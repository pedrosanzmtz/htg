"""Python lookup speed, memory and equality on the 25 Alps tiles; see run.sh.

usage: bench.py LIB DATA_DIR MODE [HGT_DIR]

LIB is srtm.py or htg. MODE is speed (CSV, best of 3 passes), mem (touches
every tile, measured from outside with time -l) or eq (htg with floor rounding
against srtm.py reading HGT_DIR; prints the number of mismatches)."""
import sys, time, random
lib, d, mode = sys.argv[1:4]
R = random.Random(5)
region = [(43+5*R.random(), 6+5*R.random()) for _ in range(200_000)]
local = [(45.5+.02*R.random(), 7.5+.02*R.random()) for _ in range(200_000)]
t0 = time.perf_counter()
if lib == "srtm.py":
    import srtm
    s = srtm.get_data(local_cache_dir=d); ver = "srtm.py"
else:
    import srtm_rs, importlib.metadata as m
    s = srtm_rs.SrtmService(d, 100); ver = "htg" + m.version("srtm-rs")
out = lambda k, v: print(f"{ver} {d.split('/')[-1]},{k},{v}")
if mode == "eq":
    import srtm
    p = srtm.get_data(local_cache_dir=sys.argv[4])
    a = [s.get_elevation(x, y, "floor") for x, y in region]
    b = [p.get_elevation(x, y) for x, y in region]
    out("floor_mismatches_vs_srtm.py", sum(x != y for x, y in zip(a, b))); sys.exit()
g = s.get_elevation
if mode == "mem":   # service style: touch all 25 tiles with 200k points; measured by time -l
    for x, y in region: g(x, y)
    out("mem_run", "ok"); sys.exit()
out("first_query_ms", f"{(g(45.51,7.51), (time.perf_counter()-t0)*1e3)[1]:.2f}")
t = time.perf_counter()
for i in range(25): g(43.5+i//5, 6.5+i%5)
out("first_touch_25_tiles_ms", f"{(time.perf_counter()-t)*1e3:.2f}")
for x, y in region: g(x, y)   # warm
def best(f, n):
    r = []
    for _ in range(3):
        t = time.perf_counter(); f(); r.append((time.perf_counter()-t)/n*1e9)
    return f"{min(r):.0f}"
def loop(p):
    for x, y in p: g(x, y)
for name, p in (("region", region), ("local", local)):
    for x, y in p: g(x, y)
    out(f"{name}_single_ns", best(lambda: loop(p), len(p)))
    if lib == "htg": out(f"{name}_listbatch_ns", best(lambda: s.get_elevations_batch(p), len(p)))
    if hasattr(s, "get_elevations_batch_np"):
        import numpy as np
        la, lo = np.array(p).T.copy()
        out(f"{name}_npbatch_ns", best(lambda: s.get_elevations_batch_np(la, lo), len(p)))
