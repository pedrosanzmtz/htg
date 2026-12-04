use std::path::{Path, PathBuf};
use std::sync::Arc;

use tempfile::TempDir;

use super::*;
use crate::filename::coords_to_filename;
use crate::SrtmTile;

const N: usize = 1201;

/// Deterministic pseudo-random generator for tests.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A synthetic SRTM3 tile with hills, a flat sea corner, duplicate columns
/// every third column, and a void first row.
fn synthetic_tile(seed: u64) -> Vec<i16> {
    let mut rng = Rng(seed | 1);
    let mut data = vec![0i16; N * N];
    for r in 0..N {
        for c in 0..N {
            let src_c = c - c % 3 * usize::from(c % 3 == 2);
            let (x, y) = (src_c as f64, r as f64);
            let h =
                800.0 + 600.0 * (x / 97.0).sin() * (y / 61.0).cos() + (x * y / 5000.0).sin() * 40.0;
            data[r * N + c] = if r > 900 && c < 300 { 0 } else { h as i16 };
        }
    }
    for c in 0..N {
        // Small deterministic noise that keeps the duplicate columns.
        let noise = (rng.next() % 5) as i16;
        for r in 1..N {
            if c % 3 != 2 {
                data[r * N + c] = data[r * N + c].wrapping_add(noise);
            } else {
                data[r * N + c] = data[r * N + c - 1];
            }
        }
    }
    data[..N].fill(crate::VOID_VALUE);
    data
}

