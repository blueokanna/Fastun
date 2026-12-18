//! The planner reserves a complete write before mutating its buffers. Fixed buffers
//! implement the same reservation contract without a fallback to the allocator.

#[cfg(feature = "wire-alloc")]
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};

use super::{
    BatchLimits, END, FlowTable, Key, Kind, Planner, Slot, WireError, Write, batch_too_large,
};

/// Caller-owned memory for the transmit planner. `P` bounds the input packet count,
/// `W` the encoded write count and `S` the bytes of prefixes and rewritten headers.
/// Payloads stay in the input slices. A partial checksum completed in software needs
/// space through the end of its checksum field.
///
/// The arrays are inline. Use static storage or a suitably sized stack for large batches.
///
/// ```
/// use fastun::wire::{BatchLimits, Framing, Packet, PlanStorage, Prefix, Takes, Writes};
///
/// let mut storage = PlanStorage::<4, 8, 512>::new();
/// let mut planner = storage.planner(BatchLimits::default());
/// let device = Takes {
///     framing: Framing { ethernet: false, prefix: Prefix::None },
///     tcp: false, udp: false, udp_max_segments: 0, max_frame: 1500,
/// };
/// let data = [0x45; 20];
/// let packets = [Packet::new(&data)];
/// let batch = planner.prepare(&device, &packets)?;
/// assert_eq!(batch.wire_bytes(), data.len());
/// batch.pieces(0, |part| assert!(core::ptr::eq(part, &data[..])));
/// # Ok::<(), fastun::wire::WireError>(())
/// ```
pub struct PlanStorage<const P: usize, const W: usize, const S: usize> {
    slots: [[Slot; 2]; P],
    next: [u32; P],
    writes: [Write; W],
    scratch: [u8; S],
}

impl<const P: usize, const W: usize, const S: usize> PlanStorage<P, W, S> {
    /// Creates empty storage with no heap allocation.
    pub const fn new() -> Self {
        const EMPTY: Write = Write {
            first: 0,
            last: 0,
            count: 0,
            pieces: 0,
            skip: 0,
            end: END,
            scratch: (0, 0),
            kind: Kind::Piece,
        };
        const VACANT: Slot = Slot {
            generation: 0,
            write: 0,
            key: Key([0; 5]),
        };
        Self {
            slots: [[VACANT; 2]; P],
            next: [END; P],
            writes: [EMPTY; W],
            scratch: [0; S],
        }
    }

    /// Borrows this storage for any number of batches. Packet and write limits are
    /// capped at the array lengths. The byte limit includes borrowed payloads.
    pub fn planner(&mut self, mut limits: BatchLimits) -> Planner<'_> {
        limits.max_packets = limits.max_packets.min(P);
        limits.max_writes = limits.max_writes.min(W);
        let slots = self.slots.as_flattened_mut();
        // Open addressing uses a mask. Rounding down still leaves at least P slots.
        let size = slots.len().checked_ilog2().map_or(0, |n| 1usize << n);
        slots[..size].fill(Slot::default());
        Planner {
            limits,
            wire_bytes: 0,
            plain_count: 0,
            table: FlowTable {
                slots: Buffer::Fixed(&mut slots[..size], size),
                generation: 0,
            },
            writes: Buffer::Fixed(&mut self.writes, 0),
            next: Buffer::Fixed(&mut self.next, 0),
            scratch: Buffer::Fixed(&mut self.scratch, 0),
        }
    }
}

impl<const P: usize, const W: usize, const S: usize> Default for PlanStorage<P, W, S> {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) enum Buffer<'a, T> {
    Fixed(&'a mut [T], usize),
    #[cfg(feature = "wire-alloc")]
    Heap(Vec<T>),
}

#[cfg(feature = "wire-alloc")]
impl<T> Default for Buffer<'_, T> {
    fn default() -> Self {
        Self::Heap(Vec::new())
    }
}

impl<T> Deref for Buffer<'_, T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::Fixed(data, used) => &data[..*used],
            #[cfg(feature = "wire-alloc")]
            Self::Heap(data) => data,
        }
    }
}

impl<T> DerefMut for Buffer<'_, T> {
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Self::Fixed(data, used) => &mut data[..*used],
            #[cfg(feature = "wire-alloc")]
            Self::Heap(data) => data,
        }
    }
}

