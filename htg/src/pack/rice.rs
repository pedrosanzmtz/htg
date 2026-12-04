//! Codec 1: block-adaptive Golomb-Rice coding of zigzagged residuals.
//!
//! Residuals are coded in groups of [`GROUP`]. Each group starts with a
//! 4-bit header: 0 means every residual in the group is zero, otherwise the
//! group's Rice parameter is `header - 1` (0 to 14). A value `u` is coded as
//! `u >> k` in unary (zeros, then a one) followed by the low `k` bits. If the
//! unary part would reach [`QMAX`], the value is written as [`QMAX`] zero bits
//! followed by 16 raw bits.

use super::bits::{unzigzag, zigzag, BitReader, BitWriter};

/// Residuals per Rice parameter.
pub(crate) const GROUP: usize = 32;
/// Unary length at which a value is escaped to 16 raw bits.
const QMAX: u32 = 20;
/// Largest Rice parameter.
const KMAX: u32 = 14;

#[inline]
fn cost(u: u32, k: u32) -> u32 {
    let q = u >> k;
    if q < QMAX {
        q + 1 + k
    } else {
        QMAX + 16
    }
}

/// Encode residuals.
pub(crate) fn encode(res: &[i16]) -> Vec<u8> {
    let mut bw = BitWriter::default();
    let mut us = [0u32; GROUP];
    for g in res.chunks(GROUP) {
        let us = &mut us[..g.len()];
        for (u, &e) in us.iter_mut().zip(g) {
            *u = u32::from(zigzag(e));
        }
        if us.iter().all(|&u| u == 0) {
            bw.put(0, 4);
            continue;
        }
        let (k, _) = (0..=KMAX)
            .map(|k| (k, us.iter().map(|&u| cost(u, k)).sum::<u32>()))
            .min_by_key(|&(_, c)| c)
            .unwrap_or((0, 0));
        bw.put(k + 1, 4);
        for &u in us.iter() {
            let q = u >> k;
            if q < QMAX {
                bw.put_unary(q);
                bw.put(u & ((1 << k) - 1), k);
            } else {
                bw.put(0, QMAX);
                bw.put(u, 16);
            }
        }
    }
    bw.finish()
}

/// Decode `res.len()` residuals. Returns `false` if the input is malformed.
pub(crate) fn decode(src: &[u8], res: &mut [i16]) -> bool {
    let mut br = BitReader::new(src);
    for g in res.chunks_mut(GROUP) {
        br.refill();
        let hd = br.get(4);
        if hd == 0 {
            g.fill(0);
            continue;
        }
        let k = hd - 1;
        if k > KMAX {
            return false;
        }
        for e in g.iter_mut() {
            br.refill();
            let tz = br.peek().trailing_zeros();
            let u = if tz < QMAX {
                br.consume(tz + 1);
                (tz << k) | br.get(k)
            } else {
                br.consume(QMAX);
                br.get(16)
            };
            if u > u32::from(u16::MAX) {
                return false;
            }
            *e = unzigzag(u as u16);
        }
    }
    !br.overrun()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut res: Vec<i16> = (0..5000)
            .map(|i: i32| ((i * 7919) % 61 - 30) as i16)
            .collect();
        res[10] = i16::MIN;
        res[11] = i16::MAX;
        res[100..164].fill(0);
        let enc = encode(&res);
        let mut out = vec![0; res.len()];
        assert!(decode(&enc, &mut out));
        assert_eq!(out, res);
    }

    #[test]
    fn truncated_input_is_rejected() {
        let res: Vec<i16> = (0..4096).map(|i: i32| (i % 50 - 25) as i16).collect();
        let enc = encode(&res);
        let mut out = vec![0; res.len()];
        assert!(!decode(&enc[..enc.len() / 2], &mut out));
        assert!(!decode(&[], &mut out));
    }
}
