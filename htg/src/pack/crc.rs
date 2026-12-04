//! CRC-32C (Castagnoli), for header and tile checksums.
//!
//! Opening a tile checks the CRC of its head, which includes the chunk index
//! (27 KB per SRTM1 tile at 32×32 chunks), and `verify` checks whole payloads.
//! The CPU's CRC32C instruction is used when present (SSE4.2 on x86-64, the
//! CRC extension on AArch64); otherwise a slicing-by-8 table, which is about
//! 5 times faster than a byte-at-a-time table.

const POLY: u32 = 0x82F6_3B78;

/// `TABLES[k][b]`: CRC of byte `b` followed by `k` zero bytes.
static TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

/// CRC-32C of `data`.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU supports SSE4.2, checked just above.
        return !unsafe { hw_x86(!0, data) };
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU supports the CRC extension, checked just above.
        return !unsafe { hw_arm(!0, data) };
    }
    !sliced(!0, data)
}

/// Portable slicing-by-8 update of a (pre-inverted) CRC.
fn sliced(mut crc: u32, data: &[u8]) -> u32 {
    let (blocks, tail) = data.as_chunks::<8>();
    for b in blocks {
        let lo = crc ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        crc = TABLES[7][(lo & 0xFF) as usize]
            ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ TABLES[4][(lo >> 24) as usize]
            ^ TABLES[3][b[4] as usize]
            ^ TABLES[2][b[5] as usize]
            ^ TABLES[1][b[6] as usize]
            ^ TABLES[0][b[7] as usize];
    }
    for &b in tail {
        crc = TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
fn hw_x86(crc: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let (blocks, tail) = data.as_chunks::<8>();
    let mut c = u64::from(crc);
    for b in blocks {
        c = _mm_crc32_u64(c, u64::from_le_bytes(*b));
    }
    let mut c = c as u32;
    for &b in tail {
        c = _mm_crc32_u8(c, b);
    }
    c
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
fn hw_arm(crc: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let (blocks, tail) = data.as_chunks::<8>();
    let mut c = crc;
    for b in blocks {
        c = __crc32cd(c, u64::from_le_bytes(*b));
    }
    for &b in tail {
        c = __crc32cb(c, b);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Byte-at-a-time reference.
    fn reference(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc = TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
        }
        !crc
    }

    #[test]
    fn known_vectors() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(!sliced(!0, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn all_paths_agree() {
        let data: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for len in (0..64).chain([255, 256, 257, 4093, 5000]) {
            for start in 0..3 {
                let d = &data[start..start + len.min(data.len() - start)];
                let want = reference(d);
                assert_eq!(!sliced(!0, d), want, "sliced, len {len}");
                assert_eq!(crc32c(d), want, "dispatch, len {len}");
            }
        }
    }
}