fn write_hgt(dir: &Path, lat: i32, lon: i32, data: &[i16]) -> PathBuf {
    let path = dir.join(coords_to_filename(lat, lon));
    let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_be_bytes()).collect();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn build_pack(dir: &Path, tiles: &[((i32, i32), Vec<i16>)]) -> PathBuf {
    let path = dir.join("test.htgpack");
    let lat_min = tiles.iter().map(|t| t.0 .0).min().unwrap();
    let lat_max = tiles.iter().map(|t| t.0 .0).max().unwrap();
    let lon_min = tiles.iter().map(|t| t.0 .1).min().unwrap();
    let lon_max = tiles.iter().map(|t| t.0 .1).max().unwrap();
    let mut w = PackWriter::create(
        &path,
        (lat_min, lon_min),
        (lat_max, lon_max),
        N,
        DEFAULT_CHUNK_LOG2,
    )
    .unwrap();
    for ((lat, lon), data) in tiles {
        let enc = encode_tile(*lat, *lon, N, data, DEFAULT_CHUNK_LOG2).unwrap();
        w.add(&enc).unwrap();
    }
    w.finish(Some(r#"{"source":"test"}"#)).unwrap();
    path
}

type Tiles = Vec<((i32, i32), Vec<i16>)>;

fn fixture() -> (TempDir, PathBuf, Tiles) {
    let tmp = TempDir::new().unwrap();
    let tiles = vec![((45, 6), synthetic_tile(1)), ((46, 7), synthetic_tile(2))];
    for ((lat, lon), data) in &tiles {
        write_hgt(tmp.path(), *lat, *lon, data);
    }
    let pack = build_pack(tmp.path(), &tiles);
    (tmp, pack, tiles)
}

#[test]
fn decode_tile_is_lossless() {
    let (_tmp, path, tiles) = fixture();
    let pack = Pack::open(&path).unwrap();
    assert_eq!(pack.tiles(), vec![(45, 6), (46, 7)]);
    assert_eq!(pack.metadata(), Some(r#"{"source":"test"}"#));
    for ((lat, lon), data) in &tiles {
        assert_eq!(&pack.decode_tile(*lat, *lon).unwrap(), data);
        pack.verify_tile(*lat, *lon).unwrap();
        let info = pack.tile_info(*lat, *lon).unwrap();
        assert!(info.unique_cols < N, "duplicate columns should be removed");
    }
    // Much smaller than the raw tiles.
    assert!(pack.file_len() < (2 * N * N * 2 / 3) as u64);
    assert!(!pack.contains_tile(45, 7));
    assert!(pack.get_elevation(45.5, 7.5).is_err());
}

#[test]
fn queries_match_hgt_exactly() {
    let (tmp, path, tiles) = fixture();
    let pack = Pack::open_with_cache(&path, 256 * 1024).unwrap();
    let mut rng = Rng(42);
    for ((lat, lon), _) in &tiles {
        let tile = SrtmTile::from_file_with_coords(
            tmp.path().join(coords_to_filename(*lat, *lon)),
            *lat,
            *lon,
        )
        .unwrap();
        let void = |v: i16| (v != crate::VOID_VALUE).then_some(v);
        let mut points: Vec<(f64, f64)> = (0..20_000)
            .map(|_| (*lat as f64 + rng.unit(), *lon as f64 + rng.unit()))
            .collect();
        // Edges and corners.
        points.extend([
            (*lat as f64, *lon as f64),
            (*lat as f64 + 0.999_999_9, *lon as f64 + 0.999_999_9),
            (*lat as f64 + 0.5, *lon as f64),
        ]);
        for (la, lo) in points {
            assert_eq!(
                pack.get_elevation(la, lo).unwrap(),
                void(tile.get_elevation(la, lo).unwrap())
            );
            assert_eq!(
                pack.get_elevation_floor(la, lo).unwrap(),
                void(tile.get_elevation_floor(la, lo).unwrap())
            );
            let a = pack.get_elevation_interpolated(la, lo).unwrap();
            let b = tile.get_elevation_interpolated(la, lo).unwrap();
            assert_eq!(a.map(f64::to_bits), b.map(f64::to_bits), "{la},{lo}");
        }
    }
    let stats = pack.stats();
    assert!(stats.evictions > 0, "small budget should evict: {stats:?}");
    assert!(stats.cached_bytes <= stats.budget_bytes);
    pack.clear_cache();
    assert_eq!(pack.stats().cached_bytes, 0);
}

#[test]
fn concurrent_reads_with_eviction() {
    let (_tmp, path, tiles) = fixture();
    let pack = Pack::open_with_cache(&path, 64 * 1024).unwrap();
    let expected = &tiles[0].1;
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let pack = &pack;
            s.spawn(move || {
                let mut rng = Rng(t + 7);
                for _ in 0..5000 {
                    // Row 0 and column N-1 belong to the neighbouring tiles.
                    let (r, c) = (
                        1 + (rng.next() % (N as u64 - 1)) as usize,
                        (rng.next() % (N as u64 - 1)) as usize,
                    );
                    let lat = 45.0 + 1.0 - r as f64 / (N - 1) as f64;
                    let lon = 6.0 + c as f64 / (N - 1) as f64;
                    let want = expected[r * N + c];
                    let got = pack.get_elevation(lat, lon).unwrap();
                    assert_eq!(got, (want != crate::VOID_VALUE).then_some(want));
                }
            });
        }
    });
    assert!(pack.stats().cached_bytes <= 64 * 1024);
}

#[test]
fn corrupt_packs_never_panic() {
    let (tmp, path, _) = fixture();
    let original = std::fs::read(&path).unwrap();
    let mut rng = Rng(99);
    let bad = tmp.path().join("bad.htgpack");
    for round in 0..120 {
        let mut bytes = original.clone();
        let flips = 1 + (rng.next() % 8) as usize;
        for _ in 0..flips {
            // Bias half the flips into the header and directory.
            let pos = if round % 2 == 0 {
                (rng.next() % 200) as usize
            } else {
                (rng.next() % bytes.len() as u64) as usize
            };
            bytes[pos] ^= 1 << (rng.next() % 8);
        }
        if round % 25 == 0 {
            bytes.truncate((rng.next() % bytes.len() as u64) as usize);
        }
        std::fs::write(&bad, &bytes).unwrap();
        let Ok(pack) = Pack::open(&bad) else { continue };
        for (lat, lon) in [(45, 6), (46, 7)] {
            let _ = pack.verify_tile(lat, lon);
            let _ = pack.decode_tile(lat, lon);
            for i in 0..200 {
                let f = i as f64 / 200.0;
                let _ = pack.get_elevation(lat as f64 + f, lon as f64 + (f * 7.0) % 1.0);
                let _ = pack.get_elevation_interpolated(lat as f64 + f, lon as f64 + f);
            }
        }
    }
}

#[test]
fn payload_corruption_is_caught_by_verify() {
    let (tmp, path, _) = fixture();
    let mut bytes = std::fs::read(&path).unwrap();
    let pack = Pack::open(&path).unwrap();
    let info = pack.tile_info(45, 6).unwrap();
    drop(pack);
    // Flip a byte near the end of the first tile's payload.
    let first_tile_end = 64 + 2 * 2 * 16 + info.stored_bytes as usize;
    bytes[first_tile_end - 10] ^= 0x40;
    let bad = tmp.path().join("bad.htgpack");
    std::fs::write(&bad, &bytes).unwrap();
    let pack = Pack::open(&bad).unwrap();
    assert!(pack.verify_tile(45, 6).is_err());
    pack.verify_tile(46, 7).unwrap();
}

#[test]
fn writer_rejects_bad_input() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("x.htgpack");
    assert!(encode_tile(0, 0, N, &[0; 10], DEFAULT_CHUNK_LOG2).is_err());
    assert!(encode_tile(0, 0, N, &vec![0; N * N], 3).is_err());
    let mut w = PackWriter::create(&path, (0, 0), (0, 0), N, DEFAULT_CHUNK_LOG2).unwrap();
    let enc = encode_tile(1, 0, N, &vec![0; N * N], DEFAULT_CHUNK_LOG2).unwrap();
    assert!(w.add(&enc).is_err(), "outside the bounding box");
    let enc = encode_tile(0, 0, N, &vec![0; N * N], DEFAULT_CHUNK_LOG2).unwrap();
    assert!(
        enc.len() < 20_000,
        "all-sea tile should be tiny: {}",
        enc.len()
    );
    w.add(&enc).unwrap();
    assert!(w.add(&enc).is_err(), "duplicate");
    w.finish(None).unwrap();
    let pack = Pack::open(&path).unwrap();
    assert_eq!(pack.get_elevation(0.5, 0.5).unwrap(), Some(0));
}

