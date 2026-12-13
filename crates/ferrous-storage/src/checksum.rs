//! CRC-32C (Castagnoli) checksum with hardware acceleration and Slice-by-8 fallback.
//!
//! Used to validate database headers, every 4 KiB page (including its page ID
//! to detect misdirected writes), and cumulative WAL frame chains.

const POLY: u32 = 0x82F6_3B78;

const TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut t = 1;
    while t < 8 {
        let mut j = 0;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
};

/// Computes the CRC-32C checksum of `bytes`.
#[inline]
pub fn crc32c(bytes: &[u8]) -> u32 {
    crc32c_update(0, bytes)
}

/// Extends an existing CRC-32C checksum `prev` with additional `bytes`.
#[inline]
pub fn crc32c_update(prev: u32, bytes: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse4.2") {
            // SAFETY: SSE4.2 support was just verified at runtime.
            return unsafe { crc32c_sse42(prev, bytes) };
        }
    }
    crc32c_slice_by_8(prev, bytes)
}

/// What going over bytes that are the same does to the difference of two
/// checksums: with it, two that go on over them are computed in one pass.
///
/// For each four bits of a difference, and for each value of them, what they
/// become: the whole is the sum of its parts.
#[derive(Debug, Clone)]
pub(crate) struct Skip([[u32; 16]; 8]);

impl Skip {
    /// For `len` bytes.
    pub(crate) fn over(mut len: usize) -> Self {
        let mut skip = Self::of(|bits| bits);
        let mut step = Self::of(|bits| (bits >> 8) ^ TABLES[0][bits as u8 as usize]);
        while len > 0 {
            if len & 1 == 1 {
                skip = Self::of(|bits| step.apply(skip.apply(bits)));
            }
            step = Self::of(|bits| step.apply(step.apply(bits)));
            len >>= 1;
        }
        skip
    }

    fn of(become_: impl Fn(u32) -> u32) -> Self {
        Self(std::array::from_fn(|part| {
            std::array::from_fn(|value| become_((value as u32) << (4 * part)))
        }))
    }

    #[inline]
    pub(crate) fn apply(&self, bits: u32) -> u32 {
        let each = self.0.iter().enumerate();
        each.fold(0, |sum, (part, skipped)| {
            sum ^ skipped[(bits >> (4 * part) & 15) as usize]
        })
    }
}

// Three independent CRC chains fit the body of a 4 KiB page. Advancing
// the raw state by a lane of zeros is linear over XOR, so we can join
// the chains with four byte lookups per lane.
#[cfg(target_arch = "x86_64")]
const LANE: usize = 1360;

#[cfg(target_arch = "x86_64")]
fn advance_lane(state: u64) -> u64 {
    static SKIP: [[u32; 256]; 4] = {
        let mut table = [[0u32; 256]; 4];
        let mut bit = 0;
        while bit < 32 {
            let mut crc = 1u32 << bit;
            let mut n = 0;
            while n < LANE {
                crc = (crc >> 8) ^ TABLES[0][crc as u8 as usize];
                n += 1;
            }
            let row = &mut table[bit / 8];
            let mask = 1 << (bit % 8);
            let mut low = 0;
            while low < mask {
                row[mask + low] = row[low] ^ crc;
                low += 1;
            }
            bit += 1;
        }
        table
    };
    let [a, b, c, d] = (state as u32).to_le_bytes();
    u64::from(SKIP[0][a as usize] ^ SKIP[1][b as usize] ^ SKIP[2][c as usize] ^ SKIP[3][d as usize])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(prev: u32, mut bytes: &[u8]) -> u32 {
    use core::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};

    let mut crc = u64::from(!prev);
    while let Some(block) = bytes.first_chunk::<{ 3 * LANE }>() {
        let mut second = 0;
        let mut third = 0;
        for offset in (0..LANE).step_by(8) {
            let word = |i: usize| u64::from_le_bytes(block[i..i + 8].try_into().unwrap());
            crc = _mm_crc32_u64(crc, word(offset));
            second = _mm_crc32_u64(second, word(LANE + offset));
            third = _mm_crc32_u64(third, word(2 * LANE + offset));
        }
        crc = advance_lane(advance_lane(crc) ^ second) ^ third;
        bytes = &bytes[block.len()..];
    }
    while bytes.len() >= 32 {
        let a = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let b = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let c = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let d = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        crc = _mm_crc32_u64(crc, a);
        crc = _mm_crc32_u64(crc, b);
        crc = _mm_crc32_u64(crc, c);
        crc = _mm_crc32_u64(crc, d);
        bytes = &bytes[32..];
    }
    while bytes.len() >= 8 {
        let word = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        crc = _mm_crc32_u64(crc, word);
        bytes = &bytes[8..];
    }
    let mut crc32 = crc as u32;
    for &b in bytes {
        crc32 = _mm_crc32_u8(crc32, b);
    }
    !crc32
}

#[inline]
fn crc32c_slice_by_8(prev: u32, mut bytes: &[u8]) -> u32 {
    let mut crc = !prev;
    while bytes.len() >= 8 {
        let lo = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) ^ crc;
        let hi = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        crc = TABLES[7][(lo & 0xFF) as usize]
            ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ TABLES[4][(lo >> 24) as usize]
            ^ TABLES[3][(hi & 0xFF) as usize]
            ^ TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ TABLES[0][(hi >> 24) as usize];
        bytes = &bytes[8..];
    }
    for &b in bytes {
        crc = (crc >> 8) ^ TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32c_reference(prev: u32, bytes: &[u8]) -> u32 {
        let mut crc = !prev;
        for &b in bytes {
            crc = (crc >> 8) ^ TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize];
        }
        !crc
    }

    #[test]
    fn rfc3720_standard_vector() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn the_difference_of_two_checksums_goes_over_the_same_bytes() {
        let data: Vec<u8> = (0..4129).map(|i| (i * 131 + i / 129 + 17) as u8).collect();
        for len in [0, 1, 2, 15, 512, 4095, 4096, 4129] {
            let skip = Skip::over(len);
            for (a, b) in [(0, 0), (0, 1), (7, u32::MAX), (0x1234_5678, 0x9abc_def0)] {
                let [one, other] = [a, b].map(|prev| crc32c_update(prev, &data[..len]));
                assert_eq!(one ^ other, skip.apply(a ^ b), "{len} bytes");
            }
        }
    }

    #[test]
    fn incremental_and_large_pages_match_reference() {
        let full = crc32c(b"hello ferrousdb paged storage");
        let part1 = crc32c(b"hello ");
        let part2 = crc32c_update(part1, b"ferrousdb ");
        let part3 = crc32c_update(part2, b"paged storage");
        assert_eq!(full, part3);

        let data: Vec<u8> = (0..=16384)
            .map(|i| (i * 131 + i / 129 + 17) as u8)
            .collect();
        for len in [
            0, 1, 7, 8, 9, 15, 16, 31, 32, 33, 64, 511, 4079, 4080, 4081, 4096, 4129, 8159, 8160,
            8161, 16384,
        ] {
            let slice = &data[..len];
            let expected = crc32c_reference(0x1234_5678, slice);
            assert_eq!(crc32c_slice_by_8(0x1234_5678, slice), expected, "len={len}");
            assert_eq!(crc32c_update(0x1234_5678, slice), expected, "len={len}");
        }
    }
}
