//! Release comparison benchmark: see run.sh. Each mode runs in a fresh
//! process: warm (preload, then 1M random queries and a path walk), first
//! (first-touch latency), warm4 (warm, 4 threads), batch (one cold 200k-point batch), preload,
//! defaults (random queries with default settings, so the default chunk
//! budget) and budget64 (random queries with a 64 MB chunk budget).
//! Region: the Alps, N43-47 E006-010 (25 SRTM1 tiles).
use std::time::Instant;
fn rng(seed: u64) -> impl FnMut() -> f64 {
    let mut s = seed;
    move || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; (s >> 11) as f64 / (1u64 << 53) as f64 }
}
fn pts(n: usize, seed: u64) -> Vec<(f64, f64)> {
    let mut r = rng(seed);
    (0..n).map(|_| (43.0 + 5.0 * r(), 6.0 + 5.0 * r())).collect()
}
fn svc(dir: &str) -> htg::SrtmService {
    let b = htg::SrtmService::builder(dir).cache_size(100).chunk_cache_bytes(1024 << 20);
    b.build()
}
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dir, mode) = (&a[1], a[2].as_str());
    let s = match mode {
        "defaults" => htg::SrtmService::new(dir, 100),
        "budget64" => {
            let b = htg::SrtmService::builder(dir).cache_size(100).chunk_cache_bytes(64 << 20);
            b.build()
        }
        _ => svc(dir),
    };
    match mode {
        "defaults" | "budget64" => {
            // Random queries over the region; the first 200,000 warm up
            // whatever the budget can hold.
            let p = pts(1_200_000, 11);
            let mut acc = 0i64;
            for &(la, lo) in &p[..200_000] { acc += s.get_elevation(la, lo).ok().flatten().unwrap_or(0) as i64; }
            let t = Instant::now();
            for &(la, lo) in &p[200_000..] { acc += s.get_elevation(la, lo).ok().flatten().unwrap_or(0) as i64; }
            println!("{mode}_random_ns,{:.0},{acc}", t.elapsed().as_nanos() as f64 / 1e6);
        }
        "warm" => {
            s.preload(None);
            let p = pts(1_000_000, 7);
            for &(la, lo) in &p[..200_000] { std::hint::black_box(s.get_elevation(la, lo).ok()); }
            let t = Instant::now(); let mut acc = 0i64;
            for &(la, lo) in &p { acc += s.get_elevation(la, lo).ok().flatten().unwrap_or(0) as i64; }
            println!("warm_nearest_ns,{:.0},{acc}", t.elapsed().as_nanos() as f64 / p.len() as f64);
            let t = Instant::now(); let mut acc = 0f64;
            for &(la, lo) in &p { acc += s.get_elevation_interpolated(la, lo).ok().flatten().unwrap_or(0.0); }
            println!("warm_interp_ns,{:.0},{}", t.elapsed().as_nanos() as f64 / p.len() as f64, acc as i64);
            // local: walk a 2 km path
            let (mut la, mut lo) = (45.5, 7.5); let t = Instant::now(); let mut acc = 0f64;
            for _ in 0..1_000_000 { la += 2e-8; lo += 3e-8; acc += s.get_elevation_interpolated(la, lo).ok().flatten().unwrap_or(0.0); }
            println!("warm_local_interp_ns,{:.0},{}", t.elapsed().as_nanos() as f64 / 1e6, acc as i64);
        }
        "warm4" => {
            // Random nearest queries on 4 threads, everything decoded.
            s.preload(None);
            let p = pts(1_000_000, 7);
            for &(la, lo) in &p[..200_000] { std::hint::black_box(s.get_elevation(la, lo).ok()); }
            let t = Instant::now();
            let acc: i64 = std::thread::scope(|sc| {
                let hs: Vec<_> = p.chunks(p.len() / 4).map(|part| {
                    let s = &s;
                    sc.spawn(move || part.iter().map(|&(la, lo)| s.get_elevation(la, lo).ok().flatten().unwrap_or(0) as i64).sum::<i64>())
                }).collect();
                hs.into_iter().map(|h| h.join().unwrap()).sum()
            });
            println!("warm4_nearest_ns,{:.1},{acc}", t.elapsed().as_nanos() as f64 / p.len() as f64);
        }
        "first" => {
            let p = pts(22_000, 99);
            let t = Instant::now(); let mut acc = 0i64;
            for &(la, lo) in &p[..2000] { acc += s.get_elevation(la, lo).ok().flatten().unwrap_or(0) as i64; }
            println!("first2000_us,{:.2},{acc}", t.elapsed().as_nanos() as f64 / 2000.0 / 1e3);
            let t = Instant::now();
            for &(la, lo) in &p[2000..] { acc += s.get_elevation(la, lo).ok().flatten().unwrap_or(0) as i64; }
            println!("next20000_us,{:.2},{acc}", t.elapsed().as_nanos() as f64 / 20000.0 / 1e3);
        }
        "batch" => {
            let p = pts(200_000, 4242);
            let t = Instant::now();
            let v: i64 = s.get_elevations_batch(&p, 0).iter().map(|&x| x as i64).sum();
            println!("cold_batch_us,{:.2},{v}", t.elapsed().as_nanos() as f64 / p.len() as f64 / 1e3);
        }
        "preload" => {
            let st = s.preload(None);
            println!("preload_ms,{},{}", st.elapsed_ms, st.tiles_loaded);
        }
        _ => unreachable!(),
    }
}
