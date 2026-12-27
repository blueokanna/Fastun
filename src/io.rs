//! Queue state, frame loans, readiness and transmit backpressure.

use crate::os::{self as io, Instant, IoSlice, IoSliceMut};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::fmt;
#[cfg(feature = "std")]
use core::future::poll_fn;
use core::ops::Range;
use core::ptr::NonNull;
#[cfg(feature = "std")]
use core::task::{Context, Poll, ready};
use core::time::Duration;

use crate::wire::{
    BatchLimits, Checksum, Decoded, Frame, Gso, Packet, Parts, Pieces, Plan, SegmentCursor,
    SegmentViews, Segments, Takes, Writes,
};

use crate::block::Block;
use crate::layer::{Ip, Layer};
use crate::sys::{self, Tunnel};

mod transmit;
use transmit::Backlog;
pub use transmit::PendingWrites;

/// How long a reader that finds frames waiting every time it looks keeps its thread before it
/// hands the thread back to the scheduler.
#[cfg(feature = "std")]
const SLICE: Duration = Duration::from_micros(1000);

/// Frames a reader holds per batch unless told otherwise.
const FRAMES: usize = 64;

/// How one end of a queue waits for its device.
pub trait Wait {
    /// Resolves once the device may have more to read, or room to write, after an attempt
    /// found it had none. Whoever calls makes an attempt after every time this resolves, and
    /// calls again only after an attempt that came up empty.
    #[cfg(feature = "std")]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    /// The same, blocking the thread until then, until `signal` is triggered or until
    /// `deadline` passes.
    fn wait(&mut self, signal: Option<&sys::Signal>, deadline: Option<Instant>) -> io::Result<()>;
}

/// A frame in the memory of a [`Source`], lent to the reader.
pub struct Loan {
    data: NonNull<u8>,
    len: usize,
    link: usize,
    checksum: Checksum,
    gso: Option<Gso>,
    /// The block the frame lies in, where it has one to itself. The source holds the block for
    /// as long as the frame is lent.
    block: Option<NonNull<Block>>,
    /// The frame was taken out of its batch.
    taken: bool,
}

// SAFETY: a lent frame is a stretch of memory that only the reader touches while it is lent.
unsafe impl Send for Loan {}
// SAFETY: as above; shared access never reads through the pointers.
unsafe impl Sync for Loan {}

impl Loan {
    /// The frame that [`crate::wire::Framing::decode`] found in `raw`. `block` is the block that
    /// `raw` lies in, if it is the only frame there and the source holds the block until it
    /// fills again; without one the frame lies in memory that holds other frames too, or that
    /// the source cannot part with.
    pub fn new(raw: &mut [u8], decoded: Decoded, block: Option<&Arc<Block>>) -> Loan {
        let frame = &mut raw[decoded.start..decoded.start + decoded.len];
        let data = NonNull::from(frame).cast();
        let block = block.map(|block| {
            NonNull::new(Arc::as_ptr(block).cast_mut()).expect("an Arc is never null")
        });
        Loan {
            data,
            len: decoded.len,
            link: decoded.link,
            checksum: decoded.checksum,
            gso: decoded.gso,
            block,
            taken: false,
        }
    }

    /// # Safety
    ///
    /// The source that lent the frame has not read again since, nor been told that the frame
    /// is done with, and no other reference to the bytes is alive.
    unsafe fn bytes<'a>(&mut self) -> &'a mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.data.as_ptr(), self.len) }
    }
}

/// Loans and their decoded byte count for one receive attempt.
pub struct Loans<'a> {
    frames: &'a mut Vec<Loan>,
    bytes: u64,
}

impl Loans<'_> {
    pub(crate) fn push(&mut self, loan: Loan) {
        self.bytes += loan.len as u64;
        self.frames.push(loan);
    }
}

/// What reading what was ready came to.
pub struct Filled {
    /// The device was found empty.
    pub dry: bool,
    /// A failure met on the way. Frames read before it stay lent.
    pub error: Option<io::Error>,
}

impl Filled {
    /// The device ran empty.
    pub fn dry() -> Filled {
        Filled {
            dry: true,
            error: None,
        }
    }

    /// The batch is full and the device may hold more.
    pub fn more() -> Filled {
        Filled {
            dry: false,
            error: None,
        }
    }

    /// Reading failed.
    pub fn failed(error: io::Error) -> Filled {
        Filled {
            dry: false,
            error: Some(error),
        }
    }
}

/// The reading end of a queue as a system has it.
///
/// # Safety
///
/// Every frame that [`Source::fill`] lists lies in memory that no other listed frame shares and
/// that stays valid, and untouched by the source, until the source fills again, is told by
/// [`Source::release`] that the frame is done with, or is dropped. A loan with a block
/// must be the sole loan of that block, lie within it, and retain the source `Arc` until
/// release. The source must regain exclusive access before reusing the block.
pub unsafe trait Source: Wait + Send {
    /// Reads the frames that are ready into the source's own memory, without waiting, and lists
    /// them in order. Frames lent before are done with.
    fn fill(&mut self, frames: &mut Loans<'_>, stats: &mut ReaderStats) -> Filled;

    /// The first `upto` frames of the last fill are done with. A source that lends memory of
    /// its driver gives it back here.
    fn release(&mut self, upto: usize) {
        let _ = upto;
    }
}

/// The writing end of a queue as a system has it.
pub trait Sink: Wait + Send {
    /// What the device takes, as it is now.
    fn takes(&self) -> Takes;

    /// Hands the device the writes of `list`, in order and without waiting, until it takes no
    /// more. Returns how many it took. A write the device refuses on its own counts as taken,
    /// and as dropped. An error includes the prefix that must never be submitted again.
    fn write(&mut self, list: &impl Writes, stats: &mut WriterStats) -> Submission;

    /// Writes submitted to the device whose completions have yet to be collected.
    /// When these are the only outstanding writes, [`Wait`] must wake for a completion.
    fn pending(&self) -> PendingWrites {
        PendingWrites::default()
    }

    /// Collects available driver completions without waiting.
    fn reap(&mut self, _stats: &mut WriterStats) -> io::Result<()> {
        Ok(())
    }