/// Round-trips real tiles when `HTG_PACK_TEST_DIR` points at a folder of
/// `.hgt` files (e.g. ArduPilot SRTM1). Run with `--release --ignored`.
#[test]
#[ignore]
fn real_tiles_roundtrip() {
    let Ok(dir) = std::env::var("HTG_PACK_TEST_DIR") else {
        eprintln!("HTG_PACK_TEST_DIR not set; skipping");
        return;
    };
    let tmp = TempDir::new().unwrap();
    let mut raw_total = 0u64;
    let mut packed_total = 0u64;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let Some((lat, lon)) = crate::filename::filename_to_lat_lon(&name) else {
            continue;
        };
        if !name.ends_with(".hgt") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let n = ((bytes.len() / 2) as f64).sqrt() as usize;
        let data: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_be_bytes(*b))
            .collect();
        let out = tmp.path().join("one.htgpack");
        let mut w =
            PackWriter::create(&out, (lat, lon), (lat, lon), n, DEFAULT_CHUNK_LOG2).unwrap();
        w.add(&encode_tile(lat, lon, n, &data, DEFAULT_CHUNK_LOG2).unwrap())
            .unwrap();
        let size = w.finish(None).unwrap();
        let pack = Pack::open(&out).unwrap();
        assert_eq!(pack.decode_tile(lat, lon).unwrap(), data, "{name}");
        raw_total += bytes.len() as u64;
        packed_total += size;
        eprintln!(
            "{name}: {:.2} MB -> {:.2} MB",
            bytes.len() as f64 / 1e6,
            size as f64 / 1e6
        );
    }
    if packed_total > 0 {
        eprintln!("total ratio {:.2}x", raw_total as f64 / packed_total as f64);
    }
}

