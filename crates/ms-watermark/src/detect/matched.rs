//! The matched map of one (context-extended) page (`G:matched_map`, `G:293-304`): for every
//! window origin, with `O = hp(luminance)` of the page, `OM = Σ O·M`, `OA = Σ O·A`,
//! `bg = clip((MA − OA)/AA, 0, 255)`, `WW = MM − 2·bg·MA + bg²·AA`,
//! `mm = (OM − bg·OA)/WW` rounded to f32: the fraction of the expected mark detail found there.
//!
//! Both correlations come from one complex FFT pair per block (overlap-save in row blocks):
//! with the kernel `K = M − i·A` and the real `O`, `IFFT2(FFT2(O) · conj(FFT2(K)))` is
//! `OM + i·OA` at every origin whose window lies inside the block (no wrap-around: the FFT is
//! at least as large as the block). The high-pass is taken over the whole page (nearest padding
//! at the extended page's edges only), not per 6000-row chunk as in the prototype.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use super::gauss::{Band, HP_RADIUS};
use super::{DetectError, DetectTemplate, PageRows};

/// Bytes per FFT pixel of a block: the complex block, its transpose and the kernel spectrum.
const FFT_BYTES_PER_PIXEL: usize = 48;

/// Bytes per page pixel of a block's f64 luminance band.
const LUMINANCE_BYTES_PER_PIXEL: usize = 8;

/// The f32 matched map: `rows × cols` window origins, row-major.
#[derive(Debug)]
pub(crate) struct MatchedMap {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) values: Vec<f32>,
}

/// The block geometry of one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockPlan {
    /// FFT rows (= image rows per block).
    pub(crate) fft_rows: usize,
    /// FFT columns (≥ the page width).
    pub(crate) fft_cols: usize,
}

/// Bytes one block of `fft_rows` needs at FFT width `fft_cols` over a page `width` wide.
pub(crate) fn block_bytes(fft_rows: usize, fft_cols: usize, width: usize) -> usize {
    let fft = fft_rows.saturating_mul(fft_cols).saturating_mul(FFT_BYTES_PER_PIXEL);
    let band = (fft_rows.saturating_add(2 * HP_RADIUS)).saturating_mul(width).saturating_mul(LUMINANCE_BYTES_PER_PIXEL);
    fft.saturating_add(band)
}

/// Whether `n` has no prime factor above 5 (a fast FFT length).
fn is_smooth(mut n: usize) -> bool {
    if n == 0 {
        return false;
    }
    for p in [2, 3, 5] {
        while n.is_multiple_of(p) {
            n /= p;
        }
    }
    n == 1
}

/// The smallest 5-smooth number `≥ n` (`n ≥ 1`).
pub(crate) fn smooth_at_least(n: usize) -> usize {
    // Terminates: a power of two lies in `[n, 2n]`.
    let mut k = n.max(1);
    while !is_smooth(k) {
        k += 1;
    }
    k
}

/// Chooses the block plan of a page `width × height` (`height ≥ frame_h`) for a `frame_h` high
/// frame: the FFT width is the smallest fast length `≥ width`; the FFT height is the smallest
/// fast length holding the whole page when that fits `budget`, otherwise the largest fast length
/// that fits it; when not even the smallest block (the smallest fast length `≥ frame_h`) fits
/// `budget`, that smallest block is still taken while it fits `hard_cap`.
///
/// # Errors
/// [`DetectError::PageTooWideForBudget`] (with `budget` = `hard_cap`) when the smallest block
/// exceeds `hard_cap`.
pub(crate) fn plan_blocks(width: usize, height: usize, frame_h: usize, budget: usize, hard_cap: usize) -> Result<BlockPlan, DetectError> {
    let fft_cols = smooth_at_least(width);
    let whole = smooth_at_least(height);
    let smallest = smooth_at_least(frame_h);
    let fits = |rows: usize, limit: usize| block_bytes(rows, fft_cols, width) <= limit;
    let fft_rows = if fits(whole, budget) {
        Some(whole)
    } else {
        (smallest..whole).rev().find(|&rows| is_smooth(rows) && fits(rows, budget)).or_else(|| fits(smallest, hard_cap).then_some(smallest))
    };
    match fft_rows {
        Some(fft_rows) if fft_rows >= frame_h => Ok(BlockPlan { fft_rows, fft_cols }),
        _ => Err(DetectError::PageTooWideForBudget { width: u32::try_from(width).unwrap_or(u32::MAX), needed_bytes: block_bytes(smallest, fft_cols, width), budget: hard_cap }),
    }
}

