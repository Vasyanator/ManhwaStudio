//! The exact integral-image prefilter of the uniform-background search (explore-algo "Prefilter
//! replacing the FFT"): three NECESSARY conditions of the pool test, each a box sum, so every
//! position that could become a pool copy survives and the direct fit runs only on survivors.
//!
//! With `P = h·w`, `N = 3P`, `O` the window and `R` a rectangle of the template lying fully in
//! the outside mask (`|R|` pixels, own per-channel mean):
//! 1. `sig > FIT_SIG_MIN` implies `Σ_c sse0_c > FIT_SIG_MIN²·N`;
//! 2. `flat_max ≤ FLAT_MAX` implies, per rectangle and channel, `SS_R,c ≤ FLAT_MAX²·|R|`
//!    (the sum of squares about the rectangle's own mean is at most the one about the fitted
//!    background);
//! 3. `flat_std < FLAT_STD_MAX` implies `Σ_R Σ_c SS_R,c < FLAT_STD_MAX²·3·|outside|` over the
//!    disjoint rectangles (each own-mean sum of squares is at most its part of the pooled one).
//!
//! Integer parts are exact (u64 integral images, u128 products); only condition 3 divides, and
//! it is compared with a 1e-9 relative slack so rounding can never drop a true pool copy.

use super::ScanError;
use crate::constants::{FIT_SIG_MIN, FLAT_MAX, FLAT_STD_MAX, PREFILTER_MAX_RECTS};

/// A rectangle inside the template frame, template pixels (`x, y` top-left, `w × h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) w: usize,
    pub(crate) h: usize,
}

impl Rect {
    fn area(self) -> usize {
        self.w * self.h
    }
}

/// Chooses up to `PREFILTER_MAX_RECTS` disjoint rectangles inside `outside` (`w × h`,
/// row-major): first the frame strips (top and bottom rows that are entirely outside, then the
/// left and right columns entirely outside between them), then the largest remaining
/// all-outside rectangles. Empty when no pixel is outside.
pub(crate) fn choose_rects(outside: &[bool], w: usize, h: usize) -> Vec<Rect> {
    let row_out = |y: usize| (0..w).all(|x| outside[y * w + x]);
    let top = (0..h).take_while(|&y| row_out(y)).count();
    let bottom = (top..h).rev().take_while(|&y| row_out(y)).count();
    let (y0, y1) = (top, h - bottom);
    let col_out = |x: usize| (y0..y1).all(|y| outside[y * w + x]);
    let left = if y0 < y1 { (0..w).take_while(|&x| col_out(x)).count() } else { 0 };
    let right = if y0 < y1 { (left..w).rev().take_while(|&x| col_out(x)).count() } else { 0 };
    let mut rects: Vec<Rect> = [Rect { x: 0, y: 0, w, h: top }, Rect { x: 0, y: y1, w, h: bottom }, Rect { x: 0, y: y0, w: left, h: y1 - y0 }, Rect { x: w - right, y: y0, w: right, h: y1 - y0 }]
        .into_iter()
        .filter(|r| r.area() > 0)
        .collect();
    let mut free: Vec<bool> = outside.to_vec();
    for rect in &rects {
        clear(&mut free, w, *rect);
    }
    while rects.len() < PREFILTER_MAX_RECTS {
        let Some(rect) = largest_rect(&free, w, h) else { break };
        clear(&mut free, w, rect);
        rects.push(rect);
    }
    rects
}

/// Marks the pixels of `rect` as used.
fn clear(free: &mut [bool], w: usize, rect: Rect) {
    for y in rect.y..rect.y + rect.h {
        free[y * w + rect.x..y * w + rect.x + rect.w].fill(false);
    }
}

/// The largest all-`true` rectangle of `mask` (histogram stack method; the first found wins a
/// tie), or `None` when no pixel is `true`.
fn largest_rect(mask: &[bool], w: usize, h: usize) -> Option<Rect> {
    let mut heights = vec![0usize; w];
    let mut best: Option<Rect> = None;
    for y in 0..h {
        for (height, &free) in heights.iter_mut().zip(&mask[y * w..(y + 1) * w]) {
            *height = if free { *height + 1 } else { 0 };
        }
        // Stack of (start column, height) with increasing heights.
        let mut stack: Vec<(usize, usize)> = Vec::new();
        // A trailing zero column flushes the stack.
        for (x, current) in heights.iter().copied().chain(std::iter::once(0)).enumerate() {
            let mut start = x;
            while let Some(&(s, height)) = stack.last() {
                if height <= current {
                    break;
                }
                stack.pop();
                let rect = Rect { x: s, y: y + 1 - height, w: x - s, h: height };
                if best.is_none_or(|b| rect.area() > b.area()) {
                    best = Some(rect);
                }
                start = s;
            }
            if current > 0 && stack.last().is_none_or(|&(_, height)| height < current) {
                stack.push((start, current));
            }
        }
    }
    best
}