#[test]
fn service_serves_pack_only_data_dir() {
    let (tmp, path, tiles) = fixture();
    let hgt_dir = TempDir::new().unwrap();
    for ((lat, lon), data) in &tiles {
        write_hgt(hgt_dir.path(), *lat, *lon, data);
    }
    let hgt_only = crate::SrtmService::new(hgt_dir.path(), 10);
    assert!(hgt_only.packs().is_empty());

    let pack_dir = TempDir::new().unwrap();
    std::fs::copy(&path, pack_dir.path().join("region.htgpack")).unwrap();
    std::fs::write(pack_dir.path().join("broken.htgpack"), b"not a pack").unwrap();
    let service = crate::SrtmService::new(pack_dir.path(), 10);
    assert_eq!(service.packs().len(), 1);
    assert_eq!(service.pack_errors().len(), 1);
    drop(tmp);

    let mut rng = Rng(5);
    let mut coords: Vec<(f64, f64)> = (0..2000)
        .map(|i| {
            let ((lat, lon), _) = &tiles[i % 2];
            (*lat as f64 + rng.unit(), *lon as f64 + rng.unit())
        })
        .collect();
    // Samples on and between chunk edges, and the tile edges, where
    // interpolation switches between one chunk lookup and four.
    let samples = service.packs()[0].samples();
    let m = (samples - 1) as f64;
    let chunk = service.packs()[0].chunk_size();
    let edges = [0, 1, chunk - 1, chunk, chunk + 1, samples - 2, samples - 1];
    for &((lat, lon), _) in &tiles {
        for &r in &edges {
            for &c in &edges {
                for d in [0.0, 0.25, 0.5] {
                    let la = lat as f64 + 1.0 - (r as f64 + d) / m;
                    let lo = lon as f64 + (c as f64 + d) / m;
                    if la >= lat as f64 && lo < (lon + 1) as f64 {
                        coords.push((la, lo));
                    }
                }
            }
        }
    }
    for &(lat, lon) in &coords {
        assert_eq!(
            service.get_elevation(lat, lon).unwrap(),
            hgt_only.get_elevation(lat, lon).unwrap()
        );
        assert_eq!(
            service.get_elevation_floor(lat, lon).unwrap(),
            hgt_only.get_elevation_floor(lat, lon).unwrap()
        );
        assert_eq!(
            service.get_elevation_interpolated(lat, lon).unwrap(),
            hgt_only.get_elevation_interpolated(lat, lon).unwrap()
        );
    }
    assert_eq!(
        service.get_elevations_batch(&coords, -1),
        hgt_only.get_elevations_batch(&coords, -1)
    );
    assert_eq!(
        service.get_elevations_batch_interpolated(&coords, -1.0),
        hgt_only.get_elevations_batch_interpolated(&coords, -1.0)
    );

    // Not in the pack and no .hgt: missing, not an error.
    assert_eq!(service.get_elevation(10.5, 10.5).unwrap(), None);
    assert!(service.get_elevation(75.0, 0.0).is_err());

    assert_eq!(
        service.scan_tile_files(),
        vec!["N45E006.hgt", "N46E007.hgt"]
    );
    let stats = service.preload(None);
    assert_eq!((stats.tiles_loaded, stats.tiles_failed), (2, 0));
    service.clear_cache();
    assert_eq!(service.packs()[0].stats().cached_bytes, 0);
}

