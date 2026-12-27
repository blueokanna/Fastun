//! How the queues of every Unix system move frames: a descriptor that is read into slots, a
//! block of memory each, and written with gathered pieces. A system brings only the calls that
//! move more than one frame at a time, where it has any; the rest is the same everywhere.

use crate::os::{self as io, ErrorKind, Instant, fd::RawFd};
use alloc::{sync::Arc, vec::Vec};
#[cfg(feature = "std")]
use core::task::{Context, Poll};

use crate::wire::{Takes, Writes};

use super::{Port, Queue, Signal};
use crate::block::{Block, Pool};
use crate::io::{Filled, Loan, Loans, ReaderStats, Submission, SubmitError, Wait, WriterStats};

/// The room for one frame: the largest IPv6 packet of 65,535 bytes of payload and its header,
/// behind the longest prefix, rounded to a cache line.
pub const SLOT: usize = 65_536 + 128;
const INITIAL_SLOTS: usize = 8;

/// The slots of a reader: a block for each frame of a batch. A frame that was taken out of its
/// batch keeps its block, and the slot gets another before it is read into again.
pub struct Slots {
    slots: Vec<Slot>,
    pool: Arc<Pool>,
}

#[derive(Default)]
struct Slot {
    block: Option<Arc<Block>>,
    filled: bool,
}

impl Slots {
    /// `count` slots.
    pub fn new(count: usize) -> io::Result<Slots> {
        let (pool, initial) = Pool::new(SLOT, count.min(INITIAL_SLOTS))?;
        let mut slots = Vec::new();
        slots.try_reserve_exact(count).map_err(io::reserve_error)?;
        slots.extend(initial.into_iter().map(|block| Slot {
            block: Some(block),
            filled: false,
        }));
        slots.resize_with(count, Slot::default);
        Ok(Slots { slots, pool })
    }

    /// The room of slot `index`, for the device to fill.
    #[cfg(any(target_vendor = "apple", test))]
    pub fn room(&mut self, index: usize) -> io::Result<&mut [u8]> {
        let block = self.slots[index].prepare(&self.pool)?;
        // SAFETY: the slot is the only owner of the block, so nothing else refers to its bytes.
        Ok(unsafe { core::slice::from_raw_parts_mut(block.start().as_ptr(), block.len()) })
    }

    /// The first `len` bytes of slot `index`, which the device filled since the slot's room was
    /// asked for, as what a read found.
    #[cfg(any(target_vendor = "apple", test))]
    pub fn filled(&mut self, index: usize, len: usize) -> Found<'_> {
        let slot = &mut self.slots[index];
        assert!(
            !slot.filled,
            "a slot is filled once before its room is asked for again"
        );
        let block = slot
            .block
            .as_ref()
            .expect("the slot was prepared for reading");
        slot.filled = true;
        // SAFETY: as in `room`; the bytes are lent until the slot's room is asked for again.
        unsafe { Found::pooled(block, len.min(block.len())) }
    }
}

impl Slot {
    fn prepare(&mut self, pool: &Arc<Pool>) -> io::Result<&Arc<Block>> {
        if self
            .block
            .as_mut()
            .is_none_or(|block| !Block::can_reuse(block))
        {
            self.block = None;
            self.block = Some(pool.block()?);
        }
        self.filled = false;
        Ok(self.block.as_ref().expect("the slot has a writable block"))
    }
}

/// What a read found for one frame: its bytes with whatever the device put in front.
pub struct Found<'a> {
    pub bytes: &'a mut [u8],
    /// The block the bytes lie in, if no other frame lies there.
    pub block: Option<&'a Arc<Block>>,
}

impl<'a> Found<'a> {
    /// The block is exclusive to this slot, the range was filled, and no other loan covers it.
    unsafe fn pooled(block: &'a Arc<Block>, len: usize) -> Self {
        // SAFETY: the caller guarantees the initialized range is exclusively accessible.
        let bytes = unsafe { core::slice::from_raw_parts_mut(block.start().as_ptr(), len) };
        Self {
            bytes,
            block: Some(block),
        }
    }
}

