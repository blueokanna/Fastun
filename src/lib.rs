//! TUN/TAP device I/O and portable packet processing.
//!
//! The default `std` feature enables the host backends. With default features disabled,
//! [`wire`] provides framing, checksums and in-place segmentation without an allocator.
//! Use [`PlanStorage`] for bounded transmit planning or enable `alloc` for growable storage.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(all(
    feature = "std",
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "illumos",
        windows
    ))
))]
compile_error!(
    "fastun device I/O is unavailable on this target; disable default features for packet processing"
);

/// Portable packet primitives and device framing.
pub use fastun_wire as wire;
pub use fastun_wire::{
    BatchLimits, Checksum, Frame, Gso, GsoKind, Packet, Pieces, PlanStorage, Segments, WireError, checksum,
};

#[cfg(feature = "std")]
#[cfg_attr(not(unix), allow(dead_code))]
mod block;
#[cfg(feature = "std")]
mod device;
#[cfg(feature = "std")]
mod io;
#[cfg(feature = "std")]
mod layer;
#[cfg(feature = "futures")]
mod stream;
#[cfg(feature = "std")]
mod sys;

#[cfg(feature = "std")]
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    windows
))]
pub use device::Tap;
#[cfg(all(feature = "std", target_os = "linux"))]
pub use device::Uring;
#[cfg(all(feature = "std", windows))]
pub use device::WintunLevel;
#[cfg(feature = "std")]
pub use device::{Builder, Device, Offload, Tun};
#[cfg(feature = "std")]
pub use io::{
    Batch, Interrupt, LentFrame, OwnedFrame, PendingWrites, Queue, Reader, ReaderStats, Writer,
    WriterStats,
};
#[cfg(feature = "std")]
pub use ipnet::IpNet;
#[cfg(feature = "std")]
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    windows
))]
pub use layer::Ethernet;
#[cfg(feature = "std")]
pub use layer::{Ip, Layer};
#[cfg(feature = "futures")]
pub use stream::{PacketSink, PacketStream};

#[cfg(all(feature = "std", unix, not(feature = "async-io")))]
pub(crate) const NO_RUNTIME: &str = "waiting asynchronously needs the tokio feature and a Tokio runtime with its I/O driver, or the async-io feature";
