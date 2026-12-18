//! Streaming Internet checksum with byte parity across scatter/gather fragments (RFC 1071).

mod backend;

/// A one's complement sum that data is still being added to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sum {
    native: u16,
    odd: bool,
}

impl Sum {
    /// The sum of nothing.
    pub const ZERO: Sum = Sum {
        native: 0,
        odd: false,
    };

    /// Adds the next bytes of the checksummed range.
    #[inline]
    pub fn bytes(self, data: &[u8]) -> Sum {
        if data.is_empty() {
            return self;
        }
        self.combine(Sum {
            native: backend::scan::<false>(data, &mut []),
            odd: data.len() & 1 != 0,
        })
    }

    /// Adds a 16-bit value, such as a length or a checksum field read as big-endian, as its two
    /// bytes in that order would be added at the place the sum has reached.
    #[inline]
    pub fn word(self, value: u16) -> Sum {
        self.combine(Sum {
            native: value.to_be(),
            odd: false,
        })
    }

    /// Appends a sum calculated independently over the next fragment.
    #[inline]
    pub fn combine(self, other: Sum) -> Sum {
        let part = if self.odd {
            other.native.swap_bytes()
        } else {
            other.native
        };
        Sum {
            native: backend::fold(u32::from(self.native) + u32::from(part)),
            odd: self.odd ^ other.odd,
        }
    }

    /// The 16-bit one's complement sum, as a big-endian field would read it.
    #[inline]
    pub fn fold(self) -> u16 {
        u16::from_be(self.native)
    }

    /// The value for a checksum field: the complement of the folded sum. The sum of a header is
    /// never zero, so the field is never `0xffff` (RFC 1624, section 3).
    #[inline]
    pub fn checksum(self) -> u16 {
        !self.fold()
    }

    /// The value for a UDP checksum field: as [`Sum::checksum`], with a result of zero written as
    /// `0xffff`, the same number in one's complement, since a zero field says that a datagram
    /// has no checksum (RFC 768).
    #[inline]
    pub fn udp_checksum(self) -> u16 {
        match self.checksum() {
            0 => 0xffff,
            value => value,
        }
    }
}

/// The sum of an IPv4 pseudo header.
#[inline]
pub fn pseudo_v4(src: &[u8], dst: &[u8], protocol: u8, length: u16) -> Sum {
    pseudo(&src[..4], &dst[..4], protocol, u32::from(length))
}

/// The sum of an IPv6 pseudo header.
#[inline]
pub fn pseudo_v6(src: &[u8], dst: &[u8], protocol: u8, length: u32) -> Sum {
    pseudo(&src[..16], &dst[..16], protocol, length)
}

#[inline]
fn pseudo(src: &[u8], dst: &[u8], protocol: u8, length: u32) -> Sum {
    // Both addresses span whole words. Sum the addresses and fields before folding once.
    let words = backend::scalar_window::<false>(src, &mut [])
        + backend::scalar_window::<false>(dst, &mut [])
        + u32::from(u16::from(protocol).to_be())
        + u32::from(((length >> 16) as u16).to_be())
        + u32::from((length as u16).to_be());
    Sum {
        native: backend::fold(words),
        odd: false,
    }
}