/// A batch stops growing at this many bytes, so its first frame is written again while it is
/// still in the cache and the flow's round trip does not stretch.
#[cfg(not(target_vendor = "apple"))]
pub const BATCH_BYTES: usize = 256 * 1024;

/// What a device says about itself to the ends of its queues.
pub trait Facts: Send + Sync + 'static {
    /// What the device takes, and how its frames are laid out, as of now.
    fn takes(&self) -> Takes;
}

/// How a system reads the frames that are ready.
pub trait Read: Send + 'static {
    /// How many slots a reader of up to `frames` frames per batch reads into.
    fn slots(&self, frames: usize) -> usize {
        frames
    }

    /// Reads what is ready, without waiting, at most `frames` frames, a frame into a slot, and
    /// hands `frame` each of them in order.
    fn read(
        &mut self,
        fd: RawFd,
        slots: &mut Slots,
        frames: usize,
        stats: &mut ReaderStats,
        frame: impl FnMut(Found<'_>),
    ) -> Filled;
}

/// How a system hands a device the writes of a list.
pub trait Write: Send + 'static {
    /// Hands the device the writes of `list` in order, without waiting, until it takes no more,
    /// and returns how many it took.
    fn write(&mut self, fd: RawFd, list: &impl Writes, stats: &mut WriterStats) -> Submission;

    /// The same way of writing for one more writer of the queue, with memory of its own.
    fn try_clone(&self) -> io::Result<Self>
    where
        Self: Sized;
}

/// The reading end of a queue.
pub struct Source<T: Facts, R: Read> {
    reads: R,
    slots: Slots,
    frames: usize,
    port: Port,
    tunnel: Arc<T>,
}

impl<T: Facts, R: Read> Source<T, R> {
    pub(crate) fn new(
        tunnel: Arc<T>,
        queue: &Arc<Queue>,
        reads: R,
        frames: usize,
    ) -> io::Result<Source<T, R>> {
        let slots = Slots::new(reads.slots(frames))?;
        Ok(Source {
            reads,
            slots,
            frames,
            port: Port::new(queue.clone(), false),
            tunnel,
        })
    }
}

impl<T: Facts, R: Read> Wait for Source<T, R> {
    #[cfg(feature = "std")]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.port.poll_ready(cx)
    }

    fn wait(&mut self, signal: Option<&Signal>, deadline: Option<Instant>) -> io::Result<()> {
        self.port.wait(signal, deadline)
    }
}

// SAFETY: every frame lies in a slot of its own, or in its own stretch of memory that the way
// of reading owns; the source writes to either only when it fills, and to a slot's block only
// while no frame that was taken out of a batch holds the block.
unsafe impl<T: Facts, R: Read> crate::io::Source for Source<T, R> {
    fn fill(&mut self, frames: &mut Loans<'_>, stats: &mut ReaderStats) -> Filled {
        let framing = self.tunnel.takes().framing;
        let mut malformed = 0;
        let filled = self.reads.read(
            self.port.fd(),
            &mut self.slots,
            self.frames,
            stats,
            |found| match framing.decode(found.bytes) {
                Some(decoded) => frames.push(Loan::new(found.bytes, decoded, found.block)),
                None => malformed += 1,
            },
        );
        stats.malformed += malformed;
        filled
    }
}

/// The writing end of a queue.
pub struct Sink<T: Facts, W: Write> {
    writes: W,
    port: Port,
    tunnel: Arc<T>,
}

impl<T: Facts, W: Write> Sink<T, W> {
    pub(crate) fn new(tunnel: Arc<T>, queue: &Arc<Queue>, writes: W) -> Sink<T, W> {
        Sink {
            writes,
            port: Port::new(queue.clone(), true),
            tunnel,
        }
    }
}

