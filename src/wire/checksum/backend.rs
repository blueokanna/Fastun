//! Native-word checksum reduction. Wide lanes are reduced at every 64 KiB boundary.

const WINDOW: usize = 64 * 1024;

#[inline]
pub(super) fn fold(sum: u32) -> u16 {
    let partial = (sum & 0xffff) + (sum >> 16);
    ((partial & 0xffff) + (partial >> 16)) as u16
}

#[inline]
pub(super) fn scan<const COPY: bool>(src: &[u8], dst: &mut [u8]) -> u16 {
    if src.len() <= WINDOW {
        return fold(window::<COPY>(src, dst));
    }
    let mut sum = 0;
    for (index, window_src) in src.chunks(WINDOW).enumerate() {
        let start = index * WINDOW;
        let window_dst = if COPY {
            &mut dst[start..start + window_src.len()]
        } else {
            &mut []
        };
        sum = fold(u32::from(sum) + window::<COPY>(window_src, window_dst));
    }
    sum
}

#[inline]
fn window<const COPY: bool>(src: &[u8], dst: &mut [u8]) -> u32 {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    if src.len() >= 64 {
        // SAFETY: NEON is part of the compilation target.
        return unsafe { neon::<COPY>(src, dst) };
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "sse2",
        any(feature = "std", target_feature = "avx2")
    ))]
    {
        let threshold = if COPY { 64 } else { 128 };
        if src.len() >= threshold && avx2::available() {
            // SAFETY: AVX2 is enabled in the target or has been detected on this CPU.
            return unsafe {
                if COPY {
                    avx2::copy(src, dst)
                } else {
                    avx2::sum(src)
                }
            };
        }
    }
    scalar_window::<COPY>(src, dst)
}

#[inline]
pub(super) fn scalar_window<const COPY: bool>(src: &[u8], dst: &mut [u8]) -> u32 {
    const WORDS: u64 = 0x0000_ffff_0000_ffff;
    let (blocks, tail) = src.as_chunks::<8>();
    let mut lanes = 0;
    for (index, bytes) in blocks.iter().enumerate() {
        let word = u64::from_ne_bytes(*bytes);
        lanes += (word & WORDS) + ((word >> 16) & WORDS);
        if COPY {
            let offset = index * 8;
            dst[offset..offset + 8].copy_from_slice(bytes);
        }
    }
    // Each packed lane holds at most 16,384 words, so the lanes cannot carry into each other.
    let words = (lanes >> 32) as u32 + lanes as u32;
    let offset = blocks.len() * 8;
    if COPY {
        dst[offset..].copy_from_slice(tail);
    }
    let (pairs, last) = tail.as_chunks::<2>();
    words
        + pairs
            .iter()
            .map(|word| u32::from(u16::from_ne_bytes(*word)))
            .sum::<u32>()
        + last
            .first()
            .map_or(0, |byte| u32::from(u16::from_ne_bytes([*byte, 0])))
}

// Soft-float x86-64 targets forbid SSE registers, including in unused AVX2 functions.
#[cfg(all(
    target_arch = "x86_64",
    target_feature = "sse2",
    any(feature = "std", target_feature = "avx2")
))]
mod avx2 {
    use super::scalar_window;
    use core::arch::x86_64::*;

    #[inline]
    pub(super) fn available() -> bool {
        #[cfg(feature = "std")]
        return std::arch::is_x86_feature_detected!("avx2");
        #[cfg(not(feature = "std"))]
        cfg!(target_feature = "avx2")
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn sum(src: &[u8]) -> u32 {
        let (blocks, rest) = src.as_chunks::<32>();
        let mut acc = [_mm256_setzero_si256(); 4];
        let bias = _mm256_set1_epi16(i16::MIN);
        let ones = _mm256_set1_epi16(1);
        let (groups, extra) = blocks.as_chunks::<4>();
        for group in groups {
            for (slot, block) in acc.iter_mut().zip(group) {
                // SAFETY: the block contains 32 readable bytes.
                let vector = unsafe { _mm256_loadu_si256(block.as_ptr().cast()) };
                *slot = _mm256_add_epi32(
                    *slot,
                    _mm256_madd_epi16(_mm256_xor_si256(vector, bias), ones),
                );
            }
        }
        for block in extra {
            // SAFETY: the remainder consists of complete vectors.
            let vector = unsafe { _mm256_loadu_si256(block.as_ptr().cast()) };
            acc[0] = _mm256_add_epi32(
                acc[0],
                _mm256_madd_epi16(_mm256_xor_si256(vector, bias), ones),
            );
        }
        let merged = _mm256_add_epi32(
            _mm256_add_epi32(acc[0], acc[1]),
            _mm256_add_epi32(acc[2], acc[3]),
        );
        reduce_avx2(merged, blocks.len()) + scalar_window::<false>(rest, &mut [])
    }

    #[target_feature(enable = "avx2")]
    fn reduce_avx2(value: __m256i, vectors: usize) -> u32 {
        let restored = _mm256_add_epi32(value, _mm256_set1_epi32((vectors * 65_536) as i32));
        let mut lanes = [0u32; 8];
        // SAFETY: the destination holds the entire vector.
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), restored) };
        lanes.into_iter().sum()
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn copy(src: &[u8], dst: &mut [u8]) -> u32 {
        let (input, tail) = src.as_chunks::<64>();
        let (output, tail_out) = dst.as_chunks_mut::<64>();
        let bias = _mm256_set1_epi16(i16::MIN);
        let ones = _mm256_set1_epi16(1);
        let mut low = _mm256_setzero_si256();
        let mut high = _mm256_setzero_si256();
        for (src, dst) in input.iter().zip(output) {
            // SAFETY: both arrays are 64 bytes long and the loads and stores accept unaligned addresses.
            unsafe {
                let src = src.as_ptr().cast::<__m256i>();
                let dst = dst.as_mut_ptr().cast::<__m256i>();
                let first = _mm256_loadu_si256(src);
                let second = _mm256_loadu_si256(src.add(1));
                _mm256_storeu_si256(dst, first);
                _mm256_storeu_si256(dst.add(1), second);
                low = _mm256_add_epi32(low, _mm256_madd_epi16(_mm256_xor_si256(first, bias), ones));
                high = _mm256_add_epi32(
                    high,
                    _mm256_madd_epi16(_mm256_xor_si256(second, bias), ones),
                );
            }
        }
        reduce_avx2(_mm256_add_epi32(low, high), input.len() * 2)
            + scalar_window::<true>(tail, tail_out)
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[target_feature(enable = "neon")]
unsafe fn neon<const COPY: bool>(src: &[u8], dst: &mut [u8]) -> u32 {
    use core::arch::aarch64::*;

    let (blocks, rest) = src.as_chunks::<16>();
    let mut acc = vdupq_n_u32(0);
    for (index, block) in blocks.iter().enumerate() {
        // SAFETY: block points to 16 readable bytes. COPY provides an equally sized destination.
        unsafe {
            let vector = vld1q_u8(block.as_ptr());
            if COPY {
                vst1q_u8(dst.as_mut_ptr().add(index * 16), vector);
            }
            acc = vpadalq_u16(acc, vreinterpretq_u16_u8(vector));
        }
    }
    let offset = blocks.len() * 16;
    let tail_dst = if COPY { &mut dst[offset..] } else { &mut [] };
    vaddvq_u32(acc) + scalar_window::<COPY>(rest, tail_dst)
}