impl<T: Copy> Buffer<'_, T> {
    pub(super) fn clear(&mut self) {
        match self {
            Self::Fixed(_, used) => *used = 0,
            #[cfg(feature = "wire-alloc")]
            Self::Heap(data) => data.clear(),
        }
    }

    pub(super) fn reserve(&mut self, additional: usize) -> Result<(), WireError> {
        match self {
            Self::Fixed(data, used) if additional > data.len() - *used => Err(batch_too_large()),
            Self::Fixed(..) => Ok(()),
            #[cfg(feature = "wire-alloc")]
            Self::Heap(data) => data.try_reserve(additional).map_err(|_| batch_too_large()),
        }
    }

    pub(super) fn extend(&mut self, count: usize, value: T) -> Result<&mut [T], WireError> {
        self.reserve(count)?;
        let start = self.len();
        match self {
            Self::Fixed(data, used) => {
                *used += count;
                data[start..*used].fill(value);
            }
            #[cfg(feature = "wire-alloc")]
            Self::Heap(data) => data.resize(start + count, value),
        }
        Ok(&mut self[start..])
    }

    /// `Planner::admit` has reserved the entire run of writes.
    pub(super) fn push(&mut self, value: T) {
        match self {
            Self::Fixed(data, used) => {
                data[*used] = value;
                *used += 1;
            }
            #[cfg(feature = "wire-alloc")]
            Self::Heap(data) => data.push(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::cut::tests::segment;
    use crate::wire::packet::build::{Flow, payload};
    use crate::wire::{
        Checksum, Framing, Packet, Pieces, Prefix, Takes, VIRTIO_HEADER, Writes, gather_into,
    };
    use alloc::vec::Vec;

    const BARE: Takes = Takes {
        framing: Framing {
            prefix: Prefix::None,
            ethernet: false,
        },
        tcp: false,
        udp: false,
        udp_max_segments: 0,
        max_frame: 1500,
    };

    #[test]
    fn empty_batches_fit_zero_capacity_and_cannot_leak_a_write() {
        let mut storage = PlanStorage::<0, 0, 0>::new();
        let mut planner = storage.planner(BatchLimits::default());
        let packets = [Packet::new(&[1])];
        assert!(planner.prepare(&BARE, &packets).is_err());
        let empty = planner.prepare(&BARE, &packets[..0]).unwrap();
        assert_eq!((empty.count(), empty.wire_bytes()), (0, 0));

        let mut storage = PlanStorage::<1, 1, 0>::new();
        let mut planner = storage.planner(BatchLimits::default());
        let single = planner.prepare(&BARE, &packets).unwrap();
        assert_eq!((single.count(), single.wire_bytes()), (1, 1));
        assert!(planner.prepare(&BARE, &[Packet::new(&[])]).is_err());
        assert_eq!(planner.writes(&packets).count(), 0);
    }

    #[test]
    fn unframed_writes_borrow_every_piece_and_still_enforce_batch_limits() {
        let body: [&[u8]; 3] = [b"ab", b"", b"c"];
        let packets = [Pieces::new(b"", &body), Pieces::new(b"de", &[])];
        let mut storage = PlanStorage::<2, 2, 0>::new();
        let mut planner = storage.planner(BatchLimits {
            max_wire_bytes: 5,
            ..BatchLimits::default()
        });
        let batch = planner.prepare(&BARE, &packets).unwrap();
        assert_eq!((batch.count(), batch.wire_bytes()), (2, 5));
        assert_eq!(batch.contiguous(0), None);
        assert!(core::ptr::eq(batch.contiguous(1).unwrap(), packets[1].head));
        let mut expected = [body[0], body[2]].into_iter();
        batch.pieces(0, |part| {
            assert!(core::ptr::eq(part, expected.next().unwrap()));
        });
        assert!(expected.next().is_none());
        let too_long = [packets[0], Pieces::new(b"def", &[])];
        assert!(planner.prepare(&BARE, &too_long).is_err());
        assert_eq!(
            (planner.writes(&packets).count(), planner.wire_bytes()),
            (0, 0)
        );
        let partial = [Packet::new(b"ab").with_checksum(Checksum::Partial {
            start: 0,
            offset: 0,
        })];
        assert!(
            planner.prepare(&BARE, &partial).is_err(),
            "a software checksum needs scratch"
        );
        assert_eq!(
            (planner.writes(&packets).count(), planner.wire_bytes()),
            (0, 0)
        );
    }

    #[test]
    fn gathering_a_prefixed_frame_respects_the_output_slice() {
        let device = Takes {
            framing: Framing {
                prefix: Prefix::Virtio(10),
                ethernet: false,
            },
            ..BARE
        };
        let pieces = [&b"ha"[..], b"", b"llo"];
        let write = device.vectored(BatchLimits::default(), &pieces).unwrap();
        let mut buffer = [0xff; 17];
        assert!(gather_into(&write, 1, &mut buffer).is_err());
        assert!(gather_into(&write, 0, &mut buffer[1..15]).is_err());
        assert_eq!(buffer[15], 0xff);
        assert_eq!(gather_into(&write, 0, &mut buffer[1..16]).unwrap(), 15);
        assert_eq!(buffer[1..11], [0; 10]);
        assert_eq!(&buffer[11..16], b"hallo");
        assert_eq!((buffer[0], buffer[16]), (0xff, 0xff));
    }

    #[test]
    fn exact_scratch_for_split_headers_and_software_segments() {
        let (whole, checksum, gso, expected) = segment(&Flow::udp(false), 128, &payload(7, 300));
        let body = [&whole[10..19], &whole[19..]];
        let input = [Pieces::new(&whole[..10], &body)
            .with_checksum(checksum)
            .with_gso(gso)];
        let mut storage = PlanStorage::<1, 3, { 28 * 3 }>::new();
        let mut planner = storage.planner(BatchLimits::default());
        let batch = planner.prepare(&BARE, &input).unwrap();
        assert_eq!(batch.count(), 3);
        assert_eq!(batch.wire_bytes(), 300 + 28 * 3);
        for (i, packet) in expected.iter().enumerate() {
            let mut output = Vec::new();
            batch.pieces(i, |part| output.extend_from_slice(part));
            assert_eq!(&output, packet);
        }
        let mut short = PlanStorage::<1, 3, { 28 * 3 - 1 }>::new();
        let mut planner = short.planner(BatchLimits::default());
        assert!(planner.prepare(&BARE, &input).is_err());
        assert_eq!(planner.writes(&input).count(), 0);
        assert_eq!(planner.wire_bytes(), 0);
        assert_eq!(
            planner
                .prepare(&BARE, &[Packet::new(&expected[0])])
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn fixed_flow_table_survives_failure_and_reuse() {
        let device = Takes {
            framing: Framing {
                prefix: Prefix::Virtio(VIRTIO_HEADER),
                ethernet: false,
            },
            udp: true,
            udp_max_segments: 3,
            ..BARE
        };
        let flow = Flow::udp(true);
        let bytes = flow.packet(0, &payload(9, 31));
        let packet = Packet::new(&bytes).with_checksum(Checksum::Valid);
        let mut storage = PlanStorage::<3, 1, 58>::new();
        for _ in 0..2 {
            let mut planner = storage.planner(BatchLimits::default());
            assert!(planner.prepare(&device, &[packet; 4]).is_err());
            assert!(planner.prepare(&BARE, &[packet; 2]).is_err());
            let input = [packet; 3];
            let writes = planner.prepare(&device, &input).unwrap();
            assert_eq!(writes.count(), 1);
            let mut out = Vec::new();
            writes.pieces(0, |part| out.extend_from_slice(part));
            assert_eq!(writes.wire_bytes(), out.len());
            assert_eq!(
                device
                    .framing
                    .decode(&mut out)
                    .unwrap()
                    .gso
                    .unwrap()
                    .segment_size,
                31
            );
            assert_eq!(&out[58..], &bytes[48..].repeat(3));
        }
    }

    #[test]
    fn failed_finish_discards_prior_prefixes() {
        let mut storage = PlanStorage::<2, 2, 10>::new();
        let mut planner = storage.planner(BatchLimits::default());
        let device = Takes {
            framing: Framing {
                prefix: Prefix::Virtio(10),
                ethernet: false,
            },
            ..BARE
        };
        let packets = [Packet::new(&[1; 16]); 2];
        assert!(planner.prepare(&device, &packets).is_err());
        assert_eq!(planner.writes(&packets).count(), 0);
        assert_eq!(
            planner
                .prepare(&device, &packets[..1])
                .unwrap()
                .wire_bytes(),
            26
        );
    }
}
