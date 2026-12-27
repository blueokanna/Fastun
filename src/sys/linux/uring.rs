//! TUN receive batching with registered buffers. The kernel pins every in-flight page.

use std::io::{Error, ErrorKind, Result};
use std::ops::Range;
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};

use io_uring::{IoUring, Probe, opcode, squeue, types};

use super::kernel_version;
use crate::device::{Options, Uring};
use crate::io::{Filled, ReaderStats};
use crate::sys::unix::transport::{Each, Found, Read, SLOT, Slots, nothing, read_each};

const RX_ENTRIES: usize = 8;
const STREAM_OFFSET: u64 = u64::MAX;

pub(super) type Mode = Uring;

pub(super) fn choose(options: &Options) -> Result<Mode> {
    match options.uring {
        Uring::Off => Ok(Uring::Off),
        Uring::Auto => Ok(if available().is_ok() {
            Uring::Auto
        } else {
            Uring::Off
        }),
        Uring::Required => available().map(|()| Uring::Required),
    }
}

pub(super) fn adopted() -> Mode {
    Uring::Off
}

fn available() -> Result<()> {
    if kernel_version() < (6, 4) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "TUN io_uring needs Linux 6.4 or later",
        ));
    }
    let mut ring = RegisteredRing::new(2, 4096)?;
    let mut probe = Probe::new();
    retry_interrupted(|| ring.ring.submitter().register_probe(&mut probe))?;
    if !probe.is_supported(opcode::ReadFixed::CODE) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "io_uring fixed reads are unavailable",
        ));
    }
    // SAFETY: the probe request references no buffers or descriptors.
    unsafe { ring.ring.submission().push(&opcode::Nop::new().build()) }.map_err(Error::other)?;
    retry_interrupted(|| ring.ring.submit_and_wait(1))?;
    Ok(())
}