/// Copies `src` into `dst`, which must have the same length, and sums the bytes on the way.
#[inline]
pub fn copy(dst: &mut [u8], src: &[u8]) -> Sum {
    assert_eq!(
        dst.len(),
        src.len(),
        "copy needs two slices of the same length"
    );
    Sum {
        native: backend::scan::<true>(src, dst),
        odd: src.len() & 1 != 0,
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};
    use proptest::prelude::*;

    use super::*;

    /// RFC 1071 as written: big-endian 16-bit words, a final odd byte padded with zero.
    fn reference(data: &[u8]) -> u16 {
        let mut acc = 0u32;
        for pair in data.chunks(2) {
            let word = u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]);
            acc += u32::from(word);
            acc = (acc & 0xffff) + (acc >> 16);
        }
        acc as u16
    }

    #[test]
    fn known_ipv4_header() {
        // RFC 1071 example data and a captured IPv4 header with its checksum zeroed.
        assert_eq!(
            Sum::ZERO
                .bytes(&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7])
                .fold(),
            0xddf2
        );
        let header = [
            0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8,
            0x00, 0x01, 0xc0, 0xa8, 0x00, 0xc7,
        ];
        assert_eq!(Sum::ZERO.bytes(&header).checksum(), 0xb861);
    }

    #[test]
    fn folds_to_ffff_only_for_a_nonzero_multiple() {
        assert_eq!(Sum::ZERO.fold(), 0);
        assert_eq!(Sum::ZERO.checksum(), 0xffff);
        assert_eq!(Sum::ZERO.bytes(&[0xff, 0xff]).fold(), 0xffff);
        assert_eq!(Sum::ZERO.word(0x1234).word(!0x1234).fold(), 0xffff);
    }

    #[test]
    fn only_udp_writes_a_zero_checksum_as_ffff() {
        let all_ones = Sum::ZERO.word(0x1234).word(!0x1234);
        assert_eq!((all_ones.checksum(), all_ones.udp_checksum()), (0, 0xffff));
        let other = Sum::ZERO.bytes(&[0x12, 0x34]);
        assert_eq!((other.checksum(), other.udp_checksum()), (!0x1234, !0x1234));
    }

    #[test]
    fn pseudo_headers() {
        let v4 = pseudo_v4(&[192, 168, 0, 1], &[10, 0, 0, 2], 6, 1480);
        assert_eq!(
            v4.fold(),
            reference(&[192, 168, 0, 1, 10, 0, 0, 2, 0, 6, 0x05, 0xc8])
        );
        let src: [u8; 16] = core::array::from_fn(|i| i as u8);
        let dst: [u8; 16] = core::array::from_fn(|i| 0xf0 | i as u8);
        let mut data = [src.as_slice(), dst.as_slice()].concat();
        data.extend_from_slice(&[0, 1, 0x23, 0x45, 0, 0, 0, 17]);
        assert_eq!(pseudo_v6(&src, &dst, 17, 0x12345).fold(), reference(&data));
    }

    #[test]
    fn large_inputs_on_every_path() {
        let data: Vec<u8> = (0..70_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for len in [0, 1, 63, 64, 65, 127, 128, 1500, 9000, 65_535, 70_000] {
            assert_eq!(
                Sum::ZERO.bytes(&data[..len]).fold(),
                reference(&data[..len]),
                "length {len}"
            );
            assert_eq!(
                backend::fold(backend::scalar_window::<false>(
                    &data[..len.min(65_536)],
                    &mut []
                )),
                backend::scan::<false>(&data[..len.min(65_536)], &mut []),
                "length {len}"
            );
            let mut copied = vec![0u8; len];
            assert_eq!(
                copy(&mut copied, &data[..len]).fold(),
                reference(&data[..len])
            );
            assert_eq!(copied, &data[..len]);
        }
        let ones = vec![0xffu8; 65_536];
        assert_eq!(Sum::ZERO.bytes(&ones).fold(), 0xffff);
    }

    proptest! {
        #[test]
        fn pseudo_headers_match_their_network_bytes(
            src in any::<[u8; 16]>(), dst in any::<[u8; 16]>(),
            protocol in any::<u8>(), length in any::<u32>(),
        ) {
            let v4_length = length as u16;
            let mut v4 = [0; 12];
            v4[..4].copy_from_slice(&src[..4]);
            v4[4..8].copy_from_slice(&dst[..4]);
            v4[9] = protocol;
            v4[10..].copy_from_slice(&v4_length.to_be_bytes());
            prop_assert_eq!(pseudo_v4(&src, &dst, protocol, v4_length), Sum::ZERO.bytes(&v4));

            let mut v6 = [0; 40];
            v6[..16].copy_from_slice(&src);
            v6[16..32].copy_from_slice(&dst);
            v6[32..36].copy_from_slice(&length.to_be_bytes());
            v6[39] = protocol;
            prop_assert_eq!(pseudo_v6(&src, &dst, protocol, length), Sum::ZERO.bytes(&v6));
        }

        #[test]
        fn matches_the_reference(data in proptest::collection::vec(any::<u8>(), 0..4096), skip in 0usize..16) {
            let data = &data[skip.min(data.len())..];
            prop_assert_eq!(Sum::ZERO.bytes(data).fold(), reference(data));
        }

        #[test]
        fn splitting_anywhere_gives_the_same_sum(data in proptest::collection::vec(any::<u8>(), 0..2048), cuts in proptest::collection::vec(any::<usize>(), 0..6)) {
            let mut cuts: Vec<usize> = cuts.into_iter().map(|cut| cut % (data.len() + 1)).collect();
            cuts.sort_unstable();
            let mut sum = Sum::ZERO;
            let mut start = 0;
            for cut in cuts.into_iter().chain([data.len()]) {
                sum = sum.bytes(&data[start..cut]);
                start = cut;
            }
            prop_assert_eq!(sum.fold(), reference(&data));
        }

        #[test]
        fn a_word_adds_what_its_two_bytes_add_wherever_the_sum_is(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            cut in any::<usize>(),
            value in any::<u16>(),
        ) {
            let cut = cut % (data.len() + 1);
            let worded = Sum::ZERO.bytes(&data[..cut]).word(value).bytes(&data[cut..]);
            let whole = [&data[..cut], &value.to_be_bytes()[..], &data[cut..]].concat();
            prop_assert_eq!(worded.fold(), reference(&whole));
        }

        #[test]
        fn combining_sums_of_pieces(data in proptest::collection::vec(any::<u8>(), 0..2048), cut in any::<usize>()) {
            let cut = cut % (data.len() + 1);
            let combined = Sum::ZERO.bytes(&data[..cut]).combine(Sum::ZERO.bytes(&data[cut..]));
            prop_assert_eq!(combined.fold(), reference(&data));
        }

        #[test]
        fn copying_sums_the_source(data in proptest::collection::vec(any::<u8>(), 0..4096), skip in 0usize..16) {
            let data = &data[skip.min(data.len())..];
            let mut out = vec![0u8; data.len() + 7];
            let target = &mut out[3..3 + data.len()];
            prop_assert_eq!(copy(target, data).fold(), reference(data));
            prop_assert_eq!(&*target, data);
        }
    }
}
