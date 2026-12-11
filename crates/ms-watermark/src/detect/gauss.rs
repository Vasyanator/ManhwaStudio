//! The detection high-pass `hp(x) = x − gaussian_filter(x, σ = 1.5, mode = 'nearest')`
//! (`G:42-43`), reproducing scipy 1.15's arithmetic bit for bit (explore-algo A.1): radius
//! `int(4·σ + 0.5) = 6`, separable, rows (axis 0) first, then columns (axis 1), each pass
//! written as f64; `nearest` = index clamp; per output sample `x[i]·w0` and then the symmetric
//! pairs from the OUTERMOST in: `out += (x[i − k] + x[i + k])·w_k` for `k = 6..=1`.
//!
//! The weights are hard-coded bit patterns of scipy's normalized `exp(−k²/(2σ²))` so no libm
//! `exp` can drift them by an ULP.

/// Gaussian radius in samples.
pub(crate) const HP_RADIUS: usize = 6;

/// Normalized weights `w_0..=w_6`, centre outwards (scipy 1.15.3, σ = 1.5, truncate 4.0).
const WEIGHTS: [f64; HP_RADIUS + 1] = [
    f64::from_bits(0x3fd1_058e_f29a_59d7),
    f64::from_bits(0x3fcb_4285_1d1c_8a96),
    f64::from_bits(0x3fbb_fdc8_8289_323c),
    f64::from_bits(0x3fa2_6dd9_e7a2_84e1),
    f64::from_bits(0x3f7f_1e74_1f80_c9b8),
    f64::from_bits(0x3f50_d891_ab53_680a),
    f64::from_bits(0x3f17_6386_49a0_fcd1),
];

/// Rows of `width` samples, the band `[top, top + rows)` of an image `image_h` rows
/// high (row-major). The band must hold every row an output row reads: for output row `y`,
/// rows `clamp(y − 6, 0, image_h − 1) ..= clamp(y + 6, 0, image_h − 1)`.
pub(crate) struct Band<'a> {
    /// Band samples, `rows · width`.
    pub(crate) values: &'a [f64],
    /// Samples per row.
    pub(crate) width: usize,
    /// Image row of the band's first row.
    pub(crate) top: usize,
    /// Height of the whole image (the clamp limit of `nearest`).
    pub(crate) image_h: usize,
}

impl Band<'_> {
    /// Band row of image row `y` clamped into the image (`nearest`).
    fn row_index(&self, y: isize) -> usize {
        let last = self.image_h.saturating_sub(1);
        let clamped = usize::try_from(y.max(0)).unwrap_or(0).min(last);
        clamped - self.top
    }

    /// Writes `hp` of image row `y` into `out` (`width` samples); `vertical` is scratch of
    /// `width` samples.
    pub(crate) fn hp_row(&self, y: usize, vertical: &mut [f64], out: &mut [f64]) {
        let width = self.width;
        let at = |row: usize| &self.values[row * width..(row + 1) * width];
        // Image rows are bounded by the image, which is far below `isize::MAX`.
        let yi = isize::try_from(y).unwrap_or(isize::MAX);
        let centre = at(self.row_index(yi));
        for (v, &c) in vertical.iter_mut().zip(centre) {
            *v = c * WEIGHTS[0];
        }
        for k in (1..=HP_RADIUS).rev() {
            let offset = isize::try_from(k).unwrap_or(0);
            let (up, down) = (at(self.row_index(yi - offset)), at(self.row_index(yi + offset)));
            for ((v, &u), &d) in vertical.iter_mut().zip(up).zip(down) {
                *v += (u + d) * WEIGHTS[k];
            }
        }
        let last = width - 1;
        for (x, (o, &c)) in out.iter_mut().zip(centre).enumerate() {
            let mut g = vertical[x] * WEIGHTS[0];
            for k in (1..=HP_RADIUS).rev() {
                g += (vertical[x.saturating_sub(k)] + vertical[(x + k).min(last)]) * WEIGHTS[k];
            }
            *o = c - g;
        }
    }
}

/// `hp` of a whole `width × height` array (row-major), nearest padding at its own edges.
/// Serial: used for the template. An empty array gives an empty result.
pub(crate) fn high_pass(values: &[f64], width: usize, height: usize) -> Vec<f64> {
    let mut out = vec![0.0f64; values.len()];
    let mut vertical = vec![0.0f64; width];
    high_pass_into(values, width, height, &mut vertical, &mut out);
    out
}

/// [`high_pass`] into caller buffers: `out` holds `width · height` samples, `vertical` at least
/// `width` (scratch). Serial: verdict windows reuse one pair of buffers per task.
pub(crate) fn high_pass_into(values: &[f64], width: usize, height: usize, vertical: &mut [f64], out: &mut [f64]) {
    if width == 0 || height == 0 {
        return;
    }
    let band = Band { values, width, top: 0, image_h: height };
    for (y, row) in out.chunks_exact_mut(width).enumerate() {
        band.hp_row(y, &mut vertical[..width], row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The integer test image `((37x + 91y + 13xy) mod 256) / 3`.
    fn image(width: usize, height: usize) -> Vec<f64> {
        let mut values = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let v = u32::try_from((x * 37 + y * 91 + x * y * 13) % 256).unwrap_or(0);
                values.push(f64::from(v) / 3.0);
            }
        }
        values
    }

    #[test]
    fn weights_sum_to_one() {
        let total: f64 = WEIGHTS[0] + 2.0 * WEIGHTS[1..].iter().sum::<f64>();
        assert!((total - 1.0).abs() < 1e-15, "{total}");
    }

    /// Values of `x − scipy.ndimage.gaussian_filter(x, 1.5, mode='nearest')` from scipy 1.15.3
    /// on `image`, as f64 bit patterns: bit-exact, including a 5-row image where `nearest`
    /// clamps several taps.
    #[test]
    fn matches_scipy_bit_exactly() {
        let cases: [(usize, usize, usize, usize, u64); 8] = [
            (20, 5, 0, 0, 0xc034_67e3_ee7c_017d),
            (20, 5, 10, 2, 0xc03a_4380_2a66_9f0c),
            (20, 5, 19, 4, 0xc03a_567d_cdcb_8277),
            (20, 5, 18, 1, 0x403f_5840_a3ba_b044),
            (11, 16, 0, 0, 0xc034_6b20_2c61_b7a2),
            (11, 16, 5, 8, 0x401d_711b_12fd_c110),
            (11, 16, 10, 15, 0xc023_6020_07aa_e51c),
            (11, 16, 9, 1, 0xc039_4a2d_9ec1_3886),
        ];
        for (width, height, x, y, bits) in cases {
            let hp = high_pass(&image(width, height), width, height);
            assert_eq!(hp[y * width + x].to_bits(), bits, "{width}x{height} at ({x}, {y}): {}", hp[y * width + x]);
        }
    }

    /// A band evaluation equals the whole-image one on the band's output rows.
    #[test]
    fn band_equals_whole_image() {
        let (width, height) = (17, 40);
        let values = image(width, height);
        let whole = high_pass(&values, width, height);
        let (top, rows) = (9, 20);
        let band = Band { values: &values[top * width..(top + rows) * width], width, top, image_h: height };
        let mut vertical = vec![0.0; width];
        let mut out = vec![0.0; width];
        for y in top + HP_RADIUS..top + rows - HP_RADIUS {
            band.hp_row(y, &mut vertical, &mut out);
            assert_eq!(out, whole[y * width..(y + 1) * width], "row {y}");
        }
    }
}
