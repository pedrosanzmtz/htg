#!/usr/bin/env bash
# srtm.py, htg 0.4.0 and htg 0.7.0 on the same 25 Alps SRTM1 tiles (macOS).
#
#   benchmarks/library-compare/run.sh WORK_DIR [ROUNDS] > results.csv
#
# The first run downloads the tiles (215 MB), installs the published packages
# (needs uv) and builds the Rust programs and a pack in WORK_DIR (about 1 GB
# plus build files). Timed runs go one at a time, versions interleaved.
# Prints CSV: suite,setup,metric,value. In setups, v04/v07 is the Python
# environment (srtm-rs 0.4.0 / 0.7.0; srtm.py is in v07).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"; cd "$1"; work=$PWD; rounds=${2:-5}

mkdir -p zips hgt pack
for la in 43 44 45 46 47; do for lo in 006 007 008 009 010; do
  t=N${la}E${lo}.hgt; [ -f "hgt/$t" ] || echo "$t"
done; done | xargs -P 6 -I{} sh -c \
  'curl -sSf --retry 3 -o zips/{}.zip https://terrain.ardupilot.org/SRTM1/{}.zip && unzip -qo zips/{}.zip -d hgt' >&2
[ -d v04 ] || { uv venv -q --python 3.12 v04; uv pip install -q --python v04/bin/python srtm-rs==0.4.0 numpy; } >&2
[ -d v07 ] || { uv venv -q --python 3.12 v07; uv pip install -q --python v07/bin/python srtm-rs==0.7.0 numpy srtm.py==0.3.7; } >&2
for v in 0.4.0 0.7.0; do
  mkdir -p "rel$v/src"
  cp "$here/../release-compare/main.rs" "rel$v/src/main.rs"
  # 0.4.0 has no packs, so no chunk budget to set.
  if [ $v = 0.4.0 ]; then
    sed 's/\.chunk_cache_bytes([^)]*)//' "$here/../release-compare/main.rs" > "rel$v/src/main.rs"
  fi
  printf '[package]\nname="relb"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nhtg="=%s"\n[profile.release]\nlto="fat"\ncodegen-units=1\n[workspace]\n' $v > "rel$v/Cargo.toml"
  (cd "rel$v" && cargo build -q --release) >&2
done
if [ ! -f pack/alps.htgpack ]; then
  (cd "$here/../.." && CARGO_TARGET_DIR="$work/clitarget" cargo build -q --release -p htg-cli) >&2
  clitarget/release/htg pack hgt -o pack/alps.htgpack >&2
  clitarget/release/htg verify pack/alps.htgpack --against hgt >&2
fi

cat hgt/* pack/* > /dev/null # warm the page cache
for _ in $(seq "$rounds"); do
  for c in "v07 srtm.py hgt" "v04 htg hgt" "v07 htg hgt" "v07 htg pack"; do
    read -r env lib data <<< "$c"
    "$env/bin/python" "$here/bench.py" "$lib" "$work/$data" speed | sed 's/^/py,/'
    /usr/bin/time -l "$env/bin/python" "$here/bench.py" "$lib" "$work/$data" mem 2>&1 | awk -v n="$c" \
      '/maximum resident/{printf "mem,%s,rss_mb,%.0f\n",n,$1/1e6}/peak memory foot/{printf "mem,%s,footprint_mb,%.0f\n",n,$1/1e6}'
  done
  for m in warm warm4 first; do
    rel0.4.0/target/release/relb hgt $m | sed 's/^/rust,0.4.0 hgt,/'
    rel0.7.0/target/release/relb hgt $m | sed 's/^/rust,0.7.0 hgt,/'
    rel0.7.0/target/release/relb pack $m | sed 's/^/rust,0.7.0 pack,/'
  done
done
for data in hgt pack; do
  v07/bin/python "$here/bench.py" htg "$work/$data" eq "$work/hgt" | sed 's/^/eq,/'
done