/// A zeroed vector of `len` values, or [`DetectError::OutOfMemory`].
pub(crate) fn try_zeroed<T: Clone + Default>(len: usize) -> Result<Vec<T>, DetectError> {
    let mut values = Vec::new();
    values.try_reserve_exact(len).map_err(|_| DetectError::OutOfMemory { bytes: len.saturating_mul(size_of::<T>()) })?;
    values.resize(len, T::default());
    Ok(values)
}

/// Row and column FFT plans of one block size, forward and inverse.
struct Plans {
    row_forward: Arc<dyn Fft<f64>>,
    row_inverse: Arc<dyn Fft<f64>>,
    col_forward: Arc<dyn Fft<f64>>,
    col_inverse: Arc<dyn Fft<f64>>,
}

impl Plans {
    fn new(plan: BlockPlan) -> Self {
        let mut planner = FftPlanner::<f64>::new();
        Self {
            row_forward: planner.plan_fft_forward(plan.fft_cols),
            row_inverse: planner.plan_fft_inverse(plan.fft_cols),
            col_forward: planner.plan_fft_forward(plan.fft_rows),
            col_inverse: planner.plan_fft_inverse(plan.fft_rows),
        }
    }
}

/// Runs `fft` over every `fft.len()`-long row of `data` in parallel (one scratch per task).
fn fft_rows(fft: &Arc<dyn Fft<f64>>, data: &mut [Complex<f64>]) {
    let len = fft.len();
    let scratch_len = fft.get_inplace_scratch_len();
    data.par_chunks_mut(len).for_each_init(|| vec![Complex::new(0.0, 0.0); scratch_len], |scratch, row| fft.process_with_scratch(row, scratch));
}

/// `to[c·rows + r] = from[r·cols + c]` (`from` is `rows × cols`).
fn transpose(from: &[Complex<f64>], to: &mut [Complex<f64>], rows: usize, cols: usize) {
    to.par_chunks_mut(rows).enumerate().for_each(|(c, column)| {
        for (r, value) in column.iter_mut().enumerate() {
            *value = from[r * cols + c];
        }
    });
}

/// The kernel spectrum `conj(FFT2(M − i·A))`, zero-padded to the plan, stored TRANSPOSED
/// (`fft_cols` rows of `fft_rows`), the layout of the column pass.
fn kernel_spectrum(t: &DetectTemplate, plan: BlockPlan, plans: &Plans) -> Result<Vec<Complex<f64>>, DetectError> {
    let (rows, cols) = (plan.fft_rows, plan.fft_cols);
    let pixels = rows.saturating_mul(cols);
    let mut block = try_zeroed::<Complex<f64>>(pixels)?;
    for y in 0..t.h {
        for x in 0..t.w {
            block[y * cols + x] = Complex::new(t.m_hp[y * t.w + x], -t.a_hp[y * t.w + x]);
        }
    }
    fft_rows(&plans.row_forward, &mut block);
    let mut spectrum = try_zeroed::<Complex<f64>>(pixels)?;
    transpose(&block, &mut spectrum, rows, cols);
    fft_rows(&plans.col_forward, &mut spectrum);
    spectrum.par_iter_mut().for_each(|value| *value = value.conj());
    Ok(spectrum)
}