impl<T: Facts, W: Write> Wait for Sink<T, W> {
    #[cfg(feature = "std")]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.port.poll_ready(cx)
    }

    fn wait(&mut self, signal: Option<&Signal>, deadline: Option<Instant>) -> io::Result<()> {
        self.port.wait(signal, deadline)
    }
}

impl<T: Facts, W: Write> crate::io::Sink for Sink<T, W> {
    fn takes(&self) -> Takes {
        self.tunnel.takes()
    }

    fn write(&mut self, list: &impl Writes, stats: &mut WriterStats) -> Submission {
        self.writes.write(self.port.fd(), list, stats)
    }

    fn try_clone(&self) -> io::Result<Self> {
        Ok(Sink {
            writes: self.writes.try_clone()?,
            port: self.port.for_writer()?,
            tunnel: self.tunnel.clone(),
        })
    }
}

/// Reads a frame per call, one into each slot: what every system can do.
#[cfg(not(target_vendor = "apple"))]
#[derive(Default)]
pub struct Each;

#[cfg(not(target_vendor = "apple"))]
impl Read for Each {
    fn read(
        &mut self,
        fd: RawFd,
        slots: &mut Slots,
        frames: usize,
        stats: &mut ReaderStats,
        frame: impl FnMut(Found<'_>),
    ) -> Filled {
        read_each(fd, slots, 0, frames, stats, frame).0
    }
}

/// Reads a frame per call into the slots from `first` on, until the device is empty, slot
/// `frames` is reached or the batch has its bytes. Also returns how many frames it read.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn read_each(
    fd: RawFd,
    slots: &mut Slots,
    first: usize,
    frames: usize,
    stats: &mut ReaderStats,
    mut frame: impl FnMut(Found<'_>),
) -> (Filled, usize) {
    let mut bytes = 0;
    for (received, slot) in slots.slots[first..frames].iter_mut().enumerate() {
        let block = match slot.prepare(&slots.pool) {
            Ok(block) => block,
            Err(error) => return (Filled::failed(error), received),
        };
        let len = loop {
            // SAFETY: the slot has exclusive access to the block and its memory is writable.
            let read = unsafe { libc::read(fd, block.start().as_ptr().cast(), block.len()) };
            stats.calls += 1;
            if read > 0 {
                break read as usize;
            }
            if read == 0 {
                return (Filled::failed(nothing()), received);
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                ErrorKind::WouldBlock => return (Filled::dry(), received),
                ErrorKind::Interrupted => continue,
                _ => return (Filled::failed(error), received),
            }
        };
        // SAFETY: the read initialized this many bytes, and no other frame uses the slot.
        frame(unsafe { Found::pooled(block, len) });
        slot.filled = true;
        bytes += len;
        if bytes >= BATCH_BYTES {
            return (Filled::more(), received + 1);
        }
    }
    (Filled::more(), frames - first)
}

/// A read that came back with nothing: these devices hand over whole frames or fail.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn nothing() -> io::Error {
    io::Error::new(ErrorKind::UnexpectedEof, "the device returned nothing")
}

/// Pointers to the pieces of writes, which are borrowed for the length of one call.
#[derive(Default)]
pub struct IoVecs(Vec<libc::iovec>);

// SAFETY: the pointers are only dereferenced by the system call made while the pieces they
// point at are borrowed, and the list is cleared before it is filled again.
unsafe impl Send for IoVecs {}
// SAFETY: as above; shared access never dereferences the pointers.
unsafe impl Sync for IoVecs {}

impl IoVecs {
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// Appends one frame and returns the number of slices.
    #[cfg(target_vendor = "apple")]
    pub(crate) fn gather(&mut self, list: &impl Writes, index: usize) -> io::Result<usize> {
        let before = self.0.len();
        let mut result = Ok(());
        list.pieces(index, |piece| {
            if result.is_ok() {
                result = if self.0.len() - before == crate::wire::MAX_PIECES {
                    Err(ErrorKind::InvalidInput.into())
                } else {
                    self.push(piece)
                };
            }
        });
        result.map(|()| self.0.len() - before)
    }

