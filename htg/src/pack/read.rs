//! Reading packs: tile lookup, chunk decoding and the decoded-chunk cache.
//!
//!
//! Decoded chunks are thin reference-counted buffers with a fixed row stride
//! of one chunk edge, so a warm read goes slot -> samples with no second hop.
//! CLOCK reference bits live in a side table.

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use memmap2::Mmap;

use super::chunk;
use super::crc::crc32c;
use super::format::{
    mask_len, rd_u32, rd_u64, Header, TileHeader, CODEC_RICE, DIR_ENTRY_LEN, FLAG_COLUMN_MASK,
    HEADER_LEN, MAGIC, PREDICTOR_LS6, TILE_HEADER_LEN, TRAILER_LEN,
};
use crate::counter::ShardedCounter;
use crate::error::{Result, SrtmError};
use crate::fastmath::{floor_i32, floor_pos, round_pos};
use crate::filename::coords_to_filename;
use crate::tile::VOID_VALUE;

/// Default chunk budget of a pack opened on its own with [`Pack::open`].
pub const DEFAULT_CHUNK_CACHE_BYTES: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// decoded chunk buffers
// ---------------------------------------------------------------------------

mod samples {
    use std::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};
    use std::ptr::NonNull;
    use std::sync::atomic::{fence, AtomicUsize, Ordering};

    /// Samples start this many bytes into the allocation (one cache line).
    const DATA_OFFSET: usize = 64;

    #[repr(C, align(64))]
    pub(super) struct Header {
        rc: AtomicUsize,
        len: usize,
    }

    /// One allocation: a 64-byte header, then `len` samples. The pointer in
    /// an `ArcSwap` slot leads straight to the samples; no second hop.
    pub(super) struct Samples(NonNull<Header>);

    // SAFETY: the buffer is immutable once published; the count is atomic.
    unsafe impl Send for Samples {}
    unsafe impl Sync for Samples {}

    impl Samples {
        /// Bytes taken by a buffer's header, on top of its samples.
        pub(super) const HEADER_BYTES: usize = DATA_OFFSET;

        fn layout(len: usize) -> Layout {
            Layout::from_size_align(DATA_OFFSET + len * 2, 64).expect("chunk layout")
        }

        /// Allocate a zeroed buffer of `len` samples.
        pub(super) fn new(len: usize) -> Self {
            let layout = Self::layout(len);
            // SAFETY: layout has non-zero size. Zeroed, so every sample is
            // initialised even where a decoder skips the padding columns.
            let p = unsafe { alloc_zeroed(layout) } as *mut Header;
            let Some(p) = NonNull::new(p) else {
                handle_alloc_error(layout)
            };
            // SAFETY: freshly allocated, properly aligned.
            unsafe {
                p.as_ptr().write(Header {
                    rc: AtomicUsize::new(1),
                    len,
                });
            }
            Samples(p)
        }

        #[inline(always)]
        pub(super) fn data(&self) -> *mut i16 {
            // SAFETY: the allocation is DATA_OFFSET + len*2 bytes.
            unsafe { (self.0.as_ptr() as *mut u8).add(DATA_OFFSET) as *mut i16 }
        }

        pub(super) fn len(&self) -> usize {
            // SAFETY: header is valid while self lives.
            unsafe { (*self.0.as_ptr()).len }
        }

        pub(super) fn as_mut_slice(&mut self) -> &mut [i16] {
            // SAFETY: called before the buffer is shared.
            unsafe { std::slice::from_raw_parts_mut(self.data(), self.len()) }
        }

        pub(super) fn bytes(&self) -> usize {
            DATA_OFFSET + self.len() * 2
        }

        /// # Safety
        /// `off < len`.
        #[inline(always)]
        pub(super) unsafe fn get(&self, off: usize) -> i16 {
            debug_assert!(off < self.len());
            *self.data().add(off)
        }
    }

    impl Clone for Samples {
        fn clone(&self) -> Self {
            // SAFETY: header is valid while self lives.
            unsafe { (*self.0.as_ptr()).rc.fetch_add(1, Ordering::Relaxed) };
            Samples(self.0)
        }
    }

    impl Drop for Samples {
        fn drop(&mut self) {
            // SAFETY: header is valid until the count reaches zero.
            unsafe {
                if (*self.0.as_ptr()).rc.fetch_sub(1, Ordering::Release) == 1 {
                    fence(Ordering::Acquire);
                    let len = (*self.0.as_ptr()).len;
                    dealloc(self.0.as_ptr() as *mut u8, Self::layout(len));
                }
            }
        }
    }

    // SAFETY: into_ptr/from_ptr round-trip the same pointer and keep the count.
    unsafe impl arc_swap::RefCnt for Samples {
        type Base = Header;
        fn into_ptr(me: Self) -> *mut Header {
            let p = me.0.as_ptr();
            std::mem::forget(me);
            p
        }
        fn as_ptr(me: &Self) -> *mut Header {
            me.0.as_ptr()
        }
        unsafe fn from_ptr(ptr: *const Header) -> Self {
            Samples(NonNull::new_unchecked(ptr as *mut Header))
        }
    }
}

