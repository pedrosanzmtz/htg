//! SRTM elevation service with LRU caching.
//!
//! This module provides [`SrtmService`], a high-level interface for querying
//! elevation data with automatic tile loading and caching.
//!
//! # Auto-Download Feature
//!
//! When compiled with the `download` feature, `SrtmService` can automatically
//! download missing tiles from a configured data source.
//!
//! ```ignore
//! use htg::{SrtmServiceBuilder, download::DownloadConfig};
//!
//! let service = SrtmServiceBuilder::new("/data/srtm")
//!     .cache_size(100)
//!     .auto_download(DownloadConfig::with_url_template(
//!         "https://example.com/srtm/{filename}.hgt.gz", // compression auto-detected
//!     ))
//!     .build()?;
//!
//! // Will download N35E138.hgt if not present locally
//! let elevation = service.get_elevation(35.5, 138.5)?;
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use arc_swap::ArcSwapOption;
use moka::notification::RemovalCause;
use moka::sync::Cache;

use crate::counter::ShardedCounter;
use crate::error::{Result, SrtmError};
use crate::fastmath::floor_i32;
use crate::filename::{coords_to_filename, filename_to_lat_lon};
use crate::pack::{decode_parallel, ChunkCache, ChunkRef, Pack, PACK_EXTENSION};
use crate::tile::{SrtmTile, VOID_VALUE};

#[cfg(feature = "download")]
use crate::download::{DownloadConfig, Downloader};

/// Statistics about cache usage.
#[derive(Debug, Clone, Default)]
pub struct CacheStats {
    /// Number of tiles currently in the cache.
    pub entry_count: u64,
    /// Number of cache hits (requests served from cache).
    pub hit_count: u64,
    /// Number of cache misses (tiles loaded from disk).
    pub miss_count: u64,
    /// Pack queries served by an already decoded chunk.
    pub pack_chunk_hits: u64,
    /// Pack chunks decoded because a query needed them.
    pub pack_chunk_misses: u64,
    /// Pack chunks dropped to stay within the chunk budget.
    pub pack_chunk_evictions: u64,
    /// Bytes held by decoded pack chunks.
    pub pack_cached_bytes: u64,
    /// The decoded-chunk budget, in bytes (0 with no packs loaded).
    pub pack_budget_bytes: u64,
}

impl CacheStats {
    /// Calculate the cache hit rate (0.0 to 1.0).
    ///
    /// Returns 0.0 if no requests have been made.
    pub fn hit_rate(&self) -> f64 {
        let total = self.hit_count + self.miss_count;
        if total == 0 {
            0.0
        } else {
            self.hit_count as f64 / total as f64
        }
    }
}

/// A geographic bounding box for filtering tiles during preload.
///
/// Coordinates are in decimal degrees (WGS84).
#[derive(Debug, Clone, Copy)]
pub struct BoundingBox {
    /// Minimum latitude (southern boundary).
    pub min_lat: f64,
    /// Minimum longitude (western boundary).
    pub min_lon: f64,
    /// Maximum latitude (northern boundary).
    pub max_lat: f64,
    /// Maximum longitude (eastern boundary).
    pub max_lon: f64,
}

impl BoundingBox {
    /// Create a new bounding box.
    ///
    /// # Arguments
    ///
    /// * `min_lat` - Southern boundary latitude
    /// * `min_lon` - Western boundary longitude
    /// * `max_lat` - Northern boundary latitude
    /// * `max_lon` - Eastern boundary longitude
    pub fn new(min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64) -> Self {
        Self {
            min_lat,
            min_lon,
            max_lat,
            max_lon,
        }
    }

    /// Check if this bounding box overlaps with a 1°×1° tile.
    ///
    /// A tile at `(tile_lat, tile_lon)` covers the area
    /// `[tile_lat, tile_lat+1) × [tile_lon, tile_lon+1)`.
    pub fn overlaps_tile(&self, tile_lat: i32, tile_lon: i32) -> bool {
        let tile_max_lat = tile_lat + 1;
        let tile_max_lon = tile_lon + 1;

        self.min_lat < tile_max_lat as f64
            && self.max_lat > tile_lat as f64
            && self.min_lon < tile_max_lon as f64
            && self.max_lon > tile_lon as f64
    }
}

/// Statistics from a preload operation.
#[derive(Debug, Clone, Default)]
pub struct PreloadStats {
    /// Number of tiles successfully loaded into cache.
    pub tiles_loaded: u64,
    /// Number of tiles that were already in cache.
    pub tiles_already_cached: u64,
    /// Number of tiles that failed to load.
    pub tiles_failed: u64,
    /// Number of tiles that matched the bounding box filter.
    pub tiles_matched: u64,
    /// Total elapsed time in milliseconds.
    pub elapsed_ms: u64,
    /// Pack chunks decoded into the chunk cache.
    pub pack_chunks_loaded: u64,
    /// True if pack tiles were left out (or only partly loaded) because the
    /// chunk budget was full. Raise the budget to preload more.
    pub pack_budget_reached: bool,
}

/// Number of 1° tile rows covered by the fast path: latitudes -60 to 60 inclusive.
const FAST_ROWS: usize = 121;
/// Number of 1° tile columns: longitudes -180 to 180 inclusive.
const FAST_COLS: usize = 361;
/// One in this many fast-path hits on a thread also touches the moka cache
/// (must be a power of two),
/// so its eviction policy keeps seeing which tiles are in use.
const TOUCH_EVERY: u64 = 64;

/// Dense table of the tiles currently held by the moka cache.
///
/// A warm query reads its tile with one atomic load and no reference-count
/// change, so readers on different threads do not contend. The moka cache
/// stays the single source of truth: its eviction listener clears the
/// matching slot, and a slot is only filled from a tile the cache holds.
struct FastTiles {
    slots: Box<[ArcSwapOption<SrtmTile>]>,
}

impl FastTiles {
    fn new() -> Self {
        Self {
            slots: (0..FAST_ROWS * FAST_COLS)
                .map(|_| ArcSwapOption::empty())
                .collect(),
        }
    }

    #[inline]
    fn slot(&self, key: (i32, i32)) -> Option<&ArcSwapOption<SrtmTile>> {
        let row = usize::try_from(key.0.checked_add(60)?).ok()?;
        let col = usize::try_from(key.1.checked_add(180)?).ok()?;
        if row < FAST_ROWS && col < FAST_COLS {
            Some(&self.slots[row * FAST_COLS + col])
        } else {
            None
        }
    }

    fn clear(&self, key: (i32, i32)) {
        if let Some(slot) = self.slot(key) {
            slot.store(None);
        }
    }

    fn clear_all(&self) {
        for slot in self.slots.iter() {
            slot.store(None);
        }
    }
}

/// One table for the tiles of every pack.
///
/// A slot is null until the tile is first asked for, then either a pointer
/// to the validated tile inside its pack or `NO_PACK` if no pack holds it.
/// Packs never change after the service is built, so slots are write-once
/// and a warm query reads one with a plain load: no pack scan, no directory
/// read from the mapping, no `OnceLock` check.
struct PackTable {
    slots: Box<[std::sync::atomic::AtomicPtr<crate::pack::TileInfo>]>,
}

const NO_PACK: *mut crate::pack::TileInfo = std::ptr::dangling_mut();

impl PackTable {
    fn new() -> Self {
        Self {
            slots: (0..FAST_ROWS * FAST_COLS)
                .map(|_| std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()))
                .collect(),
        }
    }
}

fn pack_table_for(packs: &[Pack]) -> Option<PackTable> {
    (!packs.is_empty()).then(PackTable::new)
}

/// Build the tile cache, wired to clear fast-path slots when tiles leave it.
fn build_tile_cache(
    capacity: u64,
    fast_tiles: &Arc<FastTiles>,
) -> Cache<(i32, i32), Arc<SrtmTile>> {
    let fast = Arc::clone(fast_tiles);
    Cache::builder()
        .max_capacity(capacity)
        .eviction_listener(move |key: Arc<(i32, i32)>, _tile, cause| {
            // A replaced entry is followed by a store of its replacement.
            if cause != RemovalCause::Replaced {
                fast.clear(*key);
            }
        })
        .build()
}

/// Smallest automatic chunk budget, unless the packs need less.
const MIN_AUTO_CHUNK_BUDGET: u64 = 256 << 20;

/// Chunk budget when none is configured: enough for every chunk of the
/// loaded packs, capped at a quarter of the memory available to the process
/// (but not below 256 MB). 1 GB if available memory cannot be read.
fn auto_chunk_budget(decoded_bytes: u64) -> usize {
    let cap = available_memory()
        .map_or(1 << 30, |m| m / 4)
        .max(MIN_AUTO_CHUNK_BUDGET);
    usize::try_from(decoded_bytes.min(cap)).unwrap_or(usize::MAX)
}

