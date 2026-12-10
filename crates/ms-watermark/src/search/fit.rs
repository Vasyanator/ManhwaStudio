//! The direct closed-form fit of the template at one window position (`G:uniform_maps`,
//! evaluated directly instead of through FFT correlations): per channel, `D = O − m`,
//! `b = Σ(D·om)/K` with `om = 1 − a` and `K = Σ om²`, then `sse = Σ(D − om·b)²` in a SECOND pass
//! (the one-pass `ΣD² − (ΣD·om)²/K` cancels ~5e9 down to ~1e6 on white backgrounds), and the
//! flat-constant null `sse0 = ΣO² − (ΣO)²/P` exactly from integer sums. With `N = 3P`:
//! `rms = sqrt(max(Σ sse, 0)/N)`, `sig = sqrt(max(Σ sse0 − Σ sse, 0)/N)`.

use super::SearchTemplate;
use crate::initial::as_f64;

/// The fit at one position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fit {
    /// Residual rms of the template over a constant background.
    pub(crate) rms: f64,
    /// How much better than a flat constant the template fits (rms units).
    pub(crate) sig: f64,
    /// The fitted constant background per channel.
    pub(crate) b: [f64; 3],
}

/// Fits `t` at page position `(x, y)` of an RGB page `page_w` columns wide (`raw` = its
/// interleaved bytes). The window must lie inside the page (the caller's scan bounds).
pub(crate) fn fit_at(t: &SearchTemplate, raw: &[u8], page_w: usize, x: usize, y: usize) -> Fit {
    let width = t.w;
    let row = |offset: usize| &raw[((y + offset) * page_w + x) * 3..((y + offset) * page_w + x + width) * 3];
    let mut weighted = [0.0f64; 3];
    let mut sum = [0u64; 3];
    let mut sum_sq = [0u64; 3];
    for offset in 0..t.h {
        let base = offset * width * 3;
        for (index, &value) in row(offset).iter().enumerate() {
            let channel = index % 3;
            let at = base + index;
            weighted[channel] += (f64::from(value) - t.m[at]) * t.om[at];
            sum[channel] += u64::from(value);
            sum_sq[channel] += u64::from(value) * u64::from(value);
        }
    }
    let bg: [f64; 3] = std::array::from_fn(|channel| weighted[channel] / t.k[channel]);
    let mut sse = 0.0f64;
    for offset in 0..t.h {
        let base = offset * width * 3;
        for (index, &value) in row(offset).iter().enumerate() {
            let at = base + index;
            let residual = f64::from(value) - t.m[at] - t.om[at] * bg[index % 3];
            sse += residual * residual;
        }
    }
    let pixels = u128::try_from(width * t.h).unwrap_or(u128::MAX);
    // `P·sse0_c = P·ΣO² − (ΣO)²` exactly (never negative), then one rounding division.
    let sse0: f64 = (0..3).map(|channel| u128_to_f64(pixels * u128::from(sum_sq[channel]) - u128::from(sum[channel]) * u128::from(sum[channel])) / u128_to_f64(pixels)).sum();
    let values = as_f64(3 * width * t.h);
    Fit { rms: (sse.max(0.0) / values).sqrt(), sig: ((sse0 - sse).max(0.0) / values).sqrt(), b: bg }
}

/// `u128` -> `f64` (exact integer sums, rounded once to the nearest f64).
#[expect(clippy::cast_precision_loss, reason = "a single round-to-nearest of an exact sum; far below the thresholds' sensitivity")]
fn u128_to_f64(value: u128) -> f64 {
    value as f64
}