use samples::Samples;
type FlatSlot = arc_swap::ArcSwapAny<Option<Samples>>;

// ---------------------------------------------------------------------------
// tile state
// ---------------------------------------------------------------------------

/// A validated tile of the pack, with its decoded-chunk slots.
///
/// Fields a warm query needs come first so they share cache lines.
pub(crate) struct TileInfo {
    /// Full column -> stored column.
    colmap: Box<[u16]>,
    /// `(samples - 1) as f64`.
    m: f64,
    /// `samples - 1`.
    nm1: usize,
    ncx: usize,
    log2: u32,

    slots: Box<[FlatSlot]>,

    /// CLOCK reference bits, one byte per chunk.
    refbits: Box<[AtomicU8]>,

    /// The pack this tile belongs to. Valid for the tile's whole life: the
    /// tile is owned by that `PackInner`, which lives in a `Box`.
    pack: *const PackInner,
    dir_idx: u32,
    nchunks: usize,

    th: TileHeader,
    index_off: usize,
    payload_off: usize,
}

// SAFETY: the raw pointer refers to the PackInner that owns this tile; all
// shared mutation is atomic or guarded by PackInner's locks.
unsafe impl Send for TileInfo {}
unsafe impl Sync for TileInfo {}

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
type TileSlot = std::result::Result<Box<TileInfo>, String>;

/// A byte budget for decoded chunks, shared by every pack opened with it.
///
/// Chunks of all its packs are evicted in one CLOCK order, so memory goes to
/// whichever pack is being queried. [`crate::SrtmService`] uses one for all
/// its packs.
pub struct ChunkCache {
    budget: AtomicUsize,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    queue: VecDeque<Entry>,
    used: usize,
}

/// A decoded chunk in the CLOCK queue.
struct Entry {
    pack: *const PackInner,
    tile: u32,
    chunk: u32,
}

// SAFETY: entries are only dereferenced with the cache lock held, and a pack
// removes its own entries, under the same lock, before it is freed.
unsafe impl Send for Entry {}

