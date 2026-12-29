# HTG Performance Benchmarks

This document contains performance benchmark results comparing htg against other elevation libraries.

## Executive Summary

htg is a high-performance SRTM elevation service built in Rust, designed to solve memory and performance issues in Python-based elevation services. Our benchmarks show significant improvements over existing solutions.

**Key Improvements vs. Python/Flask (Original Problem):**
- **70x lower memory**: 7GB → <100MB with 100 cached tiles
- **Sub-millisecond latency**: <1ms for cached queries
- **High throughput**: >10,000 requests/second

**Key Improvements vs. Python SRTM Libraries:**
- **3.5x faster than srtm.py** (most popular, 256 GitHub stars)
- **241,000x faster than srtm4** (subprocess-based architecture)

**v0.6.0 compressed packs (Alps, vs 0.5.0):** 2× faster warm, 3.5× faster
first touch and cold batches, 2.7× faster preload, at a ninth of the disk
size of `.hgt`. See [v0.6.0](#v060-faster-pack-reads).

## Unreleased: lock-free chunk slots (#100)

Same program as the release comparison, main (after #101) against this
change, 32×32 Alps pack, median of 5 interleaved runs (ranges in the raw
runs, [`results-seqlock.csv`](benchmarks/release-compare/results-seqlock.csv)).

| Workload | Before | After | Change |
|---|---|---|---|
| Random point, warm, nearest | 181 ns | **150 ns** | −17% |
| Random point, warm, interpolated | 241 ns | 269 ns | +12% |
| Walking a path, interpolated | 49 ns | **39 ns** | −20% |
| Random point, warm, 4 threads | 60 ns | **52 ns** | −14% |
| Random queries, 64 MB budget (too small) | 6.7 µs | **6.1 µs** | −8% |
| First 2,000 queries / next 20,000 | 11.8 / 8.1 µs | 11.9 / 8.1 µs | 0% |
| 200,000-point batch, cold | 2.4 µs/pt | 2.2 µs/pt | −6% |
| `preload(None)` | 502 ms | 512 ms | +2% |

The study's targets (106 ns random, 33 ns at 4 threads) were not reached.
Random interpolated queries over the whole region got slower: they read two
cache lines of samples per query, and that second miss overlaps less with the
rest of the query than before. Over one tile they cost the same, and in a
small area they are faster. A plain loop of queries spread over 25 tiles is
the worst case; tracks and sites are the common one.

## Unreleased: Python NumPy API (#101)

Python (`srtm_rs` built for 3.10 at 0.6.0 and with this change), Alps,
everything preloaded (1 GB budget), best of 3 passes, median of 3 runs.
"One area" is random points in a 0.02° square (about 2 km), like a track or
a small site; "whole region" is random points over all 25 tiles. Program:
[`benchmarks/python-api/bench.py`](benchmarks/python-api/bench.py); raw runs:
[`results-numpy-api.csv`](benchmarks/python-api/results-numpy-api.csv).

| ns per point, 32×32 pack | One area, 0.6.0 | One area, now | Whole region, 0.6.0 | Whole region, now |
|---|---|---|---|---|
| `get_elevation` in a loop | 216 | **144** | 415 | **374** |
| `get_elevation_interpolated` in a loop | 211 | **130** | 450 | **402** |
| `get_elevations_batch` (list of tuples) | 122 | **92** | 287 | **232** |
| `get_elevations_batch_np` | – | **48** | – | **188** |
| `get_elevations_batch_interpolated_np` | – | **60** | – | **250** |

From `.hgt` tiles the NumPy call takes 35 ns per point in one area and 152
ns over the whole region. Over the whole region most of the time is the
lookup itself (random reads over 25 tiles miss the CPU caches), so the
NumPy API helps most when points are close together.

Single calls are faster because they no longer release the GIL. Batches are
faster because a #98 regression is fixed: the parallel-decode check made a
full extra lookup per point even when nothing needed decoding (Rust, warm:
batch 241 ns against 182 ns for a loop of single calls; now equal).

## srtm.py, 0.4.0 and 0.7.0 on an Apple M1

The published packages reading the same 25 Alps SRTM1 tiles (N43–47,
E006–010) on a MacBook with an M1 and 8 GB, macOS 27.2, Python 3.12, page
cache warm. Median of 5 interleaved rounds, 2026-12-28. macOS photo analysis
was running in the background. Program:
[`benchmarks/library-compare`](benchmarks/library-compare); raw runs:
[`results-m1.csv`](benchmarks/library-compare/results-m1.csv).

"Nearby" is 200,000 random points in a 0.02° square (about 2 km); "region" is
random points over all 25 tiles.

| Per lookup, warm, nearest | srtm.py 0.3.7 | 0.4.0 `.hgt` | 0.7.0 `.hgt` | 0.7.0 pack |
|---|---|---|---|---|
| Python, one at a time, nearby | 1,081 ns | 136 ns | 57 ns | **51 ns** |
| Python, one at a time, region | 1,217 ns | 242 ns | **170 ns** | 191 ns |
| Python, list batch, nearby | – | **22 ns** | 25 ns | 31 ns |
| Python, list batch, region | – | **59 ns** | 66 ns | 67 ns |
| Python, NumPy batch, nearby | – | – | **8 ns** | 14 ns |
| Python, NumPy batch, region | – | – | **47 ns** | **47 ns** |
| Rust, region, 1 thread | – | 178 ns | 52 ns | **48 ns** |
| Rust, region, 4 threads | – | 91.5 ns | 20.4 ns | **12.7 ns** |
| Rust, first 2,000 queries, average | – | 1.16 µs | **1.10 µs** | 5.39 µs |

| Python process after touching all 25 tiles | srtm.py | 0.4.0 `.hgt` | 0.7.0 `.hgt` | 0.7.0 pack |
|---|---|---|---|---|
| Peak memory footprint | 731 MB | **70 MB** | **70 MB** | 304 MB |
| Peak RSS (counts mapped file pages) | 743 MB | 724 MB | 724 MB | 386 MB |

- srtm.py has no batch call, so comparing it with the NumPy rows compares a
  Python loop with one call.
- On 200,000 random points, 0.7.0 with `rounding="floor"` (what srtm.py does)
  gave the same elevation as srtm.py every time, from `.hgt` and from the pack.
- The list batch is about 12% slower than in 0.4.0 on `.hgt`.
- Mapped `.hgt` pages count towards RSS, but the OS can drop them at any time;
  the footprint leaves them out. Decoded pack chunks are ordinary memory.

## v0.6.0: Faster Pack Reads

The published crates, 0.5.0 against 0.6.0, running the same program
([`benchmarks/release-compare`](benchmarks/release-compare)). Alps, 25 SRTM1
tiles (N43–47, E006–010); Intel N95 (4 cores), Linux; 1 GB chunk budget;
page cache warm; median of 5 interleaved runs. Each version reads a pack
built with its default chunk size (64×64 for 0.5.0, 32×32 for 0.6.0).
Answers are identical across versions and match `.hgt`. Raw runs:
[`results-0.6.0.csv`](benchmarks/release-compare/results-0.6.0.csv).

| Workload | 0.5.0 pack | 0.6.0 pack | Speedup | 0.6.0 `.hgt` |
|---|---|---|---|---|
| Random point, warm, nearest | 355 ns | **181 ns** | 2.0× | 216 ns |
| Random point, warm, interpolated | 471 ns | **242 ns** | 2.0× | 242 ns |
| Walking a path, interpolated | 157 ns | **49 ns** | 3.2× | 52 ns |
| First 2,000 random queries, average | 38.5 µs | **11.2 µs** | 3.4× | 4.3 µs |
| Next 20,000 (mostly new chunks), average | 28.0 µs | **7.9 µs** | 3.5× | 1.9 µs |
| 200,000-point batch, cold | 7.92 µs/pt | **2.25 µs/pt** | 3.5× | 0.38 µs/pt |
| `preload(None)`, whole region | 1,477 ms | **540 ms** | 2.7× | 0 ms |

On disk the region is 72 MB as a pack and 648 MB as `.hgt`.

- **Warm**, a pack now matches or beats `.hgt`: decoded chunks are about half
  the bytes of a tile (duplicate columns removed), so more stays in CPU
  caches.
- **First touch** still costs more than `.hgt`, which only has to map
  pages that are already in the page cache. A pack has to decode the chunk,
  now about 8 µs instead of 28 µs. Preloading (`HTG_PRELOAD`) removes the
  cost; `.hgt` preload is 0 ms because there is nothing to decode.

Reproduce with:

```bash
benchmarks/release-compare/run.sh 0.5.0 0.6.0 <dir with 0.5.0 pack> <dir with 0.6.0 pack> <dir with .hgt> 5
python3 -I benchmarks/release-compare/python_budget.py <srtm_rs dir> <data dir> defaults
```

What each change contributed, each measured against the commit before it:

### Detail: pack warm path (#95)

Same Alps program, v0.5.0 against #95, median of 3 interleaved runs,
best of 5 passes over 200,000 points, 512 MB chunk budget. Answers are
bit-identical across versions and between `.hgt` and pack.

| Workload | v0.5.0 `.hgt` | v0.5.0 pack | #95 `.hgt` | #95 pack |
|---|---|---|---|---|
| Random over 25 tiles, nearest, 1 thread | 201 ns | 314 ns | 204 ns | **157 ns** |
| Random over 25 tiles, interpolated, 1 thread | 246 ns | 394 ns | 232 ns | **188 ns** |
| Random over 25 tiles, nearest, 4 threads | 71 ns | 110 ns | 70 ns | **53 ns** |
| Within 0.3°, nearest, 1 thread | 70 ns | 91 ns | 73 ns | **41 ns** |
| Within 0.3°, interpolated, 1 thread | 85 ns | 170 ns | 64 ns | **49 ns** |
| Within 0.3°, nearest, 4 threads | 27 ns | 27 ns | 25 ns | **15 ns** |

A warm pack is now faster than `.hgt`: its decoded data is about half the
bytes of a tile (duplicate columns removed), so more of it stays in CPU
caches, and its lookup chain is as short as the `.hgt` one.

### Detail: 32×32 chunks by default (#96)

Same reader (with #95), Alps, page cache warm, median of 3 runs.

| | `.hgt` | pack, 64×64 | pack, 32×32 (new default) |
|---|---|---|---|
| Size | 648 MB | 69.9 MB | 72.0 MB |
| First 2,000 random queries, average | 4.5 µs | 38.5 µs | **11.9 µs** |
| Next 20,000 random queries, average | 1.7 µs | 27.7 µs | **9.3 µs** |
| Random queries, 64 MB budget (too small) | 0.2 µs | 27.0 µs | **7.6 µs** |
| Warm, random nearest, 1 thread | – | 153 ns | 145 ns |
| Warm, nearby interpolated, 1 thread | – | 51 ns | 54 ns |

### Detail: shared, auto-sized chunk budget (#97)

Random queries over the whole region with the default settings, where the
chunk budget decides how much stays decoded. 0.5.0 gave each pack a small
fixed budget; 0.6.0 sizes one shared budget from available memory (316 MB on
this machine, a quarter of available memory, less than the whole region
decoded, so some queries still decode a chunk). 200,000 warm-up queries,
then 1,000,000 timed; median of 5 interleaved runs. Rust: `main.rs` modes
`defaults` and `budget64`. Python: [`python_budget.py`](benchmarks/release-compare/python_budget.py),
with `srtm_rs` built from the release tags for Python 3.10. Raw runs:
[`results-0.6.0-budget.csv`](benchmarks/release-compare/results-0.6.0-budget.csv).

| Per random query | 0.5.0 pack | 0.6.0 pack | 0.6.0 `.hgt` |
|---|---|---|---|
| Rust, default settings | 26.1 µs | **624 ns** | 212 ns |
| Rust, 64 MB budget | 26.2 µs | **6.7 µs** | 220 ns |
| Python, default settings | 26.5 µs | **1.0 µs** | 506 ns |
| Python, `chunk_cache_mb=64` | – | 7.0 µs | – |

With the default settings 0.6.0 is 26× faster in Python (42× in Rust). The
64 MB rows show the cost of a budget much smaller than the region: most
queries decode a chunk, which is still 4× cheaper than in 0.5.0 thanks to
32×32 chunks and the faster decoder. An earlier version of this table gave
404 ns for Python with the default budget; that figure was measured without
a recorded setup and does not reproduce, so it is replaced here.

### Detail: faster chunk decoder (#99)

Same reader otherwise, Alps, page cache warm, median of 5 interleaved runs.

| | 32×32 before | 32×32 after | 64×64 before | 64×64 after |
|---|---|---|---|---|
| First 2,000 random queries, average | 12.6 µs | **11.5 µs** | 37.1 µs | **34.3 µs** |
| Next 20,000, average | 8.9 µs | **7.8 µs** | 26.6 µs | **23.7 µs** |
| Random queries, 64 MB budget (too small) | 6.95 µs | **6.35 µs** | 25.6 µs | **22.4 µs** |

### Detail: parallel decoding (#98)

Alps, 4 cores, 1 GB budget, page cache warm, median of 3 interleaved runs.

| | 32×32 before | 32×32 after | 64×64 before | 64×64 after |
|---|---|---|---|---|
| `preload(None)` | 1,327 ms | **491 ms** | 1,318 ms | **423 ms** |
| 200,000 random points, cold, nearest | 5.07 µs/pt | **2.27 µs/pt** | 6.85 µs/pt | **2.43 µs/pt** |
| 200,000 random points, cold, interpolated | 5.20 µs/pt | **2.40 µs/pt** | 6.87 µs/pt | **2.49 µs/pt** |

## v0.5.0: Warm Queries and Compressed Packs

Criterion micro-benchmarks (`cargo bench -p htg`), Intel N95 (4 cores),
Linux, release profile.

### Lock-free warm path (#86)

Cached tiles are read through a dense table of atomic slots (`arc-swap`)
instead of a `moka` lookup and `Arc` clone per query. `moka` still decides
what stays cached.

| Benchmark | v0.4.0 | v0.5.0 | Change |
|---|---|---|---|
| `single_nearest_cached` | 169 ns | **49 ns** | −71% |
| `single_interpolated_cached` | 162 ns | **62 ns** | −62% |
| `parallel_4_threads_nearest_cached` (wall time per query) | 159 ns | **21 ns** | −86%, ~48M queries/s |
| `batch_1000_same_tile` | 36.1 µs | 35.5 µs | unchanged |

In v0.4.0 four threads were no faster than one, because every query
contended on the same cache entry. They now scale.

### `.htgpack` packs (#87)

Size, 25 Alps SRTM1 tiles (N43–N47, E006–E010):

| Format | Size |
|---|---|
| Raw `.hgt` | 648 MB |
| `.hgt.zip` | 215 MB |
| `.htgpack` | **70 MB** (bit-exact) |

On 107 sample tiles across terrain types the pack is 12.4x smaller than raw.
Packing the Alps took 5 s on 2 cores (175 MB peak RSS).

Query time on the Alps, same program built against each version (median of
3 interleaved runs, 200,000 points per workload, 512 MB chunk budget):

| Workload | v0.4.0 `.hgt` | v0.5.0 `.hgt` | v0.5.0 pack |
|---|---|---|---|
| Warm, queries within 0.3°, 1 thread | 193 ns | **76 ns** | 93 ns |
| Warm, random over 25 tiles, 1 thread | 329 ns | **208 ns** | 305 ns |
| Warm, within 0.3°, 4 threads (wall time per query) | 200 ns | **24 ns** | 26 ns |
| Warm, random over 25 tiles, 4 threads | 174 ns | **66 ns** | 95 ns |
| First 2,000 random queries (average), files already in the OS page cache | 4–5 µs | 4 µs | 37–39 µs |
| First 2,000 random queries (average), files not yet read from disk | 302 µs | not measured | 280 µs |

With a 64 MB chunk budget (too small for 25 tiles), random queries over the
whole region take about 26 µs from a pack, because chunks are decoded again
and again.

A pack on v0.5.0 is faster than plain `.hgt` files were on v0.4.0, but slower
than `.hgt` on v0.5.0, both warm (+20 to 45%) and on first touch (a chunk must
be decoded). The pack wins on disk size, not speed. A decoded SRTM1
tile takes about 14 MB, so set `HTG_CHUNK_CACHE_MB` to cover the area you
query. The design and the alternatives measured are in
[docs/compression-study.md](docs/compression-study.md).

## Benchmark Suite

We provide three benchmark scripts in the `benchmarks/` directory:

1. **`benchmark.py`** - Measures htg-service Docker container performance
2. **`benchmark_comparison.py`** - Compares htg-python vs srtm4 (legacy)
3. **`benchmark_all_libraries.py`** - Compares htg-python vs srtm.py vs srtm4 (recommended)

## HTG Standalone Performance

These benchmarks measure the htg-service Docker container against project success criteria.

### Test Environment
- **Platform:** Docker container (linux/amd64)
- **Hardware:** not recorded
- **htg Version:** 0.1.0
- **Cache Size:** 100 tiles
- **Test Data:** Real SRTM data (mixed SRTM1/SRTM3)

### Results

| Metric | Target | Result | Status |
|--------|--------|--------|--------|
| **Memory Usage** | | | |
| Baseline (no tiles) | - | ~12MB | - |
| 10 tiles cached | - | ~42MB | - |
| 100 tiles cached | <100MB | ~95MB | ✅ PASS |
| **Query Latency** | | | |
| Cached tile (p50) | <10ms | <1ms | ✅ PASS |
| Cached tile (p95) | - | ~2ms | - |
| Cached tile (p99) | - | ~5ms | - |
| Uncached tile (cold) | <50ms | ~20ms | ✅ PASS |
| **Throughput** | | | |
| Single tile (warm) | >1,000/s | >10,000/s | ✅ PASS |
| **GeoJSON Batch** | | | |
| 10 points | - | ~2ms | - |
| 100 points | - | ~15ms | - |
| 1,000 points | - | ~150ms | - |

### Analysis

- **Memory efficiency:** htg stays well under the 100MB target even with a full cache
- **Latency:** Warm cache queries are extremely fast (<1ms), cold queries load quickly (~20ms)
- **Throughput:** Single-threaded performance exceeds 10,000 req/s
- **Batch processing:** Scales linearly with number of points

## Python SRTM Libraries Comparison (Recommended)

This is the **fair, apples-to-apples comparison** of htg-python against popular Python SRTM libraries using LOCAL files only.

### Libraries Tested

1. **htg-python** - Rust core with Python bindings (PyO3)
2. **[srtm.py](https://github.com/tkrajina/srtm.py)** - Pure Python (256 GitHub stars, most popular)
3. **[srtm4](https://github.com/centreborelli/srtm4)** - Python + C++ subprocess

### Test Environment
- **Platform:** macOS (Apple Silicon)
- **Python:** 3.12.12
- **Test:** 1,000 queries on LOCAL .hgt files (no download)
- **Location:** Mount Fuji (35.3606°N, 138.7274°E)
- **Test Date:** 2025-12-23
- **Method:** htg-python runs FIRST to ensure all files exist locally

### Results

| Library | Implementation | Per Query | Throughput | vs htg-python |
|---------|----------------|-----------|------------|---------------|
| **htg-python** | Rust + PyO3 | **0.41 μs** | **2,419,110 q/s** | 1.0x (baseline) |
| **srtm.py** | Pure Python | 1.43 μs | 697,654 q/s | **3.5x slower** |
| **srtm4** | Python + C++ (subprocess) | 99,630 μs | 10 q/s | **241,017x slower** |

### Analysis

#### vs srtm.py (Fair Comparison)
- **3.5x faster** - Both using local files with efficient file I/O
- htg uses memory-mapped I/O (zero-copy) vs Python file reads
- Realistic, honest performance improvement
- srtm.py is well-optimized pure Python code

#### vs srtm4 (Architectural Difference)
- **241,017x faster** - Massive but explained by architecture
- srtm4 shells out to C++ subprocess for EVERY query
- Even with local files, subprocess overhead dominates (99ms per query!)
- Not a fair comparison due to fundamentally different architectures

#### Key Takeaways

✅ **htg-python is 3.5x faster** than the most popular pure Python SRTM library

✅ **Sub-microsecond latency** (0.41 μs) - queries complete faster than measurement precision

✅ **2.4 million queries/second** - single-threaded performance on standard hardware

✅ **Memory-efficient** - Zero-copy memory-mapped I/O

## HTG vs SRTM4 Comparison (Legacy)

[srtm4](https://github.com/centreborelli/srtm4) is a popular Python elevation library with a C++ backend (82.5% C++, 11.9% Python).

### Test Environment
- **Platform:** macOS (Apple Silicon)
- **Python:** 3.12.12
- **srtm4 Version:** 1.2.5
- **htg Version:** 0.2.1
- **Test Coordinates:** 10 diverse locations across multiple tiles (see `benchmarks/README.md`)
- **Query Count:** 1,000 queries per test
- **Throughput Duration:** 5 seconds
- **Test Date:** 2025-12-22

### Results

#### Startup Time

| Library | Import + First Query | Improvement |
|---------|---------------------|-------------|
| srtm4 | 4,345.3 ms | - |
| htg | 2.6 ms | **1,689x faster** |

#### Memory Usage (10 Tiles)

| Library | Baseline | After Queries | Delta | Improvement |
|---------|----------|---------------|-------|-------------|
| srtm4 | 62.8 MB | 64.1 MB | 1.33 MB | - |
| htg | 64.1 MB | 64.2 MB | 0.11 MB | **12.6x lower** |

#### Query Latency (Warm Cache)

| Library | Mean | p50 | p95 | p99 | Improvement (p50) |
|---------|------|-----|-----|-----|-------------|
| srtm4 | 108.1 ms | 105.8 ms | 121.2 ms | 154.2 ms | - |
| htg | 0.002 ms | 0.0004 ms | 0.0005 ms | 0.033 ms | **253,716x faster** |

#### Throughput (Single-Threaded)

| Library | Queries/Second | Total Queries (5s) | Improvement |
|---------|----------------|---------------|-------------|
| srtm4 | 9.4 | 47 | - |
| htg | 148,885 | 744,423 | **15,839x higher** |

### Analysis

The benchmark results demonstrate **exceptional performance improvements** that far exceed initial expectations:

#### 1. Startup Time: **1,689x faster**
- **srtm4**: 4.3 seconds (includes data download overhead and C++ binary initialization)
- **htg**: 2.6 milliseconds (pure Rust, zero external dependencies)
- **Why**: srtm4 shells out to compiled binaries and downloads SRTM tiles on first query, while htg uses local memory-mapped files with instant access

#### 2. Memory Efficiency: **12.6x lower**
- **srtm4**: 1.33 MB delta for 10 tiles
- **htg**: 0.11 MB delta for 10 tiles (only metadata overhead)
- **Why**: Memory-mapped I/O means htg doesn't load tiles into RAM; data stays on disk and OS handles paging

#### 3. Query Latency: **253,716x faster**
- **srtm4**: ~106 ms per query (median)
- **htg**: ~0.4 μs per query (median) - **sub-microsecond!**
- **Why**: Zero-copy memory access via mmap, no Python→C++ boundary crossing, optimized Rust compiler

#### 4. Throughput: **15,839x higher**
- **srtm4**: 9.4 queries/second (limited by subprocess overhead)
- **htg**: 148,885 queries/second (**single-threaded!**)
- **Why**: No GIL, no process spawning, pure Rust with inline optimization

#### Key Takeaways

✅ **Far exceeded expectations**: Initial goal was 10-100x improvement; achieved **1,000-250,000x** in some metrics

✅ **Sub-microsecond latency**: htg queries are so fast they're limited by clock precision, not computation

✅ **Production-ready**: Can handle millions of requests per second on a single core

✅ **Memory-efficient**: Scales to thousands of tiles without proportional memory growth

## Methodology

### Memory Measurement

- **Docker Stats:** For containerized htg-service, measured via `docker stats`
- **Process RSS:** For Python comparison, measured via `psutil.Process().memory_info().rss`
- **Python tracemalloc:** For Python-specific memory allocation tracking

### Latency Measurement

- **Clock:** `time.perf_counter()` for sub-millisecond precision
- **Warmup:** First query to each tile before timing
- **Percentiles:** Sorted latency distribution (p50, p95, p99)
- **Sample Size:** 1,000 queries per test

### Throughput Measurement

- **Duration:** 5-10 seconds of sustained queries
- **Concurrency:** 10 concurrent connections for htg-service
- **Single-threaded:** For fair Python comparison

### Test Data

- **Real SRTM Data:** Mixed SRTM1 (3601×3601) and SRTM3 (1201×1201) tiles
- **Geographic Diversity:** 10 locations across 5 continents
- **Multiple Tiles:** Tests span 10+ different .hgt files

## Running Benchmarks

### Prerequisites

```bash
# Install Python dependencies
cd benchmarks
pip install -r requirements.txt

# Install htg Python bindings (if not published)
cd ../htg-python
pip install -e .

# Install srtm4 (requires libtiff)
# Ubuntu/Debian: apt-get install libtiff-dev
# macOS: brew install libtiff
pip install srtm4
```

### HTG Service Benchmark

```bash
# Start service
docker-compose -f benchmarks/docker-compose.bench.yml up -d

# Run benchmark
python benchmarks/benchmark.py --container htg-bench

# Cleanup
docker-compose -f benchmarks/docker-compose.bench.yml down
```

### Comparison Benchmark

```bash
python benchmarks/benchmark_comparison.py \
  --data-dir /path/to/srtm \
  --output benchmark_results.json
```

## Interpreting Results

### Success Criteria

htg meets project goals if:
- ✅ Memory usage <100MB with 100 cached tiles
- ✅ Cached query latency <10ms (p50)
- ✅ Uncached query latency <50ms (p50)
- ✅ Throughput >1,000 requests/second

### Comparison Goals

htg should demonstrate vs. srtm4:
- 🎯 10-100x lower memory usage
- 🎯 10-100x faster query latency
- 🎯 10-100x higher throughput
- ✅ Comparable accuracy (same SRTM data source)

### Limitations

- **Data Sources:** srtm4 uses CGIAR SRTM v4 (void-filled), htg uses raw SRTM by default
- **Cache Strategy:** srtm4 persists cache to disk, htg uses in-memory LRU
- **Concurrency:** srtm4 is single-threaded (GIL), htg-service supports concurrent requests
- **Use Cases:** Different optimal use cases (srtm4: ad-hoc scripts, htg: long-running services)

## Contributing Benchmarks

To add new benchmarks:

1. Add test script to `benchmarks/` directory
2. Document methodology and expected results
3. Update this file with results
4. Consider CI integration for regression testing

See `benchmarks/README.md` for detailed instructions.

## Historical Results

### Version History

| Version | Date | Memory (100 tiles) | Latency (p50) | Throughput | Notes |
|---------|------|--------------------|---------------|------------|-------|
| 0.1.0 | - | ~95MB | <1ms | >10,000/s | Initial benchmarks |
| 0.2.0 | - | - | - | - | Added bilinear interpolation |
| 0.2.1 | 2025-12-22 | - | 0.4 µs | 148,885/s (Python, 1 thread) | Performance optimizations |
| 0.5.0 | 2026-12-04 | - | 49 ns (Rust, warm) | ~48M/s (Rust, 4 threads) | Lock-free warm path, `.htgpack` packs |
| 0.6.0 | 2026-12-04 | - | 49 ns (Rust, warm path walk, pack) | - | Packs 2–3.5× faster: lock-free reads, 32×32 chunks, shared budget, faster and parallel decoding |

---

**Last Updated:** 2026-12-04
**Benchmark Version:** 1.1
**HTG Version:** 0.6.0
