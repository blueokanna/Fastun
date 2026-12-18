//! Synchronous Unix syscalls for Linux and Android queues.

use std::io::Result;
use std::os::fd::RawFd;

use fastun_wire::Writes as List;

use crate::device::Options;
use crate::io::{Filled, ReaderStats, WriterStats};
use crate::sys::unix::transport::{Each, Found, Gathered, Read, Slots, Write};

#[derive(Clone, Copy)]
pub(super) struct Mode;

pub(super) fn choose(options: &Options) -> Result<Mode> {
    #[cfg(target_os = "linux")]
    if options.uring == crate::device::Uring::Required {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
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

/// How a queue is written.
pub struct Writes(Gathered);

impl Writes {
    pub(super) fn new(_uring: Mode) -> Result<Writes> {
        Ok(Writes(Gathered::default()))
    }
}

impl Write for Writes {
    fn write(&mut self, fd: RawFd, list: &impl List, stats: &mut WriterStats) -> Result<usize> {
        self.0.write(fd, list, stats)
    }

    fn try_clone(&self) -> Result<Writes> {
        Ok(Writes(Gathered::default()))
    }
}