#[test]
fn pack_takes_priority_over_hgt() {
    let (tmp, path, _) = fixture();
    // A different .hgt for a tile the pack also holds.
    write_hgt(tmp.path(), 45, 6, &vec![1234; N * N]);
    let with_pack = crate::SrtmServiceBuilder::new(tmp.path().join("empty"))
        .pack(&path)
        .chunk_cache_bytes(1 << 20);
    #[cfg(feature = "download")]
    let with_pack = with_pack.build().unwrap();
    #[cfg(not(feature = "download"))]
    let with_pack = with_pack.build();
    assert_eq!(with_pack.packs().len(), 1);
    assert_ne!(with_pack.get_elevation(45.5, 6.5).unwrap(), Some(1234));

    let service = crate::SrtmService::new(tmp.path(), 10);
    assert_eq!(service.packs().len(), 1, "discovered in the data dir");
    assert_ne!(service.get_elevation(45.5, 6.5).unwrap(), Some(1234));
}

#[test]
fn shared_cache_spans_packs() {
    let (_tmp, path, tiles) = fixture();
    let budget = 96 * 1024;
    let cache = ChunkCache::new(budget);
    let a = Pack::open_with_shared_cache(&path, cache.clone()).unwrap();
    let b = Pack::open_with_shared_cache(&path, cache.clone()).unwrap();
    let mut rng = Rng(9);
    for _ in 0..4000 {
        let ((lat, lon), _) = &tiles[0];
        let (la, lo) = (*lat as f64 + rng.unit(), *lon as f64 + rng.unit());
        assert_eq!(
            a.get_elevation(la, lo).unwrap(),
            b.get_elevation(la, lo).unwrap()
        );
    }
    let (sa, sb) = (a.stats(), b.stats());
    assert_eq!(sa.budget_bytes, budget as u64);
    assert!(sa.evictions + sb.evictions > 0, "{sa:?} {sb:?}");
    assert_eq!(
        cache.cached_bytes() as u64,
        sa.cached_bytes + sb.cached_bytes,
        "per-pack bytes add up to the shared total"
    );
    assert!(cache.cached_bytes() <= budget);

    // Dropping a pack takes its chunks out of the shared cache.
    drop(a);
    assert_eq!(cache.cached_bytes() as u64, sb.cached_bytes);
    b.clear_cache();
    assert_eq!(cache.cached_bytes(), 0);

    // Shrinking the budget evicts at once.
    for _ in 0..500 {
        let ((lat, lon), _) = &tiles[1];
        b.get_elevation(*lat as f64 + rng.unit(), *lon as f64 + rng.unit())
            .unwrap();
    }
    assert!(cache.cached_bytes() > 0);
    cache.set_budget_bytes(0);
    assert_eq!(cache.cached_bytes(), 0);
}

#[test]
fn decoded_bytes_covers_full_decode() {
    let (_tmp, path, tiles) = fixture();
    let pack = Pack::open_with_cache(&path, usize::MAX).unwrap();
    for ((lat, lon), _) in &tiles {
        pack.preload_tile(*lat, *lon).unwrap();
    }
    assert_eq!(pack.stats().cached_bytes, pack.decoded_bytes());
}

#[test]
fn service_sizes_budget_and_reports_pack_stats() {
    let (_tmp, path, tiles) = fixture();
    let dir = TempDir::new().unwrap();
    std::fs::copy(&path, dir.path().join("region.htgpack")).unwrap();

    // Automatic budget: the packs are tiny, so it covers them fully.
    let service = crate::SrtmService::new(dir.path(), 10);
    let decoded = service.packs()[0].decoded_bytes();
    assert_eq!(service.cache_stats().pack_budget_bytes, decoded);
    let ((lat, lon), _) = &tiles[0];
    for i in 0..100 {
        let f = i as f64 / 100.0;
        service
            .get_elevation(*lat as f64 + f, *lon as f64 + f)
            .unwrap();
    }
    let stats = service.cache_stats();
    assert!(
        stats.pack_chunk_misses > 0 && stats.pack_chunk_hits > 0,
        "{stats:?}"
    );
    assert_eq!(stats.pack_chunk_evictions, 0);
    assert!(stats.pack_cached_bytes > 0);

    // Explicit budget, shared by every pack.
    let small = crate::SrtmServiceBuilder::new(dir.path())
        .pack(&path)
        .chunk_cache_bytes(1 << 20)
        .build();
    #[cfg(feature = "download")]
    let small = small.unwrap();
    assert_eq!(small.packs().len(), 2);
    assert_eq!(small.cache_stats().pack_budget_bytes, 1 << 20);
    assert!(Arc::ptr_eq(
        small.packs()[0].chunk_cache(),
        small.packs()[1].chunk_cache()
    ));

    // No packs: no budget reported.
    let empty = TempDir::new().unwrap();
    assert_eq!(
        crate::SrtmService::new(empty.path(), 10)
            .cache_stats()
            .pack_budget_bytes,
        0
    );
}

