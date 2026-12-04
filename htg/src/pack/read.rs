//! Reading packs: tile lookup, chunk decoding and the decoded-chunk cache.

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use arc_swap::ArcSwapOption;
use memmap2::Mmap;

use super::chunk;
use super::crc::crc32c;
use super::format::{
    mask_len, rd_u32, rd_u64, Header, TileHeader, CODEC_RICE, DIR_ENTRY_LEN, FLAG_COLUMN_MASK,
    HEADER_LEN, MAGIC, PREDICTOR_LS6, TILE_HEADER_LEN, TRAILER_LEN,
};
use crate::counter::ShardedCounter;
use crate::error::{Result, SrtmError};
use crate::filename::coords_to_filename;
use crate::tile::VOID_VALUE;

/// Default budget for decoded chunks, per pack.
pub const DEFAULT_CHUNK_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Bookkeeping overhead counted per cached chunk, on top of its samples.
const CHUNK_OVERHEAD: usize = 64;

/// A decoded chunk.
struct Chunk {
    data: Box<[i16]>,
    width: usize,
    /// CLOCK reference bit: set on use, cleared by the eviction sweep.
    referenced: AtomicBool,
}

impl Chunk {
    fn bytes(&self) -> usize {
        self.data.len() * 2 + CHUNK_OVERHEAD
    }
}

/// A validated tile of the pack, with its decoded-chunk slots.
struct TileInfo {
    th: TileHeader,
    /// Full column -> stored column.
    colmap: Box<[u16]>,
    index_off: usize,
    payload_off: usize,
    slots: Box<[ArcSwapOption<Chunk>]>,
}

/// Counters for a pack's decoded-chunk cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackStats {
    /// Sample reads served by an already decoded chunk.
    pub chunk_hits: u64,
    /// Chunks decoded because a read found them missing.
    pub chunk_misses: u64,
    /// Chunks dropped to stay within the budget.
    pub evictions: u64,
    /// Bytes currently held by decoded chunks.
    pub cached_bytes: u64,
    /// The budget for decoded chunks, in bytes.
    pub budget_bytes: u64,
}

/// Size and layout of one tile in a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackTileInfo {
    /// South-west corner latitude.
    pub lat: i32,
    /// South-west corner longitude.
    pub lon: i32,
    /// Samples per tile edge (3601 or 1201).
    pub samples: usize,
    /// Distinct columns stored after duplicate-column removal.
    pub unique_cols: usize,
    /// Number of chunks.
    pub chunks: usize,
    /// Bytes the tile takes in the pack.
    pub stored_bytes: u64,
}

/// A lazily validated tile: its info, or why it can't be used
/// (an empty message means the pack has no such tile).
type TileSlot = std::result::Result<Arc<TileInfo>, String>;

#[derive(Default)]
struct Clock {
    queue: VecDeque<(u32, u32)>,
    used: usize,
}

/// A read-only `.htgpack` file: compressed SRTM tiles for a region.
///
/// Opening a pack maps it and checks its header. Each tile is validated the
/// first time it is used. Queries decode the 64×64 chunk they need and keep
/// decoded chunks in memory up to a byte budget; warm reads take no lock.
pub struct Pack {
    path: PathBuf,
    map: Mmap,
    header: Header,
    tiles: Box<[OnceLock<TileSlot>]>,
    budget: usize,
    clock: Mutex<Clock>,
    hits: ShardedCounter,
    misses: AtomicU64,
    evictions: AtomicU64,
}

fn invalid(path: &Path, msg: impl std::fmt::Display) -> SrtmError {
    SrtmError::InvalidPack(format!("{}: {msg}", path.display()))
}