    /// One more writing end of the same queue, which writes and waits on its own: both ends
    /// may be used by different threads at the same time.
    fn try_clone(&self) -> io::Result<Self>
    where
        Self: Sized;
}

/// A submission result with an irrevocable prefix on either path.
pub type Submission = Result<usize, SubmitError>;

/// A write failure and the number of writes already retired from the input.
#[derive(Debug)]
pub struct SubmitError {
    pub(crate) retired: usize,
    pub(crate) error: io::Error,
}

impl SubmitError {
    pub(crate) fn new(retired: usize, error: io::Error) -> Self {
        Self { retired, error }
    }
}

/// Keeps a reader whose queue never runs empty from holding its thread for good: tasks woken
/// meanwhile, such as another queue's reader, would wait behind it.
#[cfg(feature = "std")]
struct Slice {
    since: Instant,
    waiting: bool,
}

#[cfg(feature = "std")]
impl Slice {
    fn new() -> Slice {
        Slice {
            since: Instant::now(),
            waiting: false,
        }
    }

    fn poll_turn(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.waiting {
            self.waiting = false;
            self.since = Instant::now();
            return Poll::Ready(());
        }
        if self.since.elapsed() < SLICE {
            return Poll::Ready(());
        }
        self.since = Instant::now();
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn wait(&mut self) {
        self.waiting = true;
    }
}

#[derive(Clone, Default)]
struct Blocking {
    interrupt: Option<Interrupt>,
    timeout: Option<Duration>,
}

impl Blocking {
    /// Fails if the interrupt is triggered; otherwise, when a call that starts now gives up. A
    /// timeout that ends later than the clock can tell never ends.
    fn start(&self) -> io::Result<Option<Instant>> {
        if self.signal().is_some_and(|signal| signal.is_set()) {
            return Err(sys::interrupted());
        }
        match self.timeout {
            Some(timeout) => Ok(io::now()?.checked_add(timeout)),
            None => Ok(None),
        }
    }

    fn signal(&self) -> Option<&sys::Signal> {
        self.interrupt.as_ref().map(|interrupt| &*interrupt.signal)
    }
}

/// Wakes a reader or writer that is blocked in one of its `blocking_` calls, from any thread.
///
/// A reader or writer watches the interrupt it was given with `set_interrupt`. Once triggered,
/// the interrupt stays triggered: every blocking call that watches it fails at once with
/// [`io::ErrorKind::Interrupted`] until [`Interrupt::reset`]. One interrupt can be given to any
/// number of readers and writers, of any devices.
#[derive(Clone)]
pub struct Interrupt {
    signal: Arc<sys::Signal>,
}

impl Interrupt {
    /// A new interrupt that is not triggered.
    pub fn new() -> io::Result<Interrupt> {
        Ok(Interrupt {
            signal: Arc::new(sys::Signal::new()?),
        })
    }

    /// Wakes every blocking call that watches the interrupt, now and until it is reset.
    pub fn trigger(&self) -> io::Result<()> {
        self.signal.trigger()
    }

    /// Lets blocking calls wait again.
    pub fn reset(&self) -> io::Result<()> {
        self.signal.reset()
    }

    /// Whether the interrupt is triggered.
    pub fn is_triggered(&self) -> bool {
        self.signal.is_set()
    }
}

impl fmt::Debug for Interrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupt")
            .field("triggered", &self.is_triggered())
            .finish()
    }
}

/// One queue of a device, with both of its ends. A device hands out each of its queues once,
/// when it is built, and a queue is split into its two ends once, so there is never more than
/// one reader of a queue. More writers of it come from [`Writer::try_clone`].
pub struct Queue<L: Layer = Ip> {
    pub(crate) tunnel: Arc<L::Tunnel>,
    pub(crate) index: usize,
}

impl<L: Layer> Queue<L> {
    /// Which of its device's queues this is, counted from zero.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The two ends of the queue. The reader holds up to 64 frames per batch.
    pub fn split(self) -> io::Result<(Reader<L>, Writer<L>)> {
        self.split_with_capacity(FRAMES)
    }

    /// The two ends of the queue, with a reader that holds up to `frames` frames per batch.
    pub fn split_with_capacity(self, frames: usize) -> io::Result<(Reader<L>, Writer<L>)> {
        if frames == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a batch holds at least one frame",
            ));
        }
        let mut lent = Vec::new();
        lent.try_reserve_exact(frames).map_err(io::reserve_error)?;
        let source = self.tunnel.source(self.index, frames)?;
        let sink = self.tunnel.sink(self.index)?;
        let reader = Reader {
            source,
            lent,
            next: 0,
            pending: None,
            dry: false,
            #[cfg(feature = "std")]
            slice: Slice::new(),
            blocking: Blocking::default(),
            stats: ReaderStats::default(),
        };
        let writer = Writer {
            sink,
            plan: Plan::new(),
            backlog: Backlog::default(),
            blocking: Blocking::default(),
            stats: WriterStats::default(),
            observer: None,
        };
        Ok((reader, writer))
    }
}

impl<L: Layer> fmt::Debug for Queue<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Queue")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

/// Reads one queue of a device: a batch of frames at a time, or one packet at a time.
///
/// `try_` methods never wait. `blocking_` methods block the thread without a runtime.
/// On Unix, asynchronous waits use the current Tokio runtime or async-io when enabled.
/// Waiting can be cancelled without discarding buffered frames.
///
/// On Unix a Tokio runtime needs its I/O driver, which `enable_io` and `enable_all` of its
/// builder turn on. Inside a runtime without it, Tokio panics when a reader or a writer first
/// waits.
pub struct Reader<L: Layer = Ip> {
    source: <L::Tunnel as Tunnel>::Source,
    lent: Vec<Loan>,
    next: usize,
    /// An error met after some frames had been read, reported once they are handed out.
    pending: Option<io::Error>,
    /// The last read found the device empty, and nothing has said since that it may have more.
    dry: bool,
    #[cfg(feature = "std")]
    slice: Slice,
    blocking: Blocking,
    stats: ReaderStats,
}

/// Writes to one queue of a device: a batch of packets at a time, each in one stretch or in
/// pieces.
///
/// A writer retains the known unwritten suffix of an admitted batch. After an error or
/// cancellation, drain that suffix before submitting another batch. Flush the writer before
/// dropping it, and use [`Writer::observe_drop`] to inspect any outstanding writes afterward.
///
/// A queue takes packets from several threads at once: [`Writer::try_clone`] gives each of
/// them a writer of its own.
#[must_use = "submit and flush queued writes before dropping the writer"]
pub struct Writer<L: Layer = Ip> {
    sink: <L::Tunnel as Tunnel>::Sink,
    plan: Plan,
    backlog: Backlog,
    blocking: Blocking,
    stats: WriterStats,
    observer: Option<WriterObserver>,
}

