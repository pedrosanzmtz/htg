#!/usr/bin/env bash
# Compare two published htg releases with the same program.
#
#   benchmarks/release-compare/run.sh OLD NEW OLD_DATA NEW_DATA [HGT_DIR] [RUNS]
#
# OLD/NEW are crates.io versions (e.g. 0.5.0 0.6.0). OLD_DATA/NEW_DATA are
# directories holding the pack each version should read (each built with that
# version's default chunk size); HGT_DIR, if given, holds the same tiles as
# .hgt and is read with NEW. Prints CSV: version,metric,value,checksum.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
old=$1 new=$2 old_data=$3 new_data=$4 hgt=${5:-} runs=${6:-5}
work=$(mktemp -d)
for v in "$old" "$new"; do
  mkdir -p "$work/$v/src"
  cp "$here/main.rs" "$work/$v/src/main.rs"
  cat > "$work/$v/Cargo.toml" <<TOML
[package]
name = "relb"
version = "0.1.0"
edition = "2021"
[dependencies]
htg = "=$v"
[profile.release]
lto = "fat"
codegen-units = 1
[workspace]
TOML
  (cd "$work/$v" && cargo build -q --release)
done
# Warm the page cache so every run starts from the same state.
cat "$old_data"/* "$new_data"/* ${hgt:+"$hgt"/*} > /dev/null
echo "version,metric,value,checksum"
for _ in $(seq "$runs"); do
  for m in warm warm4 first batch preload defaults budget64; do
    "$work/$old/target/release/relb" "$old_data" "$m" | sed "s/^/$old pack,/"
    "$work/$new/target/release/relb" "$new_data" "$m" | sed "s/^/$new pack,/"
    if [ -n "$hgt" ]; then
      "$work/$new/target/release/relb" "$hgt" "$m" | sed "s/^/$new .hgt,/"
    fi
  done
done