/// Memory available to this process: `MemAvailable`, lowered to the cgroup
/// limit when one is set. `None` where this cannot be read (non-Linux).
fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let read = |p: &str| std::fs::read_to_string(p).ok();
        let num = |s: Option<String>| s.and_then(|s| s.trim().parse::<u64>().ok());
        let mem_available = read("/proc/meminfo").and_then(|m| {
            m.lines()
                .find_map(|l| l.strip_prefix("MemAvailable:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
                .map(|kb| kb * 1024)
        });
        // cgroup v2, then v1. "max" or a huge v1 value means no limit.
        let cgroup_left = num(read("/sys/fs/cgroup/memory.max"))
            .map(|limit| {
                limit.saturating_sub(num(read("/sys/fs/cgroup/memory.current")).unwrap_or(0))
            })
            .or_else(|| {
                num(read("/sys/fs/cgroup/memory/memory.limit_in_bytes"))
                    .filter(|&l| l < 1 << 60)
                    .map(|limit| {
                        limit.saturating_sub(
                            num(read("/sys/fs/cgroup/memory/memory.usage_in_bytes")).unwrap_or(0),
                        )
                    })
            });
        match (mem_available, cgroup_left) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Open the packs at `paths` plus every `*.htgpack` in `data_dir`, all
/// sharing one chunk cache. `budget` of `None` sizes it automatically.
///
/// Packs that fail to open are skipped and reported in the second value.
fn open_packs(
    data_dir: &Path,
    paths: &[PathBuf],
    budget: Option<usize>,
) -> (Vec<Pack>, Vec<String>, Arc<ChunkCache>) {
    let cache = ChunkCache::new(budget.unwrap_or(0));
    let mut candidates: Vec<PathBuf> = paths.to_vec();
    if let Ok(entries) = std::fs::read_dir(data_dir) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == PACK_EXTENSION))
            .collect();
        found.sort();
        candidates.extend(found);
    }
    let mut seen = HashSet::new();
    let mut packs = Vec::new();
    let mut errors = Vec::new();
    for path in candidates {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        if !seen.insert(canonical) {
            continue;
        }
        match Pack::open_with_shared_cache(&path, cache.clone()) {
            Ok(pack) => packs.push(pack),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    if budget.is_none() {
        cache.set_budget_bytes(auto_chunk_budget(
            packs.iter().map(Pack::decoded_bytes).sum(),
        ));
    }
    (packs, errors, cache)
}

/// High-level SRTM elevation service with automatic tile caching.
///
/// `SrtmService` manages loading and caching of SRTM tiles, providing a simple
/// interface to query elevation at any coordinate within the data directory.
///
/// # Example
///
/// ```ignore
/// use htg::SrtmService;
///
/// let service = SrtmService::new("/path/to/hgt/files", 100);
///
/// // Query elevation - tile is loaded automatically
/// let elevation = service.get_elevation(35.6762, 139.6503)?; // Tokyo
/// println!("Elevation: {}m", elevation);
///
/// // Second query in same tile uses cache
/// let elevation2 = service.get_elevation(35.6800, 139.6500)?;
///
/// // Check cache statistics
/// let stats = service.cache_stats();
/// println!("Cache hit rate: {:.1}%", stats.hit_rate() * 100.0);
/// ```
///
/// # Auto-Download (requires `download` feature)
///
/// ```ignore
/// use htg::{SrtmServiceBuilder, download::DownloadConfig};
///
/// let service = SrtmServiceBuilder::new("/data/srtm")
///     .cache_size(100)
///     .auto_download(DownloadConfig::with_url_template(
///         "https://example.com/srtm/{filename}.hgt.gz", // compression auto-detected
///     ))
///     .build()?;
/// ```
pub struct SrtmService {
    /// Directory containing .hgt files.
    data_dir: PathBuf,
    /// LRU cache of loaded tiles, keyed by (floor_lat, floor_lon).
    ///
    /// The cache owns capacity and eviction. Warm queries do not go through it:
    /// they read [`FastTiles`], which mirrors the cache's contents.
    tile_cache: Cache<(i32, i32), Arc<SrtmTile>>,
    /// Lock-free mirror of the cached tiles, one slot per 1°×1° tile.
    fast_tiles: Arc<FastTiles>,
    /// Number of cache hits, sharded to avoid contention between threads.
    hit_count: ShardedCounter,
    /// Number of cache misses.
    miss_count: AtomicU64,
    /// Compressed packs, searched before `.hgt` files.
    packs: Vec<Pack>,
    /// Packs that were found but could not be opened.
    pack_errors: Vec<String>,
    /// Decoded-chunk budget shared by all packs.
    chunk_cache: Arc<ChunkCache>,
    /// Dense tile table over all packs (`None` when no pack is loaded).
    pack_table: Option<PackTable>,
    /// Optional downloader for auto-downloading missing tiles.
    #[cfg(feature = "download")]
    downloader: Option<Downloader>,
}

impl SrtmService {
    /// Create a new SRTM service.
    ///
    /// # Arguments
    ///
    /// * `data_dir` - Directory containing `.hgt` files
    /// * `cache_size` - Maximum number of tiles to keep in memory
    ///
    /// # Example
    ///
    /// ```ignore
    /// use htg::SrtmService;
    ///
    /// // Cache up to 100 tiles (~280MB for SRTM3, ~2.5GB for SRTM1)
    /// let service = SrtmService::new("/data/srtm", 100);
    /// ```
    pub fn new<P: AsRef<Path>>(data_dir: P, cache_size: u64) -> Self {
        let fast_tiles = Arc::new(FastTiles::new());
        let (packs, pack_errors, chunk_cache) = open_packs(data_dir.as_ref(), &[], None);
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            tile_cache: build_tile_cache(cache_size, &fast_tiles),
            fast_tiles,
            hit_count: ShardedCounter::new(),
            miss_count: AtomicU64::new(0),
            pack_table: pack_table_for(&packs),
            packs,
            pack_errors,
            chunk_cache,
            #[cfg(feature = "download")]
            downloader: None,
        }
    }

    /// Create a builder for more configuration options.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use htg::SrtmService;
    ///
    /// let service = SrtmService::builder("/data/srtm")
    ///     .cache_size(100)
    ///     .build();
    /// ```
    pub fn builder<P: AsRef<Path>>(data_dir: P) -> SrtmServiceBuilder {
        SrtmServiceBuilder::new(data_dir)
    }

    /// Get elevation for the given coordinates using nearest-neighbor lookup.
    ///
    /// This method automatically determines which tile to load, loads it from
    /// disk (or cache), and returns the elevation at the specified location.
    ///
    /// For smoother results with sub-pixel accuracy, use [`Self::get_elevation_interpolated`].
    ///
    /// # Arguments
    ///
    /// * `lat` - Latitude in decimal degrees (-60 to 60)
    /// * `lon` - Longitude in decimal degrees (-180 to 180)
    ///
    /// # Returns
    ///
    /// - `Ok(Some(elevation))` - elevation in meters
    /// - `Ok(None)` - void data, missing tile, or tile not available
    /// - `Err(...)` - coordinates out of bounds, corrupted file, or I/O error
    ///
    /// # Example
    ///
    /// ```ignore
    /// let elevation = service.get_elevation(19.4326, -99.1332)?; // Mexico City
    /// if let Some(elev) = elevation {
    ///     println!("Elevation: {}m", elev);
    /// }
    /// ```
    pub fn get_elevation(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        if let Some((t, lat_frac, lon_frac)) = self.pack_tile(lat, lon)? {
            return t.nearest(lat_frac, lon_frac, false);
        }
        self.with_tile_for_coords(lat, lon, |tile| {
            let v = tile.get_elevation(lat, lon)?;
            Ok(if v == VOID_VALUE { None } else { Some(v) })
        })
    }

    /// Get elevation using floor-based rounding (srtm.py compatible).
    ///
    /// This method uses `floor()` instead of `round()` for grid cell selection,
    /// producing results compatible with srtm.py. The difference is typically
    /// 1-3 meters for coordinates near grid cell boundaries.
    ///
    /// # Arguments
    ///
    /// * `lat` - Latitude in decimal degrees (-60 to 60)
    /// * `lon` - Longitude in decimal degrees (-180 to 180)
    ///
    /// # Returns
    ///
    /// - `Ok(Some(elevation))` - elevation in meters
    /// - `Ok(None)` - void data, missing tile, or tile not available
    /// - `Err(...)` - coordinates out of bounds, corrupted file, or I/O error
    pub fn get_elevation_floor(&self, lat: f64, lon: f64) -> Result<Option<i16>> {
        if let Some((t, lat_frac, lon_frac)) = self.pack_tile(lat, lon)? {
            return t.nearest(lat_frac, lon_frac, true);
        }
        self.with_tile_for_coords(lat, lon, |tile| {
            let v = tile.get_elevation_floor(lat, lon)?;
            Ok(if v == VOID_VALUE { None } else { Some(v) })
        })
    }

    /// Get elevation for the given coordinates using bilinear interpolation.
    ///
    /// This method interpolates between the 4 surrounding grid points for sub-pixel
    /// accuracy. This provides smoother elevation profiles and reduces quantization
    /// error by up to half the grid resolution (~15m for SRTM1, ~45m for SRTM3).
    ///
    /// # Arguments
    ///
    /// * `lat` - Latitude in decimal degrees (-60 to 60)
    /// * `lon` - Longitude in decimal degrees (-180 to 180)
    ///
    /// # Returns
    ///
    /// The interpolated elevation in meters as a floating-point value.
    /// Returns `None` if any of the surrounding grid points contains void data.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Interpolated elevation (more accurate)
    /// if let Some(elevation) = service.get_elevation_interpolated(35.6762, 139.6503)? {
    ///     println!("Interpolated elevation: {:.1}m", elevation);
    /// }
    /// ```
    pub fn get_elevation_interpolated(&self, lat: f64, lon: f64) -> Result<Option<f64>> {
        if let Some((t, lat_frac, lon_frac)) = self.pack_tile(lat, lon)? {
            return t.interpolated(lat_frac, lon_frac);
        }
        self.with_tile_for_coords(lat, lon, |tile| tile.get_elevation_interpolated(lat, lon))
    }

    /// Get elevations for a batch of coordinates.
    ///
    /// Coordinates are grouped by tile so that each unique tile is loaded only
    /// once, regardless of how many coordinates fall within it.
    ///
    /// Returns a vector of elevation values, one per input coordinate.
    /// Uses `default` for void data, missing tiles, or errors.
    ///
    /// # Arguments
    ///
    /// * `coords` - Slice of (latitude, longitude) pairs
    /// * `default` - Default value for void/missing/error results
    ///
    /// # Example
    ///
    /// ```ignore
    /// let coords = vec![(35.3606, 138.7274), (27.9881, 86.9250)];
    /// let elevations = service.get_elevations_batch(&coords, 0);
    /// ```
    pub fn get_elevations_batch(&self, coords: &[(f64, f64)], default: i16) -> Vec<i16> {
        if !self.packs.is_empty() {
            return self.batch_pointwise(coords, default, Self::get_elevation);
        }
        self.batch_with_tile_grouping(coords, default, |tile, lat, lon| {
            match tile.get_elevation(lat, lon) {
                Ok(v) if v != VOID_VALUE => Some(v),
                _ => None,
            }
        })
    }

    /// Get elevations for a batch of coordinates using floor-based rounding.
    ///
    /// Coordinates are grouped by tile so that each unique tile is loaded only
    /// once, regardless of how many coordinates fall within it.
    ///
    /// Returns a vector of elevation values, one per input coordinate.
    /// Uses floor-based rounding for srtm.py compatibility.
    /// Uses `default` for void data, missing tiles, or errors.
    ///
    /// # Arguments
    ///
    /// * `coords` - Slice of (latitude, longitude) pairs
    /// * `default` - Default value for void/missing/error results
    pub fn get_elevations_batch_floor(&self, coords: &[(f64, f64)], default: i16) -> Vec<i16> {
        if !self.packs.is_empty() {
            return self.batch_pointwise(coords, default, Self::get_elevation_floor);
        }
        self.batch_with_tile_grouping(coords, default, |tile, lat, lon| {
            match tile.get_elevation_floor(lat, lon) {
                Ok(v) if v != VOID_VALUE => Some(v),
                _ => None,
            }
        })
    }

    /// Get interpolated elevations for a batch of coordinates.
    ///
    /// Coordinates are grouped by tile so that each unique tile is loaded only
    /// once, regardless of how many coordinates fall within it.
    ///
    /// Returns a vector of interpolated elevation values, one per input coordinate.
    /// Uses bilinear interpolation for sub-pixel accuracy.
    /// Uses `default` for void data, missing tiles, or errors.
    ///
    /// # Arguments
    ///
    /// * `coords` - Slice of (latitude, longitude) pairs
    /// * `default` - Default value for void/missing/error results
    ///
    /// # Example
    ///
    /// ```ignore
    /// let coords = vec![(35.3606, 138.7274), (27.9881, 86.9250)];
    /// let elevations = service.get_elevations_batch_interpolated(&coords, 0.0);
    /// ```
    pub fn get_elevations_batch_interpolated(
        &self,
        coords: &[(f64, f64)],
        default: f64,
    ) -> Vec<f64> {
        if !self.packs.is_empty() {
            return self.batch_pointwise(coords, default, Self::get_elevation_interpolated);
        }
        self.batch_with_tile_grouping(coords, default, |tile, lat, lon| {
            tile.get_elevation_interpolated(lat, lon).ok().flatten()
        })
    }

    /// Batch helper used when packs are loaded: decode the chunks each
    /// window of points needs in parallel ([`Self::prefetch_window`]), then
    /// read every point.
    fn batch_pointwise<T: Copy>(
        &self,
        coords: &[(f64, f64)],
        default: T,
        f: impl Fn(&Self, f64, f64) -> Result<Option<T>>,
    ) -> Vec<T> {
        let mut out = Vec::with_capacity(coords.len());
        let mut start = 0;
        while start < coords.len() {
            let end = start + self.prefetch_window(&coords[start..]);
            out.extend(
                coords[start..end]
                    .iter()
                    .map(|&(lat, lon)| f(self, lat, lon).ok().flatten().unwrap_or(default)),
            );
            start = end;
        }
        out
    }

    /// Decode, in parallel, the pack chunks that the leading points of
    /// `coords` need and that are not decoded yet. Takes at most 4,096 points
    /// and at most half the chunk budget's worth of chunks; returns how many
    /// points it covered (at least one unless `coords` is empty). Points
    /// outside packs, or out of range, are skipped. A window whose sampled
    /// points need nothing decoded is not scanned further.
    pub(crate) fn prefetch_window(&self, coords: &[(f64, f64)]) -> usize {
        const WINDOW: usize = 4096;
        /// Fewer missing chunks than this are left to the reads themselves.
        const MIN_PARALLEL: usize = 8;
        /// Points sampled per window to decide whether to scan it.
        const SAMPLE_STEP: usize = 16;
        if self.packs.is_empty() {
            return coords.len();
        }
        let window = coords.len().min(WINDOW);
        let mut missing = Vec::new();
        // Most batches over warm data need nothing decoded. Check every
        // SAMPLE_STEP-th point first, so such a window costs 1/16 of an extra
        // lookup per point instead of a full one; scan all its points only if
        // the sample finds a missing chunk.
        for &(lat, lon) in coords[..window].iter().step_by(SAMPLE_STEP) {
            if let Ok(Some((t, lat_frac, lon_frac))) = self.pack_tile(lat, lon) {
                t.missing_chunks_at(lat_frac, lon_frac, &mut missing);
                if !missing.is_empty() {
                    break;
                }
            }
        }
        if missing.is_empty() {
            return window;
        }
        missing.clear();
        let window_bytes = self.chunk_cache.budget_bytes() / 2;
        let mut bytes = 0usize;
        let mut end = 0;
        while end < coords.len() && end < WINDOW {
            let (lat, lon) = coords[end];
            if let Ok(Some((t, lat_frac, lon_frac))) = self.pack_tile(lat, lon) {
                let before = missing.len();
                t.missing_chunks_at(lat_frac, lon_frac, &mut missing);
                bytes += missing[before..]
                    .iter()
                    .map(|c| c.tile.chunk_bytes(c.chunk as usize))
                    .sum::<usize>();
                if bytes > window_bytes && end > 0 {
                    missing.truncate(before);
                    break;
                }
            }
            end += 1;
        }
        let key = |c: &ChunkRef<'_>| (std::ptr::from_ref(c.tile) as usize, c.chunk);
        missing.sort_unstable_by_key(key);
        missing.dedup_by_key(|c| key(c));
        if missing.len() >= MIN_PARALLEL {
            decode_parallel(&missing);
        }
        end
    }

    /// The pack tile for these coordinates and the position
    /// inside it, or `None` if no pack holds the tile.
    #[inline(always)]
    fn pack_tile(&self, lat: f64, lon: f64) -> Result<Option<(&crate::pack::TileInfo, f64, f64)>> {
        let Some(table) = self.pack_table.as_ref() else {
            return Ok(None);
        };
        if !(-60.0..=60.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return Err(SrtmError::OutOfBounds { lat, lon });
        }
        let (tlat, tlon) = (floor_i32(lat), floor_i32(lon));
        // In range: the bounds check above keeps tlat in -60..=60 and tlon in -180..=180.
        let slot = &table.slots[(tlat + 60) as usize * FAST_COLS + (tlon + 180) as usize];
        let mut p = slot.load(Ordering::Acquire);
        if p.is_null() {
            p = self.resolve_pack_tile(slot, tlat, tlon)?;
        }
        if p == NO_PACK {
            return Ok(None);
        }
        // SAFETY: a non-sentinel pointer refers to a tile owned by one of
        // `self.packs`, which live, unmoved, as long as `self`.
        let t = unsafe { &*p };
        Ok(Some((t, lat - f64::from(tlat), lon - f64::from(tlon))))
    }

    /// Slow path of [`Self::pack_tile`]: find and validate the tile once.
    #[cold]
    fn resolve_pack_tile(
        &self,
        slot: &std::sync::atomic::AtomicPtr<crate::pack::TileInfo>,
        tlat: i32,
        tlon: i32,
    ) -> Result<*mut crate::pack::TileInfo> {
        for pack in &self.packs {
            if pack.contains_tile(tlat, tlon) {
                let t = pack.tile(tlat, tlon)? as *const crate::pack::TileInfo as *mut _;
                slot.store(t, Ordering::Release);
                return Ok(t);
            }
        }
        slot.store(NO_PACK, Ordering::Release);
        Ok(NO_PACK)
    }

    /// Compressed packs in use, in lookup order.
    pub fn packs(&self) -> &[Pack] {
        &self.packs
    }

    /// Packs that were found or configured but could not be opened.
    pub fn pack_errors(&self) -> &[String] {
        &self.pack_errors
    }

    /// Generic tile-grouped batch helper.
    ///
    /// Groups coordinates by tile key, loads each unique tile once, applies
    /// the elevation function, and reassembles results in original input order.
    ///
    /// Includes a fast path: if all valid coordinates fall within a single tile,
    /// the HashMap allocation is skipped entirely.
    fn batch_with_tile_grouping<T: Copy>(
        &self,
        coords: &[(f64, f64)],
        default: T,
        elevation_fn: impl Fn(&SrtmTile, f64, f64) -> Option<T>,
    ) -> Vec<T> {
        let mut results = vec![default; coords.len()];

        // Fast path: check if all valid coords share the same tile key.
        // This avoids HashMap allocation for the common case (e.g., route segments).
        let mut common_key: Option<(i32, i32)> = None;
        let mut all_same_tile = true;

        for &(lat, lon) in coords {
            if !(-60.0..=60.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                continue;
            }
            let key = (lat.floor() as i32, lon.floor() as i32);
            match common_key {
                None => common_key = Some(key),
                Some(k) if k == key => {}
                _ => {
                    all_same_tile = false;
                    break;
                }
            }
        }

        if all_same_tile {
            if let Some(key) = common_key {
                if let Ok(tile) = self.load_tile(key) {
                    for (i, &(lat, lon)) in coords.iter().enumerate() {
                        if !(-60.0..=60.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                            continue;
                        }
                        if let Some(v) = elevation_fn(&tile, lat, lon) {
                            results[i] = v;
                        }
                    }
                }
            }
            return results;
        }

        // Multi-tile path: group coordinate indices by tile key
        let mut groups: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (i, &(lat, lon)) in coords.iter().enumerate() {
            // Out-of-bounds coords get the default (skip grouping)
            if !(-60.0..=60.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                continue;
            }
            let key = (lat.floor() as i32, lon.floor() as i32);
            groups.entry(key).or_default().push(i);
        }

        // Process each tile group: 1 cache lookup per tile, not per coord
        for (key, indices) in &groups {
            let tile = match self.load_tile(*key) {
                Ok(t) => t,
                Err(_) => continue, // missing tile → all coords get default
            };

            for &i in indices {
                let (lat, lon) = coords[i];
                if let Some(v) = elevation_fn(&tile, lat, lon) {
                    results[i] = v;
                }
            }
        }

        results
    }

    /// Validate coordinates, find their tile and run `f` on it.
    ///
    /// Missing tiles give `Ok(None)`. Warm tiles are read from the fast table
    /// without touching the cache or any shared reference count.
    #[inline]
    fn with_tile_for_coords<T>(
        &self,
        lat: f64,
        lon: f64,
        f: impl FnOnce(&SrtmTile) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        if !(-60.0..=60.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return Err(SrtmError::OutOfBounds { lat, lon });
        }
        let key = (floor_i32(lat), floor_i32(lon));

        if let Some(slot) = self.fast_tiles.slot(key) {
            let guard = slot.load();
            if let Some(tile) = guard.as_deref() {
                if self.hit_count.increment() & (TOUCH_EVERY - 1) == 0 {
                    // Keep moka's eviction policy aware this tile is in use.
                    let _ = self.tile_cache.get(&key);
                }
                return f(tile);
            }
        }

        match self.load_tile(key) {
            Ok(tile) => f(&tile),
            Err(SrtmError::FileNotFound { .. }) | Err(SrtmError::TileNotAvailable { .. }) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Publish a cached tile in the fast table.
    fn publish_fast(&self, key: (i32, i32), tile: &Arc<SrtmTile>) {
        let Some(slot) = self.fast_tiles.slot(key) else {
            return;
        };
        slot.store(Some(Arc::clone(tile)));
        // If the cache dropped the tile between insert and store, its eviction
        // listener may already have run: undo the store so the slot never
        // outlives the cache entry.
        if !self.tile_cache.contains_key(&key) {
            slot.compare_and_swap(tile, None::<Arc<SrtmTile>>);
        }
    }

    /// Load a tile from cache, disk, or download if enabled.
    fn load_tile(&self, key: (i32, i32)) -> Result<Arc<SrtmTile>> {
        // Check cache first — no heap allocation for the key
        if let Some(slot) = self.fast_tiles.slot(key) {
            if let Some(tile) = slot.load_full() {
                self.hit_count.increment();
                return Ok(tile);
            }
        }
        if let Some(tile) = self.tile_cache.get(&key) {
            self.hit_count.increment();
            self.publish_fast(key, &tile);
            return Ok(tile);
        }

        // Cache miss - generate filename string only now
        self.miss_count.fetch_add(1, Ordering::Relaxed);

        let filename = coords_to_filename(key.0, key.1);
        let path = self.data_dir.join(&filename);

        // If file doesn't exist, try zip extraction or download
        if !path.exists() {
            // Check for local .hgt.zip file
            let zip_path = self.data_dir.join(format!("{}.zip", filename));
            if zip_path.exists() {
                self.extract_hgt_from_zip(&zip_path, &filename)?;
            } else {
                #[cfg(feature = "download")]
                {
                    if let Some(ref downloader) = self.downloader {
                        // Try to download the tile
                        downloader.download_tile_by_name(&filename, &self.data_dir)?;
                    } else {
                        return Err(SrtmError::TileNotAvailable { filename });
                    }
                }

                #[cfg(not(feature = "download"))]
                {
                    return Err(SrtmError::FileNotFound { path });
                }
            }
        }

        let tile = Arc::new(SrtmTile::from_file_with_coords(&path, key.0, key.1)?);

        // Insert into cache, then make it visible to the fast path
        self.tile_cache.insert(key, tile.clone());
        self.publish_fast(key, &tile);

        Ok(tile)
    }

    /// Extract an .hgt file from a local .hgt.zip archive.
    fn extract_hgt_from_zip(&self, zip_path: &Path, filename: &str) -> Result<()> {
        let file = std::fs::File::open(zip_path).map_err(SrtmError::Io)?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| SrtmError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;

        // Look for the .hgt file inside the archive
        let mut found = false;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| {
                SrtmError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })?;

            // Entries whose names cannot be decoded are skipped.
            let entry_name = entry.name().map(|n| n.to_string()).unwrap_or_default();
            if entry_name.ends_with(".hgt") || entry_name == filename {
                let out_path = self.data_dir.join(filename);
                let mut out_file = std::fs::File::create(&out_path)?;
                std::io::copy(&mut entry, &mut out_file)?;
                found = true;
                break;
            }
        }

        if !found {
            return Err(SrtmError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("No .hgt file found in {}", zip_path.display()),
            )));
        }

        Ok(())
    }

    /// Check if auto-download is enabled.
    #[cfg(feature = "download")]
    pub fn has_auto_download(&self) -> bool {
        self.downloader.is_some()
    }

    /// Get cache statistics.
    ///
    /// Returns information about cache usage including hit rate.
    pub fn cache_stats(&self) -> CacheStats {
        let pack: Vec<_> = self.packs.iter().map(Pack::stats).collect();
        CacheStats {
            entry_count: self.tile_cache.entry_count(),
            hit_count: self.hit_count.sum(),
            miss_count: self.miss_count.load(Ordering::Relaxed),
            pack_chunk_hits: pack.iter().map(|p| p.chunk_hits).sum(),
            pack_chunk_misses: pack.iter().map(|p| p.chunk_misses).sum(),
            pack_chunk_evictions: pack.iter().map(|p| p.evictions).sum(),
            pack_cached_bytes: self.chunk_cache.cached_bytes() as u64,
            pack_budget_bytes: if self.packs.is_empty() {
                0
            } else {
                self.chunk_cache.budget_bytes() as u64
            },
        }
    }

    /// The decoded-chunk cache shared by all packs.
    pub fn chunk_cache(&self) -> &Arc<ChunkCache> {
        &self.chunk_cache
    }

    /// Get the data directory path.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Get the maximum cache size.
    pub fn cache_capacity(&self) -> u64 {
        self.tile_cache.policy().max_capacity().unwrap_or(0)
    }

    /// Invalidate (remove) a specific tile from the cache.
    ///
    /// This can be useful if you know a tile file has been updated.
    /// Accepts a filename (e.g., "N35E138.hgt") and parses the coordinates
    /// to find the cache entry.
    pub fn invalidate_tile(&self, filename: &str) {
        if let Some(key) = filename_to_lat_lon(filename) {
            self.tile_cache.invalidate(&key);
            self.fast_tiles.clear(key);
        }
    }

    /// Clear all tiles from the cache.
    pub fn clear_cache(&self) {
        self.tile_cache.invalidate_all();
        self.fast_tiles.clear_all();
        for pack in &self.packs {
            pack.clear_cache();
        }
    }

    /// Scan the data directory for `.hgt` and `.hgt.zip` files.
    ///
    /// Returns a sorted, deduplicated list of tile filenames (e.g., `["N35E138.hgt"]`).
    /// Both `.hgt` and `.hgt.zip` files are discovered; duplicates are merged
    /// (if both `N35E138.hgt` and `N35E138.hgt.zip` exist, only `N35E138.hgt` appears once).
    pub fn scan_tile_files(&self) -> Vec<String> {
        let mut filenames: HashSet<String> = self
            .packs
            .iter()
            .flat_map(|p| p.tiles())
            .map(|(lat, lon)| coords_to_filename(lat, lon))
            .collect();

        let entries = match std::fs::read_dir(&self.data_dir) {
            Ok(entries) => entries,
            Err(_) => {
                let mut result: Vec<String> = filenames.into_iter().collect();
                result.sort();
                return result;
            }
        };

        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();

            if name.ends_with(".hgt.zip") {
                // Strip .zip suffix to get the canonical .hgt name
                let hgt_name = name.strip_suffix(".zip").unwrap();
                filenames.insert(hgt_name.to_string());
            } else if name.ends_with(".hgt") {
                filenames.insert(name.to_string());
            }
        }

        let mut result: Vec<String> = filenames.into_iter().collect();
        result.sort();
        result
    }

    /// Preload tiles into the LRU cache.
    ///
    /// Scans the data directory for `.hgt` and `.hgt.zip` files and loads them
    /// into the cache. Optionally filters tiles by one or more bounding boxes.
    ///
    /// This is useful for warming the cache at startup to avoid cold-start latency
    /// when tiles are stored on high-latency storage (e.g., NFS).
    ///
    /// # Arguments
    ///
    /// * `bounds` - Optional slice of bounding boxes to filter tiles. If `None`,
    ///   all discovered tiles are loaded. If `Some`, only tiles that overlap with
    ///   at least one bounding box are loaded.
    ///
    /// # Returns
    ///
    /// Statistics about the preload operation.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use htg::{SrtmService, BoundingBox};
    ///
    /// let service = SrtmService::new("/data/srtm", 100);
    ///
    /// // Preload all tiles
    /// let stats = service.preload(None);
    /// println!("Loaded {} tiles in {}ms", stats.tiles_loaded, stats.elapsed_ms);
    ///
    /// // Preload only CONUS tiles
    /// let conus = BoundingBox::new(24.0, -125.0, 50.0, -66.0);
    /// let stats = service.preload(Some(&[conus]));
    /// ```
    pub fn preload(&self, bounds: Option<&[BoundingBox]>) -> PreloadStats {
        let start = Instant::now();
        let mut stats = PreloadStats::default();

        let filenames = self.scan_tile_files();
        let mut pack_tiles: Vec<(&crate::pack::TileInfo, Vec<u32>)> = Vec::new();

        for filename in &filenames {
            // Parse coordinates from filename to get tile key
            let key = match filename_to_lat_lon(filename) {
                Some(k) => k,
                None => continue, // Can't parse coordinates, skip
            };

            // Filter by bounding boxes if provided
            if let Some(boxes) = bounds {
                if !boxes.iter().any(|b| b.overlaps_tile(key.0, key.1)) {
                    continue;
                }
            }

            stats.tiles_matched += 1;

            // Tiles in a pack: queue the chunks inside the bounds; they are
            // decoded in parallel below, up to the chunk budget.
            if let Some(pack) = self.packs.iter().find(|p| p.contains_tile(key.0, key.1)) {
                let Ok(tile) = pack.tile(key.0, key.1) else {
                    stats.tiles_failed += 1;
                    continue;
                };
                let chunks = match bounds {
                    None => (0..tile.chunk_count() as u32).collect(),
                    Some(boxes) => {
                        let mut v: Vec<u32> = boxes
                            .iter()
                            .filter(|b| b.overlaps_tile(key.0, key.1))
                            .flat_map(|b| {
                                let (la, lo) = (f64::from(key.0), f64::from(key.1));
                                tile.chunks_in(
                                    ((b.min_lat - la).max(0.0), (b.max_lat - la).min(1.0)),
                                    ((b.min_lon - lo).max(0.0), (b.max_lon - lo).min(1.0)),
                                )
                            })
                            .collect();
                        v.sort_unstable();
                        v.dedup();
                        v
                    }
                };
                pack_tiles.push((tile, chunks));
                continue;
            }

            // Check if already in cache
            if self.tile_cache.get(&key).is_some() {
                stats.tiles_already_cached += 1;
                continue;
            }

            // Load the tile
            match self.load_tile(key) {
                Ok(_) => stats.tiles_loaded += 1,
                Err(_) => stats.tiles_failed += 1,
            }
        }

        self.preload_pack_chunks(&pack_tiles, &mut stats);
        stats.elapsed_ms = start.elapsed().as_millis() as u64;
        stats
    }

    /// Decode the queued pack chunks in parallel, tile by tile, until the
    /// chunk budget is full.
    fn preload_pack_chunks(
        &self,
        tiles: &[(&crate::pack::TileInfo, Vec<u32>)],
        stats: &mut PreloadStats,
    ) {
        let mut room = self
            .chunk_cache
            .budget_bytes()
            .saturating_sub(self.chunk_cache.cached_bytes());
        let mut work: Vec<ChunkRef<'_>> = Vec::new();
        // Which tile each queued chunk belongs to, and how many tiles were
        // queued in full.
        let mut owner = Vec::new();
        let mut complete = vec![false; tiles.len()];
        'tiles: for (i, (tile, chunks)) in tiles.iter().enumerate() {
            for &ci in chunks {
                if tile.is_present(ci as usize) {
                    continue;
                }
                let bytes = tile.chunk_bytes(ci as usize);
                if bytes > room {
                    stats.pack_budget_reached = true;
                    break 'tiles;
                }
                room -= bytes;
                work.push(ChunkRef { tile, chunk: ci });
                owner.push(i);
            }
            complete[i] = true;
        }
        let failed = decode_parallel(&work);
        let mut tile_failed = vec![false; tiles.len()];
        for &f in &failed {
            tile_failed[owner[f]] = true;
        }
        stats.pack_chunks_loaded += (work.len() - failed.len()) as u64;
        for i in 0..tiles.len() {
            if tile_failed[i] {
                stats.tiles_failed += 1;
            } else if complete[i] {
                stats.tiles_loaded += 1;
            }
        }
    }
}

