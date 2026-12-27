//! TUN/TAP device I/O and portable packet processing.
//!
//! The default `std` feature enables the host backends. With default features disabled,
//! [`wire`] provides framing, checksums and in-place segmentation without an allocator.
//! Use [`PlanStorage`] for bounded transmit planning or enable `wire-alloc` for growable storage.
//! On Linux and Android, `alloc` also enables device configuration, blocking I/O and
//! nonblocking attempts. The application provides an allocator and links the system C library.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(any(feature = "wire-alloc", test))]
extern crate alloc;
#[cfg(all(test, not(feature = "std")))]
extern crate std;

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

pub mod wire;
pub use wire::{
    BatchLimits, Checksum, Frame, Gso, GsoKind, Packet, Pieces, PlanStorage, SegmentViews,
    Segments, WireError, checksum,
};

#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
#[cfg_attr(not(unix), allow(dead_code))]
mod block;
#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
mod device;
#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
mod io;
#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
mod layer;
#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
pub mod os;
#[cfg(feature = "futures")]
mod stream;
#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
mod sys;

#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
mod exports {
    pub use super::device::{Builder, Device, Offload, Tun};
    pub use super::io::{
        Batch, Interrupt, LentFrame, OwnedFrame, OwnedSegments, PendingWrites, Queue, Reader,
        ReaderStats, WriteDrops, Writer, WriterDropReport, WriterObserver, WriterStats,
    };
    pub use super::layer::{Ip, Layer};
    pub use ipnet::IpNet;

    #[cfg(target_os = "linux")]
    pub use super::device::Uring;
    #[cfg(windows)]
    pub use super::device::WintunLevel;

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        windows
    ))]
    pub use super::{device::Tap, layer::Ethernet};
}
#[cfg(any(
    feature = "std",
    all(feature = "alloc", any(target_os = "linux", target_os = "android"))
))]
pub use exports::*;
#[cfg(feature = "futures")]
pub use stream::{AsPacket, PacketSink, PacketStream};

#[cfg(all(feature = "std", unix, not(feature = "async-io")))]
pub(crate) const NO_RUNTIME: &str = "waiting asynchronously needs the tokio feature and a Tokio runtime with its I/O driver, or the async-io feature";
