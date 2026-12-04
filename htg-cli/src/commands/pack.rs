//! `htg pack`, `htg unpack`, `htg verify` and pack info.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use anyhow::{bail, Context, Result};
use htg::filename::{coords_to_filename, filename_to_lat_lon};
use htg::pack::{encode_tile, Pack, PackWriter};
use indicatif::{ProgressBar, ProgressStyle};

/// A bounding box of tile corners: (south, west, north, east) in degrees.
#[derive(Clone, Copy, Debug)]
pub struct BBox {
    south: f64,
    west: f64,
    north: f64,
    east: f64,
}

impl std::str::FromStr for BBox {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let v: Vec<f64> = s
            .split(',')
            .map(|p| p.trim().parse::<f64>())
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| format!("bbox must be S,W,N,E: {e}"))?;
        let [south, west, north, east] = v[..] else {
            return Err("bbox must be S,W,N,E".into());
        };
        if south >= north || west >= east {
            return Err("bbox must have S < N and W < E".into());
        }
        Ok(BBox {
            south,
            west,
            north,
            east,
        })
    }
}

impl BBox {
    /// True if tile (lat, lon), covering [lat, lat+1) x [lon, lon+1), overlaps.
    fn overlaps(&self, lat: i32, lon: i32) -> bool {
        let (lat, lon) = (f64::from(lat), f64::from(lon));
        lat < self.north && lat + 1.0 > self.south && lon < self.east && lon + 1.0 > self.west
    }
}

struct Source {
    lat: i32,
    lon: i32,
    path: PathBuf,
}

fn tile_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let base = name.strip_suffix(".zip").unwrap_or(name);
    base.ends_with(".hgt").then(|| base.to_string())
}

/// Collect `.hgt` and `.hgt.zip` files from files and directories.
/// When a tile exists as both, the `.hgt` wins.
fn collect_sources(inputs: &[PathBuf], bbox: Option<BBox>) -> Result<Vec<Source>> {
    let mut files = Vec::new();
    for input in inputs {
        if input.is_dir() {
            for entry in
                std::fs::read_dir(input).with_context(|| format!("reading {}", input.display()))?
            {
                files.push(entry?.path());
            }
        } else if input.exists() {
            files.push(input.clone());
        } else {
            bail!("input not found: {}", input.display());
        }
    }
    let mut by_tile: std::collections::BTreeMap<(i32, i32), PathBuf> = Default::default();
    for path in files {
        let Some(name) = tile_name(&path) else {
            continue;
        };
        let Some((lat, lon)) = filename_to_lat_lon(&name) else {
            continue;
        };
        if bbox.is_some_and(|b| !b.overlaps(lat, lon)) {
            continue;
        }
        let is_zip = path.extension().is_some_and(|e| e == "zip");
        let keep_existing = by_tile
            .get(&(lat, lon))
            .is_some_and(|old| is_zip || old.extension().is_none_or(|e| e != "zip"));
        if !keep_existing {
            by_tile.insert((lat, lon), path);
        }
    }
    Ok(by_tile
        .into_iter()
        .map(|((lat, lon), path)| Source { lat, lon, path })
        .collect())
}

/// Read a tile from a `.hgt` or `.hgt.zip` file as big-endian samples.
fn read_tile_bytes(path: &Path) -> Result<Vec<u8>> {
    if path.extension().is_some_and(|e| e == "zip") {
        let file = std::fs::File::open(path)?;
        let mut zip =
            zip::ZipArchive::new(file).with_context(|| format!("opening {}", path.display()))?;
        for i in 0..zip.len() {
            let mut entry = zip.by_index(i)?;
            if entry.name().is_ok_and(|n| n.ends_with(".hgt")) {
                let mut bytes = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut bytes)?;
                return Ok(bytes);
            }
        }
        bail!("no .hgt inside {}", path.display());
    }
    Ok(std::fs::read(path)?)
}