impl ChunkCache {
    /// A cache holding at most `budget_bytes` of decoded chunks.
    pub fn new(budget_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            budget: AtomicUsize::new(budget_bytes),
            state: Mutex::new(CacheState::default()),
        })
    }

    /// The budget, in bytes.
    pub fn budget_bytes(&self) -> usize {
        self.budget.load(Ordering::Relaxed)
    }

    /// Change the budget. Shrinking it evicts chunks straight away.
    pub fn set_budget_bytes(&self, budget_bytes: usize) {
        self.budget.store(budget_bytes, Ordering::Relaxed);
        let mut st = self.lock();
        self.evict_locked(&mut st);
    }

    /// Bytes held by decoded chunks of all packs using this cache.
    pub fn cached_bytes(&self) -> usize {
        self.lock().used
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn evict_locked(&self, st: &mut CacheState) {
        let budget = self.budget_bytes();
        while st.used > budget {
            let Some(e) = st.queue.pop_front() else {
                break;
            };
            // SAFETY: see `Entry`.
            let pack = unsafe { &*e.pack };
            let Some(Ok(info)) = pack.tiles[e.tile as usize].get() else {
                continue;
            };
            let slot = &info.slots[e.chunk as usize];
            let Some(s) = slot.load_full() else {
                continue;
            };
            if info.refbits[e.chunk as usize].swap(0, Ordering::Relaxed) != 0 && st.queue.len() > 1
            {
                st.queue.push_back(e);
                continue;
            }
            slot.store(None);
            st.used -= s.bytes();
            pack.cached.fetch_sub(s.bytes() as u64, Ordering::Relaxed);
            pack.evictions.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl std::fmt::Debug for ChunkCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkCache")
            .field("budget_bytes", &self.budget_bytes())
            .field("cached_bytes", &self.cached_bytes())
            .finish()
    }
}

/// The pack itself. Boxed inside [`Pack`] so tiles can point back to it.
pub(crate) struct PackInner {
    path: PathBuf,
    map: Mmap,
    header: Header,
    tiles: Box<[OnceLock<TileSlot>]>,
    cache: Arc<ChunkCache>,
    /// Bytes of this pack's chunks in the cache.
    cached: AtomicU64,
    hits: ShardedCounter,
    misses: AtomicU64,
    evictions: AtomicU64,
}

/// A read-only `.htgpack` file: compressed SRTM tiles for a region.
///
/// Opening a pack maps it and checks its header. Each tile is validated the
/// first time it is used. Queries decode the 64×64 chunk they need and keep
/// decoded chunks in memory up to a byte budget; warm reads take no lock.
pub struct Pack {
    inner: Box<PackInner>,
}

fn invalid(path: &Path, msg: impl std::fmt::Display) -> SrtmError {
    SrtmError::InvalidPack(format!("{}: {msg}", path.display()))
}

impl Pack {
    /// Open a pack with the default chunk cache budget (64 MB).
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::open_with_cache(path, DEFAULT_CHUNK_CACHE_BYTES)
    }

    /// Open a pack with its own cache of at most `chunk_cache_bytes`.
    pub fn open_with_cache<P: AsRef<Path>>(path: P, chunk_cache_bytes: usize) -> Result<Self> {
        Self::open_with_shared_cache(path, ChunkCache::new(chunk_cache_bytes))
    }

    /// Open a pack whose decoded chunks count against a shared budget.
    pub fn open_with_shared_cache<P: AsRef<Path>>(path: P, cache: Arc<ChunkCache>) -> Result<Self> {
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
            inner: Box::new(PackInner {
                path,
                map,
                header,
                tiles: (0..cells).map(|_| OnceLock::new()).collect(),
                cache,
                cached: AtomicU64::new(0),
                hits: ShardedCounter::new(),
                misses: AtomicU64::new(0),
                evictions: AtomicU64::new(0),
            }),
        })
    }
    /// Path the pack was opened from.
    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    /// Samples per tile edge (3601 for SRTM1, 1201 for SRTM3).
    pub fn samples(&self) -> usize {
        self.inner.samples()
    }

    /// Chunk edge in samples.
    pub fn chunk_size(&self) -> usize {
        self.inner.chunk_size()
    }

    /// Size of the pack file in bytes.
    pub fn file_len(&self) -> u64 {
        self.inner.file_len()
    }

    /// The pack's JSON metadata, if any.
    pub fn metadata(&self) -> Option<&str> {
        self.inner.metadata()
    }

    /// South-west corners of every tile in the pack, sorted.
    pub fn tiles(&self) -> Vec<(i32, i32)> {
        self.inner.tiles()
    }

    /// True if the pack holds the tile with south-west corner `(lat, lon)`.
    #[inline]
    pub fn contains_tile(&self, lat: i32, lon: i32) -> bool {
        self.inner.contains_tile(lat, lon)
    }

    /// True if the pack holds the tile containing this coordinate.
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        self.inner.contains(lat, lon)
    }

    /// Nearest-sample elevation, identical to [`crate::SrtmTile::get_elevation`]
    /// on the original tile. `None` for void samples; an error if the pack
    /// does not hold the tile.
    pub fn get_elevation(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        self.inner.get_elevation(lat, lon)
    }

    /// Floor-rounded elevation, as [`crate::SrtmTile::get_elevation_floor`].
    pub fn get_elevation_floor(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        self.inner.get_elevation_floor(lat, lon)
    }

    /// Bilinear elevation, as [`crate::SrtmTile::get_elevation_interpolated`].
    pub fn get_elevation_interpolated(&self, lat: f64, lon: f64) -> Result<Option<f64>> {
        self.inner.get_elevation_interpolated(lat, lon)
    }

    /// Size and layout of a tile.
    pub fn tile_info(&self, lat: i32, lon: i32) -> Result<PackTileInfo> {
        self.inner.tile_info(lat, lon)
    }

    /// Decode a whole tile, bypassing the chunk cache.
    ///
    /// Returns `samples * samples` elevations in `.hgt` order (north to south,
    /// west to east), bit-identical to the tile the pack was built from.
    pub fn decode_tile(&self, lat: i32, lon: i32) -> Result<Vec<i16>> {
        self.inner.decode_tile(lat, lon)
    }

    /// Check a tile's payload checksum and that every chunk decodes.
    pub fn verify_tile(&self, lat: i32, lon: i32) -> Result<()> {
        self.inner.verify_tile(lat, lon)
    }

    /// Decode every chunk of a tile into the cache (up to the budget).
    pub fn preload_tile(&self, lat: i32, lon: i32) -> Result<()> {
        self.inner.preload_tile(lat, lon)
    }

    /// Drop every decoded chunk of this pack.
    pub fn clear_cache(&self) {
        self.inner.clear_cache()
    }

    /// The chunk cache this pack uses, possibly shared with other packs.
    pub fn chunk_cache(&self) -> &Arc<ChunkCache> {
        &self.inner.cache
    }

    /// Memory needed to hold every chunk of the pack decoded, in bytes.
    pub fn decoded_bytes(&self) -> u64 {
        self.inner.decoded_bytes()
    }

    /// Cache counters.
    pub fn stats(&self) -> PackStats {
        self.inner.stats()
    }

    /// The validated tile with south-west corner `(lat, lon)`.
    pub(crate) fn tile(&self, lat: i32, lon: i32) -> Result<&TileInfo> {
        self.inner.tile(lat, lon)
    }
}

