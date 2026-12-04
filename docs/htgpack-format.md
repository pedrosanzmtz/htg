# `.htgpack` format, version 1.0

A pack is one read-only file holding many SRTM tiles. It is lossless: every
tile decodes to exactly the `.hgt` it was built from. Readers memory-map it and
decode only the chunks (32×32 by default) that queries touch.

On ArduPilot SRTM1 data a pack is about 12x smaller than raw `.hgt` and 3x
smaller than `.hgt.zip`. For example, 25 Alps tiles take 648 MB raw, 215 MB
zipped and 70 MB packed.

## File layout

All integers are little-endian. Offsets are absolute file positions.

```
+------------------------------+
| Header              64 bytes |
| Tile directory               |  n_lat x n_lon entries of 16 bytes
| Tile blocks                  |  one per tile present, in any order
| Metadata (optional)          |  UTF-8 JSON
| Trailer             16 bytes |  8 zero bytes, then the magic again
+------------------------------+
```

### Header

| Offset | Type | Field |
|---|---|---|
| 0 | 8 bytes | Magic `HTGPACK\0` |
| 8 | u16 | Major version (1). Readers refuse a major version they don't know. |
| 10 | u16 | Minor version (0). Minor versions only add things. |
| 12 | u32 | Required feature bits. Readers refuse a file with an unknown bit set. None defined yet. |
| 16 | u32 | Optional feature bits. Readers ignore unknown bits. None defined yet. |
| 20 | i16, i16 | `lat_min`, `lon_min`: south-west tile of the directory, in whole degrees |
| 24 | u16, u16 | `n_lat`, `n_lon`: directory size in tiles |
| 28 | u16 | Samples per tile edge: 3601 (SRTM1) or 1201 (SRTM3) |
| 30 | u8 | `chunk_log2`: 4 to 8 (`htg pack` default 5, i.e. 32×32 chunks; packs made by htg 0.5.0 use 6) |
| 31 | u8 | Reserved, 0 |
| 32 | u64 | Directory offset |
| 40 | u64 | Metadata offset, or 0 |
| 48 | u32 | Metadata length |
| 52 | u32 | Bit mask of codec ids used (bit `id` set) |
| 56 | u32 | Reserved, 0 |
| 60 | u32 | CRC-32C of bytes 0..60 |

### Tile directory

This is a dense grid, row by row from `lat_min` northwards. Entry
`(lat - lat_min) * n_lon + (lon - lon_min)` holds:

| Type | Field |
|---|---|
| u64 | Offset of the tile block, or 0 if the pack has no such tile |
| u32 | Length of the tile's head (header, mask, tables, index) |
| u32 | CRC-32C of the tile's head |

### Tile block

| Part | Size | Content |
|---|---|---|
| Tile header | 40 bytes | See below |
| Column mask | `ceil(samples / 8)` bytes, only if flag bit 0 is set | Bit `j` (byte `j/8`, bit `j%8`) set means column `j` is stored. A clear bit means column `j` equals column `j-1`. Bit 0 is always set. |
| Codec tables | `tables_len` bytes | Empty for the Rice codec |
| Chunk index | `(ncx * ncy + 1)` × u32 | Start of each chunk relative to the payload, row by row, then the payload length. Starts at 0 and never decreases. |
| Payload | `payload_len` bytes | Chunks back to back |

Tile header:

| Offset | Type | Field |
|---|---|---|
| 0 | u16 | `samples` (equals the pack's) |
| 2 | u16 | `unique_cols`: stored columns |
| 4 | u16, u16 | `ncx = ceil(unique_cols / C)`, `ncy = ceil(samples / C)` where `C = 2^chunk_log2` |
| 8 | u8 | Codec id (1 = Rice) |
| 9 | u8 | Predictor id (1 = LS6) |
| 10 | u8 | Flags (bit 0: column mask present) |
| 11 | u8 | Quantisation step (1 = lossless; the only value in v1) |
| 12 | 5 × i16 | Predictor coefficients (Q8 fixed point, \|c\| ≤ 2047) |
| 22 | 2 bytes | Reserved |
| 24 | u32 | `tables_len` |
| 28 | u32 | `payload_len` |
| 32 | u64 | Payload checksum: CRC-32C in the low 32 bits, 0 in the high 32 |

### Chunks

Chunk `(cx, cy)` covers stored columns `cx*C ..` and rows `cy*C ..`. Row 0 is
north, as in `.hgt`. Chunks on the east and south edges are narrower or shorter.
A chunk's byte length tells how it is stored:

| Length | Meaning |
|---|---|
| 0 | Every sample is 0 (open sea) |
| 2 | Every sample equals this i16 |
| other | Codec payload (writers pad a 0- or 2-byte payload with one zero byte) |

Each chunk decodes with no reference to any other chunk.

### Predictor 1: LS6

```
pred = N + ((c0*(W-N) + c1*(NW-N) + c2*(NE-N) + c3*(WW-N) + c4*(NN-N) + 128) >> 8)
```

Arithmetic is in i32 with an arithmetic right shift. The neighbours are:

- **First row of a chunk:** the first sample is predicted as 0, the others as W.
- **First column:** predicted as N.
- **Missing NE** (last column): use N.
- **Missing WW** (second column): use W.
- **Missing NN** (second row): use N.

The residual is `(value - pred)` truncated to i16, and decoding computes
`(pred + residual)` truncated to i16. Both wrap modulo 2^16, so every i16
grid, including the void value -32768, round-trips exactly.

### Codec 1: Rice

Residuals are zigzag-mapped (`(e << 1) ^ (e >> 15)`) and coded LSB-first in
groups of 32:

- **Group header (4 bits):** 0 means every residual in the group is 0.
  Otherwise the group's Rice parameter is `k = header - 1`, from 0 to 14.
- **Each value `u`:** `q = u >> k` is written as `q` zero bits and then a one
  bit, followed by the low `k` bits of `u`.
- **Escape:** if `q ≥ 20`, the value is written as 20 zero bits followed by
  `u` in 16 raw bits.

### Integrity

- The header CRC and each tile head's CRC are checked when the pack or the tile
  is first used.
- The payload CRC is checked by `htg verify` and `Pack::verify_tile`.
- Readers must return an error, never panic or read out of bounds, on any input.

## Versioning rules

New codecs and predictors get new ids and a minor version bump. Decoders are
never removed, so old packs stay readable. Anything that changes how existing
fields are read sets a required feature bit or bumps the major version.

## Building and using packs

```bash
htg pack ./srtm1-europe/ -o europe.htgpack --bbox 35,-10,60,30   # .hgt or .hgt.zip inputs
htg verify europe.htgpack --against ./srtm1-europe/            # bit-for-bit check
htg info europe.htgpack
htg unpack europe.htgpack -o ./restored/                        # original .hgt files
```

`SrtmService` (and so `htg-service`, the CLI and the Python bindings) opens
every `*.htgpack` in its data directory. More packs can be added with
`SrtmServiceBuilder::pack()` or `HTG_PACK`. Tiles in a pack are served before
`.hgt` / `.hgt.zip` files.

### Memory

Decoded chunks are kept up to one byte budget shared by all of a service's
packs (`HTG_CHUNK_CACHE_MB`, `SrtmServiceBuilder::chunk_cache_bytes`, Python
`chunk_cache_mb`). By default the budget holds every chunk of the loaded
packs, capped at a quarter of the memory available to the process (the
cgroup limit in a container), and at least 256 MB. A pack opened on its own
with `Pack::open` gets 64 MB; packs can share a `ChunkCache` with
`Pack::open_with_shared_cache`. A decoded SRTM1 tile takes about 14 MB after
duplicate columns are removed (2 KB per 32×32 chunk, about 6,800 chunks).

Size the budget to the area your queries actually cover. If queries fall all
over a region larger than the budget, most of them decode a chunk (about
8 µs each with 32×32 chunks, 26 µs with 64×64), which is far slower than
warm reads (under 200 ns). Smaller chunks also shrink the working set of
scattered queries, because each query keeps only one small chunk warm.
