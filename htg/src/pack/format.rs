//! On-disk layout of `.htgpack` files (format version 1). All integers are
//! little-endian; offsets are absolute file positions.
//!
//! ```text
//! Header            64 bytes
//! Tile directory    n_lat * n_lon entries of 16 bytes, row by row from lat_min
//! Tile blocks       one per tile present
//! Metadata          UTF-8 JSON (optional)
//! Trailer           8 zero bytes, then the magic again
//! ```
//!
//! A tile block is a *head* (40-byte tile header, column mask, codec tables,
//! chunk index) followed by the chunk payloads. See `docs/htgpack-format.md`.

use super::crc::crc32c;

pub(crate) const MAGIC: &[u8; 8] = b"HTGPACK\0";
pub(crate) const VERSION_MAJOR: u16 = 1;
pub(crate) const VERSION_MINOR: u16 = 0;
pub(crate) const HEADER_LEN: usize = 64;
pub(crate) const DIR_ENTRY_LEN: usize = 16;
pub(crate) const TRAILER_LEN: usize = 16;
pub(crate) const TILE_HEADER_LEN: usize = 40;

/// Codec id of the Rice codec.
pub(crate) const CODEC_RICE: u8 = 1;
/// Predictor id of LS6.
pub(crate) const PREDICTOR_LS6: u8 = 1;
/// Tile flag: a column mask follows the tile header.
pub(crate) const FLAG_COLUMN_MASK: u8 = 1;

/// Required feature bits this reader understands (none yet).
pub(crate) const KNOWN_REQUIRED_FEATURES: u32 = 0;

#[inline]
pub(crate) fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
#[inline]
pub(crate) fn rd_i16(b: &[u8], o: usize) -> i16 {
    i16::from_le_bytes([b[o], b[o + 1]])
}
#[inline]
pub(crate) fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
#[inline]
pub(crate) fn rd_u64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

/// The fixed 64-byte file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    pub lat_min: i16,
    pub lon_min: i16,
    pub n_lat: u16,
    pub n_lon: u16,
    pub samples: u16,
    pub chunk_log2: u8,
    pub dir_offset: u64,
    pub meta_offset: u64,
    pub meta_len: u32,
    pub codec_mask: u32,
}

impl Header {
    pub(crate) fn to_bytes(self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..8].copy_from_slice(MAGIC);
        b[8..10].copy_from_slice(&VERSION_MAJOR.to_le_bytes());
        b[10..12].copy_from_slice(&VERSION_MINOR.to_le_bytes());
        // 12..16 required features, 16..20 optional features: zero.
        b[20..22].copy_from_slice(&self.lat_min.to_le_bytes());
        b[22..24].copy_from_slice(&self.lon_min.to_le_bytes());
        b[24..26].copy_from_slice(&self.n_lat.to_le_bytes());
        b[26..28].copy_from_slice(&self.n_lon.to_le_bytes());
        b[28..30].copy_from_slice(&self.samples.to_le_bytes());
        b[30] = self.chunk_log2;
        b[32..40].copy_from_slice(&self.dir_offset.to_le_bytes());
        b[40..48].copy_from_slice(&self.meta_offset.to_le_bytes());
        b[48..52].copy_from_slice(&self.meta_len.to_le_bytes());
        b[52..56].copy_from_slice(&self.codec_mask.to_le_bytes());
        let crc = crc32c(&b[0..60]);
        b[60..64].copy_from_slice(&crc.to_le_bytes());
        b
    }

    pub(crate) fn parse(b: &[u8]) -> Result<Header, String> {
        if b.len() < HEADER_LEN {
            return Err("file shorter than the pack header".into());
        }
        if &b[0..8] != MAGIC {
            return Err("not an htgpack file (bad magic)".into());
        }
        if crc32c(&b[0..60]) != rd_u32(b, 60) {
            return Err("header checksum mismatch".into());
        }
        let major = rd_u16(b, 8);
        if major != VERSION_MAJOR {
            return Err(format!(
                "pack format version {major}.{} is not supported by this htg (reads {VERSION_MAJOR}.x)",
                rd_u16(b, 10)
            ));
        }
        let required = rd_u32(b, 12);
        if required & !KNOWN_REQUIRED_FEATURES != 0 {
            return Err(format!(
                "pack needs features this htg does not support (bits {required:#x})"
            ));
        }
        let h = Header {
            lat_min: rd_i16(b, 20),
            lon_min: rd_i16(b, 22),
            n_lat: rd_u16(b, 24),
            n_lon: rd_u16(b, 26),
            samples: rd_u16(b, 28),
            chunk_log2: b[30],
            dir_offset: rd_u64(b, 32),
            meta_offset: rd_u64(b, 40),
            meta_len: rd_u32(b, 48),
            codec_mask: rd_u32(b, 52),
        };
        if !(4..=8).contains(&h.chunk_log2) {
            return Err(format!("unsupported chunk size 2^{}", h.chunk_log2));
        }
        if h.samples < 2 {
            return Err(format!("invalid samples per tile edge: {}", h.samples));
        }
        if h.codec_mask & !(1 << CODEC_RICE) != 0 {
            return Err(format!(
                "pack uses codecs this htg does not support (mask {:#x})",
                h.codec_mask
            ));
        }
        let lat_end = i32::from(h.lat_min) + i32::from(h.n_lat);
        let lon_end = i32::from(h.lon_min) + i32::from(h.n_lon);
        if h.lat_min < -90 || lat_end > 90 || h.lon_min < -180 || lon_end > 180 {
            return Err("tile directory extends beyond the globe".into());
        }
        Ok(h)
    }

    pub(crate) fn dir_len(&self) -> usize {
        usize::from(self.n_lat) * usize::from(self.n_lon) * DIR_ENTRY_LEN
    }

    /// Directory index of tile `(lat, lon)`, if the directory covers it.
    #[inline]
    pub(crate) fn dir_index(&self, lat: i32, lon: i32) -> Option<usize> {
        let r = lat - i32::from(self.lat_min);
        let c = lon - i32::from(self.lon_min);
        if r < 0 || c < 0 || r >= i32::from(self.n_lat) || c >= i32::from(self.n_lon) {
            return None;
        }
        Some(r as usize * usize::from(self.n_lon) + c as usize)
    }
}