/// A service over the fixture pack with the given chunk budget, and one
/// over the same tiles as `.hgt` files.
fn pack_and_hgt_services(
    budget: usize,
) -> (
    TempDir,
    TempDir,
    crate::SrtmService,
    crate::SrtmService,
    Tiles,
) {
    let (tmp, path, tiles) = fixture();
    let hgt_dir = TempDir::new().unwrap();
    for ((lat, lon), data) in &tiles {
        write_hgt(hgt_dir.path(), *lat, *lon, data);
    }
    let pack_dir = TempDir::new().unwrap();
    std::fs::copy(&path, pack_dir.path().join("region.htgpack")).unwrap();
    drop(tmp);
    let packed = crate::SrtmServiceBuilder::new(pack_dir.path())
        .chunk_cache_bytes(budget)
        .build();
    #[cfg(feature = "download")]
    let packed = packed.unwrap();
    let hgt = crate::SrtmService::new(hgt_dir.path(), 10);
    (hgt_dir, pack_dir, packed, hgt, tiles)
}

#[test]
fn batches_match_hgt_with_parallel_decode() {
    // Small budget: windows are cut by bytes, chunks are evicted between
    // windows, and some reads decode on their own.
    for budget in [48 * 1024, 64 << 20] {
        let (_h, _p, packed, hgt, tiles) = pack_and_hgt_services(budget);
        let mut rng = Rng(77);
        let mut coords: Vec<(f64, f64)> = (0..20_000)
            .map(|i| {
                let ((lat, lon), _) = &tiles[i % 2];
                (*lat as f64 + rng.unit(), *lon as f64 + rng.unit())
            })
            .collect();
        coords.push((75.0, 0.0)); // out of range
        coords.push((10.5, 10.5)); // no tile
        assert_eq!(
            packed.get_elevations_batch(&coords, -1),
            hgt.get_elevations_batch(&coords, -1)
        );
        assert_eq!(
            packed.get_elevations_batch_floor(&coords, -1),
            hgt.get_elevations_batch_floor(&coords, -1)
        );
        let a = packed.get_elevations_batch_interpolated(&coords, -1.0);
        let b = hgt.get_elevations_batch_interpolated(&coords, -1.0);
        assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()));
        let s = packed.cache_stats();
        assert!(s.pack_cached_bytes <= s.pack_budget_bytes, "{s:?}");
    }
}

#[cfg(feature = "geojson")]
#[test]
fn geojson_on_pack_matches_hgt() {
    let (_h, _p, packed, hgt, tiles) = pack_and_hgt_services(64 << 20);
    let ((lat, lon), _) = tiles[0];
    let line: Vec<Vec<f64>> = (0..3000)
        .map(|i| {
            let f = i as f64 / 3000.0;
            vec![lon as f64 + f, lat as f64 + 1.0 - f]
        })
        .collect();
    let g = geojson::Geometry::new_line_string(line);
    let a = crate::geojson::add_elevations_to_geometry(&packed, g.clone()).unwrap();
    let b = crate::geojson::add_elevations_to_geometry(&hgt, g).unwrap();
    assert_eq!(a, b);
    assert!(packed.cache_stats().pack_chunk_misses > 0);
}

