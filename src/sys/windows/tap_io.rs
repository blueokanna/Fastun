//! Ethernet frames of a TAP-Windows adapter through overlapped reads and writes. Many reads wait
//! in the driver at once, so that frames that come close together are taken in one batch without
//! a call each; the driver completes reads in the order they were posted. Writes do not wait for
//! one another either.

use std::cell::UnsafeCell;
use std::io::{Error, ErrorKind, Result};
use std::mem::zeroed;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use crate::wire::{Framing, Prefix, Takes, Writes, gather_into};
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};

use super::tap::Tap;
use super::wait::{Event, Signal, Watch, signalled, wait};
use crate::block::Memory;
use crate::io::{Filled, Loan, Loans, PendingWrites, ReaderStats, Wait, WriterStats};

/// Room around the Ethernet payload the driver carries: the Ethernet header and one VLAN tag.
const FRAME_OVERHEAD: usize = 14 + 4;
/// Writes that may wait in the driver at once.
const WRITES: usize = 64;

/// A TAP-Windows adapter moves bare Ethernet frames.
const FRAMING: Framing = Framing {
    prefix: Prefix::None,
    ethernet: true,
};

/// One overlapped transfer: the structure the driver reports to, which stays in place while the
/// transfer runs, its event and its buffer.
struct Transfer {
    overlapped: Box<UnsafeCell<OVERLAPPED>>,
    event: Event,
    buffer: Memory,
    in_flight: Option<usize>,
}

// SAFETY: the structure and the buffer belong to the transfer and the driver; the handles may
// be used from any thread.
unsafe impl Send for Transfer {}
// SAFETY: shared access touches nothing the driver writes.
unsafe impl Sync for Transfer {}

impl Transfer {
    fn new(size: usize) -> Result<Transfer> {
        // SAFETY: plain old data.
        Ok(Transfer {
            overlapped: Box::new(UnsafeCell::new(unsafe { zeroed() })),
            event: Event::new(true)?,
            buffer: Memory::try_new(size)?,
            in_flight: None,
        })
    }

    fn prepare(&mut self) -> Result<*mut OVERLAPPED> {
        debug_assert!(self.in_flight.is_none());
        self.event.reset()?;
        // SAFETY: plain old data.
        let request = self.overlapped.get_mut();
        *request = unsafe { zeroed() };
        request.hEvent = self.event.handle();
        Ok(self.overlapped.get())
    }

    fn finished(&self) -> Result<bool> {
        signalled(self.event.handle())
    }

    fn submitted(&mut self, started: i32, size: usize) -> Result<()> {
        if started == 0 {
            let error = Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        self.in_flight = Some(size);
        Ok(())
    }

    fn complete(&mut self, handle: HANDLE) -> Result<(usize, usize)> {
        let submitted = self
            .in_flight
            .take()
            .expect("a completion requires pending I/O");
        let mut moved = 0u32;
        // SAFETY: the completion event was observed, and the request is still allocated.
        if unsafe { GetOverlappedResult(handle, self.overlapped.get(), &mut moved, 0) } == 0 {
            return Err(Error::last_os_error());
        }
        if moved as usize > submitted {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "invalid TAP transfer length",
            ));
        }
        Ok((moved as usize, submitted))
    }

    fn buffer(&mut self) -> &mut [u8] {
        debug_assert!(self.in_flight.is_none());
        // SAFETY: an idle transfer owns its allocation exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.buffer.start().as_ptr(), self.buffer.len()) }
    }

    /// Stops a running transfer and waits for it, so that its structure and buffer may go: until
    /// the system signals the event, which it does last.
    fn cancel(&mut self, handle: HANDLE) {
        if self.in_flight.is_some() {
            let mut moved = 0u32;
            // SAFETY: the transfer runs with this structure; waits until the driver lets go.
            unsafe {
                CancelIoEx(handle, self.overlapped.get());
                GetOverlappedResult(handle, self.overlapped.get(), &mut moved, 1);
                WaitForSingleObject(self.event.handle(), INFINITE);
            }
            self.in_flight = None;
        }
    }
}

/// The reading end of a TAP-Windows adapter's queue.
pub struct Source {
    /// Keeps the adapter's file open while reads run.
    tap: Arc<Tap>,
    reads: Box<[Transfer]>,
    /// The read posted first of those the driver holds or the last fill collected.
    next: usize,
    /// How many reads from `next` on the last fill collected. Their buffers hold its frames
    /// until the next fill posts them again.
    collected: usize,
    /// Calls made to post reads that the reader's statistics have not counted.
    calls: u64,
    watch: Watch,
}

