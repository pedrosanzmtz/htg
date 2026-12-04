//! LS6: a chunk-local linear predictor with five per-tile coefficients.
//!
//! `pred = N + ((c0*(W-N) + c1*(NW-N) + c2*(NE-N) + c3*(WW-N) + c4*(NN-N) + 128) >> 8)`
//!
//! Each chunk is predicted on its own. On the first row a sample is predicted
//! from its west neighbour (the very first sample from 0); in the first column
//! from its north neighbour. Missing NE / WW / NN neighbours fall back to N, W
//! and N. Residuals wrap modulo 2^16, so every i16 grid, voids included,
//! round-trips exactly.

/// Coefficient magnitude limit (Q8 fixed point), so the sums fit in i32.
const COEFF_LIMIT: f64 = 2047.0;

#[inline(always)]
fn ls(c: &[i32; 5], w: i32, n: i32, nw: i32, ne: i32, ww: i32, nn: i32) -> i32 {
    n + ((c[0] * (w - n)
        + c[1] * (nw - n)
        + c[2] * (ne - n)
        + c[3] * (ww - n)
        + c[4] * (nn - n)
        + 128)
        >> 8)
}

fn widen(c: [i16; 5]) -> [i32; 5] {
    c.map(i32::from)
}

/// Residuals of a `w` x `h` chunk.
pub(crate) fn forward(coeffs: [i16; 5], w: usize, h: usize, src: &[i16], res: &mut [i16]) {
    debug_assert_eq!(src.len(), w * h);
    debug_assert_eq!(res.len(), w * h);
    let c = widen(coeffs);
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let v = i32::from(src[i]);
            let pred = if y == 0 {
                if x == 0 {
                    0
                } else {
                    i32::from(src[i - 1])
                }
            } else if x == 0 {
                i32::from(src[i - w])
            } else {
                let wv = i32::from(src[i - 1]);
                let n = i32::from(src[i - w]);
                let nw = i32::from(src[i - w - 1]);
                let ne = if x + 1 < w {
                    i32::from(src[i - w + 1])
                } else {
                    n
                };
                let ww = if x >= 2 { i32::from(src[i - 2]) } else { wv };
                let nn = if y >= 2 { i32::from(src[i - 2 * w]) } else { n };
                ls(&c, wv, n, nw, ne, ww, nn)
            };
            res[i] = (v - pred) as i16;
        }
    }
}

/// Rebuild a chunk from its residuals: the exact inverse of [`forward`].
pub(crate) fn inverse(coeffs: [i16; 5], w: usize, h: usize, res: &[i16], out: &mut [i16]) {
    debug_assert_eq!(res.len(), w * h);
    debug_assert_eq!(out.len(), w * h);
    if w == 0 || h == 0 {
        return;
    }
    let c = widen(coeffs);
    out[0] = res[0];
    for x in 1..w {
        out[x] = out[x - 1].wrapping_add(res[x]);
    }
    for y in 1..h {
        let (prev, cur) = out.split_at_mut(y * w);
        let nrow = &prev[(y - 1) * w..y * w];
        let nnrow = if y >= 2 {
            &prev[(y - 2) * w..(y - 1) * w]
        } else {
            nrow
        };
        let cur = &mut cur[..w];
        let r = &res[y * w..(y + 1) * w];
        cur[0] = nrow[0].wrapping_add(r[0]);
        let mut wv = i32::from(cur[0]);
        let mut ww = wv;
        for x in 1..w {
            let n = i32::from(nrow[x]);
            let ne = if x + 1 < w { i32::from(nrow[x + 1]) } else { n };
            let pred = ls(
                &c,
                wv,
                n,
                i32::from(nrow[x - 1]),
                ne,
                ww,
                i32::from(nnrow[x]),
            );
            let v = (pred + i32::from(r[x])) as i16;
            cur[x] = v;
            ww = wv;
            wv = i32::from(v);
        }
    }
}

