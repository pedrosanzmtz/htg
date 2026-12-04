//! Exact replacements for `f64::floor` / `f64::round` on the query path.
//!
//! On baseline x86-64 (no SSE4.1) `floor` and `round` are calls into libm,
//! which sit between the address computation and the sample load. These
//! helpers use a truncating conversion and one comparison instead, and return
//! exactly what the libm versions return for every input the query path can
//! produce.

/// `x.floor() as i32`, for finite `x` with `|x| < 2^31`.
#[inline(always)]
pub(crate) fn floor_i32(x: f64) -> i32 {
    let t = x as i32; // truncates toward zero
    t - i32::from(f64::from(t) > x)
}

/// `x.floor() as usize`, for `x >= 0`.
#[inline(always)]
pub(crate) fn floor_pos(x: f64) -> usize {
    x as usize
}

/// `x.round() as usize` (half away from zero), for `0 <= x < 2^52`.
#[inline(always)]
pub(crate) fn round_pos(x: f64) -> usize {
    let t = x as usize;
    // `x - t` is exact for x < 2^52.
    t + usize::from(x - t as f64 >= 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_libm() {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let specials = [
            0.0,
            -0.0,
            0.5,
            0.49999999999999994,
            0.5000000000000001,
            1.0,
            1.5,
            2.5,
            3599.5,
            3600.0,
            3599.4999999999995,
            -1e-17,
            -1.0,
            -0.9999999999999999,
            -59.99999999999999,
            60.0,
            -60.0,
            179.99999999999997,
            -180.0,
            1e-300,
            -1e-300,
        ];
        for &x in &specials {
            assert_eq!(floor_i32(x), x.floor() as i32, "floor {x}");
            if x >= 0.0 {
                assert_eq!(floor_pos(x), x.floor() as usize, "floor_pos {x}");
                assert_eq!(round_pos(x), x.round() as usize, "round {x}");
            }
        }
        for _ in 0..2_000_000 {
            let u = (next() >> 11) as f64 / (1u64 << 53) as f64;
            let x = (u - 0.5) * 400.0;
            assert_eq!(floor_i32(x), x.floor() as i32);
            let y = u * 3600.0;
            assert_eq!(floor_pos(y), y.floor() as usize);
            assert_eq!(round_pos(y), y.round() as usize);
            // values straddling .5 and integers
            let k = (next() % 3601) as f64;
            for d in [-1e-12, 0.0, 1e-12, 0.5 - 1e-12, 0.5, 0.5 + 1e-12] {
                let z = k + d;
                if z >= 0.0 {
                    assert_eq!(round_pos(z), z.round() as usize);
                    assert_eq!(floor_pos(z), z.floor() as usize);
                }
                assert_eq!(floor_i32(z - 1800.0), (z - 1800.0).floor() as i32);
            }
        }
    }
}
