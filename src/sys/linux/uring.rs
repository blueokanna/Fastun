//! TUN batching with registered buffers. The kernel owns a pin on any in-flight page.

use std::io::{Error, ErrorKind, Result};
use std::ops::Range;
use std::os::fd::RawFd;
use std::ptr::{self, NonNull};

use fastun_wire::Writes as List;
use io_uring::{IoUring, Probe, opcode, squeue, types};

use super::kernel_version;
use crate::device::{Options, Uring};
use crate::io::{Filled, ReaderStats, WriterStats};
use crate::sys::unix::transport::{
    BATCH_BYTES, Each, Found, Gathered, Read, SLOT, Slots, Write, Wrote, nothing, read_each, wrote,
};

const RX_ENTRIES: usize = 8;
const TX_ENTRIES: usize = 64;
const STREAM_OFFSET: u64 = u64::MAX;

pub(super) type Mode = Uring;

pub(super) fn choose(options: &Options) -> Result<Mode> {
    match options.uring {
        Uring::Off => Ok(Uring::Off),
        Uring::Auto => Ok(adopted()),
        Uring::Required => available().map(|()| Uring::Required),
    }
}

pub(super) fn adopted() -> Mode {
    if available().is_ok() {
        Uring::Auto
    } else {
        Uring::Off
    }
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
    ring.ring.submitter().register_probe(&mut probe)?;
    if !probe.is_supported(opcode::ReadFixed::CODE) || !probe.is_supported(opcode::WriteFixed::CODE)
    {
        return Err(Error::new(
            ErrorKind::Unsupported,
            "io_uring fixed reads and writes are unavailable",
        ));
    }
    // SAFETY: the probe request references no buffers or descriptors.
    unsafe { ring.ring.submission().push(&opcode::Nop::new().build()) }.map_err(Error::other)?;
    ring.ring.submit_and_wait(1)?;
    Ok(())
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

#[derive(Clone, Copy)]
enum Operation {
    Read,
    Write,
}

impl RegisteredRing {
    fn new(entries: usize, bytes: usize) -> Result<Self> {
        let area = Mapping::new(bytes)?;
        let ring = IoUring::new(entries as u32)?;
        let region = libc::iovec {
            iov_base: area.base.as_ptr().cast(),
            iov_len: bytes,
        };
        // SAFETY: `area` stays mapped until after `ring` closes. Only fixed operations use it.
        unsafe { ring.submitter().register_buffers(&[region]) }?;
        Ok(Self { ring, area })
    }

    fn execute(
        &mut self,
        fd: RawFd,
        operation: Operation,
        spans: &[Range<usize>],
        results: &mut [i32],
        calls: &mut u64,
    ) -> Result<()> {
        {
            let mut sq = self.ring.submission();
            for (index, span) in spans.iter().enumerate() {
                let address = self.area.base.as_ptr().wrapping_add(span.start);
                let len = span.len() as u32;
                let (entry, link) = match operation {
                    Operation::Read => (
                        opcode::ReadFixed::new(types::Fd(fd), address, len, 0)
                            .offset(STREAM_OFFSET)
                            .rw_flags(libc::RWF_NOWAIT)
                            .build(),
                        // A short read is a frame. Keep the chain ordered even on short reads.
                        squeue::Flags::IO_HARDLINK,
                    ),
                    Operation::Write => (
                        opcode::WriteFixed::new(types::Fd(fd), address, len, 0)
                            .offset(STREAM_OFFSET)
                            .rw_flags(libc::RWF_NOWAIT)
                            .build(),
                        squeue::Flags::IO_LINK,
                    ),
                };
                let entry = if index + 1 == spans.len() {
                    entry
                } else {
                    entry.flags(link)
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
        if let Err(error) = ring.execute(
            fd,
            Operation::Read,
            &spans[..count],
            &mut results,
            &mut stats.calls,
        ) {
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

pub struct Writes {
    backend: Backend,
    direct: Gathered,
}

impl Writes {
    pub(super) fn new(mode: Mode) -> Result<Self> {
        Ok(Self {
            backend: Backend::open(mode, TX_ENTRIES, BATCH_BYTES)?,
            direct: Gathered::default(),
        })
    }
}

impl Write for Writes {
    fn write(&mut self, fd: RawFd, list: &impl List, stats: &mut WriterStats) -> Result<usize> {
        let mut sent = 0;
        let mut spans = [const { 0..0 }; TX_ENTRIES];
        let mut results = [0; TX_ENTRIES];
        while let Some(ring) = self.backend.ring()? {
            if list.count() - sent < 2 {
                break;
            }
            let count = stage(ring.area.bytes(), &mut spans, list, sent);
            if count < 2 {
                break;
            }
            let results = &mut results[..count];
            if let Err(error) = ring.execute(
                fd,
                Operation::Write,
                &spans[..count],
                results,
                &mut stats.calls,
            ) {
                self.backend.ring = None;
                return Err(error);
            }
            if refused_fixed(results) {
                self.backend.unsupported()?;
                break;
            }
            for (index, (&code, span)) in results.iter().zip(&spans[..count]).enumerate() {
                if code >= 0 && code as usize == span.len() {
                    stats.writes += 1;
                    sent += 1;
                    continue;
                }
                if results[index + 1..]
                    .iter()
                    .any(|result| *result != -libc::ECANCELED)
                {
                    self.backend.ring = None;
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "unexpected io_uring write chain result",
                    ));
                }
                if code == -libc::EAGAIN {
                    return Ok(sent);
                }
                if code == -libc::EINTR {
                    break;
                }
                if code >= 0 {
                    return Err(Error::new(ErrorKind::WriteZero, "short device write"));
                }
                if code == -libc::ECANCELED {
                    return Err(Error::from_raw_os_error(libc::ECANCELED));
                }
                match wrote::<()>(Err(Error::from_raw_os_error(-code)), stats)? {
                    Wrote::Taken => sent += 1,
                    Wrote::Full => return Ok(sent),
                }
                break;
            }
        }
        self.direct
            .write(fd, &Suffix { list, start: sent }, stats)
            .map(|count| sent + count)
    }

    fn try_clone(&self) -> Result<Self> {
        Self::new(
            if matches!(self.backend.mode, Uring::Auto) && self.backend.ring.is_none() {
                Uring::Off
            } else {
                self.backend.mode
            },
        )
    }
}

fn refused_fixed(results: &[i32]) -> bool {
    results.first() == Some(&-libc::EOPNOTSUPP)
        && results
            .iter()
            .all(|&code| code == -libc::EOPNOTSUPP || code == -libc::ECANCELED)
}

fn stage(area: &mut [u8], spans: &mut [Range<usize>], list: &impl List, first: usize) -> usize {
    let mut end = 0;
    let mut count = 0;
    for (span, index) in spans.iter_mut().zip(first..list.count()) {
        let start = end;
        let mut fits = true;
        list.pieces(index, |piece| {
            fits &= piece.len() <= area.len() - end;
            if fits {
                area[end..end + piece.len()].copy_from_slice(piece);
                end += piece.len();
            }
        });
        if !fits || end == start {
            break;
        }
        *span = start..end;
        count += 1;
    }
    count
}

struct Suffix<'a, W> {
    list: &'a W,
    start: usize,
}

impl<W: List> List for Suffix<'_, W> {
    fn count(&self) -> usize {
        self.list.count() - self.start
    }

    fn pieces<'a>(&'a self, index: usize, each: impl FnMut(&'a [u8])) {
        self.list.pieces(self.start + index, each);
    }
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

        let mut required = Writes {
            backend: Backend {
                mode: Uring::Required,
                ring: None,
            },
            direct: Gathered::default(),
        };
        assert_eq!(
            required.backend.unsupported().unwrap_err().raw_os_error(),
            Some(libc::EOPNOTSUPP)
        );
        let mut stats = WriterStats::default();
        let error = required.write(-1, &TestWrites, &mut stats).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Other);
        assert_eq!(stats.calls, 0);
    }

    struct TestWrites;

    impl List for TestWrites {
        fn count(&self) -> usize {
            2
        }

        fn pieces<'a>(&'a self, index: usize, mut each: impl FnMut(&'a [u8])) {
            let [head, body] = [[&b"a"[..], &b"bc"[..]], [&b"def"[..], &b"gh"[..]]][index];
            each(head);
            each(body);
        }
    }

    #[test]
    fn staging_submits_only_complete_frames_and_preserves_their_order() {
        let mut bytes = [0; 8];
        let mut spans = [const { 0..0 }; 2];
        assert_eq!(stage(&mut bytes[..7], &mut spans, &TestWrites, 0), 1);
        assert_eq!(spans, [0..3, 0..0]);
        assert_eq!(&bytes[..3], b"abc");

        assert_eq!(stage(&mut bytes, &mut spans, &TestWrites, 0), 2);
        assert_eq!(spans, [0..3, 3..8]);
        assert_eq!(&bytes, b"abcdefgh");
    }
}
