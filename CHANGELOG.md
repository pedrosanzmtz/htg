# Changelog

All notable changes to htg (crate `htg`, PyPI `srtm-rs`, Docker `htg-service`).
Releases before 0.5.0 are listed on the
[GitHub releases page](https://github.com/pedrosanzmtz/htg/releases).

## [Unreleased]

## [0.7.0] - 2026-12-04

### Added
- **Python: NumPy batch API** (#101). `get_elevations_batch_np(lats, lons)`
  and `get_elevations_batch_interpolated_np(lats, lons)` take arrays (or
  anything `numpy.asarray` accepts) and return int16 / float64 arrays,
  without building Python tuples. Points in one area: 48 ns per point
  instead of 92 ns with `get_elevations_batch` (Alps pack, warm). NumPy is
  an optional dependency (`pip install srtm-rs[numpy]`).
- Python tests (`htg-python/tests`), run in CI on Python 3.12 and 3.14.

### Changed
- **Lock-free chunk slots** (#100). Decoded pack chunks are read through a
  seqlock (a generation checked before and after reading) instead of
  `arc-swap` with reference-counted buffers; buffers come from a pool owned
  by the chunk cache and are recycled on eviction. Alps, warm: random
  lookups 181 → 150 ns, nearby interpolated 49 → 39 ns, 4 threads 60 → 52 ns,
  over-budget queries 6.7 → 6.1 µs. Random interpolated queries over a whole
  region are about 12% slower (241 → 269 ns). Evicted buffers are kept for
  reuse until the cache is dropped, so lowering the budget at run time does
  not return memory. The slot code is tested under Miri in CI.
- Python single-point calls (`get_elevation`, `get_elevation_interpolated`)
  no longer release the GIL: a warm lookup is far shorter than releasing
  and re-acquiring it. 10–33% faster per call; the first query of a tile
  holds the GIL while the tile is opened.

### Fixed
- Batch queries on packs no longer pay for a full extra lookup per point
  when everything is already decoded (a #98 regression: warm batches were up
  to 2× slower than a loop of single queries). The parallel-decode check now
  samples each window first.

## [0.6.0] - 2026-12-04

### Changed
- **One chunk budget for all packs, sized automatically** (#97).
  `HTG_CHUNK_CACHE_MB` and `SrtmServiceBuilder::chunk_cache_bytes` now set
  one budget shared by every pack instead of one per pack. The default
  holds every chunk of the loaded packs, capped at a quarter of available
  memory (the cgroup limit in a container) and at least 256 MB, instead of
  64 MB per pack. On the Alps pack from Python with default settings,
  random queries went from 26.5 µs (thrashing in 64 MB) to 1.0 µs
  (see BENCHMARKS.md; an earlier figure of 0.4 µs did not reproduce).
- Python: `SrtmService(..., chunk_cache_mb=None)` sets the budget.
- Pack chunk hits, misses, evictions, cached bytes and the budget are in
  `CacheStats` (Rust and Python) and `/stats`, which showed nothing for
  pack traffic before. `htg-service` logs the budget at startup and warns
  once a minute while the chunk cache is thrashing.
- New `htg::pack::ChunkCache`, `Pack::open_with_shared_cache`,
  `Pack::chunk_cache` and `Pack::decoded_bytes`.
- `CacheStats` has new public fields; code building it with a struct
  literal needs `..Default::default()`.
- **Faster warm queries on packs** (#95). Packs are now faster than `.hgt`
  files once warm (Alps, Intel N95, 1 thread): random 314 → 157 ns
  (`.hgt` 204), nearby interpolated 170 → 49 ns (`.hgt` 64). Changes:
  - one tile table across all packs, so a query no longer scans packs or
    reads the tile directory;
  - interpolation reads its four samples with one chunk lookup when they
    share a chunk;
  - decoded chunks are a single allocation (one fewer pointer hop);
  - exact integer floor/round instead of libm calls, which also speeds up
    interpolated `.hgt` queries by about 25%.
  Results are bit-identical to 0.5.0.
- **`htg pack` makes 32×32 chunks by default** (#96), down from 64×64.
  Packs are 2.9% larger (Alps: 70.0 → 72.0 MB) and the first query into an
  area is about 3 times faster (27.7 → 9.3 µs), as is each miss when the
  chunk budget is too small (27 → 7.6 µs). Warm speed is unchanged. Existing
  packs keep working; `--chunk 64` gives the old layout and `--chunk 16` a
  further 3x on first queries for about 8% more size.
- **Parallel decoding for batches and preload** (#98): batch queries (and
  GeoJSON position lists) decode the pack chunks each window of points needs
  on all cores before reading them; preload decodes only the chunks inside
  its bounding boxes, in parallel, and stops at the chunk budget
  (`PreloadStats.pack_chunks_loaded`, `pack_budget_reached`). htg-service runs
  POST `/elevation` on the blocking pool. Alps, 4 cores: preload
  1.33 s → 0.49 s; 200,000 random points cold 5.1 → 2.3 µs per point.
- **Faster chunk decoding** (#99): a Rice decoder that refills its bit
  buffer only when needed and an LS6 inverse that rebuilds two rows at once,
  decoding straight into the chunk buffer. First queries and cache misses
  are 9–13% faster (Alps, 32×32: 8.9 → 7.8 µs per new chunk). Same results
  on every input; the previous decoder stays as the reference in tests and
  in the writer's round-trip check.
- CRC-32C uses the CPU's CRC instruction (SSE4.2 or ARMv8 CRC) with a
  slicing-by-8 fallback, so opening tiles and `htg verify` are faster.

## [0.5.0] - 2026-12-04

### Added
- **Compressed `.htgpack` region packs** (#87). One file per region, lossless,
  served before `.hgt` files and memory-mapped in place.
  - Alps, 25 SRTM1 tiles: 648 MB raw, 215 MB as `.hgt.zip`, **70 MB packed**.
    On 107 sample tiles the pack is 12.4x smaller than raw.
  - Every pack is checked bit-for-bit while it is written, and `htg verify`
    can check it again against the source tiles.
  - New CLI commands: `htg pack`, `htg unpack`, `htg verify` and
    `htg info <file>.htgpack`.
  - New settings: `HTG_PACK` (more packs) and `HTG_CHUNK_CACHE_MB`
    (decoded-chunk budget per pack, default 64 MB).
  - How it works: [docs/compression-study.md](docs/compression-study.md).
    Format spec: [docs/htgpack-format.md](docs/htgpack-format.md).
- Python 3.14 wheels (#91).

### Changed
- **Faster warm queries** (#86). Cached tiles are now read through a
  lock-free table instead of a cache lookup on every query. On an Intel N95:
  - single nearest query: 169 → 49 ns;
  - single interpolated query: 162 → 62 ns;
  - 4 threads: 159 → 21 ns per query (about 48 million queries per second),
    because threads no longer contend on the cache.
- Dependency updates (#91): PyO3 0.30, geojson 1.0, axum 0.8, zip 9,
  reqwest 0.13, thiserror 2. The Docker image builds with Rust 1.100.

### Fixed
- **SRTM3 auto-download** (#85) picked the ArduPilot folder from five rough
  bounding boxes and got about 930 of 14,301 tiles wrong. The folder now comes
  from an exact table generated from the server's listings, covering all nine
  folders (including Antarctic, Arctic, Islands and Misc). Coordinates with
  no tile return `None` instead of a URL that 404s.
- Docs: ArduPilot SRTM1 URLs have no continent folder (#84).

### Breaking
- Functions in `htg::geojson` take and return geojson **1.0** types
  (`Geometry`, `GeometryValue`, `Position`). Callers using geojson 0.24 must
  upgrade it.

### Known limits
- A pack trades disk for RAM: a fully decoded SRTM1 tile takes about 14 MB.
  If queries roam over more tiles than `HTG_CHUNK_CACHE_MB` holds, most
  queries decode a chunk (26 µs instead of under 0.1 µs). Size the budget to
  the area you query.
- Batch queries go point by point when packs are loaded. Parallel decoding,
  a smaller rANS codec (about 7%) and a shared budget across packs are
  planned in #83.

[Unreleased]: https://github.com/pedrosanzmtz/htg/compare/v0.7.0...HEAD
[0.7.0]: https://github.com/pedrosanzmtz/htg/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/pedrosanzmtz/htg/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/pedrosanzmtz/htg/compare/v0.4.0...v0.5.0