#[test]
fn preload_is_chunk_granular_and_respects_budget() {
    let (_h, _p, packed, _hgt, tiles) = pack_and_hgt_services(64 << 20);
    let ((lat, lon), _) = tiles[0];
    let total = packed.packs()[0].tile_info(lat, lon).unwrap().chunks as u64;
    let (la, lo) = (lat as f64, lon as f64);
    let bbox = crate::BoundingBox::new(la + 0.4, lo + 0.4, la + 0.6, lo + 0.6);
    let stats = packed.preload(Some(&[bbox]));
    assert_eq!(stats.tiles_loaded, 1, "{stats:?}");
    assert!(!stats.pack_budget_reached);
    assert!(
        stats.pack_chunks_loaded > 0 && stats.pack_chunks_loaded < total / 4,
        "{} of {total}",
        stats.pack_chunks_loaded
    );
    // Everything inside the box is now decoded.
    let misses = packed.cache_stats().pack_chunk_misses;
    let mut rng = Rng(3);
    for _ in 0..2000 {
        let (a, b) = (la + 0.4 + 0.2 * rng.unit(), lo + 0.4 + 0.2 * rng.unit());
        packed.get_elevation_interpolated(a, b).unwrap();
    }
    assert_eq!(packed.cache_stats().pack_chunk_misses, misses);

    // A budget smaller than the region: preload stops and says so.
    let (_h, _p, small, _hgt, _) = pack_and_hgt_services(256 * 1024);
    let stats = small.preload(None);
    assert!(stats.pack_budget_reached, "{stats:?}");
    assert!(stats.pack_chunks_loaded > 0);
    assert!(stats.tiles_loaded < 2);
    let s = small.cache_stats();
    assert!(s.pack_cached_bytes <= s.pack_budget_bytes);
}

/// Readers on several threads while a tiny budget makes chunks evict and
/// refill constantly: every answer must still match the `.hgt` tiles, so a
/// reader never accepts a chunk that was being replaced under it.
#[test]
fn concurrent_reads_with_constant_eviction_match_hgt() {
    // Room for 16 chunks of 32x32.
    let (_h, _p, packed, hgt, tiles) = pack_and_hgt_services(16 * 32 * 32 * 2);
    let mut rng = Rng(99);
    let coords: Vec<(f64, f64)> = (0..40_000)
        .map(|i| {
            let ((lat, lon), _) = &tiles[i % 2];
            (*lat as f64 + rng.unit(), *lon as f64 + rng.unit())
        })
        .collect();
    let want_n: Vec<_> = coords
        .iter()
        .map(|&(a, b)| hgt.get_elevation(a, b).unwrap())
        .collect();
    let want_i: Vec<_> = coords
        .iter()
        .map(|&(a, b)| {
            hgt.get_elevation_interpolated(a, b)
                .unwrap()
                .map(f64::to_bits)
        })
        .collect();
    std::thread::scope(|s| {
        for t in 0..4 {
            let (packed, coords, want_n, want_i) = (&packed, &coords, &want_n, &want_i);
            s.spawn(move || {
                // Each thread walks the points from a different start.
                let n = coords.len();
                for k in 0..n {
                    let i = (k + t * n / 4) % n;
                    let (a, b) = coords[i];
                    assert_eq!(packed.get_elevation(a, b).unwrap(), want_n[i], "point {i}");
                    let got = packed
                        .get_elevation_interpolated(a, b)
                        .unwrap()
                        .map(f64::to_bits);
                    assert_eq!(got, want_i[i], "point {i}");
                }
            });
        }
    });
    let s = packed.cache_stats();
    assert!(s.pack_chunk_evictions > 1000, "{s:?}");
    assert!(s.pack_cached_bytes <= s.pack_budget_bytes, "{s:?}");
}
