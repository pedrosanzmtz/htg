# Why `.htgpack` looks the way it does

A condensed version of the study behind the pack format (#83). It
measured how small ArduPilot's SRTM tiles can get without losing a single
sample, and how fast Rust can read them back. The format itself is
specified in [htgpack-format.md](htgpack-format.md).

All measurements are on an Intel N95 (4 cores). Sizes are from 31 sample
SRTM1 tiles chosen across terrain types (mountain, hills, plain, desert,
coast, polar), scaled to the whole 23,997-tile set where stated.

## Result

| Format | 31 tiles | vs raw | Whole set |
|---|---|---|---|
| Raw `.hgt` | 804 MB | 1x | 622 GB |
| `.hgt.zip` (what ArduPilot serves) | 190 MB | 4.2x | 105 GB |
| Pack, Rice codec (**shipped in 0.5.0**) | 64.7 MB | 12.4x | about 37 GB |
| Pack, rANS codec (planned) | 60.4 MB | 13.3x | about 34 GB |

A region the size of a continent's area of interest (10°×10°) comes to
roughly 160–290 MB with the Rice codec; 20°×20° to 0.5–1 GB. Real-world check: the 25 Alps
tiles are 70 MB packed against 215 MB zipped, and round-trip bit-exactly.

## Where the size goes

Each step below is measured on the same 31 tiles.

| Step | Size | Change |
|---|---|---|
| `.hgt.zip`: deflate over the whole tile | 190 MB | |
| Row differencing, then deflate, in 64×64 chunks | 149 MB | −21% |
| 2D predictor and an entropy coder made for residuals | 88 MB | −41% |
| **Remove duplicate columns**, least-squares (LS6) predictor | 60 MB | −31% |

Three ideas carry the result:

1. **Predict, then code the error.** Elevation is smooth, so each sample is
   predicted from its already-decoded neighbours (above, left, above-left…)
   with six weights fitted per tile (LS6). Only the small prediction errors
   are stored, with a coder built for small signed numbers. This roughly
   halves the zip size by itself.
2. **Duplicate columns.** ArduPilot's SRTM1 tiles were resampled so that
   roughly every other column exactly repeats its western neighbour (about
   1,909 distinct columns out of 3,601). No predictor tested recovers that,
   so the pack stores a bit mask and each distinct column once. Worth 31%
   on top of every codec.
3. **Chunking is nearly free.** Coding 64×64 chunks independently costs
   2.2% against coding whole tiles, and means a query decodes 8 KB, not
   26 MB. Chunks that are all zero (open sea) take 0 bytes; constant chunks
   take 2. That covers about 10% of chunks.

## Chunk size

| Chunk | Size vs 64×64 | First query into a cold chunk (Rice) | Memory per decoded chunk |
|---|---|---|---|
| 32×32 | +2.9% | 8 µs | 2 KB |
| **64×64** | 0 | 30 µs | 8 KB |
| 128×128 | −1.0% | 120 µs | 33 KB |
| Whole tile | −1.4% | 47 ms | 13.75 MB |

64×64 was the first default. From 0.6 the default is 32×32: with the Rice
codec it costs only 2.9% in size and cuts the first-query decode, and every
miss when the chunk budget is too small, by about 3 times. `--chunk 16`
gets within 1.5x of `.hgt` first-query time for about 11% more size. The
chunk size is stored per pack, so older packs keep working.

## Why Rice first, rANS later

| Entropy coder | Size vs rANS | Decode time per chunk | Code size |
|---|---|---|---|
| rANS with contexts | 0 | 46 µs | ~110-line decoder, tables |
| **Rice** | +7.2% | 28 µs | under 30-line decoder, no tables |
| zstd-19 (C library) | +7.3% | 19 µs | C build dependency in every wheel |

Rice is 7% larger but simpler and faster to decode, so it shipped first.
rANS is reserved as codec id 2 in the format, so existing packs stay valid
when it lands.

## What was rejected

- **General-purpose compressors (zstd, LZ4, deflate):** no smaller than
  Rice on the same residuals, and zstd needs a C library. The pure-Rust
  `ruzstd` was 4.4x slower than C zstd on small chunks.
- **Cloud-optimised GeoTIFF:** 118–134 MB on the 31 tiles against 60 MB.
  Fine for interchange; `htg unpack` gives GIS tools the original `.hgt`.
- **LERC:** larger than the zips on these tiles.
- **JPEG-XL / JPEG-LS:** no smaller, decode whole tiles, JPEG-XL takes
  0.3–0.7 s per tile.
- **Uncompressed direct blocks (GraphHopper-style):** about 2.1x larger than
  the pack but needing no decode. Possible later as a per-pack option for
  latency-critical sites.
- **Lossy ±1 m:** saves 37–40%, but turns gentle slopes into 3 m steps,
  which breaks slope and line-of-sight work, and cannot be undone once
  shipped. Not offered; lossless regions already fit in under 1 GB.

## Reading it fast in Rust

- **The cache structure mattered more than the codec.** A flat table of
  atomic pointers (`arc-swap`) instead of a general concurrent cache cut
  warm queries by about 60% and let them scale across threads. The same
  idea now serves plain `.hgt` tiles (0.5.0, #86): 169 → 49 ns per query,
  48 million queries per second on 4 threads.
- **Warm queries never touch the codec**, so codec choice only affects the
  first query into a chunk.
- **SIMD didn't pay.** The predictor is a serial chain (each sample needs
  its left neighbour); a scalar loop decoding two rows at once beat AVX2.
  One generic x86-64 build is enough; `-C target-cpu=native` made no
  measurable difference.
- **Zero-copy:** chunks are decoded straight from the memory map; opening a
  pack takes about 12 µs.

## Costs to know about

- Decoded chunks live in RAM: about 14 MB per fully touched SRTM1 tile.
  `HTG_CHUNK_CACHE_MB` bounds it per pack (default 64 MB). If queries roam
  over more area than the budget, most of them decode a chunk (about 26 µs
  instead of under 0.1 µs).
- A pack is slower than `.hgt` files on the same version: on the Alps,
  93 against 76 ns for nearby warm queries and 305 against 208 ns for
  random ones, and 37 µs against 4 µs for the first query into an area
  once the files are in the OS page cache. Full table in
  [BENCHMARKS.md](../BENCHMARKS.md).