/// The matched map of `rows` (the page plus its context) within `budget` bytes per block (or the
/// smallest block up to `hard_cap`, see [`plan_blocks`]). `rows` must be at least the frame in
/// both directions.
///
/// # Errors
/// [`DetectError::Cancelled`] (checked per block); [`DetectError::PageTooWideForBudget`];
/// [`DetectError::OutOfMemory`] when the map or a block cannot be allocated.
pub(crate) fn matched_map(t: &DetectTemplate, rows: &PageRows<'_>, budget: usize, hard_cap: usize, cancel: &AtomicBool) -> Result<MatchedMap, DetectError> {
    let (width, height) = (rows.width, rows.height);
    let plan = plan_blocks(width, height, t.h, budget, hard_cap)?;
    let map_rows = height - t.h + 1;
    let map_cols = width - t.w + 1;
    let mut values = try_zeroed::<f32>(map_rows.saturating_mul(map_cols))?;
    let plans = Plans::new(plan);
    let spectrum = kernel_spectrum(t, plan, &plans)?;
    let pixels = plan.fft_rows * plan.fft_cols;
    let mut block = try_zeroed::<Complex<f64>>(pixels)?;
    let mut transposed = try_zeroed::<Complex<f64>>(pixels)?;
    let band_capacity = (plan.fft_rows + 2 * HP_RADIUS).saturating_mul(width);
    let mut luminance = try_zeroed::<f64>(band_capacity)?;
    // Inverse FFTs are unnormalized.
    let scale = 1.0 / f64::from(u32::try_from(pixels).unwrap_or(u32::MAX));
    let step = plan.fft_rows - t.h + 1;
    for start in (0..map_rows).step_by(step) {
        if cancel.load(Ordering::Relaxed) {
            return Err(DetectError::Cancelled);
        }
        let block_rows = plan.fft_rows.min(height - start);
        // Luminance rows `band_top..band_end` hold every row the high-pass of the block reads.
        let band_top = start.saturating_sub(HP_RADIUS);
        let band_end = (start + block_rows + HP_RADIUS).min(height);
        let band = &mut luminance[..(band_end - band_top) * width];
        band.par_chunks_mut(width).enumerate().for_each(|(i, row)| rows.luminance_row(band_top + i, 0, row));
        let band = Band { values: band, width, top: band_top, image_h: height };
        block.fill(Complex::new(0.0, 0.0));
        block.par_chunks_mut(plan.fft_cols).take(block_rows).enumerate().for_each_init(
            || (vec![0.0f64; width], vec![0.0f64; width]),
            |(vertical, out), (i, row)| {
                band.hp_row(start + i, vertical, out);
                for (value, &o) in row.iter_mut().zip(out.iter()) {
                    *value = Complex::new(o, 0.0);
                }
            },
        );
        fft_rows(&plans.row_forward, &mut block);
        transpose(&block, &mut transposed, plan.fft_rows, plan.fft_cols);
        fft_rows(&plans.col_forward, &mut transposed);
        transposed.par_iter_mut().zip(spectrum.par_iter()).for_each(|(value, kernel)| *value *= kernel);
        fft_rows(&plans.col_inverse, &mut transposed);
        transpose(&transposed, &mut block, plan.fft_cols, plan.fft_rows);
        let valid = (block_rows - t.h + 1).min(map_rows - start);
        fft_rows(&plans.row_inverse, &mut block[..valid * plan.fft_cols]);
        let out = &mut values[start * map_cols..(start + valid) * map_cols];
        out.par_chunks_mut(map_cols).enumerate().for_each(|(i, out_row)| {
            let row = &block[i * plan.fft_cols..i * plan.fft_cols + map_cols];
            for (o, value) in out_row.iter_mut().zip(row) {
                *o = t.matched_value(value.re * scale, value.im * scale);
            }
        });
    }
    Ok(MatchedMap { rows: map_rows, cols: map_cols, values })
}