    fn push(&mut self, piece: &[u8]) -> io::Result<()> {
        if self.0.len() == self.0.capacity() {
            self.0.try_reserve(1).map_err(io::reserve_error)?;
        }
        self.0.push(vector(piece));
        Ok(())
    }

    /// A short write cannot be resumed. The next write would start a new frame.
    #[cfg(not(target_os = "ios"))]
    pub(crate) fn write_frame(
        &mut self,
        fd: RawFd,
        list: &impl Writes,
        index: usize,
        stats: &mut WriterStats,
    ) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(frame) = list.contiguous(index) {
            stats.calls += 1;
            // SAFETY: the slice keeps the entire frame readable through the call.
            let written = retry(|| unsafe { libc::write(fd, frame.as_ptr().cast(), frame.len()) });
            return frame_written(written?, frame.len());
        }
        // Most frames have one piece or a prefix followed by a few payload slices.
        const INLINE: usize = 8;
        let mut inline = [const { core::mem::MaybeUninit::<libc::iovec>::uninit() }; INLINE];
        let (mut count, mut size) = (0, 0usize);
        let mut status = Ok(());
        list.pieces(index, |piece| {
            if status.is_err() {
                return;
            }
            if count == crate::wire::MAX_PIECES {
                status = Err(ErrorKind::InvalidInput.into());
                return;
            }
            size = size.saturating_add(piece.len());
            if count < INLINE {
                inline[count].write(vector(piece));
            } else {
                status = (|| {
                    if count == INLINE {
                        // A previous call can unwind before clearing the heap buffer.
                        self.clear();
                        // SAFETY: every inline entry was initialized by a preceding visit.
                        let head =
                            unsafe { core::slice::from_raw_parts(inline.as_ptr().cast(), INLINE) };
                        self.0.try_reserve(INLINE + 1).map_err(io::reserve_error)?;
                        self.0.extend_from_slice(head);
                    }
                    self.push(piece)
                })();
            }
            count += 1;
        });
        let result = status.and_then(|()| {
            if size == 0 || size > isize::MAX as usize {
                return Err(ErrorKind::InvalidInput.into());
            }
            stats.calls += 1;
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if count == 1 {
                let entry = unsafe { inline[0].assume_init_ref() };
                return retry(|| unsafe { libc::write(fd, entry.iov_base, entry.iov_len) });
            }
            let iov = if count <= INLINE {
                inline.as_ptr().cast()
            } else {
                self.0.as_ptr()
            };
            retry(|| unsafe { libc::writev(fd, iov, count as libc::c_int) })
        });
        self.clear();
        frame_written(result?, size)
    }

    #[cfg(target_vendor = "apple")]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(target_vendor = "apple")]
    pub(crate) fn as_ptr(&self) -> *const libc::iovec {
        self.0.as_ptr()
    }
}

#[cfg(not(target_os = "ios"))]
fn frame_written(written: usize, expected: usize) -> io::Result<()> {
    if written != expected {
        return Err(io::Error::new(ErrorKind::WriteZero, "short device write"));
    }
    Ok(())
}

fn vector(piece: &[u8]) -> libc::iovec {
    libc::iovec {
        iov_base: piece.as_ptr().cast_mut().cast(),
        iov_len: piece.len(),
    }
}

/// Writes a frame per call, its pieces gathered: what every system can do.
#[cfg(not(target_vendor = "apple"))]
#[derive(Default)]
pub struct Gathered {
    iov: IoVecs,
}

#[cfg(not(target_vendor = "apple"))]
impl Write for Gathered {
    fn write(&mut self, fd: RawFd, list: &impl Writes, stats: &mut WriterStats) -> Submission {
        for index in 0..list.count() {
            let result = self.iov.write_frame(fd, list, index, stats);
            match wrote(result, stats) {
                Ok(Wrote::Taken) => (),
                Ok(Wrote::Full) => return Ok(index),
                Err(error) => return Err(write_failure(index, error, stats)),
            }
        }
        Ok(list.count())
    }