impl Source {
    pub(super) fn new(tap: Arc<Tap>, capacity: usize) -> Result<Source> {
        let size = tap.frame_mtu()? as usize + FRAME_OVERHEAD;
        let reads = (0..capacity)
            .map(|_| Transfer::new(size))
            .collect::<Result<Vec<_>>>()?
            .into_boxed_slice();
        let mut source = Source {
            tap,
            reads,
            next: 0,
            collected: 0,
            calls: 0,
            watch: Watch::new()?,
        };
        for index in 0..capacity {
            source.post(index)?;
        }
        Ok(source)
    }

    /// Starts read `index`.
    fn post(&mut self, index: usize) -> Result<()> {
        let handle = self.tap.handle();
        let read = &mut self.reads[index];
        let overlapped = read.prepare()?;
        let capacity = read.buffer.len();
        // SAFETY: the buffer and the structure stay in place until the read is collected or
        // cancelled.
        let started = unsafe {
            ReadFile(
                handle,
                read.buffer.start().as_ptr(),
                capacity as u32,
                std::ptr::null_mut(),
                overlapped,
            )
        };
        self.calls += 1;
        read.submitted(started, capacity)
    }

    /// Posts again the reads whose frames were handed out, then collects the reads that
    /// finished, in the order they were posted.
    fn refill(&mut self, frames: &mut Loans<'_>, stats: &mut ReaderStats) -> Filled {
        self.watch.disarm();
        let count = self.reads.len();
        while self.collected > 0 {
            if let Err(error) = self.post(self.next) {
                return Filled::failed(error);
            }
            self.next = (self.next + 1) % count;
            self.collected -= 1;
        }
        let handle = self.tap.handle();
        while self.collected < count {
            let read = &mut self.reads[self.awaited()];
            match read.finished() {
                Ok(true) => {}
                Ok(false) => return Filled::dry(),
                Err(error) => return Filled::failed(error),
            }
            let result = read.complete(handle);
            self.collected += 1;
            let length = match result {
                Ok((length, _)) => length,
                // The system cancels the reads of a thread that ends: they go again.
                Err(error) if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => {
                    continue;
                }
                Err(error) => return Filled::failed(error),
            };
            let raw = &mut read.buffer()[..length];
            match FRAMING.decode(raw) {
                Some(decoded) => frames.push(Loan::new(raw, decoded, None)),
                None => stats.malformed += 1,
            }
        }
        Filled::more()
    }

    /// Which read finishes next.
    fn awaited(&self) -> usize {
        (self.next + self.collected) % self.reads.len()
    }
}

impl Wait for Source {
    /// Resolves at once when the read that finishes next has finished already.
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let read = &self.reads[self.awaited()];
        self.watch
            .poll_signalled(cx, read.event.handle(), None, || read.finished())
    }

    fn wait(&mut self, signal: Option<&Signal>, deadline: Option<Instant>) -> Result<()> {
        wait(
            Some(self.reads[self.awaited()].event.handle()),
            signal,
            deadline,
            None,
        )
    }
}

// SAFETY: every listed frame lies in the buffer of a read of its own, which the source owns.
// A buffer goes back to the driver only when the source fills again and posts its read anew,
// and is freed only when the source is dropped, after the reads that still run were cancelled.
unsafe impl crate::io::Source for Source {
    fn fill(&mut self, frames: &mut Loans<'_>, stats: &mut ReaderStats) -> Filled {
        let filled = self.refill(frames, stats);
        stats.calls += std::mem::take(&mut self.calls);
        filled
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let handle = self.tap.handle();
        for read in self.reads.iter_mut() {
            read.cancel(handle);
        }
        self.watch.disarm();
    }
}

/// The writing end of a TAP-Windows adapter's queue.
pub struct Sink {
    /// Keeps the adapter's file open while writes run.
    tap: Arc<Tap>,
    writes: Box<[Transfer]>,
    /// The write to use next; the oldest of the running ones is `running` writes before it.
    next: usize,
    running: usize,
    running_bytes: usize,
    /// The largest frame the driver takes.
    frame: usize,
    watch: Watch,
}

impl Sink {
    pub(super) fn new(tap: Arc<Tap>) -> Result<Sink> {
        let frame = tap.frame_mtu()? as usize + FRAME_OVERHEAD;
        let writes = (0..WRITES)
            .map(|_| Transfer::new(frame))
            .collect::<Result<Vec<_>>>()?
            .into_boxed_slice();
        Ok(Sink {
            tap,
            writes,
            next: 0,
            running: 0,
            running_bytes: 0,
            frame,
            watch: Watch::new()?,
        })
    }

