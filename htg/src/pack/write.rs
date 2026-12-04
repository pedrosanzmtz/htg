//! Building packs: encode tiles, then stream them into a pack file.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use super::chunk;
use super::crc::crc32c;
use super::format::{
    mask_len, Header, TileHeader, CODEC_RICE, DIR_ENTRY_LEN, FLAG_COLUMN_MASK, HEADER_LEN, MAGIC,
    PREDICTOR_LS6, TILE_HEADER_LEN,
};
use super::predict;
use crate::error::{Result, SrtmError};

/// Default chunk edge: 2^5 = 32 samples.
///
/// 32×32 chunks are 2.9% larger than 64×64 but decode about 3 times faster on
/// first touch (and on every miss when the chunk budget is too small).
pub const DEFAULT_CHUNK_LOG2: u8 = 5;

fn invalid(msg: impl Into<String>) -> SrtmError {
    SrtmError::InvalidPack(msg.into())
}

/// A tile encoded and verified, ready to be added to a [`PackWriter`].
///
/// Encoding is independent per tile, so tiles can be encoded in parallel and
/// written in any order.
pub struct EncodedTile {
    lat: i32,
    lon: i32,
    samples: usize,
    chunk_log2: u8,
    head_len: u32,
    head_crc: u32,
    bytes: Vec<u8>,
    unique_cols: usize,
}

impl EncodedTile {
    /// South-west corner of the tile.
    pub fn coords(&self) -> (i32, i32) {
        (self.lat, self.lon)
    }

    /// Encoded size in bytes (head and payload).
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True if the encoding is empty (never the case for a valid tile).
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Number of distinct columns stored after removing duplicate columns.
    pub fn unique_cols(&self) -> usize {
        self.unique_cols
    }
}

/// Encode one tile losslessly.
///
/// `data` holds `samples * samples` elevations in `.hgt` order: rows from
/// north to south, each row from west to east. The tile is decoded again and
/// compared before this returns, so an `Ok` result is known to be lossless.
pub fn encode_tile(
    lat: i32,
    lon: i32,
    samples: usize,
    data: &[i16],
    chunk_log2: u8,
) -> Result<EncodedTile> {
    if !(4..=8).contains(&chunk_log2) {
        return Err(invalid(format!(
            "chunk size 2^{chunk_log2} not in 2^4..2^8"
        )));
    }
    if samples < 2 || samples > usize::from(u16::MAX) || data.len() != samples * samples {
        return Err(invalid(format!(
            "tile has {} samples, expected {samples}x{samples}",
            data.len()
        )));
    }
    let n = samples;
    let c = 1usize << chunk_log2;

    // Columns that repeat their western neighbour over every row.
    let mut dup = vec![true; n];
    dup[0] = false;
    for row in data.chunks_exact(n) {
        for j in 1..n {
            if dup[j] && row[j] != row[j - 1] {
                dup[j] = false;
            }
        }
    }
    let kept: Vec<usize> = (0..n).filter(|&j| !dup[j]).collect();
    let w = kept.len();
    let grid: Vec<i16> = if w == n {
        data.to_vec()
    } else {
        data.chunks_exact(n)
            .flat_map(|row| kept.iter().map(move |&j| row[j]))
            .collect()
    };

    let coeffs = predict::fit(w, n, &grid);
    let ncx = w.div_ceil(c);
    let ncy = n.div_ceil(c);

    // Encode chunks row by row, checking each one decodes back exactly.
    let mut payload = Vec::new();
    let mut index = Vec::with_capacity((ncx * ncy + 1) * 4);
    let mut src = Vec::with_capacity(c * c);
    let mut back = vec![0i16; c * c];
    let mut scratch = Vec::new();
    for cy in 0..ncy {
        for cx in 0..ncx {
            let (x0, y0) = (cx * c, cy * c);
            let (cw, ch) = (c.min(w - x0), c.min(n - y0));
            src.clear();
            for y in y0..y0 + ch {
                src.extend_from_slice(&grid[y * w + x0..y * w + x0 + cw]);
            }
            let start = payload.len();
            index.extend_from_slice(&u32_len(start)?.to_le_bytes());
            chunk::encode(coeffs, cw, ch, &src, &mut payload);
            let out = &mut back[..cw * ch];
            if !chunk::decode(coeffs, cw, ch, &payload[start..], out, &mut scratch)
                || out != &src[..]
            {
                return Err(invalid(format!(
                    "internal error: chunk ({cx},{cy}) of tile {lat},{lon} did not round-trip"
                )));
            }
        }
    }
    index.extend_from_slice(&u32_len(payload.len())?.to_le_bytes());

    let has_mask = w != n;
    let mut flags = 0;
    let mut mask = Vec::new();
    if has_mask {
        flags |= FLAG_COLUMN_MASK;
        mask = vec![0u8; mask_len(n)];
        for &j in &kept {
            mask[j / 8] |= 1 << (j % 8);
        }
    }
    let th = TileHeader {
        samples: n as u16,
        unique_cols: w as u16,
        ncx: ncx as u16,
        ncy: ncy as u16,
        codec: CODEC_RICE,
        predictor: PREDICTOR_LS6,
        flags,
        qstep: 1,
        coeffs,
        tables_len: 0,
        payload_len: u32_len(payload.len())?,
        payload_crc: crc32c(&payload),
    };
    let mut bytes = Vec::with_capacity(TILE_HEADER_LEN + mask.len() + index.len() + payload.len());
    bytes.extend_from_slice(&th.to_bytes());
    bytes.extend_from_slice(&mask);
    bytes.extend_from_slice(&index);
    let head_len = u32_len(bytes.len())?;
    let head_crc = crc32c(&bytes);
    bytes.extend_from_slice(&payload);

    Ok(EncodedTile {
        lat,
        lon,
        samples: n,
        chunk_log2,
        head_len,
        head_crc,
        bytes,
        unique_cols: w,
    })
}