impl Pack {
    /// Open a pack with the default chunk cache budget (64 MB).
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_cache(path, DEFAULT_CHUNK_CACHE_BYTES)
    }

    /// Open a pack, keeping at most `chunk_cache_bytes` of decoded chunks.
    pub fn open_with_cache<P: AsRef<Path>>(path: P, chunk_cache_bytes: usize) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        // SAFETY: packs are immutable once written. As with `.hgt` tiles, the
        // file must not be truncated while it is mapped.
        let map = unsafe { Mmap::map(&file)? };
        let header = Header::parse(&map).map_err(|e| invalid(&path, e))?;
        let len = map.len();
        let dir_end = (header.dir_offset as usize)
            .checked_add(header.dir_len())
            .filter(|&end| header.dir_offset as usize >= HEADER_LEN && end <= len)
            .ok_or_else(|| invalid(&path, "tile directory out of range"))?;
        if len < dir_end + TRAILER_LEN || &map[len - 8..] != MAGIC {
            return Err(invalid(&path, "missing trailer (file truncated?)"));
        }
        if header.meta_len > 0 {
            let ok = (header.meta_offset as usize)
                .checked_add(header.meta_len as usize)
                .is_some_and(|end| end <= len - TRAILER_LEN);
            if !ok {
                return Err(invalid(&path, "metadata out of range"));
            }
        }
        let cells = usize::from(header.n_lat) * usize::from(header.n_lon);
        Ok(Self {
            path,
            map,
            header,
            tiles: (0..cells).map(|_| OnceLock::new()).collect(),
            budget: chunk_cache_bytes,
            clock: Mutex::new(Clock::default()),
            hits: ShardedCounter::new(),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        })
    }

    /// Path the pack was opened from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Samples per tile edge (3601 for SRTM1, 1201 for SRTM3).
    pub fn samples(&self) -> usize {
        usize::from(self.header.samples)
    }

    /// Chunk edge in samples.
    pub fn chunk_size(&self) -> usize {
        1 << self.header.chunk_log2
    }

    /// Size of the pack file in bytes.
    pub fn file_len(&self) -> u64 {
        self.map.len() as u64
    }

    /// The pack's JSON metadata, if any.
    pub fn metadata(&self) -> Option<&str> {
        if self.header.meta_len == 0 {
            return None;
        }
        let start = self.header.meta_offset as usize;
        std::str::from_utf8(&self.map[start..start + self.header.meta_len as usize]).ok()
    }

    fn dir_entry(&self, idx: usize) -> (u64, u32, u32) {
        let o = self.header.dir_offset as usize + idx * DIR_ENTRY_LEN;
        (
            rd_u64(&self.map, o),
            rd_u32(&self.map, o + 8),
            rd_u32(&self.map, o + 12),
        )
    }

    /// South-west corners of every tile in the pack, sorted.
    pub fn tiles(&self) -> Vec<(i32, i32)> {
        let n_lon = usize::from(self.header.n_lon);
        (0..self.tiles.len())
            .filter(|&i| self.dir_entry(i).0 != 0)
            .map(|i| {
                (
                    i32::from(self.header.lat_min) + (i / n_lon) as i32,
                    i32::from(self.header.lon_min) + (i % n_lon) as i32,
                )
            })
            .collect()
    }

    /// True if the pack holds the tile with south-west corner `(lat, lon)`.
    #[inline]
    pub fn contains_tile(&self, lat: i32, lon: i32) -> bool {
        self.header
            .dir_index(lat, lon)
            .is_some_and(|i| self.dir_entry(i).0 != 0)
    }

    /// True if the pack holds the tile containing this coordinate.
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat.is_finite()
            && lon.is_finite()
            && self.contains_tile(lat.floor() as i32, lon.floor() as i32)
    }

    fn tile(&self, lat: i32, lon: i32) -> Result<(usize, &TileInfo)> {
        let not_available = || SrtmError::TileNotAvailable {
            filename: coords_to_filename(lat, lon),
        };
        let idx = self.header.dir_index(lat, lon).ok_or_else(not_available)?;
        let info = self.tiles[idx].get_or_init(|| self.load_tile(idx));
        match info {
            Ok(info) => Ok((idx, info)),
            Err(e) if e.is_empty() => Err(not_available()),
            Err(e) => Err(invalid(
                &self.path,
                format!("tile {}: {e}", coords_to_filename(lat, lon)),
            )),
        }
    }

    /// Parse and validate a tile's head. An empty error means "no such tile".
    fn load_tile(&self, idx: usize) -> TileSlot {
        let (off, head_len, head_crc) = self.dir_entry(idx);
        if off == 0 {
            return Err(String::new());
        }
        let off = usize::try_from(off).map_err(|_| "offset out of range")?;
        let head_len = head_len as usize;
        let data_end = self.map.len() - TRAILER_LEN;
        let head = off
            .checked_add(head_len)
            .filter(|&end| head_len >= TILE_HEADER_LEN && end <= data_end)
            .map(|end| &self.map[off..end])
            .ok_or("tile head out of range")?;
        if crc32c(head) != head_crc {
            return Err("tile head checksum mismatch".into());
        }
        let th = TileHeader::parse(head);
        let n = usize::from(th.samples);
        let w = usize::from(th.unique_cols);
        let c = self.chunk_size();
        if n != self.samples() {
            return Err(format!(
                "tile has {n} samples per edge, pack has {}",
                self.samples()
            ));
        }
        if th.codec != CODEC_RICE || th.predictor != PREDICTOR_LS6 || th.qstep != 1 {
            return Err(format!(
                "unsupported codec {} / predictor {} / quantisation {}",
                th.codec, th.predictor, th.qstep
            ));
        }
        if w == 0 || w > n {
            return Err(format!("invalid stored column count {w}"));
        }
        if usize::from(th.ncx) != w.div_ceil(c) || usize::from(th.ncy) != n.div_ceil(c) {
            return Err("chunk grid does not match the tile size".into());
        }
        let mut pos = TILE_HEADER_LEN;
        let colmap: Box<[u16]> = if th.flags & FLAG_COLUMN_MASK != 0 {
            let mask = head
                .get(pos..pos + mask_len(n))
                .ok_or("column mask out of range")?;
            pos += mask.len();
            let mut map = Vec::with_capacity(n);
            let mut stored = 0usize;
            for j in 0..n {
                if mask[j / 8] >> (j % 8) & 1 == 1 {
                    stored += 1;
                } else if j == 0 {
                    return Err("column mask does not store column 0".into());
                }
                map.push((stored - 1) as u16);
            }
            if stored != w {
                return Err("column mask does not match the stored column count".into());
            }
            map.into()
        } else {
            if w != n {
                return Err("stored columns removed but no column mask".into());
            }
            (0..n as u16).collect()
        };
        pos += th.tables_len as usize;
        let nchunks = usize::from(th.ncx) * usize::from(th.ncy);
        let index_len = (nchunks + 1) * 4;
        if pos + index_len != head_len {
            return Err("tile head length does not match its contents".into());
        }
        let index_off = off + pos;
        let payload_off = off + head_len;
        let payload_len = th.payload_len as usize;
        if payload_off
            .checked_add(payload_len)
            .is_none_or(|end| end > data_end)
        {
            return Err("tile payload out of range".into());
        }
        let mut prev = 0u32;
        for i in 0..=nchunks {
            let v = rd_u32(&self.map, index_off + i * 4);
            if (i == 0 && v != 0) || v < prev {
                return Err("chunk index is not increasing".into());
            }
            prev = v;
        }
        if prev as usize != payload_len {
            return Err("chunk index does not end at the payload length".into());
        }
        Ok(Arc::new(TileInfo {
            th,
            colmap,
            index_off,
            payload_off,
            slots: (0..nchunks).map(|_| ArcSwapOption::empty()).collect(),
        }))
    }

    /// Chunk geometry: (x0, y0, width, height) in stored-grid samples.
    fn chunk_rect(&self, t: &TileInfo, ci: usize) -> (usize, usize, usize, usize) {
        let c = self.chunk_size();
        let ncx = usize::from(t.th.ncx);
        let (x0, y0) = ((ci % ncx) * c, (ci / ncx) * c);
        let w = usize::from(t.th.unique_cols);
        let n = usize::from(t.th.samples);
        (x0, y0, c.min(w - x0), c.min(n - y0))
    }

    fn decode_chunk_into(
        &self,
        t: &TileInfo,
        ci: usize,
        dst: &mut [i16],
        scratch: &mut Vec<i16>,
    ) -> Result<(usize, usize)> {
        let (_, _, cw, ch) = self.chunk_rect(t, ci);
        let a = rd_u32(&self.map, t.index_off + ci * 4) as usize;
        let b = rd_u32(&self.map, t.index_off + ci * 4 + 4) as usize;
        let payload = &self.map[t.payload_off + a..t.payload_off + b];
        if !chunk::decode(t.th.coeffs, cw, ch, payload, &mut dst[..cw * ch], scratch) {
            return Err(invalid(&self.path, format!("corrupt chunk {ci}")));
        }
        Ok((cw, ch))
    }

    /// Read one sample (full-grid row and column), decoding its chunk if needed.
    #[inline]
    fn sample(&self, dir_idx: usize, t: &TileInfo, row: usize, col: usize) -> Result<i16> {
        let n = usize::from(t.th.samples);
        let row = row.min(n - 1);
        let scol = usize::from(t.colmap[col.min(n - 1)]);
        let log2 = self.header.chunk_log2;
        let (cx, cy) = (scol >> log2, row >> log2);
        let ci = cy * usize::from(t.th.ncx) + cx;
        let (ry, rx) = (row - (cy << log2), scol - (cx << log2));

        {
            let guard = t.slots[ci].load();
            if let Some(chunk) = guard.as_deref() {
                if !chunk.referenced.load(Ordering::Relaxed) {
                    chunk.referenced.store(true, Ordering::Relaxed);
                }
                self.hits.increment();
                return Ok(chunk.data[ry * chunk.width + rx]);
            }
        }

        let chunk = self.fill(dir_idx, t, ci)?;
        Ok(chunk.data[ry * chunk.width + rx])
    }

    /// Decode a missing chunk and publish it in its slot.
    fn fill(&self, dir_idx: usize, t: &TileInfo, ci: usize) -> Result<Arc<Chunk>> {
        self.misses.fetch_add(1, Ordering::Relaxed);
        let c = self.chunk_size();
        let mut buf = vec![0i16; c * c];
        let mut scratch = Vec::new();
        let (cw, ch) = self.decode_chunk_into(t, ci, &mut buf, &mut scratch)?;
        buf.truncate(cw * ch);
        let chunk = Arc::new(Chunk {
            data: buf.into_boxed_slice(),
            width: cw,
            referenced: AtomicBool::new(true),
        });

        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        // Another thread may have decoded the same chunk meanwhile.
        if let Some(existing) = t.slots[ci].load_full() {
            return Ok(existing);
        }
        t.slots[ci].store(Some(Arc::clone(&chunk)));
        clock.used += chunk.bytes();
        clock.queue.push_back((dir_idx as u32, ci as u32));
        self.evict_locked(&mut clock);
        Ok(chunk)
    }

    /// CLOCK sweep: drop unreferenced chunks until within budget.
    fn evict_locked(&self, clock: &mut Clock) {
        while clock.used > self.budget {
            let Some((ti, ci)) = clock.queue.pop_front() else {
                break;
            };
            let Some(Ok(info)) = self.tiles[ti as usize].get() else {
                continue;
            };
            let slot = &info.slots[ci as usize];
            let Some(chunk) = slot.load_full() else {
                continue;
            };
            if chunk.referenced.swap(false, Ordering::Relaxed) && clock.queue.len() > 1 {
                clock.queue.push_back((ti, ci));
                continue;
            }
            slot.store(None);
            clock.used -= chunk.bytes();
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Drop every decoded chunk.
    pub fn clear_cache(&self) {
        let mut clock = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        for (ti, ci) in clock.queue.drain(..) {
            if let Some(Ok(info)) = self.tiles[ti as usize].get() {
                info.slots[ci as usize].store(None);
            }
        }
        clock.used = 0;
    }

    /// Cache counters.
    pub fn stats(&self) -> PackStats {
        let used = self.clock.lock().map(|c| c.used).unwrap_or(0);
        PackStats {
            chunk_hits: self.hits.sum(),
            chunk_misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            cached_bytes: used as u64,
            budget_bytes: self.budget as u64,
        }
    }

    fn locate(&self, lat: f64, lon: f64) -> Result<(usize, &TileInfo, f64, f64)> {
        if !lat.is_finite() || !lon.is_finite() {
            return Err(SrtmError::OutOfBounds { lat, lon });
        }
        let (la, lo) = (lat.floor(), lon.floor());
        let (idx, t) = self.tile(la as i32, lo as i32)?;
        Ok((idx, t, lat - la, lon - lo))
    }

    fn nearest(&self, lat: f64, lon: f64, round: fn(f64) -> f64) -> Result<Option<i16>> {
        let (idx, t, lat_frac, lon_frac) = self.locate(lat, lon)?;
        let m = (usize::from(t.th.samples) - 1) as f64;
        let row = round((1.0 - lat_frac) * m) as usize;
        let col = round(lon_frac * m) as usize;
        let v = self.sample(idx, t, row, col)?;
        Ok((v != VOID_VALUE).then_some(v))
    }

    /// Nearest-sample elevation, identical to [`crate::SrtmTile::get_elevation`]
    /// on the original tile. `None` for void samples; an error if the pack
    /// does not hold the tile.
    pub fn get_elevation(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        self.nearest(lat, lon, f64::round)
    }

    /// Floor-rounded elevation, as [`crate::SrtmTile::get_elevation_floor`].
    pub fn get_elevation_floor(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        self.nearest(lat, lon, f64::floor)
    }

    /// Bilinear elevation, as [`crate::SrtmTile::get_elevation_interpolated`].
    pub fn get_elevation_interpolated(&self, lat: f64, lon: f64) -> Result<Option<f64>> {
        let (idx, t, lat_frac, lon_frac) = self.locate(lat, lon)?;
        let n = usize::from(t.th.samples);
        let m = (n - 1) as f64;
        let row_pos = (1.0 - lat_frac) * m;
        let col_pos = lon_frac * m;
        let row0 = row_pos.floor() as usize;
        let col0 = col_pos.floor() as usize;
        let row1 = (row0 + 1).min(n - 1);
        let col1 = (col0 + 1).min(n - 1);
        let row_weight = row_pos - row0 as f64;
        let col_weight = col_pos - col0 as f64;
        let v00 = self.sample(idx, t, row0, col0)?;
        let v10 = self.sample(idx, t, row0, col1)?;
        let v01 = self.sample(idx, t, row1, col0)?;
        let v11 = self.sample(idx, t, row1, col1)?;
        if [v00, v10, v01, v11].contains(&VOID_VALUE) {
            return Ok(None);
        }
        let v0 = f64::from(v00) + (f64::from(v10) - f64::from(v00)) * col_weight;
        let v1 = f64::from(v01) + (f64::from(v11) - f64::from(v01)) * col_weight;
        Ok(Some(v0 + (v1 - v0) * row_weight))
    }

    /// Size and layout of a tile.
    pub fn tile_info(&self, lat: i32, lon: i32) -> Result<PackTileInfo> {
        let (idx, t) = self.tile(lat, lon)?;
        let (_, head_len, _) = self.dir_entry(idx);
        Ok(PackTileInfo {
            lat,
            lon,
            samples: usize::from(t.th.samples),
            unique_cols: usize::from(t.th.unique_cols),
            chunks: t.slots.len(),
            stored_bytes: u64::from(head_len) + u64::from(t.th.payload_len),
        })
    }

    /// Decode a whole tile, bypassing the chunk cache.
    ///
    /// Returns `samples * samples` elevations in `.hgt` order (north to south,
    /// west to east), bit-identical to the tile the pack was built from.
    pub fn decode_tile(&self, lat: i32, lon: i32) -> Result<Vec<i16>> {
        let (_, t) = self.tile(lat, lon)?;
        let n = usize::from(t.th.samples);
        let w = usize::from(t.th.unique_cols);
        let mut grid = vec![0i16; w * n];
        let c = self.chunk_size();
        let mut buf = vec![0i16; c * c];
        let mut scratch = Vec::new();
        for ci in 0..t.slots.len() {
            let (x0, y0, _, _) = self.chunk_rect(t, ci);
            let (cw, ch) = self.decode_chunk_into(t, ci, &mut buf, &mut scratch)?;
            for y in 0..ch {
                let dst = (y0 + y) * w + x0;
                grid[dst..dst + cw].copy_from_slice(&buf[y * cw..(y + 1) * cw]);
            }
        }
        if w == n {
            return Ok(grid);
        }
        let mut full = Vec::with_capacity(n * n);
        for row in grid.chunks_exact(w) {
            full.extend(t.colmap.iter().map(|&s| row[usize::from(s)]));
        }
        Ok(full)
    }

    /// Check a tile's payload checksum and that every chunk decodes.
    pub fn verify_tile(&self, lat: i32, lon: i32) -> Result<()> {
        let (_, t) = self.tile(lat, lon)?;
        let start = t.payload_off;
        let payload = &self.map[start..start + t.th.payload_len as usize];
        if crc32c(payload) != t.th.payload_crc {
            return Err(invalid(
                &self.path,
                format!(
                    "tile {}: payload checksum mismatch",
                    coords_to_filename(lat, lon)
                ),
            ));
        }
        self.decode_tile(lat, lon).map(|_| ())
    }

    /// Decode every chunk of a tile into the cache (up to the budget).
    pub fn preload_tile(&self, lat: i32, lon: i32) -> Result<()> {
        let (idx, t) = self.tile(lat, lon)?;
        for ci in 0..t.slots.len() {
            if t.slots[ci].load().is_none() {
                self.fill(idx, t, ci)?;
            }
        }
        Ok(())
    }
}