fn retry_interrupted<T>(mut call: impl FnMut() -> Result<T>) -> Result<T> {
    loop {
        match call() {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

struct Mapping {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is owned by one endpoint. Transferring ownership leaves its address fixed.
unsafe impl Send for Mapping {}

impl Mapping {
    fn new(len: usize) -> Result<Self> {
        // SAFETY: a new private anonymous mapping with no requested address.
        let raw = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        let Some(base) = NonNull::new(raw.cast()) else {
            // SAFETY: mmap just returned this range.
            unsafe { libc::munmap(raw, len) };
            return Err(Error::other("io_uring buffer was mapped at address zero"));
        };
        let area = Self { base, len };
        // SAFETY: the mapping is live. Excluding it from fork prevents copy-on-write aliases.
        if unsafe { libc::madvise(raw, len, libc::MADV_DONTFORK) } < 0 {
            return Err(Error::last_os_error());
        }
        Ok(area)
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: callers only access memory before submission or after all CQEs were read.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this removes the userspace mapping. Fixed I/O uses pinned backing pages, which
        // remain valid until the kernel has finished tearing down the ring.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.len) };
    }
}

struct RegisteredRing {
    // Close the ring before unmapping the userspace address range.
    ring: IoUring,
    area: Mapping,
}

impl RegisteredRing {
    fn new(entries: usize, bytes: usize) -> Result<Self> {
        let area = Mapping::new(bytes)?;
        let ring = retry_interrupted(|| IoUring::new(entries as u32))?;
        let region = libc::iovec {
            iov_base: area.base.as_ptr().cast(),
            iov_len: bytes,
        };
        // SAFETY: `area` stays mapped until after `ring` closes. Only fixed operations use it.
        retry_interrupted(|| unsafe { ring.submitter().register_buffers(&[region]) })?;
        Ok(Self { ring, area })
    }

    fn execute(
        &mut self,
        fd: RawFd,
        spans: &[Range<usize>],
        results: &mut [i32],
        calls: &mut u64,
    ) -> Result<()> {
        {
            let mut sq = self.ring.submission();
            for (index, span) in spans.iter().enumerate() {
                let address = self.area.base.as_ptr().wrapping_add(span.start);
                let len = span.len() as u32;
                let entry = opcode::ReadFixed::new(types::Fd(fd), address, len, 0)
                    .offset(STREAM_OFFSET)
                    .rw_flags(libc::RWF_NOWAIT)
                    .build();
                let entry = if index + 1 == spans.len() {
                    entry
                } else {
                    // A short read is a frame. Keep the chain ordered even on short reads.
                    entry.flags(squeue::Flags::IO_HARDLINK)
                };
                // SAFETY: the SQE addresses only the registered mapping, in a disjoint span for
                // each read. On any error the caller drops the ring before reusing its storage.
                unsafe { sq.push(&entry.user_data(index as u64)) }.map_err(Error::other)?;
            }
        }
        let mut completed = 0;
        let mut seen = 0u64;
        while completed < spans.len() {
            *calls += 1;
            let outcome = self.ring.submit_and_wait(spans.len() - completed);
            for cqe in self.ring.completion() {
                let index = cqe.user_data() as usize;
                if index >= spans.len() || seen & (1 << index) != 0 {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "unexpected io_uring completion",
                    ));
                }
                results[index] = cqe.result();
                seen |= 1 << index;
                completed += 1;
            }
            if completed < spans.len()
                && let Err(error) = outcome
                && error.kind() != ErrorKind::Interrupted
            {
                return Err(error);
            }
        }
        Ok(())
    }
}

struct Backend {
    mode: Mode,
    ring: Option<RegisteredRing>,
}

impl Backend {
    fn open(mode: Mode, entries: usize, bytes: usize) -> Result<Self> {
        let ring = match mode {
            Uring::Off => None,
            Uring::Auto => RegisteredRing::new(entries, bytes).ok(),
            Uring::Required => Some(RegisteredRing::new(entries, bytes)?),
        };
        Ok(Self { mode, ring })
    }

    fn ring(&mut self) -> Result<Option<&mut RegisteredRing>> {
        if self.ring.is_none() && matches!(self.mode, Uring::Required) {
            return Err(Error::other("the required io_uring backend has failed"));
        }
        Ok(self.ring.as_mut())
    }

    fn unsupported(&mut self) -> Result<()> {
        self.ring = None;
        if matches!(self.mode, Uring::Required) {
            return Err(Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        Ok(())
    }
}

pub struct Reads {
    backend: Backend,
    ahead: usize,
}

impl Reads {
    pub(super) fn new(mode: Mode, frames: usize) -> Result<Self> {
        let entries = frames.saturating_sub(1).min(RX_ENTRIES);
        let mode = if entries < 2 { Uring::Off } else { mode };
        Ok(Self {
            backend: Backend::open(mode, entries.next_power_of_two(), entries * SLOT)?,
            ahead: 0,
        })
    }
}

impl Read for Reads {
    fn read(
        &mut self,
        fd: RawFd,
        slots: &mut Slots,
        frames: usize,
        stats: &mut ReaderStats,
        mut frame: impl FnMut(Found<'_>),
    ) -> Filled {
        let ring = match self.backend.ring() {
            Ok(Some(ring)) => ring,
            Ok(None) => return Each.read(fd, slots, frames, stats, frame),
            Err(error) => return Filled::failed(error),
        };
        if self.ahead < 2 {
            let (filled, received) = read_each(fd, slots, 0, frames, stats, frame);
            self.ahead = received.saturating_sub(1).min(RX_ENTRIES);
            return filled;
        }
        let (filled, received) = read_each(fd, slots, 0, 1, stats, &mut frame);
        if received == 0 {
            self.ahead = 0;
            return filled;
        }
        let count = self.ahead.min(ring.area.len / SLOT);
        let spans: [_; RX_ENTRIES] = std::array::from_fn(|index| index * SLOT..(index + 1) * SLOT);
        let mut results = [0; RX_ENTRIES];
        if let Err(error) = ring.execute(fd, &spans[..count], &mut results, &mut stats.calls) {
            self.backend.ring = None;
            return Filled::failed(error);
        }
        if refused_fixed(&results[..count]) {
            if let Err(error) = self.backend.unsupported() {
                return Filled::failed(error);
            }
            return read_each(fd, slots, 1, frames, stats, frame).0;
        }
        let mut filled = if results[count - 1] == -libc::EAGAIN {
            Filled::dry()
        } else {
            Filled::more()
        };
        let mut received = 0;
        for (&result, data) in results[..count]
            .iter()
            .zip(ring.area.bytes().as_chunks_mut::<SLOT>().0)
        {
            match result {
                1.. if result as usize <= SLOT => {
                    frame(Found {
                        bytes: &mut data[..result as usize],
                        block: None,
                    });
                    received += 1;
                }
                code if code == -libc::EAGAIN || code == -libc::EINTR => {}
                code if filled.error.is_none() => {
                    filled.error = Some(match code {
                        0 => nothing(),
                        1.. => Error::new(ErrorKind::InvalidData, "oversized io_uring read result"),
                        _ => Error::from_raw_os_error(-code),
                    });
                }
                _ => {}
            }
        }
        self.ahead = if filled.dry {
            received
        } else {
            (received + 1).min(RX_ENTRIES)
        };
        filled
    }
}

fn refused_fixed(results: &[i32]) -> bool {
    results.first() == Some(&-libc::EOPNOTSUPP)
        && results
            .iter()
            .all(|&code| code == -libc::EOPNOTSUPP || code == -libc::ECANCELED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_auto_mode_can_resume_with_syscalls_after_fixed_io_is_refused() {
        let mut auto = Backend {
            mode: Uring::Auto,
            ring: None,
        };
        auto.unsupported().unwrap();
        assert!(matches!(auto.ring(), Ok(None)));

        let mut required = Backend {
            mode: Uring::Required,
            ring: None,
        };
        assert_eq!(
            required.unsupported().unwrap_err().raw_os_error(),
            Some(libc::EOPNOTSUPP)
        );
        assert!(matches!(required.ring(), Err(error) if error.kind() == ErrorKind::Other));
    }
}