    fn try_clone(&self) -> io::Result<Gathered> {
        Ok(Gathered::default())
    }
}

/// Makes a system call again while a signal interrupts it. A negative result becomes the error.
pub(crate) fn retry(mut call: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        let result = call();
        if result >= 0 {
            return Ok(result as usize);
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Whether a device took a write.
pub(crate) enum Wrote {
    /// Taken, or refused on its own and counted as dropped.
    Taken,
    /// The device is full.
    Full,
}

/// What a write came to: counted as taken, counted as dropped when the system refused it on its
/// own, such as a packet it found malformed or a write to an interface that is down, or an error
/// when the device is gone.
pub(crate) fn wrote(result: io::Result<()>, stats: &mut WriterStats) -> io::Result<Wrote> {
    let Err(error) = result else {
        stats.writes += 1;
        return Ok(Wrote::Taken);
    };
    let reason: fn(&mut crate::WriteDrops) -> &mut u64 = match error.raw_os_error() {
        Some(libc::EAGAIN) => return Ok(Wrote::Full),
        Some(libc::EINVAL | libc::EMSGSIZE) => |drops: &mut crate::WriteDrops| &mut drops.invalid,
        Some(libc::ENOBUFS | libc::ENOMEM) => |drops: &mut crate::WriteDrops| &mut drops.no_buffer,
        Some(libc::ENETDOWN) => |drops: &mut crate::WriteDrops| &mut drops.link_down,
        _ => return Err(error),
    };
    stats.dropped(reason, 1);
    Ok(Wrote::Taken)
}

pub(crate) fn write_failure(
    index: usize,
    error: io::Error,
    stats: &mut WriterStats,
) -> SubmitError {
    if error.kind() == ErrorKind::WriteZero {
        stats.dropped(|drops| &mut drops.short_write, 1);
        return SubmitError::new(index + 1, error);
    }
    SubmitError::new(index, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detach(found: Found<'_>) -> Arc<Block> {
        let block = found.block.unwrap();
        let ptr = core::ptr::NonNull::new(Arc::as_ptr(block).cast_mut()).unwrap();
        unsafe { Block::detach(ptr) }
    }

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn vectored_writes_reuse_the_buffer_across_frame_sizes() {
        use crate::wire::{BatchLimits, Framing, Prefix};
        use std::os::{fd::AsRawFd, unix::net::UnixDatagram};

        let (sender, receiver) = UnixDatagram::pair().unwrap();
        receiver
            .set_read_timeout(Some(core::time::Duration::from_secs(1)))
            .unwrap();
        let takes = Takes {
            framing: Framing {
                ethernet: false,
                prefix: Prefix::None,
            },
            tcp: false,
            udp: false,
            udp_max_segments: 0,
            max_frame: 1500,
        };
        let mut iov = IoVecs::default();
        let mut stats = WriterStats::default();
        let mut received = [0; 32];
        for (round, count) in [1, 8, 9, 17, 1, 9].into_iter().enumerate() {
            let data: [u8; 17] = core::array::from_fn(|i| (round * 17 + i) as u8);
            let pieces: [&[u8]; 17] = data.each_ref().map(core::slice::from_ref);
            let list = takes
                .vectored(BatchLimits::default(), &pieces[..count])
                .unwrap();
            iov.write_frame(sender.as_raw_fd(), &list, 0, &mut stats)
                .unwrap();
            let len = receiver.recv(&mut received).unwrap();
            assert_eq!(&received[..len], &data[..count]);
        }
        assert_eq!(stats.calls, 6);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_failed_replacement_preserves_both_read_and_unread_packets() {
        use std::os::{fd::AsRawFd, unix::net::UnixDatagram};

        let (sender, receiver) = UnixDatagram::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        sender.send(b"first").unwrap();
        sender.send(b"second").unwrap();
        let mut slots = Slots::new(2).unwrap();
        // Force a failed reservation for the second slot without exhausting system memory.
        slots.slots[1].block = None;
        let pool = core::mem::replace(&mut slots.pool, Pool::new(usize::MAX, 0).unwrap().0);
        let mut stats = ReaderStats::default();
        let mut packets = Vec::new();
        let (filled, read) = read_each(
            receiver.as_raw_fd(),
            &mut slots,
            0,
            2,
            &mut stats,
            |frame| {
                packets.push(frame.bytes.to_vec());
            },
        );
        assert_eq!(read, 1);
        assert_eq!(filled.error.unwrap().kind(), ErrorKind::OutOfMemory);
        slots.pool = pool;
        let (filled, read) = read_each(
            receiver.as_raw_fd(),
            &mut slots,
            1,
            2,
            &mut stats,
            |frame| {
                packets.push(frame.bytes.to_vec());
            },
        );
        assert_eq!(read, 1);
        assert!(filled.error.is_none());
        assert_eq!(packets, [b"first".as_slice(), b"second".as_slice()]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_short_write_is_never_counted_or_retried_as_a_frame() {
        use crate::wire::{BatchLimits, Framing, Prefix};
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let mut fds = [-1; 2];
        // SAFETY: pipe2 fills both slots with new descriptors on success.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        // SAFETY: each end is now owned exactly once.
        let [_read, write] = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        let fd = write.as_raw_fd();
        // SAFETY: this command takes no further argument.
        let capacity = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
        assert!(capacity > 0);
        let takes = Takes {
            framing: Framing {
                ethernet: false,
                prefix: Prefix::None,
            },
            tcp: false,
            udp: false,
            udp_max_segments: 0,
            max_frame: usize::MAX,
        };
        let body = alloc::vec![0; capacity as usize];
        let pieces = [&b"x"[..], &body];
        let list = takes.vectored(BatchLimits::default(), &pieces).unwrap();
        let mut stats = WriterStats::default();
        let error = Gathered::default()
            .write(fd, &list, &mut stats)
            .unwrap_err();
        assert_eq!(error.error.kind(), ErrorKind::WriteZero);
        assert_eq!(error.retired, 1);
        assert_eq!(
            (stats.calls, stats.writes, stats.drops.short_write),
            (1, 0, 1)
        );
    }

    #[test]
    fn a_slot_whose_frame_was_taken_gets_another_block() {
        let mut slots = Slots::new(2).unwrap();
        let first = slots.room(0).unwrap().as_mut_ptr();
        slots.room(0).unwrap()[..3].copy_from_slice(b"abc");
        let found = slots.filled(0, 3);
        assert_eq!(found.bytes, b"abc");
        let taken = detach(found);
        let second = slots.room(0).unwrap().as_mut_ptr();
        assert_ne!(second, first);
        slots.room(0).unwrap().fill(0xff);
        // SAFETY: the block is the taken frame's alone.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(taken.start().as_ptr(), 3) },
            b"abc"
        );
        assert!(slots.filled(0, 1).block.is_some());
        assert_eq!(slots.room(0).unwrap().as_mut_ptr(), second);
        drop(taken);
        slots.room(1).unwrap();
        let other = detach(slots.filled(1, 1));
        assert_eq!(slots.room(1).unwrap().as_mut_ptr(), first);
        drop(other);
    }

    #[test]
    fn a_detached_frame_dropped_on_another_thread_allows_slot_reuse() {
        let mut slots = Slots::new(1).unwrap();
        let start = slots.room(0).unwrap().as_mut_ptr();
        let owned = detach(slots.filled(0, 1));
        std::thread::spawn(move || drop(owned)).join().unwrap();
        assert_eq!(slots.room(0).unwrap().as_mut_ptr(), start);
    }

    #[test]
    #[should_panic(expected = "a slot is filled once")]
    fn a_slot_is_not_lent_twice() {
        let mut slots = Slots::new(1).unwrap();
        slots.room(0).unwrap();
        slots.filled(0, 1);
        slots.filled(0, 1);
    }
}
