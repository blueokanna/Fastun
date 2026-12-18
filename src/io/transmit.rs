//! Ordered ownership of the suffix left behind by a short device batch.

use std::io;

use fastun_wire::Writes;

use super::{Sink, WriterStats};

/// Device writes retained by a writer after backpressure.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PendingWrites {
    /// Number of encoded writes awaiting delivery to the device.
    pub writes: usize,
    /// Remaining encoded bytes, including device prefixes.
    pub wire_bytes: usize,
}

#[derive(Default)]
pub(super) struct Backlog {
    bytes: Vec<u8>,
    ends: Vec<usize>,
    next: usize,
}

impl Backlog {
    pub(super) fn is_empty(&self) -> bool {
        self.next == self.ends.len()
    }

    pub(super) fn pending(&self) -> PendingWrites {
        PendingWrites {
            writes: self.count(),
            wire_bytes: self.bytes.len() - self.bytes_at(self.next),
        }
    }

    pub(super) fn submit(
        &mut self,
        sink: &mut impl Sink,
        writes: &impl Writes,
        wire_bytes: usize,
        packets: usize,
        stats: &mut WriterStats,
    ) -> io::Result<()> {
        debug_assert!(self.is_empty());
        if writes.count() == 0 {
            return Ok(());
        }
        // Allocation failure must occur before the device can consume a prefix of this batch.
        self.bytes
            .try_reserve_exact(wire_bytes)
            .map_err(io::Error::other)?;
        self.ends
            .try_reserve_exact(writes.count())
            .map_err(io::Error::other)?;
        stats.packets += packets as u64;
        let consumed = sink.write(writes, stats)?;
        self.keep(writes, consumed);
        Ok(())
    }

    pub(super) fn drain(
        &mut self,
        sink: &mut impl Sink,
        stats: &mut WriterStats,
    ) -> io::Result<bool> {
        match sink.write(self, stats) {
            Ok(count) => {
                self.done(count);
                Ok(self.is_empty())
            }
            Err(error) => {
                // A failed backend call may have consumed an unknown prefix.
                self.clear();
                Err(error)
            }
        }
    }

    fn bytes_at(&self, index: usize) -> usize {
        index
            .checked_sub(1)
            .map_or(0, |previous| self.ends[previous])
    }

    pub(super) fn keep(&mut self, list: &impl Writes, from: usize) {
        for index in from..list.count() {
            list.pieces(index, |piece| self.bytes.extend_from_slice(piece));
            self.ends.push(self.bytes.len());
        }
    }

    pub(super) fn done(&mut self, count: usize) {
        self.next += count;
        if self.is_empty() {
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.ends.clear();
        self.next = 0;
    }
}

impl Writes for Backlog {
    fn count(&self) -> usize {
        self.ends.len() - self.next
    }

    fn pieces<'a>(&'a self, index: usize, mut each: impl FnMut(&'a [u8])) {
        let index = self.next + index;
        let bytes = &self.bytes[self.bytes_at(index)..self.ends[index]];
        if !bytes.is_empty() {
            each(bytes);
        }
    }
}