/// Builder for creating [`SrtmService`] with custom configuration.
///
/// # Example
///
/// ```ignore
/// use htg::SrtmServiceBuilder;
///
/// let service = SrtmServiceBuilder::new("/data/srtm")
///     .cache_size(100)
///     .build();
/// ```
///
/// # With Auto-Download (requires `download` feature)
///
/// ```ignore
/// use htg::{SrtmServiceBuilder, download::DownloadConfig};
///
/// let service = SrtmServiceBuilder::new("/data/srtm")
///     .cache_size(100)
///     .auto_download(DownloadConfig::with_url_template(
///         "https://example.com/srtm/{filename}.hgt.gz", // compression auto-detected
///     ))
///     .build()?;
/// ```
pub struct SrtmServiceBuilder {
    data_dir: PathBuf,
    cache_size: u64,
    packs: Vec<PathBuf>,
    chunk_cache_bytes: Option<usize>,
    #[cfg(feature = "download")]
    download_config: Option<DownloadConfig>,
}

impl SrtmServiceBuilder {
    /// Create a new builder with the specified data directory.
    pub fn new<P: AsRef<Path>>(data_dir: P) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            cache_size: 100, // Default cache size
            packs: Vec::new(),
            chunk_cache_bytes: None,
            #[cfg(feature = "download")]
            download_config: None,
        }
    }

    /// Create a builder configured from environment variables.
    ///
    /// # Environment Variables
    ///
    /// | Variable | Description | Default |
    /// |----------|-------------|---------|
    /// | `HTG_DATA_DIR` | Directory containing .hgt files | Required |
    /// | `HTG_CACHE_SIZE` | Maximum tiles in cache | 100 |
    /// | `HTG_DOWNLOAD_SOURCE` | Named source: "ardupilot"* | None |
    /// | `HTG_DOWNLOAD_URL` | URL template for custom downloads* | None |
    /// | `HTG_DOWNLOAD_GZIP` | Whether URL serves gzip files* | false |
    ///
    /// *Only used when `download` feature is enabled.
    ///
    /// # Named Sources
    ///
    /// - `ardupilot` or `ardupilot-srtm1` - ArduPilot SRTM1 (30m resolution, ~25MB/tile)
    /// - `ardupilot-srtm3` - ArduPilot SRTM3 (90m resolution, ~2.8MB/tile)
    ///
    /// # URL Template Placeholders
    ///
    /// - `{filename}` - Full filename (e.g., "N35E138")
    /// - `{lat_prefix}` - N or S
    /// - `{lat}` - Latitude digits (e.g., "35")
    /// - `{lon_prefix}` - E or W
    /// - `{lon}` - Longitude digits (e.g., "138")
    /// - `{continent}` - Continent subdirectory (e.g., "Eurasia", "North_America")
    ///
    /// # Example
    ///
    /// ```bash
    /// # Using ArduPilot source (recommended)
    /// export HTG_DATA_DIR=/data/srtm
    /// export HTG_DOWNLOAD_SOURCE=ardupilot
    ///
    /// # Or using custom URL template
    /// export HTG_DATA_DIR=/data/srtm
    /// export HTG_CACHE_SIZE=50
    /// export HTG_DOWNLOAD_URL="https://example.com/srtm/{filename}.hgt.gz"
    /// ```
    ///
    /// ```ignore
    /// use htg::SrtmServiceBuilder;
    ///
    /// let service = SrtmServiceBuilder::from_env()?.build()?;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if `HTG_DATA_DIR` is not set.
    pub fn from_env() -> Result<Self> {
        let data_dir = std::env::var("HTG_DATA_DIR").map_err(|_| {
            SrtmError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "HTG_DATA_DIR environment variable not set",
            ))
        })?;

        let cache_size: u64 = std::env::var("HTG_CACHE_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(100);

        #[cfg(feature = "download")]
        let download_config = {
            // Check for named source first (e.g., "ardupilot")
            if let Ok(source) = std::env::var("HTG_DOWNLOAD_SOURCE") {
                match source.to_lowercase().as_str() {
                    "ardupilot" | "ardupilot-srtm1" => Some(DownloadConfig::ardupilot_srtm1()),
                    "ardupilot-srtm3" => Some(DownloadConfig::ardupilot_srtm3()),
                    _ => {
                        // Unknown source name, fall through to URL template
                        None
                    }
                }
            } else {
                None
            }
            .or_else(|| {
                // Fall back to custom URL template
                match std::env::var("HTG_DOWNLOAD_URL") {
                    Ok(url_template) => {
                        // Check for explicit compression setting, otherwise auto-detect from URL
                        if let Ok(gzip_setting) = std::env::var("HTG_DOWNLOAD_GZIP") {
                            let is_gzipped =
                                gzip_setting.eq_ignore_ascii_case("true") || gzip_setting == "1";
                            let compression = if is_gzipped {
                                crate::download::Compression::Gzip
                            } else {
                                crate::download::Compression::None
                            };
                            Some(DownloadConfig::with_url_template_and_compression(
                                url_template,
                                compression,
                            ))
                        } else {
                            Some(DownloadConfig::with_url_template(url_template))
                        }
                    }
                    Err(_) => None,
                }
            })
        };

        // HTG_PACK: pack files or directories, separated like PATH entries.
        let mut packs = Vec::new();
        if let Some(list) = std::env::var_os("HTG_PACK") {
            for p in std::env::split_paths(&list) {
                if p.is_dir() {
                    if let Ok(entries) = std::fs::read_dir(&p) {
                        packs.extend(
                            entries
                                .flatten()
                                .map(|e| e.path())
                                .filter(|f| f.extension().is_some_and(|e| e == PACK_EXTENSION)),
                        );
                    }
                } else if !p.as_os_str().is_empty() {
                    packs.push(p);
                }
            }
        }
        let chunk_cache_bytes = std::env::var("HTG_CHUNK_CACHE_MB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|mb| mb * 1024 * 1024);

        Ok(Self {
            data_dir: PathBuf::from(data_dir),
            cache_size,
            packs,
            chunk_cache_bytes,
            #[cfg(feature = "download")]
            download_config,
        })
    }

    /// Set the data directory.
    ///
    /// Overrides the directory set in the constructor or from environment.
    pub fn data_dir<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.data_dir = path.as_ref().to_path_buf();
        self
    }

    /// Set the maximum number of tiles to keep in cache.
    ///
    /// Default is 100 tiles.
    pub fn cache_size(mut self, size: u64) -> Self {
        self.cache_size = size;
        self
    }

    /// Use a compressed pack (repeatable). Packs listed here are searched
    /// before those found in the data directory, which are always used.
    pub fn pack<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.packs.push(path.as_ref().to_path_buf());
        self
    }

    /// Budget for decoded pack chunks, in bytes, shared by all packs.
    ///
    /// By default the budget covers every chunk of the loaded packs, capped
    /// at a quarter of the memory available to the process (at least
    /// 256 MB). A decoded SRTM1 tile takes about 14 MB.
    pub fn chunk_cache_bytes(mut self, bytes: usize) -> Self {
        self.chunk_cache_bytes = Some(bytes);
        self
    }

    /// Enable auto-download with the specified configuration.
    ///
    /// When enabled, missing tiles will be downloaded from the configured source.
    /// Compression format is auto-detected from the URL extension (.gz, .zip).
    ///
    /// # Example
    ///
    /// ```ignore
    /// use htg::{SrtmServiceBuilder, download::DownloadConfig};
    ///
    /// let service = SrtmServiceBuilder::new("/data/srtm")
    ///     .auto_download(DownloadConfig::with_url_template(
    ///         "https://example.com/{filename}.hgt.gz", // compression auto-detected
    ///     ))
    ///     .build()?;
    /// ```
    #[cfg(feature = "download")]
    pub fn auto_download(mut self, config: DownloadConfig) -> Self {
        self.download_config = Some(config);
        self
    }

    /// Build the [`SrtmService`].
    ///
    /// # Errors
    ///
    /// Returns an error if auto-download is enabled but the downloader
    /// cannot be created (e.g., due to TLS initialization failure).
    #[cfg(feature = "download")]
    pub fn build(self) -> Result<SrtmService> {
        let downloader = match self.download_config {
            Some(config) => Some(Downloader::new(config)?),
            None => None,
        };

        let fast_tiles = Arc::new(FastTiles::new());
        let (packs, pack_errors, chunk_cache) =
            open_packs(&self.data_dir, &self.packs, self.chunk_cache_bytes);
        Ok(SrtmService {
            data_dir: self.data_dir,
            tile_cache: build_tile_cache(self.cache_size, &fast_tiles),
            fast_tiles,
            hit_count: ShardedCounter::new(),
            miss_count: AtomicU64::new(0),
            pack_table: pack_table_for(&packs),
            packs,
            pack_errors,
            chunk_cache,
            downloader,
        })
    }

    /// Build the [`SrtmService`].
    #[cfg(not(feature = "download"))]
    pub fn build(self) -> SrtmService {
        let fast_tiles = Arc::new(FastTiles::new());
        let (packs, pack_errors, chunk_cache) =
            open_packs(&self.data_dir, &self.packs, self.chunk_cache_bytes);
        SrtmService {
            data_dir: self.data_dir,
            tile_cache: build_tile_cache(self.cache_size, &fast_tiles),
            fast_tiles,
            hit_count: ShardedCounter::new(),
            miss_count: AtomicU64::new(0),
            pack_table: pack_table_for(&packs),
            packs,
            pack_errors,
            chunk_cache,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::TempDir;

    /// File size for SRTM3 (1201 × 1201 × 2 bytes)
    const SRTM3_SIZE: usize = 1201 * 1201 * 2;
    const SRTM3_SAMPLES: usize = 1201;

    /// Create a test SRTM3 file with elevation = 500m at center
    fn create_test_tile(dir: &Path, filename: &str, center_elevation: i16) {
        let mut data = vec![0u8; SRTM3_SIZE];

        // Set center elevation (row 600, col 600)
        let center_offset = (600 * SRTM3_SAMPLES + 600) * 2;
        let bytes = center_elevation.to_be_bytes();
        data[center_offset] = bytes[0];
        data[center_offset + 1] = bytes[1];

        let path = dir.join(filename);
        let mut file = fs::File::create(path).unwrap();
        file.write_all(&data).unwrap();
    }

    #[test]
    fn test_service_basic() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        // Query center of tile
        let elevation = service.get_elevation(35.5, 138.5).unwrap();
        assert_eq!(elevation, Some(500));
    }

    #[test]
    fn test_cache_hit() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        // First query - cache miss
        let _ = service.get_elevation(35.5, 138.5).unwrap();
        let stats1 = service.cache_stats();
        assert_eq!(stats1.miss_count, 1);
        assert_eq!(stats1.hit_count, 0);

        // Second query in same tile - cache hit
        let _ = service.get_elevation(35.6, 138.6).unwrap();
        let stats2 = service.cache_stats();
        assert_eq!(stats2.miss_count, 1);
        assert_eq!(stats2.hit_count, 1);

        // Note: entry_count may be lazy, so we just verify hit/miss counts
    }

    #[test]
    fn test_multiple_tiles() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        create_test_tile(temp_dir.path(), "N36E138.hgt", 1000);

        let service = SrtmService::new(temp_dir.path(), 10);

        let elev1 = service.get_elevation(35.5, 138.5).unwrap();
        let elev2 = service.get_elevation(36.5, 138.5).unwrap();

        assert_eq!(elev1, Some(500));
        assert_eq!(elev2, Some(1000));

        let stats = service.cache_stats();
        // Verify miss count (entry_count may be lazy)
        assert_eq!(stats.miss_count, 2);
    }

    #[test]
    fn test_invalid_coordinates() {
        let temp_dir = TempDir::new().unwrap();
        let service = SrtmService::new(temp_dir.path(), 10);

        // Latitude out of SRTM coverage
        assert!(service.get_elevation(70.0, 0.0).is_err());
        assert!(service.get_elevation(-70.0, 0.0).is_err());

        // Longitude out of range
        assert!(service.get_elevation(0.0, 200.0).is_err());
        assert!(service.get_elevation(0.0, -200.0).is_err());
    }

    #[test]
    fn test_missing_file() {
        let temp_dir = TempDir::new().unwrap();
        let service = SrtmService::new(temp_dir.path(), 10);

        // Query for a tile that doesn't exist — returns Ok(None)
        let result = service.get_elevation(50.0, 50.0).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_missing_file_interpolated() {
        let temp_dir = TempDir::new().unwrap();
        let service = SrtmService::new(temp_dir.path(), 10);

        // Query for a tile that doesn't exist — returns Ok(None)
        let result = service.get_elevation_interpolated(50.0, 50.0).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_void_data_returns_none() {
        let temp_dir = TempDir::new().unwrap();
        // Create tile where center elevation is VOID_VALUE
        create_test_tile(temp_dir.path(), "N35E138.hgt", VOID_VALUE);

        let service = SrtmService::new(temp_dir.path(), 10);

        // Void data returns None
        let result = service.get_elevation(35.5, 138.5).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_elevations_batch() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        let coords = vec![
            (35.5, 138.5), // valid tile, center = 500
            (50.0, 50.0),  // missing tile
            (35.1, 138.1), // valid tile, edge = 0 (default data)
        ];
        let results = service.get_elevations_batch(&coords, -1);

        assert_eq!(results[0], 500);
        assert_eq!(results[1], -1); // missing tile → default
                                    // Third result is 0 (zero-filled tile data), which is a valid value
        assert_eq!(results[2], 0);
    }

    #[test]
    fn test_get_elevations_batch_interpolated() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        let coords = vec![
            (35.5, 138.5), // valid tile, center = 500.0
            (50.0, 50.0),  // missing tile
        ];
        let results = service.get_elevations_batch_interpolated(&coords, -1.0);

        assert_eq!(results.len(), 2);
        assert!((results[0] - 500.0).abs() < 1.0); // interpolated, close to 500
        assert_eq!(results[1], -1.0); // missing tile → default
    }

    #[test]
    fn test_hgt_zip_extraction() {
        let temp_dir = TempDir::new().unwrap();

        // Create a .hgt file and zip it
        let hgt_data = vec![0u8; SRTM3_SIZE];
        let zip_path = temp_dir.path().join("N40E010.hgt.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut zip_writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip_writer.start_file("N40E010.hgt", options).unwrap();
        zip_writer.write_all(&hgt_data).unwrap();
        zip_writer.finish().unwrap();

        let service = SrtmService::new(temp_dir.path(), 10);

        // Query should extract from zip and return elevation
        let result = service.get_elevation(40.5, 10.5).unwrap();
        assert_eq!(result, Some(0)); // zero-filled data

        // Extracted .hgt file should now exist
        assert!(temp_dir.path().join("N40E010.hgt").exists());
    }

    #[test]
    fn test_cache_stats() {
        let stats = CacheStats {
            entry_count: 5,
            hit_count: 80,
            miss_count: 20,
            ..Default::default()
        };

        assert_eq!(stats.hit_rate(), 0.8);

        let empty_stats = CacheStats::default();
        assert_eq!(empty_stats.hit_rate(), 0.0);
    }

    #[test]
    fn test_fast_path_follows_eviction() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 100);
        create_test_tile(temp_dir.path(), "N36E138.hgt", 200);

        let service = SrtmService::new(temp_dir.path(), 1);
        for _ in 0..50 {
            assert_eq!(service.get_elevation(35.5, 138.5).unwrap(), Some(100));
            assert_eq!(service.get_elevation(36.5, 138.5).unwrap(), Some(200));
        }
        service.tile_cache.run_pending_tasks();
        assert!(service.tile_cache.entry_count() <= 1);

        // Every fast-path slot must belong to a tile the cache still holds.
        for key in [(35, 138), (36, 138)] {
            let in_fast = service.fast_tiles.slot(key).unwrap().load().is_some();
            if in_fast {
                assert!(service.tile_cache.contains_key(&key), "stale slot {key:?}");
            }
        }
    }

    #[test]
    fn test_invalidate_tile_reloads_file() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 100);
        let service = SrtmService::new(temp_dir.path(), 10);
        assert_eq!(service.get_elevation(35.5, 138.5).unwrap(), Some(100));

        // Replace the file (new inode, so the old mapping stays valid).
        fs::remove_file(temp_dir.path().join("N35E138.hgt")).unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 300);

        // Still served from the cached tile until it is invalidated.
        assert_eq!(service.get_elevation(35.5, 138.5).unwrap(), Some(100));
        service.invalidate_tile("N35E138.hgt");
        assert_eq!(service.get_elevation(35.5, 138.5).unwrap(), Some(300));
    }

    #[test]
    fn test_concurrent_queries() {
        let temp_dir = TempDir::new().unwrap();
        for (i, name) in ["N35E138.hgt", "N35E139.hgt", "N36E138.hgt"]
            .iter()
            .enumerate()
        {
            create_test_tile(temp_dir.path(), name, 100 * (i as i16 + 1));
        }
        // Capacity 2 with 3 tiles forces evictions while threads read.
        let service = SrtmService::new(temp_dir.path(), 2);
        let points = [(35.5, 138.5, 100), (35.5, 139.5, 200), (36.5, 138.5, 300)];
        std::thread::scope(|s| {
            for t in 0..4 {
                let service = &service;
                s.spawn(move || {
                    for i in 0..2000 {
                        let (lat, lon, want) = points[(i + t) % points.len()];
                        assert_eq!(service.get_elevation(lat, lon).unwrap(), Some(want));
                    }
                });
            }
        });
        let stats = service.cache_stats();
        assert_eq!(stats.hit_count + stats.miss_count, 8000);
    }

    #[test]
    fn test_clear_cache() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        // Load a tile
        let _ = service.get_elevation(35.5, 138.5).unwrap();
        assert_eq!(service.cache_stats().miss_count, 1);

        // Clear cache
        service.clear_cache();

        // After clearing, next access should be a miss again
        let _ = service.get_elevation(35.5, 138.5).unwrap();
        assert_eq!(service.cache_stats().miss_count, 2);
    }

    #[test]
    fn test_cache_capacity() {
        let temp_dir = TempDir::new().unwrap();
        let service = SrtmService::new(temp_dir.path(), 100);

        assert_eq!(service.cache_capacity(), 100);
    }

    #[test]
    fn test_get_elevation_floor() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        // At center, floor and normal should agree
        let elev = service.get_elevation_floor(35.5, 138.5).unwrap();
        assert_eq!(elev, Some(500));
    }

    #[test]
    fn test_get_elevation_floor_missing_tile() {
        let temp_dir = TempDir::new().unwrap();
        let service = SrtmService::new(temp_dir.path(), 10);

        let result = service.get_elevation_floor(50.0, 50.0).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_elevations_batch_floor() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        let coords = vec![
            (35.5, 138.5), // valid tile, center = 500
            (50.0, 50.0),  // missing tile
        ];
        let results = service.get_elevations_batch_floor(&coords, -1);

        assert_eq!(results[0], 500);
        assert_eq!(results[1], -1); // missing tile → default
    }

    #[test]
    fn test_from_env_missing_data_dir() {
        // Temporarily unset the env var if it exists
        let original = std::env::var("HTG_DATA_DIR").ok();
        std::env::remove_var("HTG_DATA_DIR");

        let result = SrtmServiceBuilder::from_env();
        assert!(result.is_err());

        // Restore original value if it existed
        if let Some(val) = original {
            std::env::set_var("HTG_DATA_DIR", val);
        }
    }

    #[test]
    fn test_from_env_with_values() {
        let temp_dir = TempDir::new().unwrap();

        // Save original values
        let orig_dir = std::env::var("HTG_DATA_DIR").ok();
        let orig_size = std::env::var("HTG_CACHE_SIZE").ok();

        // Set test values
        std::env::set_var("HTG_DATA_DIR", temp_dir.path());
        std::env::set_var("HTG_CACHE_SIZE", "50");

        let builder = SrtmServiceBuilder::from_env().unwrap();
        assert_eq!(builder.data_dir, temp_dir.path());
        assert_eq!(builder.cache_size, 50);

        // Restore original values
        match orig_dir {
            Some(v) => std::env::set_var("HTG_DATA_DIR", v),
            None => std::env::remove_var("HTG_DATA_DIR"),
        }
        match orig_size {
            Some(v) => std::env::set_var("HTG_CACHE_SIZE", v),
            None => std::env::remove_var("HTG_CACHE_SIZE"),
        }
    }

    #[test]
    fn test_from_env_default_cache_size() {
        let temp_dir = TempDir::new().unwrap();

        // Save original values
        let orig_dir = std::env::var("HTG_DATA_DIR").ok();
        let orig_size = std::env::var("HTG_CACHE_SIZE").ok();

        // Set only data dir, no cache size
        std::env::set_var("HTG_DATA_DIR", temp_dir.path());
        std::env::remove_var("HTG_CACHE_SIZE");

        let builder = SrtmServiceBuilder::from_env().unwrap();
        assert_eq!(builder.cache_size, 100); // Default value

        // Restore original values
        match orig_dir {
            Some(v) => std::env::set_var("HTG_DATA_DIR", v),
            None => std::env::remove_var("HTG_DATA_DIR"),
        }
        match orig_size {
            Some(v) => std::env::set_var("HTG_CACHE_SIZE", v),
            None => std::env::remove_var("HTG_CACHE_SIZE"),
        }
    }

    // --- Preload tests ---

    #[test]
    fn test_preload_all_tiles() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        create_test_tile(temp_dir.path(), "N36E139.hgt", 1000);

        let service = SrtmService::new(temp_dir.path(), 10);
        let stats = service.preload(None);

        assert_eq!(stats.tiles_matched, 2);
        assert_eq!(stats.tiles_loaded, 2);
        assert_eq!(stats.tiles_already_cached, 0);
        assert_eq!(stats.tiles_failed, 0);
    }

    #[test]
    fn test_preload_with_bounding_box() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        create_test_tile(temp_dir.path(), "N50E010.hgt", 1000);

        let service = SrtmService::new(temp_dir.path(), 10);

        // Bounding box that only covers Japan area (N35E138)
        let bbox = BoundingBox::new(34.0, 137.0, 37.0, 140.0);
        let stats = service.preload(Some(&[bbox]));

        assert_eq!(stats.tiles_matched, 1);
        assert_eq!(stats.tiles_loaded, 1);

        // Verify the right tile was loaded
        let elev = service.get_elevation(35.5, 138.5).unwrap();
        assert_eq!(elev, Some(500));
    }

    #[test]
    fn test_preload_multiple_bounding_boxes() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        create_test_tile(temp_dir.path(), "N50E010.hgt", 1000);
        create_test_tile(temp_dir.path(), "N20E020.hgt", 200);

        let service = SrtmService::new(temp_dir.path(), 10);

        // Two bounding boxes: one for Japan, one for Europe
        let japan = BoundingBox::new(34.0, 137.0, 37.0, 140.0);
        let europe = BoundingBox::new(49.0, 9.0, 52.0, 12.0);
        let stats = service.preload(Some(&[japan, europe]));

        assert_eq!(stats.tiles_matched, 2); // N35E138 and N50E010
        assert_eq!(stats.tiles_loaded, 2);
    }

    #[test]
    fn test_preload_already_cached() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        create_test_tile(temp_dir.path(), "N36E139.hgt", 1000);

        let service = SrtmService::new(temp_dir.path(), 10);

        // First preload
        let stats1 = service.preload(None);
        assert_eq!(stats1.tiles_loaded, 2);
        assert_eq!(stats1.tiles_already_cached, 0);

        // Second preload — tiles should be cached
        let stats2 = service.preload(None);
        assert_eq!(stats2.tiles_loaded, 0);
        assert_eq!(stats2.tiles_already_cached, 2);
    }

    #[test]
    fn test_preload_empty_directory() {
        let temp_dir = TempDir::new().unwrap();
        let service = SrtmService::new(temp_dir.path(), 10);

        let stats = service.preload(None);
        assert_eq!(stats.tiles_matched, 0);
        assert_eq!(stats.tiles_loaded, 0);
    }

    #[test]
    fn test_preload_with_zip_files() {
        let temp_dir = TempDir::new().unwrap();

        // Create a .hgt.zip file
        let hgt_data = vec![0u8; SRTM3_SIZE];
        let zip_path = temp_dir.path().join("N40E010.hgt.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut zip_writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip_writer.start_file("N40E010.hgt", options).unwrap();
        zip_writer.write_all(&hgt_data).unwrap();
        zip_writer.finish().unwrap();

        // Also create a regular .hgt file
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);
        let stats = service.preload(None);

        assert_eq!(stats.tiles_matched, 2);
        assert_eq!(stats.tiles_loaded, 2);
        assert_eq!(stats.tiles_failed, 0);
    }

    #[test]
    fn test_bounding_box_overlaps_tile() {
        // Tile N35E138 covers [35, 36) x [138, 139)
        let bbox = BoundingBox::new(35.5, 138.5, 36.5, 139.5);
        assert!(bbox.overlaps_tile(35, 138)); // overlaps

        // Completely outside
        let bbox = BoundingBox::new(40.0, 140.0, 41.0, 141.0);
        assert!(!bbox.overlaps_tile(35, 138)); // no overlap

        // Touching edge (exclusive boundary)
        let bbox = BoundingBox::new(36.0, 139.0, 37.0, 140.0);
        assert!(!bbox.overlaps_tile(35, 138)); // tile ends at 36,139

        // Bbox fully contains tile
        let bbox = BoundingBox::new(34.0, 137.0, 37.0, 140.0);
        assert!(bbox.overlaps_tile(35, 138));

        // Tile fully contains bbox
        let bbox = BoundingBox::new(35.2, 138.2, 35.8, 138.8);
        assert!(bbox.overlaps_tile(35, 138));

        // Negative coordinates
        let bbox = BoundingBox::new(-13.5, -78.5, -11.5, -76.5);
        assert!(bbox.overlaps_tile(-13, -78));
        assert!(bbox.overlaps_tile(-12, -78));
        assert!(bbox.overlaps_tile(-13, -77));
    }

    #[test]
    fn test_preload_no_match() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);

        let service = SrtmService::new(temp_dir.path(), 10);

        // Bounding box far from any tile
        let bbox = BoundingBox::new(-50.0, -50.0, -49.0, -49.0);
        let stats = service.preload(Some(&[bbox]));

        assert_eq!(stats.tiles_matched, 0);
        assert_eq!(stats.tiles_loaded, 0);
    }

    #[test]
    fn test_scan_tile_files() {
        let temp_dir = TempDir::new().unwrap();
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        create_test_tile(temp_dir.path(), "N36E139.hgt", 1000);

        // Create a non-tile file that should be ignored
        fs::write(temp_dir.path().join("readme.txt"), "not a tile").unwrap();

        let service = SrtmService::new(temp_dir.path(), 10);
        let files = service.scan_tile_files();

        assert_eq!(files.len(), 2);
        assert_eq!(files[0], "N35E138.hgt");
        assert_eq!(files[1], "N36E139.hgt");
    }

    #[test]
    fn test_scan_tile_files_deduplicates_zip() {
        let temp_dir = TempDir::new().unwrap();

        // Create both .hgt and .hgt.zip for same tile
        create_test_tile(temp_dir.path(), "N35E138.hgt", 500);
        let hgt_data = vec![0u8; SRTM3_SIZE];
        let zip_path = temp_dir.path().join("N35E138.hgt.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut zip_writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip_writer.start_file("N35E138.hgt", options).unwrap();
        zip_writer.write_all(&hgt_data).unwrap();
        zip_writer.finish().unwrap();

        let service = SrtmService::new(temp_dir.path(), 10);
        let files = service.scan_tile_files();

        // Should deduplicate to single entry
        assert_eq!(files.len(), 1);
        assert_eq!(files[0], "N35E138.hgt");
    }
}