/// Least-squares fit of the five coefficients (Q8) over a `w` x `h` grid.
pub(crate) fn fit(w: usize, h: usize, data: &[i16]) -> [i16; 5] {
    if w < 4 || h < 3 {
        return [256, 0, 0, 0, 0];
    }
    let mut ata = [[0f64; 5]; 5];
    let mut atb = [0f64; 5];
    // Every other row is plenty of data for five unknowns.
    let step = if h > 600 { 2 } else { 1 };
    for y in (2..h).step_by(step) {
        let row = &data[y * w..(y + 1) * w];
        let nrow = &data[(y - 1) * w..y * w];
        let nnrow = &data[(y - 2) * w..(y - 1) * w];
        for x in 2..w - 1 {
            let n = f64::from(nrow[x]);
            let f = [
                f64::from(row[x - 1]) - n,
                f64::from(nrow[x - 1]) - n,
                f64::from(nrow[x + 1]) - n,
                f64::from(row[x - 2]) - n,
                f64::from(nnrow[x]) - n,
            ];
            let t = f64::from(row[x]) - n;
            // Skip void neighbourhoods so they don't dominate the fit.
            if t.abs() > 4000.0 || f.iter().any(|v| v.abs() > 4000.0) {
                continue;
            }
            for i in 0..5 {
                atb[i] += f[i] * t;
                for j in 0..5 {
                    ata[i][j] += f[i] * f[j];
                }
            }
        }
    }
    // A small ridge term keeps flat tiles solvable.
    for (i, row) in ata.iter_mut().enumerate() {
        row[i] += 1e-3;
    }
    let sol = solve5(ata, atb);
    sol.map(|v| {
        let q = (v * 256.0).round();
        if q.is_finite() {
            q.clamp(-COEFF_LIMIT, COEFF_LIMIT) as i16
        } else {
            0
        }
    })
}

/// Gaussian elimination with partial pivoting.
fn solve5(mut a: [[f64; 5]; 5], mut b: [f64; 5]) -> [f64; 5] {
    for i in 0..5 {
        let p = (i..5)
            .max_by(|&r, &s| a[r][i].abs().total_cmp(&a[s][i].abs()))
            .unwrap_or(i);
        a.swap(i, p);
        b.swap(i, p);
        let d = a[i][i];
        if d.abs() < 1e-12 {
            continue;
        }
        for r in i + 1..5 {
            let f = a[r][i] / d;
            for c in i..5 {
                a[r][c] -= f * a[i][c];
            }
            b[r] -= f * b[i];
        }
    }
    let mut x = [0f64; 5];
    for i in (0..5).rev() {
        let mut s = b[i];
        for c in i + 1..5 {
            s -= a[i][c] * x[c];
        }
        x[i] = if a[i][i].abs() < 1e-12 {
            0.0
        } else {
            s / a[i][i]
        };
    }
    x
}

/// Rebuild sample (`y`, `x`) with every edge rule of [`inverse`].
///
/// # Safety
/// `y < h`, `x < w`; `res` holds `w * h` samples and `out` at least
/// `(h - 1) * stride + w`, with every sample this one depends on written.
#[inline(always)]
unsafe fn sample_any(
    c: &[i32; 5],
    w: usize,
    stride: usize,
    res: *const i16,
    out: *mut i16,
    y: usize,
    x: usize,
) {
    // SAFETY: the caller keeps (y, x) and its neighbours inside both buffers.
    unsafe {
        let r = *res.add(y * w + x);
        let o = out.add(y * stride + x);
        if y == 0 {
            *o = if x == 0 {
                r
            } else {
                (*o.sub(1)).wrapping_add(r)
            };
            return;
        }
        let nrow = out.add((y - 1) * stride);
        if x == 0 {
            *o = (*nrow).wrapping_add(r);
            return;
        }
        let n = i32::from(*nrow.add(x));
        let ne = if x + 1 < w {
            i32::from(*nrow.add(x + 1))
        } else {
            n
        };
        let wv = i32::from(*o.sub(1));
        let ww = if x >= 2 { i32::from(*o.sub(2)) } else { wv };
        let nn = if y >= 2 {
            i32::from(*out.add((y - 2) * stride + x))
        } else {
            n
        };
        let pred = ls(c, wv, n, i32::from(*nrow.add(x - 1)), ne, ww, nn);
        *o = (pred + i32::from(r)) as i16;
    }
}