/// The frames of one read. They live in the reader's memory, or on Windows in the driver's,
/// until the batch is dropped; a frame that is to live longer is taken out of the batch with
/// [`LentFrame::into_owned`].
pub struct Batch<'a> {
    source: &'a mut dyn Source,
    lent: &'a mut [Loan],
    /// How many frames of the read came before these.
    first: usize,
}

/// A frame borrowed from a receive batch. The bytes can be edited in place, but
/// the frame cannot be replaced independently of its backing receive block.
///
/// ```compile_fail
/// use fastun::{Frame, LentFrame};
/// fn replace<'a>(loan: &mut LentFrame<'a>, other: Frame<'a>) {
///     **loan = other;
/// }
/// ```
pub struct LentFrame<'a> {
    frame: Frame<'a>,
    loan: &'a mut Loan,
}

/// A frame that was taken out of its [`Batch`] with [`LentFrame::into_owned`]: it lives until
/// it is dropped, on whatever thread, whatever becomes of the reader and its device.
///
/// Where the reader had read the frame into a block of its own, the frame keeps that block,
/// about 64 KiB whatever the frame's length, and gives it back to the reader when it is dropped.
pub struct OwnedFrame {
    bytes: OwnedBytes,
    link: usize,
    checksum: Checksum,
    gso: Option<Gso>,
}

enum OwnedBytes {
    Pooled {
        block: Arc<Block>,
        range: Range<usize>,
    },
    Copied(Box<[u8]>),
}

/// What a reader has done so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReaderStats {
    /// Frames read.
    pub frames: u64,
    /// Bytes read.
    pub bytes: u64,
    /// System calls made to read.
    pub calls: u64,
    /// Frames the system handed over in a shape the device never agreed to, and that were
    /// dropped.
    pub malformed: u64,
}

/// What a writer has done so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriterStats {
    /// Input packets admitted before device submission, including batches with a write error.
    pub packets: u64,
    /// Writes the device took: a segment joined from many packets counts once.
    pub writes: u64,
    /// System calls made to write.
    pub calls: u64,
    /// Total writes retired without a successful completion.
    pub dropped: u64,
    /// Why those writes were retired.
    pub drops: WriteDrops,
}

/// Counts of writes retired without a successful completion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteDrops {
    /// The frame or its length was rejected.
    pub invalid: u64,
    /// The link was down.
    pub link_down: u64,
    /// The system had insufficient buffer space.
    pub no_buffer: u64,
    /// The write completed with fewer bytes than the frame contained.
    pub short_write: u64,
    /// A submitted write completed with a driver error.
    pub driver: u64,
    /// The caller explicitly discarded buffered writes.
    pub discarded: u64,
    /// Writes retired after an indeterminate batch result.
    pub indeterminate: u64,
}

/// Outstanding writes when a writer was dropped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriterDropReport {
    /// Buffered writes that had yet to be submitted and were discarded.
    pub buffered: PendingWrites,
    /// Driver submissions whose outcome the writer had yet to collect.
    pub submitted: PendingWrites,
    /// The writer's last statistics.
    pub stats: WriterStats,
}

/// A handle that can inspect a writer's disposition after its owner drops it.
#[derive(Clone)]
pub struct WriterObserver(Arc<io::Mutex<Option<WriterDropReport>>>);

impl WriterObserver {
    /// Returns the report once the writer has been dropped.
    pub fn report(&self) -> Option<WriterDropReport> {
        *io::lock(&self.0)
    }
}

impl WriterStats {
    pub(crate) fn dropped(&mut self, reason: fn(&mut WriteDrops) -> &mut u64, count: usize) {
        self.dropped += count as u64;
        *reason(&mut self.drops) += count as u64;
    }
}

