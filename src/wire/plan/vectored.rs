//! Single-frame scatter/gather path without allocating a batch or a flow table.

use core::ops::Deref;

use super::{BatchLimits, MAX_PIECES, Takes, WireError, Writes, invalid, too_long};
use crate::wire::MAX_PREFIX;

/// One validated write over borrowed slices, including its device prefix.
/// Construct it with [`Takes::vectored`]. The input must stay stable through submission.
pub struct Vectored<'a, B> {
    prefix: [u8; MAX_PREFIX],
    prefix_len: usize,
    bufs: &'a [B],
    wire_bytes: usize,
}

impl Takes {
    /// Encodes a single ordinary packet with its checksums already in place.
    /// Empty slices are skipped. One vector slot is reserved for device framing.
    pub fn vectored<'a, B: Deref<Target = [u8]>>(
        &self,
        limits: BatchLimits,
        bufs: &'a [B],
    ) -> Result<Vectored<'a, B>, WireError> {
        if limits.max_packets == 0 || limits.max_writes == 0 {
            return Err(invalid("the transmit batch excludes device writes"));
        }
        let mut size = 0usize;
        let mut first = None;
        for (index, buf) in bufs
            .iter()
            .map(Deref::deref)
            .filter(|b| !b.is_empty())
            .enumerate()
        {
            if index >= MAX_PIECES - 1 {
                return Err(invalid("the packet has too many pieces for one write"));
            }
            first.get_or_insert(buf[0]);
            size = size
                .checked_add(buf.len())
                .filter(|n| *n <= self.max_frame)
                .ok_or_else(too_long)?;
        }
        self.check_frame(size, first)?;
        let (prefix, prefix_len) = self
            .framing
            .prefix
            .plain(first.is_some_and(|b| b >> 4 == 6))?;
        let wire_bytes = limits.encoded_size(0, 1, size, prefix_len)?;
        Ok(Vectored {
            prefix,
            prefix_len,
            bufs,
            wire_bytes,
        })
    }
}

impl<B> Vectored<'_, B> {
    /// Size of this write including its device prefix.
    pub fn wire_bytes(&self) -> usize {
        self.wire_bytes
    }
}

impl<B: Deref<Target = [u8]>> Writes for Vectored<'_, B> {
    fn count(&self) -> usize {
        1
    }

    fn pieces<'a>(&'a self, index: usize, mut each: impl FnMut(&'a [u8])) {
        assert_eq!(index, 0, "a vectored packet has one write");
        if self.prefix_len > 0 {
            each(&self.prefix[..self.prefix_len]);
        }
        for piece in self.bufs.iter().map(Deref::deref).filter(|b| !b.is_empty()) {
            each(piece);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Family, Framing, Prefix};

    #[test]
    fn empty_slices_do_not_consume_slots_and_prefix_counts_toward_budget() {
        let device = Takes {
            framing: Framing {
                prefix: Prefix::Family(Family { inet: 2, inet6: 30 }),
                ethernet: false,
            },
            tcp: false,
            udp: false,
            udp_max_segments: 0,
            max_frame: MAX_PIECES,
        };
        let limits = BatchLimits {
            max_wire_bytes: MAX_PIECES + 3,
            ..BatchLimits::default()
        };
        let mut parts = [&[0x60][..]; MAX_PIECES];
        assert!(device.vectored(BatchLimits::default(), &parts).is_err());
        parts[0] = &[];
        let write = device.vectored(limits, &parts).unwrap();
        let mut total = 0;
        write.pieces(0, |piece| {
            if total == 0 {
                assert_eq!(piece, 30u32.to_be_bytes());
            }
            total += piece.len();
        });
        assert_eq!(total, write.wire_bytes());
        assert_eq!(total, limits.max_wire_bytes);
        assert!(
            device
                .vectored(
                    BatchLimits {
                        max_wire_bytes: total - 1,
                        ..limits
                    },
                    &parts
                )
                .is_err()
        );
        assert!(device.vectored(limits, &parts[..1]).is_err());
    }
}
