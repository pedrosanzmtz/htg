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

/// Little-endian 64-bit load at `pos`, zero-padded past the end of `src`.
#[inline(always)]
fn load64(src: &[u8], pos: usize) -> u64 {
    match src.get(pos..pos + 8) {
        Some(b) => u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        None => {
            let mut b = [0u8; 8];
            if let Some(tail) = src.get(pos..) {
                b[..tail.len()].copy_from_slice(tail);
            }
            u64::from_le_bytes(b)
        }
    }
}

/// Bit reader for [`decode_fast`]: refills only when a value might not fit,
/// and never re-reads the same bytes into the low bits.
struct FastBits<'a> {
    src: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl FastBits<'_> {
    /// After this at least 56 bits are buffered (zeros past the end).
    #[inline(always)]
    fn refill(&mut self) {
        self.buf |= load64(self.src, self.pos) << self.n;
        self.pos += ((63 - self.n) >> 3) as usize;
        self.n |= 56;
    }

    #[inline(always)]
    fn consume(&mut self, nbits: u32) {
        self.buf >>= nbits;
        self.n -= nbits;
    }

    /// True if more bits were consumed than the input holds.
    fn overrun(&self) -> bool {
        (self.pos * 8).saturating_sub(self.n as usize) > self.src.len() * 8
    }
}

/// [`decode`], faster: same results on every input, malformed ones included.
pub(crate) fn decode_fast(src: &[u8], res: &mut [i16]) -> bool {
    let mut br = FastBits {
        src,
        pos: 0,
        buf: 0,
        n: 0,
    };
    for g in res.chunks_mut(GROUP) {
        if br.n < 4 {
            br.refill();
        }
        let hd = (br.buf & 15) as u32;
        br.consume(4);
        if hd == 0 {
            g.fill(0);
            continue;
        }
        let k = hd - 1;
        if k > KMAX {
            return false;
        }
        let mask = (1u64 << k) - 1;
        // Bits a value that is not escaped can take.
        let need = QMAX + k;
        for e in g.iter_mut() {
            if br.n < need {
                br.refill();
            }
            let tz = br.buf.trailing_zeros();
            if tz < QMAX {
                let u = (u64::from(tz) << k) | ((br.buf >> (tz + 1)) & mask);
                br.consume(tz + 1 + k);
                if u > u64::from(u16::MAX) {
                    return false;
                }
                *e = unzigzag(u as u16);
            } else {
                if br.n < QMAX + 16 {
                    br.refill();
                }
                let u = ((br.buf >> QMAX) & 0xFFFF) as u16;
                br.consume(QMAX + 16);
                *e = unzigzag(u);
            }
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

    /// The fast decoder agrees with the reference on valid and damaged input.
    #[test]
    fn fast_decoder_matches_reference() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..3000 {
            let len = 1 + (next() % 1200) as usize;
            let spread = 1 << (next() % 16);
            let res: Vec<i16> = (0..len)
                .map(|_| match next() % 40 {
                    0 => next() as i16,
                    1..=8 => 0,
                    _ => ((next() % (2 * spread)) as i64 - spread as i64) as i16,
                })
                .collect();
            let mut enc = encode(&res);
            match case % 4 {
                1 if !enc.is_empty() => {
                    let i = (next() as usize) % enc.len();
                    enc[i] ^= 1 << (next() % 8);
                }
                2 => enc.truncate((next() as usize) % (enc.len() + 1)),
                3 => enc = (0..(next() % 64)).map(|_| next() as u8).collect(),
                _ => {}
            }
            let (mut a, mut b) = (vec![7i16; len], vec![7i16; len]);
            let (ra, rb) = (decode(&enc, &mut a), decode_fast(&enc, &mut b));
            assert_eq!(ra, rb, "case {case}: validity differs");
            if ra {
                assert_eq!(a, b, "case {case}");
            }
        }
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