impl<L: Layer> Reader<L> {
    /// Waits for at least one frame and takes every frame that is ready, up to the reader's
    /// capacity.
    #[cfg(feature = "std")]
    pub async fn recv(&mut self) -> io::Result<Batch<'_>> {
        poll_fn(|cx| self.poll_fill(cx)).await?;
        Ok(self.batch())
    }

    /// [`Reader::recv`] for code that polls.
    #[cfg(feature = "std")]
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Batch<'_>>> {
        ready!(self.poll_fill(cx))?;
        Poll::Ready(Ok(self.batch()))
    }

    /// Takes the frames that are ready, or fails with [`io::ErrorKind::WouldBlock`].
    pub fn try_recv(&mut self) -> io::Result<Batch<'_>> {
        self.try_fill()?;
        Ok(self.batch())
    }

    /// Waits for at least one frame and takes up to one batch.
    pub fn blocking_recv(&mut self) -> io::Result<Batch<'_>> {
        self.blocking_fill()?;
        Ok(self.batch())
    }

    /// Waits for one packet and copies it into `buf`, cut from its segment and with a complete
    /// checksum. Returns its length. A packet longer than `buf` is kept for the next call, which
    /// fails with [`io::ErrorKind::InvalidInput`] until a buffer is large enough.
    #[cfg(feature = "std")]
    pub async fn recv_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_recv_packet(cx, &mut *buf)).await
    }

    /// [`Reader::recv_packet`] for code that polls.
    #[cfg(feature = "std")]
    pub fn poll_recv_packet(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_recv_vectored(cx, &mut [IoSliceMut::new(buf)])
    }

    #[cfg(feature = "futures")]
    pub(crate) fn poll_packet_len(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        ready!(self.poll_fill(cx))?;
        let loan = &self.lent[self.next];
        let length = loan.gso.map_or(loan.len, |gso| {
            loan.len
                .min(usize::from(gso.header_len) + usize::from(gso.segment_size))
        });
        Poll::Ready(Ok(length))
    }

    /// Receives one packet with a complete checksum without waiting.
    pub fn try_recv_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.try_recv_vectored(&mut [IoSliceMut::new(buf)])
    }

    /// Waits for a packet and copies it with a complete checksum. If `buf` is too small,
    /// the packet remains available for the next call.
    pub fn blocking_recv_packet(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.blocking_recv_vectored(&mut [IoSliceMut::new(buf)])
    }

    /// [`Reader::recv_packet`] into several buffers, filled in order.
    #[cfg(feature = "std")]
    pub async fn recv_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        poll_fn(|cx| self.poll_recv_vectored(cx, &mut *bufs)).await
    }

    /// [`Reader::recv_vectored`] for code that polls.
    #[cfg(feature = "std")]
    pub fn poll_recv_vectored(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_fill(cx))?;
        Poll::Ready(self.take_packet(bufs))
    }

    /// Receives one packet into successive buffers without waiting.
    pub fn try_recv_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        self.try_fill()?;
        self.take_packet(bufs)
    }

    /// Waits for one packet and fills the buffers in order.
    pub fn blocking_recv_vectored(&mut self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        self.blocking_fill()?;
        self.take_packet(bufs)
    }

    /// Waits until a read would not wait. The frames that came in are kept for the next read.
    #[cfg(feature = "std")]
    pub async fn readable(&mut self) -> io::Result<()> {
        poll_fn(|cx| self.poll_fill(cx)).await
    }

    /// [`Reader::readable`] for code that polls.
    #[cfg(feature = "std")]
    pub fn poll_readable(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_fill(cx)
    }

    /// Blocks until frames are available and retains them for the next read.
    pub fn blocking_readable(&mut self) -> io::Result<()> {
        self.blocking_fill()
    }

    /// The interrupt that wakes the `blocking_` calls.
    pub fn set_interrupt(&mut self, interrupt: Option<Interrupt>) {
        self.blocking.interrupt = interrupt;
    }

    /// How long a `blocking_` call waits before it fails with [`io::ErrorKind::TimedOut`].
    /// Without a timeout it waits for good.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.blocking.timeout = timeout;
    }

    /// What the reader has done so far.
    pub fn stats(&self) -> ReaderStats {
        self.stats
    }

    fn holds(&self) -> bool {
        self.next < self.lent.len()
    }

    /// Attempts one batch, including a batch made up entirely of malformed frames.
    fn attempt(&mut self) -> io::Result<bool> {
        self.lent.clear();
        self.next = 0;
        let mut loans = Loans {
            frames: &mut self.lent,
            bytes: 0,
        };
        let filled = self.source.fill(&mut loans, &mut self.stats);
        self.stats.bytes += loans.bytes;
        self.dry = filled.dry;
        self.stats.frames += self.lent.len() as u64;
        if let Some(error) = filled.error {
            if self.lent.is_empty() {
                return Err(error);
            }
            self.pending = Some(error);
        }
        Ok(!self.lent.is_empty())
    }

    /// Makes frames available, reading if every frame was handed out.
    #[cfg(feature = "std")]
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.holds() {
            return Poll::Ready(Ok(()));
        }
        if let Some(error) = self.pending.take() {
            return Poll::Ready(Err(error));
        }
        loop {
            ready!(self.slice.poll_turn(cx));
            if self.dry {
                if self.source.poll_ready(cx)?.is_pending() {
                    self.slice.wait();
                    return Poll::Pending;
                }
                self.dry = false;
            }
            if self.attempt()? {
                return Poll::Ready(Ok(()));
            }
        }
    }

    fn try_fill(&mut self) -> io::Result<()> {
        if self.holds() {
            return Ok(());
        }
        if let Some(error) = self.pending.take() {
            return Err(error);
        }
        if self.attempt()? {
            Ok(())
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    fn blocking_fill(&mut self) -> io::Result<()> {
        let deadline = self.blocking.start()?;
        if self.holds() {
            return Ok(());
        }
        if let Some(error) = self.pending.take() {
            return Err(error);
        }
        while !self.attempt()? {
            let signal = self.blocking.signal();
            if self.dry {
                self.source.wait(signal, deadline)?;
            } else if signal.is_some_and(|signal| signal.is_set()) {
                return Err(sys::interrupted());
            } else if let Some(deadline) = deadline
                && io::now()? >= deadline
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(())
    }

    fn batch(&mut self) -> Batch<'_> {
        let first = self.next;
        self.next = self.lent.len();
        Batch {
            source: &mut self.source,
            lent: &mut self.lent[first..],
            first,
        }
    }

    /// Copies the next packet into `out`. There must be a frame left.
    fn take_packet(&mut self, out: &mut [IoSliceMut<'_>]) -> io::Result<usize> {
        let frame = &mut self.lent[self.next];
        // SAFETY: the source has not read again since it lent the frame, and nothing else
        // refers to its bytes: a batch that did has been dropped.
        let bytes = unsafe { frame.bytes() };
        let (length, rest) =
            Frame::trusted(bytes, frame.link, frame.checksum, frame.gso).take_first(out)?;
        match rest {
            Some(rest) => {
                // SAFETY: the frame left over lies inside the frame that was lent.
                frame.data = unsafe { frame.data.add(rest.skip) };
                frame.len -= rest.skip;
                frame.gso = rest.gso;
            }
            None => {
                self.next += 1;
                self.source.release(self.next);
            }
        }
        Ok(length)
    }
}

impl<L: Layer> Writer<L> {
    /// Writes every packet, in order within each flow, and returns once the device has taken
    /// them all. See [`WriterStats::drops`] for device refusals. A system error can occur after
    /// partial submission. The confirmed unwritten suffix of an admitted batch stays buffered.
    #[cfg(feature = "std")]
    pub async fn send(&mut self, packets: &[Packet<'_>]) -> io::Result<()> {
        poll_fn(|cx| self.poll_flush(cx)).await?;
        self.put(packets)?;
        poll_fn(|cx| self.poll_flush(cx)).await
    }

    /// Submits a batch and retains its unwritten suffix. Waits only for earlier buffered
    /// writes to be submitted.
    #[cfg(feature = "std")]
    pub fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[Packet<'_>],
    ) -> Poll<io::Result<()>> {
        ready!(self.poll_backlog(cx))?;
        Poll::Ready(self.put(packets))
    }

    /// Submits a batch without waiting and retains its unwritten suffix. Returns
    /// [`io::ErrorKind::WouldBlock`] before accepting it if earlier writes are still buffered.
    pub fn try_send(&mut self, packets: &[Packet<'_>]) -> io::Result<()> {
        self.try_backlog()?;
        self.put(packets)
    }

    /// Writes the batch and waits for pending writes. See [`WriterStats::drops`] for device
    /// refusals. Errors may follow partial submission, with the unwritten suffix retained.
    pub fn blocking_send(&mut self, packets: &[Packet<'_>]) -> io::Result<()> {
        let deadline = self.blocking.start()?;
        self.blocking_flush(deadline)?;
        self.put(packets)?;
        self.blocking_flush(deadline)
    }

    /// [`Writer::send`] for packets whose bytes come in pieces: each has its headers in its
    /// head and its payload in the pieces behind it, which may be of any type that holds bytes,
    /// such as `&[u8]`, `Vec<u8>` or `Bytes`. The pieces go to the device as they lie; what
    /// [`Writer::send`] does with packets, joining runs of a flow, cutting segments and
    /// completing checksums, is done with these without putting their bytes together. A packet
    /// may come in up to 1023 pieces, its head counted.
    #[cfg(feature = "std")]
    pub async fn send_pieces<B: AsRef<[u8]>>(
        &mut self,
        packets: &[Pieces<'_, B>],
    ) -> io::Result<()> {
        poll_fn(|cx| self.poll_flush(cx)).await?;
        self.put(packets)?;
        poll_fn(|cx| self.poll_flush(cx)).await
    }

    /// [`Writer::send_pieces`] for code that polls, taking the packets as [`Writer::poll_send`]
    /// does.
    #[cfg(feature = "std")]
    pub fn poll_send_pieces<B: AsRef<[u8]>>(
        &mut self,
        cx: &mut Context<'_>,
        packets: &[Pieces<'_, B>],
    ) -> Poll<io::Result<()>> {
        ready!(self.poll_backlog(cx))?;
        Poll::Ready(self.put(packets))
    }

    /// [`Writer::try_send`] for packets split across slices.
    pub fn try_send_pieces<B: AsRef<[u8]>>(&mut self, packets: &[Pieces<'_, B>]) -> io::Result<()> {
        self.try_backlog()?;
        self.put(packets)
    }

    /// [`Writer::blocking_send`] for packets split across slices.
    pub fn blocking_send_pieces<B: AsRef<[u8]>>(
        &mut self,
        packets: &[Pieces<'_, B>],
    ) -> io::Result<()> {
        let deadline = self.blocking.start()?;
        self.blocking_flush(deadline)?;
        self.put(packets)?;
        self.blocking_flush(deadline)
    }

    /// Writes one packet whose bytes come in pieces, such as a header and a payload, without
    /// joining them first. Its checksums are taken as they are. A packet may come in up to 1023
    /// pieces that are not empty.
    #[cfg(feature = "std")]
    pub async fn send_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        poll_fn(|cx| self.poll_flush(cx)).await?;
        self.put_vectored(bufs)?;
        poll_fn(|cx| self.poll_flush(cx)).await
    }

    /// [`Writer::send_vectored`] for code that polls, taking the packet as
    /// [`Writer::poll_send`] does.
    #[cfg(feature = "std")]
    pub fn poll_send_vectored(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<()>> {
        ready!(self.poll_backlog(cx))?;
        Poll::Ready(self.put_vectored(bufs))
    }

    /// Submits the slices as one packet without waiting or modifying its checksums.
    pub fn try_send_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        self.try_backlog()?;
        self.put_vectored(bufs)
    }

    /// Writes up to 1,023 nonempty slices as one packet with its existing checksums.
    pub fn blocking_send_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        let deadline = self.blocking.start()?;
        self.blocking_flush(deadline)?;
        self.put_vectored(bufs)?;
        self.blocking_flush(deadline)
    }

    /// Drains buffered writes and waits for driver completions where the backend exposes them.
    #[cfg(feature = "std")]
    pub async fn writable(&mut self) -> io::Result<()> {
        poll_fn(|cx| self.poll_flush(cx)).await
    }

    /// [`Writer::writable`] for code that polls.
    #[cfg(feature = "std")]
    pub fn poll_writable(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }

    /// Blocks until buffered writes and pending driver completions have been drained.
    pub fn blocking_writable(&mut self) -> io::Result<()> {
        self.blocking_flush(self.blocking.start()?)
    }

    /// The interrupt that wakes the `blocking_` calls.
    pub fn set_interrupt(&mut self, interrupt: Option<Interrupt>) {
        self.blocking.interrupt = interrupt;
    }

    /// How long a `blocking_` call waits before it fails with [`io::ErrorKind::TimedOut`].
    /// Without a timeout it waits for good. Packets it took stay taken.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.blocking.timeout = timeout;
    }

    /// What the writer has done so far.
    pub fn stats(&self) -> WriterStats {
        self.stats
    }

    /// Limits applied when admitting a new batch.
    pub fn batch_limits(&self) -> BatchLimits {
        self.plan.limits()
    }

    #[cfg(feature = "futures")]
    pub(crate) fn packet_cost(&mut self, packet: Packet<'_>) -> io::Result<(usize, usize)> {
        let takes = self.sink.takes();
        if packet.gso.is_none() && !matches!(packet.checksum, Checksum::Partial { .. }) {
            let buffers = [packet.data];
            let write = takes.vectored(self.plan.limits(), &buffers)?;
            return Ok((write.count(), write.wire_bytes()));
        }
        let packets = [packet];
        let writes = self.plan.prepare(&takes, &packets)?;
        Ok((writes.count(), writes.wire_bytes()))
    }

    /// Sets the limits for future batches. Previously accepted writes retain their order.
    pub fn set_batch_limits(&mut self, limits: BatchLimits) {
        if limits != self.plan.limits() {
            self.plan = Plan::with_limits(limits);
            if self.backlog.is_empty() {
                self.backlog = Backlog::default();
            }
        }
    }

    /// Counts buffered writes and driver submissions whose completions have yet to be collected.
    pub fn pending(&self) -> PendingWrites {
        let buffered = self.backlog.pending();
        let submitted = self.sink.pending();
        PendingWrites {
            writes: buffered.writes.saturating_add(submitted.writes),
            wire_bytes: buffered.wire_bytes.saturating_add(submitted.wire_bytes),
        }
    }

    /// Discards writes still buffered by this writer and returns their count and size.
    /// Driver submissions remain pending until their completions have been collected.
    pub fn discard_buffered(&mut self) -> PendingWrites {
        let buffered = self.backlog.pending();
        self.backlog.clear();
        self.stats
            .dropped(|drops| &mut drops.discarded, buffered.writes);
        buffered
    }

    /// Enables a final report for this writer. Drain it with [`Writer::blocking_writable`]
    /// or `writable` before dropping it.
    pub fn observe_drop(&mut self) -> WriterObserver {
        self.observer
            .get_or_insert_with(|| WriterObserver(Arc::new(io::Mutex::new(None))))
            .clone()
    }

    /// One more writer of the same queue, for another task or thread to write at the same
    /// time. It has the interrupt and the timeout of this one, counts what it does on its own,
    /// and keeps on its own what the device does not take from it at once.
    ///
    /// Each writer hands the device its packets in the order it was given them. Between two
    /// writers there is no order: a flow whose packets have to arrive in order goes through
    /// one writer at a time, and moves to another only once [`Writer::blocking_writable`] has said that
    /// the device took everything the first was given.
    ///
    /// On the Apple systems the writers of a TUN interface take turns at the system call:
    /// the system loses packets that are written to a utun socket at the same time.
    pub fn try_clone(&self) -> io::Result<Writer<L>> {
        Ok(Writer {
            sink: self.sink.try_clone()?,
            plan: Plan::with_limits(self.plan.limits()),
            backlog: Backlog::default(),
            blocking: self.blocking.clone(),
            stats: WriterStats::default(),
            observer: None,
        })
    }

    fn put<P: Parts>(&mut self, packets: &[P]) -> io::Result<()> {
        let writes = self.plan.prepare(&self.sink.takes(), packets)?;
        self.backlog.submit(
            &mut self.sink,
            &writes,
            writes.wire_bytes(),
            packets.len(),
            &mut self.stats,
        )
    }

    fn put_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        let list = self.sink.takes().vectored(self.plan.limits(), bufs)?;
        self.backlog
            .submit(&mut self.sink, &list, list.wire_bytes(), 1, &mut self.stats)
    }

    #[cfg(feature = "std")]
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_backlog(cx))?;
        while !self.reap()? {
            ready!(self.sink.poll_ready(cx))?;
        }
        Poll::Ready(Ok(()))
    }

    #[cfg(feature = "std")]
    fn poll_backlog(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.backlog.is_empty() && !self.backlog.drain(&mut self.sink, &mut self.stats)? {
            ready!(self.sink.poll_ready(cx))?;
        }
        Poll::Ready(Ok(()))
    }

    fn try_backlog(&mut self) -> io::Result<()> {
        if self.backlog.is_empty() || self.backlog.drain(&mut self.sink, &mut self.stats)? {
            Ok(())
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    fn blocking_flush(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        while !self.backlog.is_empty() && !self.backlog.drain(&mut self.sink, &mut self.stats)? {
            self.sink.wait(self.blocking.signal(), deadline)?;
        }
        while !self.reap()? {
            self.sink.wait(self.blocking.signal(), deadline)?;
        }
        Ok(())
    }

    fn reap(&mut self) -> io::Result<bool> {
        if self.sink.pending().writes != 0 {
            self.sink.reap(&mut self.stats)?;
        }
        Ok(self.sink.pending().writes == 0)
    }
}

impl<L: Layer> Drop for Writer<L> {
    fn drop(&mut self) {
        if let Some(observer) = &self.observer {
            *io::lock(&observer.0) = Some(WriterDropReport {
                buffered: self.backlog.pending(),
                submitted: self.sink.pending(),
                stats: self.stats,
            });
        }
    }
}

impl Batch<'_> {
    /// How many frames there are: those of the read that have not been taken out.
    pub fn len(&self) -> usize {
        self.lent.iter().filter(|loan| !loan.taken).count()
    }

    /// Whether there is no frame.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The frames, in the order they were read. Each is lent for as long as the batch lives,
    /// and stays in the batch unless it is taken out with [`LentFrame::into_owned`].
    pub fn frames(&mut self) -> impl Iterator<Item = LentFrame<'_>> {
        self.lent.iter_mut().filter(|loan| !loan.taken).map(|loan| {
            // SAFETY: the source has not read again since it lent the frames, each lies apart
            // from the others, none of these was taken out, and the batch, borrowed for as
            // long as the frame lives, is the only way to them.
            let bytes = unsafe { loan.bytes() };
            LentFrame {
                frame: Frame::trusted(bytes, loan.link, loan.checksum, loan.gso),
                loan,
            }
        })
    }
}

impl<'a> LentFrame<'a> {
    /// Mutably borrows the frame bytes. Preserve the layout described by the offload metadata.
    pub fn data_mut(&mut self) -> &mut [u8] {
        self.frame.data_mut()
    }

    /// Completes a partial checksum and records the new state for later visits to this batch.
    pub fn complete_checksum(&mut self) {
        self.frame.complete_checksum();
        self.loan.checksum = self.frame.checksum();
    }

    /// Removes the frame from its batch and cuts it in place without copying its payload.
    pub fn segments(self) -> Segments<'a> {
        self.loan.taken = true;
        self.frame.into_segments()
    }

    /// The size of the receive block lent exclusively to this frame, if it has one.
    pub fn block_len(&self) -> Option<usize> {
        // SAFETY: the source holds the block for as long as the frame is lent.
        self.loan.block.map(|block| unsafe { block.as_ref() }.len())
    }

    /// The bytes of the frame, which stays in its batch: they are lent for as long as the batch
    /// is borrowed, so the bytes of every frame that stays can be held together while others
    /// are taken out.
    pub fn into_data(self) -> &'a mut [u8] {
        self.frame.into_data()
    }

    /// Detaches the frame from its receive batch.
    ///
    /// Small frames are copied out of large receive blocks so those blocks can be reused.
    /// Larger frames detach their block when possible. Shared and registered buffers are copied.
    pub fn into_owned(self) -> OwnedFrame {
        let LentFrame { frame, loan } = self;
        let (checksum, gso) = (frame.checksum(), frame.gso());
        let bytes = frame.into_data();
        loan.taken = true;
        let bytes = match loan.block.filter(|block| {
            // SAFETY: the source keeps the block alive for the lifetime of the loan.
            let capacity = unsafe { block.as_ref() }.len();
            bytes.len() > 4096 || bytes.len() > capacity / 8
        }) {
            Some(block) => {
                // SAFETY: the source holds the block for as long as the frame is lent, and the
                // batch that lent it is still borrowed: the block is alive and shared from here.
                let block = unsafe { Block::detach(block) };
                let start = bytes.as_ptr().addr() - block.start().as_ptr().addr();
                let range = start..start + bytes.len();
                assert!(range.end <= block.len(), "frame outside its receive block");
                OwnedBytes::Pooled { block, range }
            }
            None => OwnedBytes::Copied(Box::from(&*bytes)),
        };
        OwnedFrame {
            bytes,
            link: loan.link,
            checksum,
            gso,
        }
    }
}

impl<'a> core::ops::Deref for LentFrame<'a> {
    type Target = Frame<'a>;

    fn deref(&self) -> &Frame<'a> {
        &self.frame
    }
}