fn samples_of(len: usize, path: &Path) -> Result<usize> {
    match len {
        25_934_402 => Ok(3601),
        2_884_802 => Ok(1201),
        _ => bail!("{}: {len} bytes is neither SRTM1 nor SRTM3", path.display()),
    }
}

fn decode_be(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_be_bytes(*b))
        .collect()
}

fn progress(len: usize, msg: &str) -> ProgressBar {
    let pb = ProgressBar::new(len as u64);
    pb.set_style(
        ProgressStyle::with_template("{msg} [{bar:40}] {pos}/{len} tiles ({eta})")
            .unwrap()
            .progress_chars("=> "),
    );
    pb.set_message(msg.to_string());
    pb
}

/// `htg pack`
pub fn pack(
    inputs: Vec<PathBuf>,
    output: PathBuf,
    bbox: Option<BBox>,
    chunk: usize,
    jobs: usize,
) -> Result<()> {
    let chunk_log2 = match chunk {
        16 => 4,
        32 => 5,
        64 => 6,
        128 => 7,
        256 => 8,
        _ => bail!("--chunk must be 16, 32, 64, 128 or 256"),
    };
    let sources = collect_sources(&inputs, bbox)?;
    if sources.is_empty() {
        bail!("no .hgt or .hgt.zip tiles found in the inputs");
    }
    let first = read_tile_bytes(&sources[0].path)?;
    let samples = samples_of(first.len(), &sources[0].path)?;
    drop(first);

    let lat_min = sources.iter().map(|s| s.lat).min().unwrap_or(0);
    let lat_max = sources.iter().map(|s| s.lat).max().unwrap_or(0);
    let lon_min = sources.iter().map(|s| s.lon).min().unwrap_or(0);
    let lon_max = sources.iter().map(|s| s.lon).max().unwrap_or(0);
    let mut writer = PackWriter::create(
        &output,
        (lat_min, lon_min),
        (lat_max, lon_max),
        samples,
        chunk_log2,
    )
    .with_context(|| format!("creating {}", output.display()))?;

    let jobs = jobs.max(1);
    let next = AtomicUsize::new(0);
    let pb = progress(sources.len(), "Packing");
    let mut raw_bytes = 0u64;
    let result: Result<()> = std::thread::scope(|s| {
        // Bounded, so at most a few encoded tiles wait in memory.
        let (tx, rx) = mpsc::sync_channel(jobs);
        for _ in 0..jobs {
            let tx = tx.clone();
            let (sources, next) = (&sources, &next);
            s.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(src) = sources.get(i) else { break };
                let encoded = (|| -> Result<(u64, htg::pack::EncodedTile)> {
                    let bytes = read_tile_bytes(&src.path)?;
                    let n = samples_of(bytes.len(), &src.path)?;
                    if n != samples {
                        bail!(
                            "{} has {n} samples per edge but the pack has {samples}; \
                             pack SRTM1 and SRTM3 separately",
                            src.path.display()
                        );
                    }
                    let tile = encode_tile(src.lat, src.lon, n, &decode_be(&bytes), chunk_log2)
                        .with_context(|| format!("encoding {}", src.path.display()))?;
                    Ok((bytes.len() as u64, tile))
                })();
                if tx.send(encoded).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for encoded in rx {
            let (raw, tile) = encoded?;
            writer.add(&tile)?;
            raw_bytes += raw;
            pb.inc(1);
        }
        Ok(())
    });
    result?;
    pb.finish_and_clear();

    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let meta = serde_json::json!({
        "tool": format!("htg-cli {}", env!("CARGO_PKG_VERSION")),
        "created_unix": created,
        "tiles": writer.tiles(),
        "samples": samples,
    });
    let tiles = writer.tiles();
    let size = writer.finish(Some(&meta.to_string()))?;
    println!(
        "Wrote {}: {tiles} tiles, {:.1} MB ({:.1}x smaller than raw .hgt, {:.1} MB)",
        output.display(),
        size as f64 / 1e6,
        raw_bytes as f64 / size.max(1) as f64,
        raw_bytes as f64 / 1e6,
    );
    Ok(())
}

/// `htg unpack`
pub fn unpack(pack_path: PathBuf, output: PathBuf, bbox: Option<BBox>) -> Result<()> {
    let pack = Pack::open(&pack_path)?;
    std::fs::create_dir_all(&output)?;
    let tiles: Vec<_> = pack
        .tiles()
        .into_iter()
        .filter(|&(lat, lon)| bbox.is_none_or(|b| b.overlaps(lat, lon)))
        .collect();
    let pb = progress(tiles.len(), "Unpacking");
    for &(lat, lon) in &tiles {
        let data = pack.decode_tile(lat, lon)?;
        let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_be_bytes()).collect();
        std::fs::write(output.join(coords_to_filename(lat, lon)), bytes)?;
        pb.inc(1);
    }
    pb.finish_and_clear();
    println!("Wrote {} tiles to {}", tiles.len(), output.display());
    Ok(())
}

