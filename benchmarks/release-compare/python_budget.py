"""Random queries over the Alps through srtm-rs, with default settings or a
64 MB chunk budget (default mode works with any version; budget64 needs
chunk_cache_mb, added in 0.6.0). Same counts as main.rs: 200,000 warm-up
queries, then 1,000,000 timed.

usage: python3 -I python_budget.py MODULE_DIR DATA_DIR defaults|budget64

MODULE_DIR holds the srtm_rs extension to test (a wheel unpacked, or
libsrtm_rs.so from `cargo build --release -p htg-python` at a release tag,
renamed srtm_rs.so).
"""
import sys, time
sys.path.insert(0, sys.argv[1])
import srtm_rs
d, mode = sys.argv[2], sys.argv[3]
if mode == "defaults":
    s = srtm_rs.SrtmService(d, 100)
else:
    s = srtm_rs.SrtmService(d, 100, chunk_cache_mb=64)
x = 4242
def rnd():
    global x
    x ^= (x << 13) & 0xFFFFFFFFFFFFFFFF
    x ^= x >> 7
    x ^= (x << 17) & 0xFFFFFFFFFFFFFFFF
    return (x >> 11) / (1 << 53)
pts = [(43 + 5 * rnd(), 6 + 5 * rnd()) for _ in range(1_200_000)]
acc = 0
for la, lo in pts[:200_000]:
    acc += s.get_elevation(la, lo) or 0
t = time.perf_counter()
for la, lo in pts[200_000:]:
    acc += s.get_elevation(la, lo) or 0
ns = (time.perf_counter() - t) / 1_000_000 * 1e9
budget = getattr(s.cache_stats(), "pack_budget_bytes", "")
print(f"py_{mode}_random_ns,{ns:.0f},{acc},{budget}")