/// The fixed 40-byte header at the start of each tile block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TileHeader {
    pub samples: u16,
    pub unique_cols: u16,
    pub ncx: u16,
    pub ncy: u16,
    pub codec: u8,
    pub predictor: u8,
    pub flags: u8,
    pub qstep: u8,
    pub coeffs: [i16; 5],
    pub tables_len: u32,
    pub payload_len: u32,
    pub payload_crc: u32,
}

impl TileHeader {
    pub(crate) fn to_bytes(self) -> [u8; TILE_HEADER_LEN] {
        let mut b = [0u8; TILE_HEADER_LEN];
        b[0..2].copy_from_slice(&self.samples.to_le_bytes());
        b[2..4].copy_from_slice(&self.unique_cols.to_le_bytes());
        b[4..6].copy_from_slice(&self.ncx.to_le_bytes());
        b[6..8].copy_from_slice(&self.ncy.to_le_bytes());
        b[8] = self.codec;
        b[9] = self.predictor;
        b[10] = self.flags;
        b[11] = self.qstep;
        for (i, c) in self.coeffs.iter().enumerate() {
            b[12 + 2 * i..14 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        // 22..24 reserved
        b[24..28].copy_from_slice(&self.tables_len.to_le_bytes());
        b[28..32].copy_from_slice(&self.payload_len.to_le_bytes());
        // Payload checksum field is 64 bits wide; v1 stores a CRC-32C in the
        // low half and zero in the high half.
        b[32..40].copy_from_slice(&u64::from(self.payload_crc).to_le_bytes());
        b
    }

    pub(crate) fn parse(b: &[u8]) -> TileHeader {
        let mut coeffs = [0i16; 5];
        for (i, c) in coeffs.iter_mut().enumerate() {
            *c = rd_i16(b, 12 + 2 * i);
        }
        TileHeader {
            samples: rd_u16(b, 0),
            unique_cols: rd_u16(b, 2),
            ncx: rd_u16(b, 4),
            ncy: rd_u16(b, 6),
            codec: b[8],
            predictor: b[9],
            flags: b[10],
            qstep: b[11],
            coeffs,
            tables_len: rd_u32(b, 24),
            payload_len: rd_u32(b, 28),
            payload_crc: rd_u64(b, 32) as u32,
        }
    }
}

/// Size in bytes of a column mask for `samples` columns.
pub(crate) fn mask_len(samples: usize) -> usize {
    samples.div_ceil(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_and_validation() {
        let h = Header {
            lat_min: 44,
            lon_min: 5,
            n_lat: 3,
            n_lon: 4,
            samples: 3601,
            chunk_log2: 6,
            dir_offset: 64,
            meta_offset: 0,
            meta_len: 0,
            codec_mask: 1 << CODEC_RICE,
        };
        let b = h.to_bytes();
        assert_eq!(Header::parse(&b).unwrap(), h);
        assert_eq!(h.dir_index(44, 5), Some(0));
        assert_eq!(h.dir_index(46, 8), Some(11));
        assert_eq!(h.dir_index(47, 5), None);
        assert_eq!(h.dir_index(44, 4), None);

        let mut bad = b;
        bad[25] ^= 1;
        assert!(Header::parse(&bad).unwrap_err().contains("checksum"));
        let mut bad = b;
        bad[0] = b'X';
        assert!(Header::parse(&bad).unwrap_err().contains("magic"));
    }

    #[test]
    fn tile_header_roundtrip() {
        let t = TileHeader {
            samples: 3601,
            unique_cols: 1909,
            ncx: 30,
            ncy: 57,
            codec: CODEC_RICE,
            predictor: PREDICTOR_LS6,
            flags: FLAG_COLUMN_MASK,
            qstep: 1,
            coeffs: [200, -40, 30, -2047, 2047],
            tables_len: 0,
            payload_len: 123_456,
            payload_crc: 0xDEAD_BEEF,
        };
        assert_eq!(TileHeader::parse(&t.to_bytes()), t);
    }
}