impl OwnedFrame {
    /// The bytes: the IP packet, or the Ethernet frame on a layer 2 device.
    pub fn data(&self) -> &[u8] {
        match &self.bytes {
            OwnedBytes::Copied(bytes) => bytes,
            // SAFETY: into_owned checked the range. The pool cannot reuse the block while held.
            OwnedBytes::Pooled { block, range } => unsafe {
                core::slice::from_raw_parts(block.start().as_ptr().add(range.start), range.len())
            },
        }
    }

    /// The bytes, for rewriting headers in place. Keep the lengths as they are.
    pub fn data_mut(&mut self) -> &mut [u8] {
        match &mut self.bytes {
            OwnedBytes::Copied(bytes) => bytes,
            OwnedBytes::Pooled { block, range } => unsafe {
                core::slice::from_raw_parts_mut(
                    block.start().as_ptr().add(range.start),
                    range.len(),
                )
            },
        }
    }

    /// How far the transport checksum is done.
    pub fn checksum(&self) -> Checksum {
        self.checksum
    }

    /// Set when the frame is a segment that stands for several packets.
    pub fn gso(&self) -> Option<Gso> {
        self.gso
    }

    /// The frame as a packet to write, as [`Frame::packet`].
    pub fn packet(&self) -> Packet<'_> {
        Packet {
            data: self.data(),
            checksum: self.checksum,
            gso: self.gso,
        }
    }

    /// Completes a partial checksum, as [`Frame::complete_checksum`].
    pub fn complete_checksum(&mut self) {
        let mut frame = self.frame();
        frame.complete_checksum();
        self.checksum = frame.checksum();
    }

    /// Consumes the frame and lends its individual packets without copying the payload.
    pub fn segments(self) -> OwnedSegments {
        let cursor = SegmentCursor::new(self.data(), self.link, self.checksum, self.gso);
        OwnedSegments {
            frame: self,
            cursor,
        }
    }

    /// Visits the packets as adjusted headers and borrowed payloads, leaving the frame intact.
    pub fn segment_views(&self) -> SegmentViews<'_> {
        SegmentViews::new(self.data(), self.link, self.checksum, self.gso)
    }

    /// The frame over its own bytes.
    fn frame(&mut self) -> Frame<'_> {
        let (link, checksum, gso) = (self.link, self.checksum, self.gso);
        Frame::trusted(self.data_mut(), link, checksum, gso)
    }
}