    /// Starts the next write with the first `size` bytes of its buffer.
    fn start(&mut self, size: usize, stats: &mut WriterStats) -> Result<()> {
        let handle = self.tap.handle();
        let write = &mut self.writes[self.next];
        let overlapped = write.prepare()?;
        // SAFETY: the buffer and the structure stay in place until the write is collected or
        // cancelled.
        let started = unsafe {
            WriteFile(
                handle,
                write.buffer.start().as_ptr(),
                size as u32,
                std::ptr::null_mut(),
                overlapped,
            )
        };
        stats.calls += 1;
        write.submitted(started, size)?;
        self.next = (self.next + 1) % self.writes.len();
        self.running += 1;
        self.running_bytes += size;
        Ok(())
    }

    /// Collects the writes that finished, oldest first; a write the driver refused counts as
    /// dropped.
    fn reap_completed(&mut self, stats: &mut WriterStats) -> Result<()> {
        let handle = self.tap.handle();
        while self.running > 0 {
            let write = &mut self.writes[self.oldest()];
            if !write.finished()? {
                break;
            }
            self.running_bytes -= write.in_flight.expect("a running transfer has a length");
            let result = write.complete(handle);
            self.running -= 1;
            match result {
                Ok((moved, submitted)) if moved == submitted => stats.writes += 1,
                Ok(_) => stats.dropped(|drops| &mut drops.short_write, 1),
                Err(error) => {
                    stats.dropped(|drops| &mut drops.driver, 1);
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Which write is the oldest running one.
    fn oldest(&self) -> usize {
        let count = self.writes.len();
        (self.next + count - self.running) % count
    }
}

impl Wait for Sink {
    /// Resolves at once when the oldest running write has finished already.
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let write = &self.writes[self.oldest()];
        self.watch
            .poll_signalled(cx, write.event.handle(), None, || write.finished())
    }

    fn wait(&mut self, signal: Option<&Signal>, deadline: Option<Instant>) -> Result<()> {
        wait(
            Some(self.writes[self.oldest()].event.handle()),
            signal,
            deadline,
            None,
        )
    }
}

impl crate::io::Sink for Sink {
    fn takes(&self) -> Takes {
        Takes {
            framing: FRAMING,
            tcp: false,
            udp: false,
            udp_max_segments: 0,
            max_frame: self.frame,
        }
    }

    fn pending(&self) -> PendingWrites {
        PendingWrites {
            writes: self.running,
            wire_bytes: self.running_bytes,
        }
    }

    fn reap(&mut self, stats: &mut WriterStats) -> Result<()> {
        self.watch.disarm();
        self.reap_completed(stats)
    }

    /// Copies each write into the buffer of a free transfer and starts it, until every transfer
    /// runs.
    fn write(&mut self, list: &impl Writes, stats: &mut WriterStats) -> crate::io::Submission {
        self.reap(stats)
            .map_err(|error| crate::io::SubmitError::new(0, error))?;
        for index in 0..list.count() {
            let failure = |error| crate::io::SubmitError::new(index, error);
            if self.running == self.writes.len() {
                self.reap_completed(stats).map_err(failure)?;
                if self.running == self.writes.len() {
                    return Ok(index);
                }
            }
            let buffer = self.writes[self.next].buffer();
            let size = gather_into(list, index, buffer).map_err(|error| failure(error.into()))?;
            self.start(size, stats).map_err(failure)?;
        }
        Ok(list.count())
    }

    /// One more set of overlapped writes on the adapter's file.
    fn try_clone(&self) -> Result<Sink> {
        Sink::new(self.tap.clone())
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        let handle = self.tap.handle();
        for write in self.writes.iter_mut() {
            write.cancel(handle);
        }
        self.watch.disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OVERLAPPED,
    };

    #[test]
    fn a_transfer_uses_a_fresh_event_and_stays_valid_until_completion() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("fastun-overlapped-{}-{stamp}", std::process::id()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OVERLAPPED | FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)
            .unwrap();
        let handle = file.as_raw_handle();
        let mut transfer = Transfer::new(4).unwrap();

        for bytes in [b"send", b"next"] {
            transfer.buffer().copy_from_slice(bytes);
            let request = transfer.prepare().unwrap();
            assert!(!transfer.finished().unwrap());
            // SAFETY: the file and transfer stay alive until completion or cancellation.
            let started = unsafe {
                WriteFile(
                    handle,
                    transfer.buffer.start().as_ptr(),
                    4,
                    std::ptr::null_mut(),
                    request,
                )
            };
            transfer.submitted(started, 4).unwrap();
            let ready = wait(
                Some(transfer.event.handle()),
                None,
                Some(Instant::now() + Duration::from_secs(5)),
                None,
            );
            if ready.is_err() {
                transfer.cancel(handle);
            }
            ready.unwrap();
            assert_eq!(transfer.complete(handle).unwrap(), (4, 4));
        }
    }
}
