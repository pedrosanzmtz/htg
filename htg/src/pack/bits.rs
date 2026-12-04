//! LSB-first bit writer and a bounds-checked bit reader.

/// Appends bits least-significant first.
#[derive(Default)]
pub(crate) struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    n: u32,
}

impl BitWriter {
    /// Append the low `nbits` (at most 32) bits of `v`.
    #[inline]
    pub(crate) fn put(&mut self, v: u32, nbits: u32) {
        debug_assert!(nbits <= 32);
        debug_assert!(nbits == 32 || u64::from(v) < (1u64 << nbits));
        self.buf |= u64::from(v) << self.n;
        self.n += nbits;
        while self.n >= 8 {
            self.out.push(self.buf as u8);
            self.buf >>= 8;
            self.n -= 8;
        }
    }

    /// `q` zero bits followed by a one bit.
    #[inline]
    pub(crate) fn put_unary(&mut self, mut q: u32) {
        while q >= 24 {
            self.put(0, 24);
            q -= 24;
        }
        self.put(1 << q, q + 1);
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push(self.buf as u8);
        }
        self.out
    }
}

/// Reads bits least-significant first.
///
/// Reading past the end yields zero bits instead of panicking; callers check
/// [`BitReader::overrun`] once decoding is done.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut r = BitReader {
            data,
            pos: 0,
            buf: 0,
            n: 0,
        };
        r.refill();
        r
    }

    /// After this call at least 56 bits are buffered.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        let word = match self.data.get(self.pos..self.pos + 8) {
            Some(b) => u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            None => {
                let mut b = [0u8; 8];
                if let Some(tail) = self.data.get(self.pos..) {
                    b[..tail.len()].copy_from_slice(tail);
                }
                u64::from_le_bytes(b)
            }
        };
        self.buf |= word << self.n;
        self.pos += ((63 - self.n) >> 3) as usize;
        self.n |= 56;
    }

    #[inline(always)]
    pub(crate) fn peek(&self) -> u64 {
        self.buf
    }

    #[inline(always)]
    pub(crate) fn consume(&mut self, nbits: u32) {
        debug_assert!(nbits <= self.n);
        self.buf >>= nbits;
        self.n -= nbits;
    }

    /// Read `nbits` (at most 32) bits. Needs a recent enough [`Self::refill`].
    #[inline(always)]
    pub(crate) fn get(&mut self, nbits: u32) -> u32 {
        let v = (self.buf & ((1u64 << nbits) - 1)) as u32;
        self.consume(nbits);
        v
    }

    /// True if more bits were consumed than the input holds.
    pub(crate) fn overrun(&self) -> bool {
        (self.pos * 8).saturating_sub(self.n as usize) > self.data.len() * 8
    }
}

#[inline(always)]
pub(crate) fn zigzag(e: i16) -> u16 {
    ((e << 1) ^ (e >> 15)) as u16
}

#[inline(always)]
pub(crate) fn unzigzag(u: u16) -> i16 {
    ((u >> 1) as i16) ^ -((u & 1) as i16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_bits() {
        let mut w = BitWriter::default();
        let vals: Vec<(u32, u32)> = (0..2000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) % (1 << (i % 17)), i % 17))
            .collect();
        for &(v, n) in &vals {
            w.put(v, n);
        }
        w.put_unary(70);
        w.put(5, 3);
        let b = w.finish();
        let mut r = BitReader::new(&b);
        for &(v, n) in &vals {
            r.refill();
            assert_eq!(r.get(n), v);
        }
        let mut q = 0;
        loop {
            r.refill();
            let tz = r.peek().trailing_zeros();
            if tz >= 24 {
                r.consume(24);
                q += 24;
            } else {
                r.consume(tz + 1);
                q += tz;
                break;
            }
        }
        assert_eq!(q, 70);
        r.refill();
        assert_eq!(r.get(3), 5);
        assert!(!r.overrun());
        r.refill();
        r.get(32);
        r.refill();
        r.get(32);
        assert!(r.overrun());
    }

    #[test]
    fn zigzag_roundtrip() {
        for e in [-32768i16, -1, 0, 1, 32767, -100, 100] {
            assert_eq!(unzigzag(zigzag(e)), e);
        }
        assert_eq!(zigzag(-1), 1);
        assert_eq!(zigzag(1), 2);
    }
}
