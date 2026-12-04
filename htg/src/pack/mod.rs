//! Compressed region packs (`.htgpack`).
//!
//! A pack holds many SRTM tiles in one memory-mapped, read-only file, about
//! 13 times smaller than raw `.hgt` and 3 times smaller than `.hgt.zip` on
//! ArduPilot SRTM1 data, and it is lossless. Queries return exactly what the
//! original `.hgt` files would.
//!
//! How a tile is stored:
//! 1. Columns that repeat their western neighbour over every row are stored
//!    once (ArduPilot SRTM1 tiles below 60° hold about 1,909 distinct columns
//!    out of 3,601).
//! 2. The remaining grid is cut into chunks (32×32 by default), each
//!    decodable on its own.
//! 3. Each chunk is coded with a per-tile least-squares linear predictor
//!    (LS6) and block-adaptive Rice coding. All-zero chunks take no bytes;
//!    constant chunks take two.
//!
//! [`SrtmService`](crate::SrtmService) opens every `*.htgpack` in its data
//! directory and serves those tiles before looking for `.hgt` files.
//!
//! ```ignore
//! use htg::pack::{encode_tile, Pack, PackWriter, DEFAULT_CHUNK_LOG2};
//!
//! let mut w = PackWriter::create("alps.htgpack", (45, 6), (47, 10), 3601, DEFAULT_CHUNK_LOG2)?;
//! w.add(&encode_tile(46, 7, 3601, &samples, DEFAULT_CHUNK_LOG2)?)?;
//! w.finish(None)?;
//!
//! let pack = Pack::open("alps.htgpack")?;
//! let h = pack.get_elevation(46.5, 7.9)?;
//! ```

mod bits;
mod chunk;
mod crc;
mod format;
mod predict;
mod read;
mod rice;
mod slots;
mod write;

pub(crate) use read::{decode_parallel, ChunkRef, TileInfo};
pub use read::{ChunkCache, Pack, PackStats, PackTileInfo, DEFAULT_CHUNK_CACHE_BYTES};
pub use write::{encode_tile, EncodedTile, PackWriter, DEFAULT_CHUNK_LOG2};

/// File extension of packs.
pub const PACK_EXTENSION: &str = "htgpack";

#[cfg(test)]
mod tests;