/// u64 integral images of one band of page rows: Σ O and Σ O² per channel, `(rows + 1) ×
/// (width + 1) × 3` values each (row 0 and column 0 are zero).
pub(crate) struct Integrals {
    stride: usize,
    sum: Vec<u64>,
    sq: Vec<u64>,
}

impl Integrals {
    /// Builds the integrals of `rows` page rows starting at row `start` of an RGB page of
    /// `width` columns (`raw` = the page's interleaved bytes; the rows must exist).
    ///
    /// # Errors
    /// [`ScanError::OutOfMemory`] when a table cannot be allocated (never aborts).
    pub(crate) fn build(raw: &[u8], width: usize, start: usize, rows: usize) -> Result<Self, ScanError> {
        let stride = width + 1;
        let values = (rows + 1).saturating_mul(stride).saturating_mul(3);
        let table = || -> Result<Vec<u64>, ScanError> {
            let mut table = Vec::new();
            table.try_reserve_exact(values).map_err(|_| ScanError::OutOfMemory { bytes: values.saturating_mul(16) })?;
            table.resize(values, 0);
            Ok(table)
        };
        let mut sum = table()?;
        let mut sq = table()?;
        for r in 0..rows {
            let line = &raw[(start + r) * width * 3..(start + r + 1) * width * 3];
            let mut run = [0u64; 3];
            let mut run_sq = [0u64; 3];
            for (x, px) in line.as_chunks::<3>().0.iter().enumerate() {
                let above = (r * stride + x + 1) * 3;
                let here = ((r + 1) * stride + x + 1) * 3;
                for c in 0..3 {
                    let v = u64::from(px[c]);
                    run[c] += v;
                    run_sq[c] += v * v;
                    sum[here + c] = sum[above + c] + run[c];
                    sq[here + c] = sq[above + c] + run_sq[c];
                }
            }
        }
        Ok(Self { stride, sum, sq })
    }

    /// `(Σ O, Σ O²)` of channel `c` over the box at band row `y`, column `x`, size `w × h`.
    pub(crate) fn sums(&self, y: usize, x: usize, h: usize, w: usize, channel: usize) -> (u64, u64) {
        let idx = |row: usize, col: usize| (row * self.stride + col) * 3 + channel;
        let (bottom_right, top_right, bottom_left, top_left) = (idx(y + h, x + w), idx(y, x + w), idx(y + h, x), idx(y, x));
        // Integral-image identity: the box sum `(br + tl) − (tr + bl)` is never negative, and no
        // partial sum can overflow (a page has at most 2^32 pixels of at most 255² each).
        let boxed = |table: &[u64]| (table[bottom_right] + table[top_left]) - (table[top_right] + table[bottom_left]);
        (boxed(&self.sum), boxed(&self.sq))
    }
}

/// The prefilter of one template: its rectangles and constants.
pub(crate) struct Prefilter {
    /// Frame size.
    pub(crate) w: usize,
    pub(crate) h: usize,
    rects: Vec<Rect>,
    /// `FIT_SIG_MIN²·3·P²` (condition 1, scaled by `P`).
    sig_bound: u128,
    /// `FLAT_STD_MAX²·3·|outside|·(1 + 1e-9)` (condition 3).
    std_bound: f64,
}

impl Prefilter {
    /// A prefilter over `rects` for a `w × h` frame with `outside_count` outside pixels.
    pub(crate) fn new(w: usize, h: usize, rects: Vec<Rect>, outside_count: usize) -> Self {
        let p = u128::try_from(w * h).unwrap_or(u128::MAX);
        // FIT_SIG_MIN² = 9 exactly; written through the constant so it follows it.
        let sig_sq = (FIT_SIG_MIN * FIT_SIG_MIN).ceil();
        let sig_bound = p.saturating_mul(p).saturating_mul(3).saturating_mul(float_to_u128(sig_sq));
        let std_bound = FLAT_STD_MAX * FLAT_STD_MAX * 3.0 * crate::initial::as_f64(outside_count) * (1.0 + 1e-9);
        Self { w, h, rects, sig_bound, std_bound }
    }