/// [`inverse`], faster, writing rows `stride` samples apart.
///
/// Each sample depends on the one to its left, so a row is a serial chain.
/// This decodes two rows at once, the second two columns behind the first,
/// so the CPU overlaps the two chains. Results are identical to [`inverse`].
pub(crate) fn inverse_fast(
    coeffs: [i16; 5],
    w: usize,
    h: usize,
    stride: usize,
    res: &[i16],
    out: &mut [i16],
) {
    const K: usize = 2;
    const LAG: usize = 2 * (K - 1);
    if w == 0 || h == 0 {
        return;
    }
    assert!(stride >= w && res.len() >= w * h && out.len() >= (h - 1) * stride + w);
    let c = widen(coeffs);
    let (res, out) = (res.as_ptr(), out.as_mut_ptr());
    // SAFETY: every (y, x) below has y < h and x < w, checked by the assert,
    // and is visited after the samples it depends on (row above up to x + 1,
    // two rows above at x, same row before x).
    unsafe {
        let mut y = 0;
        // Rows 0 and 1 have no NN neighbour: plain row order.
        while y < h && y < 2 {
            for x in 0..w {
                sample_any(&c, w, stride, res, out, y, x);
            }
            y += 1;
        }
        while y + K <= h && w > LAG + 3 {
            // Ramp-up: the second row starts LAG columns late.
            for x in 0..=LAG {
                for j in 0..K {
                    if x >= 2 * j {
                        sample_any(&c, w, stride, res, out, y + j, x - 2 * j);
                    }
                }
            }
            let mut wv = [0i32; K];
            let mut ww = [0i32; K];
            for j in 0..K {
                let col = LAG - 2 * j;
                let o = out.add((y + j) * stride + col);
                wv[j] = i32::from(*o);
                ww[j] = if col >= 1 {
                    i32::from(*o.sub(1))
                } else {
                    wv[j]
                };
            }
            // Steady state: every row is at column >= 1 and has an NE sample.
            for x in LAG + 1..w - 1 {
                for j in 0..K {
                    let col = x - 2 * j;
                    let row = y + j;
                    let nrow = out.add((row - 1) * stride + col);
                    let n = i32::from(*nrow);
                    let pred = ls(
                        &c,
                        wv[j],
                        n,
                        i32::from(*nrow.sub(1)),
                        i32::from(*nrow.add(1)),
                        ww[j],
                        i32::from(*out.add((row - 2) * stride + col)),
                    );
                    let v = (pred + i32::from(*res.add(row * w + col))) as i16;
                    *out.add(row * stride + col) = v;
                    ww[j] = wv[j];
                    wv[j] = i32::from(v);
                }
            }
            // Ramp-down.
            for x in w - 1..w + LAG {
                for j in 0..K {
                    if x >= 2 * j && x - 2 * j < w {
                        sample_any(&c, w, stride, res, out, y + j, x - 2 * j);
                    }
                }
            }
            y += K;
        }
        while y < h {
            for x in 0..w {
                sample_any(&c, w, stride, res, out, y, x);
            }
            y += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terrain(w: usize, h: usize) -> Vec<i16> {
        (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f64, (i / w) as f64);
                (1000.0 + 300.0 * (x / 9.0).sin() * (y / 13.0).cos() + (i % 7) as f64) as i16
            })
            .collect()
    }

    #[test]
    fn roundtrip_shapes_and_extremes() {
        for (w, h) in [(1, 1), (1, 5), (5, 1), (2, 2), (64, 64), (37, 64), (64, 17)] {
            let mut src = terrain(w, h);
            if src.len() > 3 {
                src[1] = i16::MIN;
                src[2] = i16::MAX;
            }
            let c = fit(w, h, &src);
            for coeffs in [c, [2047, -2047, 2047, -2047, 2047], [0; 5]] {
                let mut res = vec![0; w * h];
                forward(coeffs, w, h, &src, &mut res);
                let mut out = vec![0; w * h];
                inverse(coeffs, w, h, &res, &mut out);
                assert_eq!(out, src, "{w}x{h} {coeffs:?}");
            }
        }
    }

    #[test]
    fn fit_is_sane_on_flat_data() {
        let flat = vec![5i16; 64 * 64];
        let c = fit(64, 64, &flat);
        assert!(c.iter().all(|v| v.abs() <= 2047));
    }

    #[test]
    fn fast_inverse_matches_reference() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let shapes = (1..=9).chain([31, 32, 33, 63, 64]);
        for w in shapes.clone() {
            for h in shapes.clone() {
                for t in 0..4 {
                    let coeffs: [i16; 5] = std::array::from_fn(|_| match t {
                        0 => 2047,
                        1 => -2047,
                        _ => (next() % 4095) as i16 - 2047,
                    });
                    let res: Vec<i16> = (0..w * h).map(|_| next() as i16).collect();
                    let mut want = vec![0i16; w * h];
                    inverse(coeffs, w, h, &res, &mut want);
                    let stride = w + (t % 2) * 3;
                    let mut got = vec![-1i16; (h - 1) * stride + w];
                    inverse_fast(coeffs, w, h, stride, &res, &mut got);
                    for y in 0..h {
                        assert_eq!(
                            &got[y * stride..y * stride + w],
                            &want[y * w..(y + 1) * w],
                            "w {w} h {h} t {t} row {y}"
                        );
                    }
                }
            }
        }
    }
}
