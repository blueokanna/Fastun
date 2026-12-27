//! Synchronous Unix syscalls for Linux and Android queues.

use crate::os::{Result, fd::RawFd};

use crate::device::Options;
use crate::io::{Filled, ReaderStats};
use crate::sys::unix::transport::{Each, Found, Read, Slots};

#[derive(Clone, Copy)]
pub(super) struct Mode;

pub(super) fn choose(options: &Options) -> Result<Mode> {
    #[cfg(target_os = "linux")]
    if options.uring == crate::device::Uring::Required {
        return Err(crate::os::Error::new(
            crate::os::ErrorKind::Unsupported,
            "io_uring requires the uring feature on 64-bit Linux",
        ));
    }
    let _ = options;
    Ok(Mode)
}

pub(super) fn adopted() -> Mode {
    Mode
}

/// How a queue is read.
pub struct Reads(Each);

impl Reads {
    pub(super) fn new(_uring: Mode, _frames: usize) -> Result<Reads> {
        Ok(Reads(Each))
    }
}

impl Read for Reads {
    fn read(
        &mut self,
        fd: RawFd,
        slots: &mut Slots,
        frames: usize,
        stats: &mut ReaderStats,
        frame: impl FnMut(Found<'_>),
    ) -> Filled {
        self.0.read(fd, slots, frames, stats, frame)
    }
}
