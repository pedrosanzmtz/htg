"""Warm Python query costs: single calls, list batch, NumPy batch.

usage: python3 bench.py DATA_DIR [SPAN_DEG] [PKG_DIR ...]

DATA_DIR holds the Alps (.hgt tiles N43-47 E006-010, or their pack). SPAN_DEG
is the side of the square the random points fall in: 5 (default) is the
whole region, 0.02 one small area at 45.5N 7.5E. PKG_DIRs, if given, go first
on sys.path (to test a built srtm_rs or numpy that is not installed).
Prints CSV: metric,ns per point (best of 3).
"""
import sys, time
sys.path[:0] = sys.argv[3:]
import numpy as np, srtm_rs
s = srtm_rs.SrtmService(sys.argv[1], 100, chunk_cache_mb=1024)
s.preload()
rng = np.random.default_rng(5)
span = float(sys.argv[2]) if len(sys.argv) > 2 else 5.0
base = (43.0, 6.0) if span >= 1 else (45.5, 7.5)
lats = base[0] + span * rng.random(1_000_000); lons = base[1] + span * rng.random(1_000_000)
coords = list(zip(lats.tolist(), lons.tolist()))
s.get_elevations_batch(coords)  # warm
def per_pt(f, n):
    best = 1e9
    for _ in range(3):
        t = time.perf_counter(); f(); best = min(best, (time.perf_counter() - t) / n * 1e9)
    return best
la, lo = lats[:200_000].tolist(), lons[:200_000].tolist()
g, gi = s.get_elevation, s.get_elevation_interpolated
def singles():
    for a, b in zip(la, lo): g(a, b)
def singles_i():
    for a, b in zip(la, lo): gi(a, b)
print(f"single_nearest_ns,{per_pt(singles, 200_000):.0f}")
print(f"single_interp_ns,{per_pt(singles_i, 200_000):.0f}")
print(f"list_batch_ns,{per_pt(lambda: s.get_elevations_batch(coords), 1_000_000):.0f}")
print(f"list_batch_interp_ns,{per_pt(lambda: s.get_elevations_batch_interpolated(coords), 1_000_000):.0f}")
if hasattr(s, "get_elevations_batch_np"):
    a = s.get_elevations_batch_np(lats, lons); assert a.tolist() == s.get_elevations_batch(coords)
    print(f"np_batch_ns,{per_pt(lambda: s.get_elevations_batch_np(lats, lons), 1_000_000):.0f}")
    print(f"np_batch_interp_ns,{per_pt(lambda: s.get_elevations_batch_interpolated_np(lats, lons), 1_000_000):.0f}")