/// An owned frame being cut in place into its constituent packets.
pub struct OwnedSegments {
    frame: OwnedFrame,
    cursor: SegmentCursor,
}

impl OwnedSegments {
    /// How many packets there are in all.
    pub fn count(&self) -> usize {
        self.cursor.count()
    }

    /// The next packet, valid until the next call to this method.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Frame<'_>> {
        self.cursor.next(self.frame.data_mut())
    }
}

impl AsRef<[u8]> for OwnedFrame {
    fn as_ref(&self) -> &[u8] {
        self.data()
    }
}

/// The frame's bytes as `Bytes`, to share and slice them without copying. A frame that keeps a
/// block of its reader's keeps it until the last of the `Bytes` is dropped.
#[cfg(feature = "bytes")]
impl From<OwnedFrame> for bytes::Bytes {
    fn from(frame: OwnedFrame) -> bytes::Bytes {
        match frame.bytes {
            OwnedBytes::Copied(bytes) => bytes::Bytes::from(bytes),
            OwnedBytes::Pooled { .. } => bytes::Bytes::from_owner(frame),
        }
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.source.release(self.first + self.lent.len());
    }
}

impl<L: Layer> fmt::Debug for Reader<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl<L: Layer> fmt::Debug for Writer<L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Writer")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Batch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Batch")
            .field("frames", &self.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for LentFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.frame.fmt(f)
    }
}