/// `htg verify`
pub fn verify(pack_path: PathBuf, against: Option<PathBuf>) -> Result<()> {
    let pack = Pack::open(&pack_path)?;
    let tiles = pack.tiles();
    let pb = progress(tiles.len(), "Verifying");
    let mut failures = Vec::new();
    let mut compared = 0;
    for &(lat, lon) in &tiles {
        let name = coords_to_filename(lat, lon);
        if let Err(e) = pack.verify_tile(lat, lon) {
            failures.push(format!("{name}: {e}"));
        } else if let Some(dir) = &against {
            let hgt = dir.join(&name);
            let zip = dir.join(format!("{name}.zip"));
            let src = if hgt.exists() {
                Some(hgt)
            } else {
                zip.exists().then_some(zip)
            };
            if let Some(src) = src {
                let original = decode_be(&read_tile_bytes(&src)?);
                if pack.decode_tile(lat, lon)? != original {
                    failures.push(format!("{name}: differs from {}", src.display()));
                }
                compared += 1;
            }
        }
        pb.inc(1);
    }
    pb.finish_and_clear();
    if !failures.is_empty() {
        for f in &failures {
            eprintln!("FAIL {f}");
        }
        bail!(
            "{} of {} tiles failed verification",
            failures.len(),
            tiles.len()
        );
    }
    match against {
        Some(dir) => println!(
            "OK: {} tiles pass checksums; {compared} match the originals in {}",
            tiles.len(),
            dir.display()
        ),
        None => println!("OK: {} tiles pass checksums and decode", tiles.len()),
    }
    Ok(())
}

/// `htg info <file.htgpack>`
pub fn info(pack_path: &Path) -> Result<()> {
    let pack = Pack::open(pack_path)?;
    let tiles = pack.tiles();
    let raw = (pack.samples() * pack.samples() * 2) as u64 * tiles.len() as u64;
    println!("Pack:        {}", pack_path.display());
    println!(
        "Resolution:  {} ({}x{} samples per tile)",
        if pack.samples() == 3601 {
            "SRTM1"
        } else {
            "SRTM3"
        },
        pack.samples(),
        pack.samples()
    );
    println!("Tiles:       {}", tiles.len());
    if let (Some(first), Some(last)) = (tiles.first(), tiles.last()) {
        let lon_min = tiles.iter().map(|t| t.1).min().unwrap_or(first.1);
        let lon_max = tiles.iter().map(|t| t.1).max().unwrap_or(last.1);
        println!(
            "Coverage:    lat {} to {}, lon {} to {}",
            first.0,
            last.0 + 1,
            lon_min,
            lon_max + 1
        );
    }
    println!("Chunk size:  {}x{}", pack.chunk_size(), pack.chunk_size());
    println!(
        "File size:   {:.1} MB ({:.1}x smaller than {:.1} MB of raw .hgt)",
        pack.file_len() as f64 / 1e6,
        raw as f64 / pack.file_len().max(1) as f64,
        raw as f64 / 1e6
    );
    if let Some(meta) = pack.metadata() {
        println!("Metadata:    {meta}");
    }
    Ok(())
}
