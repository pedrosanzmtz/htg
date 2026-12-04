use std::io::Write;

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use tempfile::TempDir;

const SRTM3_SAMPLES: usize = 1201;
const SRTM3_SIZE: usize = SRTM3_SAMPLES * SRTM3_SAMPLES * 2;

/// Create a synthetic SRTM3 tile with a simple elevation gradient.
fn create_tile(dir: &std::path::Path, filename: &str) {
    let mut data = vec![0u8; SRTM3_SIZE];
    for row in 0..SRTM3_SAMPLES {
        for col in 0..SRTM3_SAMPLES {
            let elev = ((row + col) % 4000) as i16;
            let offset = (row * SRTM3_SAMPLES + col) * 2;
            let bytes = elev.to_be_bytes();
            data[offset] = bytes[0];
            data[offset + 1] = bytes[1];
        }
    }
    let path = dir.join(filename);
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(&data).unwrap();
}

fn bench_single_nearest(c: &mut Criterion) {
    let tmp = TempDir::new().unwrap();
    create_tile(tmp.path(), "N35E138.hgt");
    let service = htg::SrtmService::new(tmp.path(), 10);

    // Warm the cache
    let _ = service.get_elevation(35.5, 138.5);

    c.bench_function("single_nearest_cached", |b| {
        b.iter(|| {
            black_box(
                service
                    .get_elevation(black_box(35.3606), black_box(138.7274))
                    .unwrap(),
            );
        });
    });
}

fn bench_single_interpolated(c: &mut Criterion) {
    let tmp = TempDir::new().unwrap();
    create_tile(tmp.path(), "N35E138.hgt");
    let service = htg::SrtmService::new(tmp.path(), 10);

    // Warm the cache
    let _ = service.get_elevation(35.5, 138.5);

    c.bench_function("single_interpolated_cached", |b| {
        b.iter(|| {
            black_box(
                service
                    .get_elevation_interpolated(black_box(35.3606), black_box(138.7274))
                    .unwrap(),
            );
        });
    });
}

fn bench_batch_same_tile(c: &mut Criterion) {
    let tmp = TempDir::new().unwrap();
    create_tile(tmp.path(), "N35E138.hgt");
    let service = htg::SrtmService::new(tmp.path(), 10);

    // Generate 1000 coords within the same tile
    let coords: Vec<(f64, f64)> = (0..1000)
        .map(|i| {
            let frac = i as f64 / 1000.0;
            (35.0 + frac * 0.99, 138.0 + frac * 0.99)
        })
        .collect();

    // Warm the cache
    let _ = service.get_elevation(35.5, 138.5);

    c.bench_function("batch_1000_same_tile", |b| {
        b.iter(|| {
            black_box(service.get_elevations_batch(black_box(&coords), 0));
        });
    });
}

fn bench_batch_multi_tile(c: &mut Criterion) {
    let tmp = TempDir::new().unwrap();
    create_tile(tmp.path(), "N35E138.hgt");
    create_tile(tmp.path(), "N36E138.hgt");
    create_tile(tmp.path(), "N35E139.hgt");
    let service = htg::SrtmService::new(tmp.path(), 10);

    // Generate 1000 coords spread across 3 tiles
    let coords: Vec<(f64, f64)> = (0..1000)
        .map(|i| match i % 3 {
            0 => (35.0 + (i as f64 / 3000.0) * 0.99, 138.5),
            1 => (36.0 + (i as f64 / 3000.0) * 0.99, 138.5),
            _ => (35.0 + (i as f64 / 3000.0) * 0.99, 139.5),
        })
        .collect();

    // Warm the cache
    let _ = service.get_elevation(35.5, 138.5);
    let _ = service.get_elevation(36.5, 138.5);
    let _ = service.get_elevation(35.5, 139.5);

    c.bench_function("batch_1000_multi_tile", |b| {
        b.iter(|| {
            black_box(service.get_elevations_batch(black_box(&coords), 0));
        });
    });
}

/// Warm single-point queries from several threads at once, over 4 tiles.
/// Reported time is per query (total wall time / total queries).
fn bench_parallel_nearest(c: &mut Criterion) {
    const THREADS: usize = 4;
    let tmp = TempDir::new().unwrap();
    for name in ["N35E138.hgt", "N35E139.hgt", "N36E138.hgt", "N36E139.hgt"] {
        create_tile(tmp.path(), name);
    }
    let service = htg::SrtmService::new(tmp.path(), 10);
    let points: Vec<(f64, f64)> = (0..1024)
        .map(|i| {
            let f = i as f64 / 1024.0;
            (35.0 + 1.99 * f, 138.0 + 1.99 * ((f * 7.3) % 1.0))
        })
        .collect();
    for &(lat, lon) in &points {
        let _ = service.get_elevation(lat, lon);
    }

    c.bench_function("parallel_4_threads_nearest_cached", |b| {
        b.iter_custom(|iters| {
            let per_thread = iters.div_ceil(THREADS as u64);
            let start = std::time::Instant::now();
            std::thread::scope(|s| {
                for t in 0..THREADS {
                    let service = &service;
                    let points = &points;
                    s.spawn(move || {
                        for i in 0..per_thread {
                            let (lat, lon) = points[(i as usize + t * 256) % points.len()];
                            black_box(service.get_elevation(lat, lon).unwrap());
                        }
                    });
                }
            });
            start.elapsed() * (iters as u32).max(1) / ((per_thread * THREADS as u64) as u32).max(1)
        });
    });
}

criterion_group!(
    benches,
    bench_single_nearest,
    bench_single_interpolated,
    bench_batch_same_tile,
    bench_batch_multi_tile,
    bench_parallel_nearest,
);
criterion_main!(benches);