    /// Whether the window at band row `y`, column `x` passes all three necessary conditions.
    pub(crate) fn passes(&self, ii: &Integrals, y: usize, x: usize) -> bool {
        let pixels = u128::try_from(self.w * self.h).unwrap_or(u128::MAX);
        let mut spread = 0u128;
        for channel in 0..3 {
            let (sum, sum_sq) = ii.sums(y, x, self.h, self.w, channel);
            let (sum, sum_sq) = (u128::from(sum), u128::from(sum_sq));
            spread += pixels * sum_sq - sum * sum;
        }
        if spread <= self.sig_bound {
            return false;
        }
        let flat_sq = float_to_u128((FLAT_MAX * FLAT_MAX).floor());
        let mut total = 0.0;
        for rect in &self.rects {
            let area = u128::try_from(rect.area()).unwrap_or(u128::MAX);
            for channel in 0..3 {
                let (sum, sum_sq) = ii.sums(y + rect.y, x + rect.x, rect.h, rect.w, channel);
                let (sum, sum_sq) = (u128::from(sum), u128::from(sum_sq));
                // `area·SS` exactly (Cauchy-Schwarz: never negative).
                let scaled_ss = area * sum_sq - sum * sum;
                if scaled_ss > flat_sq * area * area {
                    return false;
                }
                total += u128_to_f64(scaled_ss) / u128_to_f64(area);
            }
        }
        total < self.std_bound
    }
}

/// A non-negative integral-valued threshold as `u128`.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "callers pass small non-negative integral constants (9, 100)")]
fn float_to_u128(value: f64) -> u128 {
    value as u128
}

/// `u128` -> `f64` (sums of squares far below 2^100; the relative rounding is covered by the
/// condition-3 slack).
#[expect(clippy::cast_precision_loss, reason = "rounded to the nearest f64; condition 3 carries a relative slack for it")]
fn u128_to_f64(value: u128) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_strips_come_first_then_the_largest_interior_rectangles() {
        // 10 × 8 mask: everything outside except a block at rows 2..6, columns 3..8, with a
        // 2 × 2 hole at rows 3..5, columns 5..7.
        let (w, h) = (10, 8);
        let mut outside = vec![true; w * h];
        for y in 2..6 {
            for x in 3..8 {
                outside[y * w + x] = (3..5).contains(&y) && (5..7).contains(&x);
            }
        }
        let rects = choose_rects(&outside, w, h);
        assert_eq!(&rects[..4], &[Rect { x: 0, y: 0, w: 10, h: 2 }, Rect { x: 0, y: 6, w: 10, h: 2 }, Rect { x: 0, y: 2, w: 3, h: 4 }, Rect { x: 8, y: 2, w: 2, h: 4 }]);
        assert_eq!(rects[4], Rect { x: 5, y: 3, w: 2, h: 2 });
        assert_eq!(rects.len(), 5);
        assert_eq!(choose_rects(&[false; 6], 3, 2), Vec::new());
    }

    #[test]
    fn integral_box_sums_match_direct_sums() {
        let (w, rows) = (5, 4);
        let raw: Vec<u8> = (0u8..).take(w * (rows + 2) * 3).map(|v| v.wrapping_mul(37)).collect();
        let ii = Integrals::build(&raw, w, 2, rows).expect("small band");
        let direct = |y: usize, x: usize, h: usize, bw: usize, c: usize| {
            let mut s = (0u64, 0u64);
            for yy in y..y + h {
                for xx in x..x + bw {
                    let v = u64::from(raw[((2 + yy) * w + xx) * 3 + c]);
                    s.0 += v;
                    s.1 += v * v;
                }
            }
            s
        };
        for c in 0..3 {
            assert_eq!(ii.sums(1, 1, 3, 4, c), direct(1, 1, 3, 4, c));
            assert_eq!(ii.sums(0, 0, rows, w, c), direct(0, 0, rows, w, c));
        }
    }
}
