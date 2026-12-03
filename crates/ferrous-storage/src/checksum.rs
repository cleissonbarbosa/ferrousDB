//! CRC-32C (Castagnoli) checksum in pure Rust.
//!
//! Used to validate database headers, every 4 KiB page (including its page ID
//! to detect misdirected writes), and cumulative WAL frame chains.

const POLY: u32 = 0x82F6_3B78;

const TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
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
        table[i] = crc;
        i += 1;
    }
    table
};

/// Computes the CRC-32C checksum of `bytes`.
#[inline]
pub fn crc32c(bytes: &[u8]) -> u32 {
    crc32c_update(0, bytes)
}

/// Extends an existing CRC-32C checksum `prev` with additional `bytes`.
#[inline]
pub fn crc32c_update(prev: u32, bytes: &[u8]) -> u32 {
    let mut crc = !prev;
    for &b in bytes {
        crc = (crc >> 8) ^ TABLE[((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3720_standard_vector() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn incremental_matches_oneshot() {
        let full = crc32c(b"hello ferrousdb paged storage");
        let part1 = crc32c(b"hello ");
        let part2 = crc32c_update(part1, b"ferrousdb ");
        let part3 = crc32c_update(part2, b"paged storage");
        assert_eq!(full, part3);
    }
}
