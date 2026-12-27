//! Device framing, Internet checksums and in-place segmentation.
//!
//! [`PlanStorage`] supplies all memory for a batch, including coalescing and segmentation.
//! With `wire-alloc`, the same planner can grow its buffers on demand.

pub mod checksum;
mod cut;
mod framing;
mod packet;
mod plan;
mod tunhdr;
mod vnet;

#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
pub(crate) use cut::SegmentCursor;
pub use cut::{Frame, Rest, SegmentViews, Segments, take_first};
pub use framing::{Decoded, Family, Framing, MAX_PREFIX, Prefix, VIRTIO_HEADER};
pub use packet::{Checksum, Gso, GsoKind, Packet, Parts, Pieces};
pub use plan::{
    BatchLimits, MAX_PIECES, PlanStorage, Planned, Planner, Takes, Vectored, Writes, gather_into,
};
#[cfg(feature = "wire-alloc")]
pub use plan::{Plan, gather};

/// Invalid framing, packet metadata or packet buffer size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WireError(&'static str);

impl core::fmt::Display for WireError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.0)
    }
}

impl core::error::Error for WireError {}

#[cfg(feature = "std")]
impl From<WireError> for std::io::Error {
    fn from(error: WireError) -> Self {
        Self::new(std::io::ErrorKind::InvalidInput, error)
    }
}