impl fmt::Debug for OwnedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedFrame")
            .field("data", &self.data())
            .field("checksum", &self.checksum)
            .field("gso", &self.gso)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::wire::gather;

    use super::*;

    const BARE: Takes = Takes {
        framing: crate::wire::Framing {
            prefix: crate::wire::Prefix::None,
            ethernet: false,
        },
        tcp: false,
        udp: false,
        udp_max_segments: 0,
        max_frame: 1500,
    };

    #[test]
    fn a_backlog_keeps_writes_in_order() {
        let (header, payload) = (*b"ab", *b"c");
        let pieces = [IoSlice::new(&header), IoSlice::new(&payload)];
        let mut backlog = Backlog::default();
        assert!(backlog.is_empty());
        let limits = BatchLimits::default();
        backlog
            .keep(&BARE.vectored(limits, &pieces).unwrap(), 0, 3)
            .unwrap();
        let second = [IoSlice::new(b"d"), IoSlice::new(b""), pieces[1]];
        backlog
            .keep(&BARE.vectored(limits, &second).unwrap(), 0, 5)
            .unwrap();
        let mut bytes = Vec::new();
        assert_eq!(backlog.count(), 2);
        gather(&backlog, 0, &mut bytes);
        assert_eq!(bytes, b"abc");
        backlog.done(1);
        gather(&backlog, 0, &mut bytes);
        assert_eq!((backlog.count(), &bytes[..]), (1, &b"dc"[..]));
        backlog.done(1);
        assert!(backlog.is_empty());
    }

    #[test]
    fn a_changed_payload_cannot_grow_a_deferred_batch() {
        use std::cell::Cell;

        struct Payload(Cell<&'static [u8]>);
        impl AsRef<[u8]> for Payload {
            fn as_ref(&self) -> &[u8] {
                self.0.get()
            }
        }

        let body = [Payload(Cell::new(b"a"))];
        let packets = [Pieces::new(b"h", &body); 2];
        let mut plan = Plan::new();
        let writes = plan.prepare(&BARE, &packets).unwrap();
        let mut backlog = Backlog::default();
        body[0].0.set(b"too long");
        let err = backlog.keep(&writes, 0, writes.wire_bytes()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(backlog.pending(), PendingWrites::default());
    }

    #[test]
    fn submission_reserves_before_io_and_keeps_only_the_unwritten_suffix() {
        #[derive(Clone, Default)]
        struct OneWrite {
            calls: usize,
            fail: bool,
        }

        impl Wait for OneWrite {
            #[cfg(feature = "std")]
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn wait(&mut self, _: Option<&sys::Signal>, _: Option<Instant>) -> io::Result<()> {
                Ok(())
            }
        }

        impl Sink for OneWrite {
            fn takes(&self) -> Takes {
                BARE
            }

            fn write(&mut self, _: &impl Writes, _: &mut WriterStats) -> Submission {
                self.calls += 1;
                if self.fail {
                    Err(SubmitError::new(1, io::ErrorKind::Other.into()))
                } else {
                    Ok(1)
                }
            }

            fn try_clone(&self) -> io::Result<Self> {
                Ok(Self::default())
            }
        }

        let mut sink = OneWrite::default();
        let mut stats = WriterStats::default();
        let mut backlog = Backlog::default();
        let mut plan = Plan::new();
        let packets = [
            Packet::new(b"first"),
            Packet::new(b"second"),
            Packet::new(b"third"),
        ];
        plan.plan(&sink.takes(), &packets).unwrap();
        let writes = plan.writes(&packets);
        assert!(
            backlog
                .submit(&mut sink, &writes, usize::MAX, packets.len(), &mut stats)
                .is_err()
        );
        assert_eq!(sink.calls, 0);
        assert_eq!(stats.packets, 0);
        backlog
            .submit(
                &mut sink,
                &writes,
                plan.wire_bytes(),
                packets.len(),
                &mut stats,
            )
            .unwrap();
        assert_eq!(backlog.count(), 2);
        let mut pending = Vec::new();
        gather(&backlog, 0, &mut pending);
        assert_eq!(pending, b"second");
        assert_eq!(sink.calls, 1);
        assert_eq!(stats.packets, 3);

        sink.fail = true;
        let failure = backlog.drain(&mut sink, &mut stats).unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::Other);
        assert_eq!(
            backlog.pending(),
            PendingWrites {
                writes: 1,
                wire_bytes: 5
            }
        );
        gather(&backlog, 0, &mut pending);
        assert_eq!(pending, b"third");
        sink.fail = false;
        assert!(backlog.drain(&mut sink, &mut stats).unwrap());

        sink.fail = true;
        let failure = backlog
            .submit(
                &mut sink,
                &writes,
                plan.wire_bytes(),
                packets.len(),
                &mut stats,
            )
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::Other);
        assert_eq!(
            backlog.pending(),
            PendingWrites {
                writes: 2,
                wire_bytes: 11
            }
        );
        gather(&backlog, 0, &mut pending);
        assert_eq!(pending, b"second");
    }

    #[test]
    fn an_owned_frame_goes_to_any_thread() {
        fn anywhere<T: Send + Sync + 'static>() {}
        anywhere::<OwnedFrame>();
    }

    #[test]
    fn a_frame_taken_out_keeps_its_block_after_the_reader_let_go() {
        let (pool, mut blocks) = crate::block::Pool::new(16, 1).unwrap();
        let block = blocks.remove(0);
        // SAFETY: the block is held alone, and nothing else refers to its memory.
        let raw = unsafe { std::slice::from_raw_parts_mut(block.start().as_ptr(), block.len()) };
        raw[10..14].copy_from_slice(b"abcd");
        let decoded = Decoded {
            start: 10,
            len: 4,
            link: 0,
            checksum: Checksum::Unverified,
            gso: None,
        };
        let mut loan = Loan::new(raw, decoded, Some(&block));
        // SAFETY: the frame was just lent, and nothing else refers to its bytes.
        let bytes = unsafe { loan.bytes() };
        let frame = LentFrame {
            frame: Frame::trusted(bytes, 0, Checksum::Unverified, None),
            loan: &mut loan,
        };
        let mut owned = frame.into_owned();
        assert!(matches!(owned.bytes, OwnedBytes::Pooled { .. }));
        drop((block, blocks, pool));
        assert_eq!(owned.data(), b"abcd");
        owned.data_mut()[0] = b'X';
        assert_eq!(owned.data(), b"Xbcd");
        #[cfg(feature = "bytes")]
        assert_eq!(bytes::Bytes::from(owned), &b"Xbcd"[..]);
    }

    #[test]
    fn small_owned_frames_leave_their_receive_block_reusable() {
        let (_, mut blocks) = crate::block::Pool::new(65_536, 1).unwrap();
        let block = blocks.remove(0);
        // SAFETY: this block has just been allocated and is exclusively owned.
        let raw = unsafe { core::slice::from_raw_parts_mut(block.start().as_ptr(), 1500) };
        raw.fill(42);
        let mut loan = Loan::new(
            raw,
            Decoded {
                start: 0,
                len: raw.len(),
                link: 0,
                checksum: Checksum::Unverified,
                gso: None,
            },
            Some(&block),
        );
        // SAFETY: this is the sole loan of the freshly filled block.
        let frame = Frame::trusted(unsafe { loan.bytes() }, 0, Checksum::Unverified, None);
        let owned = LentFrame {
            frame,
            loan: &mut loan,
        }
        .into_owned();
        assert!(matches!(owned.bytes, OwnedBytes::Copied(_)));
        assert_eq!(Arc::strong_count(&block), 1);
        assert_eq!(owned.data(), &[42; 1500]);
    }

    #[test]
    fn checksum_survives_a_second_visit_and_driver_buffer_reuse() {
        let mut raw = [0, 0, 1, 2];
        let mut loan = Loan::new(
            &mut raw,
            Decoded {
                start: 0,
                len: 4,
                link: 0,
                checksum: Checksum::Partial {
                    start: 0,
                    offset: 0,
                },
                gso: None,
            },
            None,
        );
        let visit = |loan: &mut Loan, detach: bool| {
            // SAFETY: the driver buffer is still held and each visit ends before the next.
            let bytes = unsafe { loan.bytes() };
            let mut frame = LentFrame {
                frame: Frame::trusted(bytes, 0, loan.checksum, None),
                loan,
            };
            frame.complete_checksum();
            detach.then(|| frame.into_owned())
        };
        visit(&mut loan, false);
        let owned = visit(&mut loan, true).unwrap();
        raw.fill(0);
        assert_eq!(owned.checksum(), Checksum::Valid);
        assert_eq!(owned.data(), &[0xfe, 0xfd, 1, 2]);
        #[cfg(feature = "bytes")]
        assert_eq!(bytes::Bytes::from(owned), &[0xfe, 0xfd, 1, 2][..]);
    }

    #[test]
    fn a_timeout_too_long_to_end_is_a_wait_without_end() {
        let blocking = Blocking {
            interrupt: None,
            timeout: Some(Duration::MAX),
        };
        assert_eq!(blocking.start().unwrap(), None);
        let blocking = Blocking {
            interrupt: None,
            timeout: Some(Duration::from_secs(1)),
        };
        assert!(blocking.start().unwrap().is_some());
    }

    #[test]
    fn an_interrupt_stays_triggered_until_reset() {
        let interrupt = Interrupt::new().unwrap();
        assert!(!interrupt.is_triggered());
        interrupt.trigger().unwrap();
        interrupt.trigger().unwrap();
        assert!(interrupt.clone().is_triggered());
        interrupt.reset().unwrap();
        assert!(!interrupt.is_triggered());
        interrupt.reset().unwrap();
    }
}
