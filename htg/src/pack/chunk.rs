//! Chunk payloads.
//!
//! A chunk's byte length, taken from the tile's chunk index, says how it is
//! stored: 0 bytes means every sample is 0 (open sea), 2 bytes is one i16
//! (little-endian) repeated over the chunk, anything else is a codec payload.

use super::{predict, rice};

/// Encode one chunk and append it to `out`.
pub(crate) fn encode(coeffs: [i16; 5], w: usize, h: usize, src: &[i16], out: &mut Vec<u8>) {
    let first = src[0];
    if src.iter().all(|&v| v == first) {
        if first != 0 {
            out.extend_from_slice(&first.to_le_bytes());
        }
        return;
    }
    let mut res = vec![0i16; w * h];
    predict::forward(coeffs, w, h, src, &mut res);
    let bytes = rice::encode(&res);
    out.extend_from_slice(&bytes);
    // Lengths 0 and 2 are reserved for constant chunks; pad (the decoder
    // ignores trailing bytes).
    if bytes.is_empty() || bytes.len() == 2 {
        out.push(0);
    }
}

/// Decode one chunk into `dst` (`w * h` samples). Returns `false` if the
/// payload is malformed.
pub(crate) fn decode(
    coeffs: [i16; 5],
    w: usize,
    h: usize,
    payload: &[u8],
    dst: &mut [i16],
    scratch: &mut Vec<i16>,
) -> bool {
    debug_assert_eq!(dst.len(), w * h);
    match payload.len() {
        0 => {
            dst.fill(0);
            true
        }
        2 => {
            dst.fill(i16::from_le_bytes([payload[0], payload[1]]));
            true
        }
        _ => {
            scratch.clear();
            scratch.resize(w * h, 0);
            if !rice::decode(payload, scratch) {
                return false;
            }
            predict::inverse(coeffs, w, h, scratch, dst);
            true
        }
    }
}

/// [`decode`] with the fast kernels, writing rows `stride` samples apart:
/// sample (y, x) goes to `dst[y * stride + x]`. Columns from `w` to `stride`
/// are left as they are. Same results as [`decode`] on every input.
pub(crate) fn decode_strided(
    coeffs: [i16; 5],
    w: usize,
    h: usize,
    stride: usize,
    payload: &[u8],
    dst: &mut [i16],
    scratch: &mut Vec<i16>,
) -> bool {
    if w == 0 || h == 0 {
        return true;
    }
    debug_assert!(stride >= w && dst.len() >= (h - 1) * stride + w);
    match payload.len() {
        0 | 2 => {
            let v = match payload {
                [a, b] => i16::from_le_bytes([*a, *b]),
                _ => 0,
            };
            for y in 0..h {
                dst[y * stride..y * stride + w].fill(v);
            }
            true
        }
        _ => {
            scratch.clear();
            scratch.resize(w * h, 0);
            if !rice::decode_fast(payload, scratch) {
                return false;
            }
            predict::inverse_fast(coeffs, w, h, stride, scratch, dst);
            true
        }
    }
}