fn u32_len(n: usize) -> Result<u32> {
    u32::try_from(n).map_err(|_| invalid("tile too large"))
}

/// Writes a pack file.
///
/// The tile grid (bounding box) and samples per tile are fixed up front;
/// tiles can then be added in any order. Call [`PackWriter::finish`] to
/// complete the file.
pub struct PackWriter {
    out: BufWriter<File>,
    header: Header,
    dir: Vec<(u64, u32, u32)>,
    pos: u64,
    tiles: usize,
}

impl PackWriter {
    /// Create a pack covering tiles with south-west corners from
    /// `(lat_min, lon_min)` to `(lat_max, lon_max)` inclusive.
    pub fn create<P: AsRef<Path>>(
        path: P,
        (lat_min, lon_min): (i32, i32),
        (lat_max, lon_max): (i32, i32),
        samples: usize,
        chunk_log2: u8,
    ) -> Result<Self> {
        if lat_min > lat_max || lon_min > lon_max {
            return Err(invalid("empty tile range"));
        }
        if lat_min < -90 || lat_max >= 90 || lon_min < -180 || lon_max >= 180 {
            return Err(invalid("tile range beyond the globe"));
        }
        if !(4..=8).contains(&chunk_log2) {
            return Err(invalid(format!(
                "chunk size 2^{chunk_log2} not in 2^4..2^8"
            )));
        }
        let samples = u16::try_from(samples).map_err(|_| invalid("samples too large"))?;
        let header = Header {
            lat_min: lat_min as i16,
            lon_min: lon_min as i16,
            n_lat: (lat_max - lat_min + 1) as u16,
            n_lon: (lon_max - lon_min + 1) as u16,
            samples,
            chunk_log2,
            dir_offset: HEADER_LEN as u64,
            meta_offset: 0,
            meta_len: 0,
            codec_mask: 1 << CODEC_RICE,
        };
        let cells = usize::from(header.n_lat) * usize::from(header.n_lon);
        let mut out = BufWriter::new(File::create(path.as_ref())?);
        // Placeholder header and directory, rewritten by finish().
        out.write_all(&vec![0u8; HEADER_LEN + header.dir_len()])?;
        Ok(Self {
            out,
            header,
            dir: vec![(0, 0, 0); cells],
            pos: (HEADER_LEN + header.dir_len()) as u64,
            tiles: 0,
        })
    }

    /// Append an encoded tile.
    pub fn add(&mut self, tile: &EncodedTile) -> Result<()> {
        if tile.samples != usize::from(self.header.samples) {
            return Err(invalid(format!(
                "tile {},{} has {} samples per edge, pack has {}",
                tile.lat, tile.lon, tile.samples, self.header.samples
            )));
        }
        if tile.chunk_log2 != self.header.chunk_log2 {
            return Err(invalid("tile was encoded with a different chunk size"));
        }
        let idx = self
            .header
            .dir_index(tile.lat, tile.lon)
            .ok_or_else(|| invalid(format!("tile {},{} outside the pack", tile.lat, tile.lon)))?;
        if self.dir[idx].0 != 0 {
            return Err(invalid(format!(
                "tile {},{} added twice",
                tile.lat, tile.lon
            )));
        }
        self.out.write_all(&tile.bytes)?;
        self.dir[idx] = (self.pos, tile.head_len, tile.head_crc);
        self.pos += tile.bytes.len() as u64;
        self.tiles += 1;
        Ok(())
    }

    /// Number of tiles added so far.
    pub fn tiles(&self) -> usize {
        self.tiles
    }

    /// Write metadata, trailer, header and directory; returns the file size.
    pub fn finish(mut self, metadata_json: Option<&str>) -> Result<u64> {
        if let Some(meta) = metadata_json {
            self.header.meta_offset = self.pos;
            self.header.meta_len =
                u32::try_from(meta.len()).map_err(|_| invalid("metadata too large"))?;
            self.out.write_all(meta.as_bytes())?;
            self.pos += meta.len() as u64;
        }
        self.out.write_all(&[0u8; 8])?;
        self.out.write_all(MAGIC)?;
        self.pos += 16;

        let mut head = Vec::with_capacity(HEADER_LEN + self.header.dir_len());
        head.extend_from_slice(&self.header.to_bytes());
        for &(off, len, crc) in &self.dir {
            head.extend_from_slice(&off.to_le_bytes());
            head.extend_from_slice(&len.to_le_bytes());
            head.extend_from_slice(&crc.to_le_bytes());
        }
        debug_assert_eq!(head.len(), HEADER_LEN + self.dir.len() * DIR_ENTRY_LEN);
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&head)?;
        self.out.flush()?;
        self.out.get_ref().sync_all()?;
        Ok(self.pos)
    }
}