impl PackInner {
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

    pub(crate) fn tile(&self, lat: i32, lon: i32) -> Result<&TileInfo> {
        let not_available = || SrtmError::TileNotAvailable {
            filename: coords_to_filename(lat, lon),
        };
        let idx = self.header.dir_index(lat, lon).ok_or_else(not_available)?;
        let info = self.tiles[idx].get_or_init(|| self.load_tile(idx));
        match info {
            Ok(info) => Ok(info),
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

        Ok(Box::new(TileInfo {
            colmap,
            m: (n - 1) as f64,
            nm1: n - 1,
            ncx: usize::from(th.ncx),
            log2: u32::from(self.header.chunk_log2),
            slots: (0..nchunks).map(|_| FlatSlot::new(None)).collect(),
            refbits: (0..nchunks).map(|_| AtomicU8::new(0)).collect(),
            pack: self as *const PackInner,
            dir_idx: idx as u32,
            nchunks,
            th,
            index_off,
            payload_off,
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

    fn chunk_payload(&self, t: &TileInfo, ci: usize) -> &[u8] {
        let a = rd_u32(&self.map, t.index_off + ci * 4) as usize;
        let b = rd_u32(&self.map, t.index_off + ci * 4 + 4) as usize;
        &self.map[t.payload_off + a..t.payload_off + b]
    }

    /// Decode chunk `ci` densely (`cw * ch` samples, row stride `cw`).
    fn decode_chunk_into(
        &self,
        t: &TileInfo,
        ci: usize,
        dst: &mut [i16],
        scratch: &mut Vec<i16>,
    ) -> Result<(usize, usize)> {
        let (_, _, cw, ch) = self.chunk_rect(t, ci);
        let payload = self.chunk_payload(t, ci);
        if !chunk::decode_strided(
            t.th.coeffs,
            cw,
            ch,
            cw,
            payload,
            &mut dst[..cw * ch],
            scratch,
        ) {
            return Err(invalid(&self.path, format!("corrupt chunk {ci}")));
        }
        Ok((cw, ch))
    }

    /// Decode chunk `ci` with a fixed row stride of one chunk edge:
    /// `dst` holds `C * ch` samples, sample (y, x) at `y * C + x`.
    fn decode_chunk_strided(&self, t: &TileInfo, ci: usize, dst: &mut [i16]) -> Result<()> {
        let c = self.chunk_size();
        let (_, _, cw, ch) = self.chunk_rect(t, ci);
        let payload = self.chunk_payload(t, ci);
        let ok = SCRATCH.with(|s| {
            let s = &mut *s.borrow_mut();
            chunk::decode_strided(t.th.coeffs, cw, ch, c, payload, dst, &mut s.0)
        });
        if ok {
            Ok(())
        } else {
            Err(invalid(&self.path, format!("corrupt chunk {ci}")))
        }
    }

    #[inline(always)]
    fn count_hit(&self) {
        {
            self.hits.increment();
        }
    }

    /// Cache counters.
    pub fn stats(&self) -> PackStats {
        PackStats {
            chunk_hits: self.hits.sum(),
            chunk_misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            cached_bytes: self.cached.load(Ordering::Relaxed),
            budget_bytes: self.cache.budget_bytes() as u64,
        }
    }

    fn locate(&self, lat: f64, lon: f64) -> Result<(&TileInfo, f64, f64)> {
        if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
            return Err(SrtmError::OutOfBounds { lat, lon });
        }
        let (la, lo) = (floor_i32(lat), floor_i32(lon));
        let t = self.tile(la, lo)?;
        Ok((t, lat - f64::from(la), lon - f64::from(lo)))
    }

    /// Nearest-sample elevation, identical to [`crate::SrtmTile::get_elevation`]
    /// on the original tile. `None` for void samples; an error if the pack
    /// does not hold the tile.
    pub fn get_elevation(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        let (t, lat_frac, lon_frac) = self.locate(lat, lon)?;
        t.nearest(lat_frac, lon_frac, false)
    }

    /// Floor-rounded elevation, as [`crate::SrtmTile::get_elevation_floor`].
    pub fn get_elevation_floor(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        let (t, lat_frac, lon_frac) = self.locate(lat, lon)?;
        t.nearest(lat_frac, lon_frac, true)
    }

    /// Bilinear elevation, as [`crate::SrtmTile::get_elevation_interpolated`].
    pub fn get_elevation_interpolated(&self, lat: f64, lon: f64) -> Result<Option<f64>> {
        let (t, lat_frac, lon_frac) = self.locate(lat, lon)?;
        t.interpolated(lat_frac, lon_frac)
    }

    /// Size and layout of a tile.
    pub fn tile_info(&self, lat: i32, lon: i32) -> Result<PackTileInfo> {
        let t = self.tile(lat, lon)?;
        let (_, head_len, _) = self.dir_entry(t.dir_idx as usize);
        Ok(PackTileInfo {
            lat,
            lon,
            samples: usize::from(t.th.samples),
            unique_cols: usize::from(t.th.unique_cols),
            chunks: t.nchunks,
            stored_bytes: u64::from(head_len) + u64::from(t.th.payload_len),
        })
    }

    /// Decode a whole tile, bypassing the chunk cache.
    ///
    /// Returns `samples * samples` elevations in `.hgt` order (north to south,
    /// west to east), bit-identical to the tile the pack was built from.
    pub fn decode_tile(&self, lat: i32, lon: i32) -> Result<Vec<i16>> {
        let t = self.tile(lat, lon)?;
        let n = usize::from(t.th.samples);
        let w = usize::from(t.th.unique_cols);
        let mut grid = vec![0i16; w * n];
        let c = self.chunk_size();
        let mut buf = vec![0i16; c * c];
        let mut scratch = Vec::new();
        for ci in 0..t.nchunks {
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
        let t = self.tile(lat, lon)?;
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
        let t = self.tile(lat, lon)?;
        for ci in 0..t.nchunks {
            if !t.present(ci) {
                self.fill(t, ci)?;
            }
        }
        Ok(())
    }
}

thread_local! {
    /// Per-thread decode scratch for residuals.
    static SCRATCH: std::cell::RefCell<(Vec<i16>,)> =
        const { std::cell::RefCell::new((Vec::new(),)) };
}

// ---------------------------------------------------------------------------
// decoded-chunk cache
// ---------------------------------------------------------------------------

impl PackInner {
    fn fill(&self, t: &TileInfo, ci: usize) -> Result<Samples> {
        self.misses.fetch_add(1, Ordering::Relaxed);
        let c = self.chunk_size();
        let (_, _, _, ch) = self.chunk_rect(t, ci);
        let mut s = Samples::new(c * ch);
        self.decode_chunk_strided(t, ci, s.as_mut_slice())?;

        let mut st = self.cache.lock();
        if let Some(existing) = t.slots[ci].load_full() {
            return Ok(existing);
        }
        t.refbits[ci].store(1, Ordering::Relaxed);
        t.slots[ci].store(Some(s.clone()));
        st.used += s.bytes();
        self.cached.fetch_add(s.bytes() as u64, Ordering::Relaxed);
        st.queue.push_back(Entry {
            pack: self,
            tile: t.dir_idx,
            chunk: ci as u32,
        });
        self.cache.evict_locked(&mut st);
        Ok(s)
    }

    /// Drop every decoded chunk of this pack.
    pub fn clear_cache(&self) {
        let mut st = self.cache.lock();
        let me: *const PackInner = self;
        let mut freed = 0;
        st.queue.retain(|e| {
            if e.pack != me {
                return true;
            }
            if let Some(Ok(info)) = self.tiles[e.tile as usize].get() {
                if let Some(s) = info.slots[e.chunk as usize].swap(None) {
                    freed += s.bytes();
                }
            }
            false
        });
        st.used -= freed;
        self.cached.fetch_sub(freed as u64, Ordering::Relaxed);
    }

    /// Memory needed to hold every chunk of the pack decoded, in bytes.
    ///
    /// Read from the tile headers without validating them; a tile whose
    /// header cannot be read counts as having no duplicate columns.
    pub fn decoded_bytes(&self) -> u64 {
        let n = self.samples();
        let c = self.chunk_size();
        let data_end = self.map.len() - TRAILER_LEN;
        (0..self.tiles.len())
            .filter_map(|i| {
                let off = usize::try_from(self.dir_entry(i).0)
                    .ok()
                    .filter(|&o| o != 0)?;
                let w = off
                    .checked_add(TILE_HEADER_LEN)
                    .filter(|&end| end <= data_end)
                    .map(|_| usize::from(TileHeader::parse(&self.map[off..]).unique_cols))
                    .filter(|&w| w > 0 && w <= n)
                    .unwrap_or(n);
                let (ncx, ncy) = (w.div_ceil(c), n.div_ceil(c));
                Some((ncx * c * n * 2 + ncx * ncy * Samples::HEADER_BYTES) as u64)
            })
            .sum()
    }
}

impl Drop for PackInner {
    fn drop(&mut self) {
        // Remove this pack's entries from a cache other packs may share.
        self.clear_cache();
    }
}

impl TileInfo {
    #[inline]
    fn present(&self, ci: usize) -> bool {
        self.slots[ci].load().is_some()
    }

    #[inline(always)]
    fn read<const K: usize>(&self, ci: usize, at: [(usize, usize); K]) -> Result<[i16; K]> {
        let log2 = self.log2;
        {
            let guard = self.slots[ci].load();
            if let Some(s) = guard.as_ref() {
                let r = &self.refbits[ci];
                if r.load(Ordering::Relaxed) == 0 {
                    r.store(1, Ordering::Relaxed);
                }
                self.pack().count_hit();
                // SAFETY: ry < chunk rows and rx < C, so the offset is in the buffer.
                return Ok(at.map(|(ry, rx)| unsafe { s.get((ry << log2) | rx) }));
            }
        }
        let s = self.pack().fill(self, ci)?;
        // SAFETY: as above.
        Ok(at.map(|(ry, rx)| unsafe { s.get((ry << log2) | rx) }))
    }
}

// ---------------------------------------------------------------------------
// query paths
// ---------------------------------------------------------------------------

impl TileInfo {
    #[inline(always)]
    fn pack(&self) -> &PackInner {
        // SAFETY: see the field's documentation.
        unsafe { &*self.pack }
    }

    /// Read one sample (full-grid row and column), decoding its chunk if needed.
    #[inline(always)]
    fn sample(&self, row: usize, col: usize) -> Result<i16> {
        let row = row.min(self.nm1);
        let scol = usize::from(self.colmap[col.min(self.nm1)]);
        let log2 = self.log2;
        let (cx, cy) = (scol >> log2, row >> log2);
        let ci = cy * self.ncx + cx;
        let (ry, rx) = (row - (cy << log2), scol - (cx << log2));
        Ok(self.read(ci, [(ry, rx)])?[0])
    }

    /// Nearest (or floor-rounded) sample for a position inside the tile.
    #[inline(always)]
    pub(crate) fn nearest(&self, lat_frac: f64, lon_frac: f64, floor: bool) -> Result<Option<i16>> {
        let (row, col) = if floor {
            (
                floor_pos((1.0 - lat_frac) * self.m),
                floor_pos(lon_frac * self.m),
            )
        } else {
            (
                round_pos((1.0 - lat_frac) * self.m),
                round_pos(lon_frac * self.m),
            )
        };
        let v = self.sample(row, col)?;
        Ok((v != VOID_VALUE).then_some(v))
    }

    /// Bilinear elevation for a position inside the tile.
    #[inline(always)]
    pub(crate) fn interpolated(&self, lat_frac: f64, lon_frac: f64) -> Result<Option<f64>> {
        let row_pos = (1.0 - lat_frac) * self.m;
        let col_pos = lon_frac * self.m;
        let row0 = floor_pos(row_pos);
        let col0 = floor_pos(col_pos);
        let row1 = (row0 + 1).min(self.nm1);
        let col1 = (col0 + 1).min(self.nm1);
        let row_weight = row_pos - row0 as f64;
        let col_weight = col_pos - col0 as f64;

        let [v00, v10, v01, v11] = {
            // All four samples usually sit in one chunk: look it up once.
            let log2 = self.log2;
            let row0 = row0.min(self.nm1);
            let (s0, s1) = (
                usize::from(self.colmap[col0.min(self.nm1)]),
                usize::from(self.colmap[col1]),
            );
            let (cy, cx) = (row0 >> log2, s0 >> log2);
            if row1 >> log2 == cy && s1 >> log2 == cx {
                let ci = cy * self.ncx + cx;
                let (y0, y1) = (row0 - (cy << log2), row1 - (cy << log2));
                let (x0, x1) = (s0 - (cx << log2), s1 - (cx << log2));
                self.read(ci, [(y0, x0), (y0, x1), (y1, x0), (y1, x1)])?
            } else {
                [
                    self.sample(row0, col0)?,
                    self.sample(row0, col1)?,
                    self.sample(row1, col0)?,
                    self.sample(row1, col1)?,
                ]
            }
        };

        if [v00, v10, v01, v11].contains(&VOID_VALUE) {
            return Ok(None);
        }
        let v0 = f64::from(v00) + (f64::from(v10) - f64::from(v00)) * col_weight;
        let v1 = f64::from(v01) + (f64::from(v11) - f64::from(v01)) * col_weight;
        Ok(Some(v0 + (v1 - v0) * row_weight))
    }
}

// ---------------------------------------------------------------------------
// parallel decoding for batch queries and preload
// ---------------------------------------------------------------------------

/// A chunk to decode: its tile and index.
#[derive(Clone, Copy)]
pub(crate) struct ChunkRef<'a> {
    pub(crate) tile: &'a TileInfo,
    pub(crate) chunk: u32,
}

impl TileInfo {
    /// Bytes a decoded chunk of this tile takes in the cache.
    pub(crate) fn chunk_bytes(&self, ci: usize) -> usize {
        let c = 1usize << self.log2;
        let rows = c.min(usize::from(self.th.samples) - (ci / self.ncx) * c);
        c * rows * 2 + Samples::HEADER_BYTES
    }

    /// Number of chunks of the tile.
    pub(crate) fn chunk_count(&self) -> usize {
        self.nchunks
    }

    /// True if chunk `ci` is decoded.
    pub(crate) fn is_present(&self, ci: usize) -> bool {
        self.present(ci)
    }

    /// The chunk holding full-grid sample (`row`, `col`).
    #[inline]
    fn chunk_of(&self, row: usize, col: usize) -> usize {
        let scol = usize::from(self.colmap[col.min(self.nm1)]);
        (row.min(self.nm1) >> self.log2) * self.ncx + (scol >> self.log2)
    }

    /// Push the chunks a nearest, floor or bilinear query at this position
    /// can read and that are not decoded yet (possibly with duplicates).
    pub(crate) fn missing_chunks_at<'a>(
        &'a self,
        lat_frac: f64,
        lon_frac: f64,
        out: &mut Vec<ChunkRef<'a>>,
    ) {
        let row0 = floor_pos((1.0 - lat_frac) * self.m).min(self.nm1);
        let col0 = floor_pos(lon_frac * self.m).min(self.nm1);
        let (row1, col1) = ((row0 + 1).min(self.nm1), (col0 + 1).min(self.nm1));
        let mut last = usize::MAX;
        for (r, c) in [(row0, col0), (row0, col1), (row1, col0), (row1, col1)] {
            let ci = self.chunk_of(r, c);
            if ci != last && !self.present(ci) {
                out.push(ChunkRef {
                    tile: self,
                    chunk: ci as u32,
                });
            }
            last = ci;
        }
    }

    /// Chunks covering the part of the tile inside the given fractions of
    /// the tile (`0..=1`, south to north and west to east).
    pub(crate) fn chunks_in(&self, lat: (f64, f64), lon: (f64, f64)) -> Vec<u32> {
        let m = self.m;
        let row_lo = floor_pos(((1.0 - lat.1) * m).clamp(0.0, m));
        let row_hi = ((1.0 - lat.0) * m).clamp(0.0, m).ceil() as usize;
        let col_lo = floor_pos((lon.0 * m).clamp(0.0, m));
        let col_hi = ((lon.1 * m).clamp(0.0, m).ceil() as usize).min(self.nm1);
        let (s_lo, s_hi) = (
            usize::from(self.colmap[col_lo]) >> self.log2,
            usize::from(self.colmap[col_hi]) >> self.log2,
        );
        let (y_lo, y_hi) = (row_lo >> self.log2, row_hi.min(self.nm1) >> self.log2);
        let mut out = Vec::with_capacity((y_hi - y_lo + 1) * (s_hi - s_lo + 1));
        for cy in y_lo..=y_hi {
            for cx in s_lo..=s_hi {
                out.push((cy * self.ncx + cx) as u32);
            }
        }
        out
    }
}

/// Decode every chunk in `chunks` that is not decoded yet, on up to
/// `available_parallelism` threads. Returns the indices into `chunks` of
/// those that failed to decode.
pub(crate) fn decode_parallel(chunks: &[ChunkRef<'_>]) -> Vec<usize> {
    let run = |i: usize| -> bool {
        let ChunkRef { tile, chunk } = chunks[i];
        let ci = chunk as usize;
        tile.present(ci) || tile.pack().fill(tile, ci).is_ok()
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(chunks.len() / 4);
    if threads <= 1 {
        return (0..chunks.len()).filter(|&i| !run(i)).collect();
    }
    let next = AtomicUsize::new(0);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= chunks.len() {
                    break;
                }
                if !run(i) {
                    failed.lock().unwrap_or_else(|e| e.into_inner()).push(i);
                }
            });
        }
    });
    failed.into_inner().unwrap_or_else(|e| e.into_inner())
}
