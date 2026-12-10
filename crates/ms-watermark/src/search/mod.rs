/*
File: crates/ms-watermark/src/search/mod.rs

Purpose:
The uniform-background search of one page (explore-algo S3, the prototype's `G:uniform_maps`
+ `G:build_pool` without FFT): every window position where the template fits over a CONSTANT
background (`rms < FIT_RMS_MAX`, `sig > FIT_SIG_MIN`), thinned by non-maximum suppression and
judged by the flatness of its outside pixels (`Pool` or `NotFlat`).

Main items:
- `SearchTemplate`: the template prepared for the search (`m`, `om = 1 − a`, `K_c = Σ om²`,
  outside mask, prefilter rectangles); `SearchSetupError::NoOutsideFrame` when no pixel lies
  outside the mark.
- `scan_page` -> `PageScan` (found copies, prefilter survivor count); `ScanError`.
- `prefilter.rs`: exact integral-image necessary conditions; `fit.rs`: the two-pass direct fit
  on survivors; `nms.rs`: suppression among candidates.

Memory and threading:
The page is scanned in bands of integral images (`INTEGRAL_BAND_BYTES`, rows overlapping by
`h − 1` so every window position is evaluated exactly once); survivors are capped by
`MAX_SURVIVORS_PER_PAGE`. Rayon's global pool runs the prefilter by position rows and the
direct fits; `cancel` is checked once per band and once per 4096 survivors.

Deviations from the prototype:
- per page: windows never cross a page seam;
- the background of the flatness test is the f64 two-pass fit, not the FFT's f32 map;
- positions failing the prefilter's frame tests never become candidates, so they cannot win an
  NMS neighbourhood over a flat copy (the pool can only grow relative to the prototype).
*/

mod fit;
mod nms;
mod prefilter;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use image::RgbImage;
use rayon::prelude::*;

use crate::constants::{FIT_RMS_MAX, FIT_SIG_MIN, FLAT_MAX, FLAT_STD_MAX, INTEGRAL_BAND_BYTES, MAX_SURVIVORS_PER_PAGE};
use crate::geometry::{PageKey, widen};
use crate::initial::{flat_stats, outside_median};
use crate::template::Template;
use fit::{Fit, fit_at};
use nms::{Candidate, suppress};
use prefilter::{Integrals, Prefilter, choose_rects};

/// Survivors fitted between two cancel checks.
const FIT_CHUNK: usize = 4096;

/// Why a template cannot be searched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SearchSetupError {
    /// No template pixel lies outside the mark, so neither a background nor flatness can be
    /// measured (and the prefilter would keep nearly every position).
    #[error("the template has no pixel outside the mark")]
    NoOutsideFrame,
}

/// Why a page scan stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScanError {
    /// The caller's cancel flag was set.
    #[error("the scan was cancelled")]
    Cancelled,
    /// Too many positions passed the prefilter; the page is skipped.
    #[error("{survivors} positions passed the prefilter, at most {limit} are scanned per page")]
    PrefilterIneffective {
        /// Survivors stored when the scan gave up (`limit + 1`: collection stops there).
        survivors: usize,
        /// The limit.
        limit: usize,
    },
    /// The integral-image band budget cannot hold even the smallest band of this page (`h + 1`
    /// rows of `width + 1` pixels at 48 bytes each); the page is skipped.
    #[error("a page {width} px wide needs {needed_bytes} bytes per scan band, the budget is {budget}")]
    PageTooWideForBudget {
        /// Page width in pixels.
        width: u32,
        /// Bytes of the smallest band.
        needed_bytes: usize,
        /// The band budget.
        budget: usize,
    },
    /// The integral images of a band could not be allocated; the page is skipped.
    #[error("cannot allocate {bytes} bytes for the scan band")]
    OutOfMemory {
        /// Bytes requested.
        bytes: usize,
    },
}

/// Bytes per pixel of one band's integral images: Σ O and Σ O², 3 channels, u64.
pub(crate) const INTEGRAL_BYTES_PER_PIXEL: usize = 48;

/// Knobs of a scan: the survivor limit, the band budget and a per-row hook (tests).
struct ScanParams<'a> {
    limit: usize,
    band_bytes: usize,
    /// Called at the start of every prefilter row with its page row (tests inject a cancel).
    row_hook: Option<&'a (dyn Fn(usize) + Sync)>,
}

/// A template prepared for the search. Built once per template; read-only and shareable.
pub struct SearchTemplate {
    /// Frame width / height.
    pub(crate) w: usize,
    pub(crate) h: usize,
    /// Mark colour, f64, `h·w·3` row-major.
    pub(crate) m: Vec<f64>,
    /// `1 − a`, same layout.
    pub(crate) om: Vec<f64>,
    /// `Σ om²` per channel.
    pub(crate) k: [f64; 3],
    /// Per pixel: outside the mark (`Template::outside_mask`).
    outside: Vec<bool>,
    prefilter: Prefilter,
}

impl std::fmt::Debug for SearchTemplate {
    /// Shows the frame, not the arrays.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchTemplate").field("w", &self.w).field("h", &self.h).field("k", &self.k).finish_non_exhaustive()
    }
}

impl SearchTemplate {
    /// Prepares `t` for the search.
    ///
    /// # Errors
    /// [`SearchSetupError::NoOutsideFrame`] when no pixel lies outside the mark.
    pub fn new(t: &Template) -> Result<Self, SearchSetupError> {
        let frame = t.frame();
        let (width, height) = (widen(frame.w), widen(frame.h));
        let outside = t.outside_mask();
        let outside_count = outside.iter().filter(|&&is_out| is_out).count();
        if outside_count == 0 {
            return Err(SearchSetupError::NoOutsideFrame);
        }
        let m: Vec<f64> = t.m().iter().map(|&v| f64::from(v)).collect();
        let om: Vec<f64> = t.a().iter().map(|&v| 1.0 - f64::from(v)).collect();
        let mut k = [0.0f64; 3];
        for (index, &value) in om.iter().enumerate() {
            k[index % 3] += value * value;
        }
        let rects = choose_rects(&outside, width, height);
        Ok(Self { w: width, h: height, m, om, k, prefilter: Prefilter::new(width, height, rects, outside_count), outside })
    }
}

/// Whether a found copy joins the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundVerdict {
    /// Flat surroundings: offered to the library by `grow`.
    Pool,
    /// The template fits, but the surroundings are not flat enough (`FLAT_STD_MAX`,
    /// `FLAT_MAX`).
    NotFlat,
}

/// One copy found by the search.
#[derive(Clone)]
pub struct FoundCopy {
    /// The page.
    pub key: PageKey,
    /// Window origin (left), decoded-page px.
    pub x: u32,
    /// Window origin (top), decoded-page px.
    pub y: u32,
    /// Fit rms.
    pub rms: f64,
    /// Fit signal.
    pub sig: f64,
    /// Standard deviation of the outside pixels around the fitted background.
    pub flat_std: f64,
    /// Largest absolute deviation of an outside pixel from the fitted background.
    pub flat_max: f64,
    /// Pool or not.
    pub verdict: FoundVerdict,
    /// The raw window for a `Pool` copy (taken by `grow`); `None` for `NotFlat`.
    pub window: Option<RgbImage>,
    /// Background to offer with: the per-channel median of the window over the outside mask.
    pub bg: [f64; 3],
}

impl std::fmt::Debug for FoundCopy {
    /// Shows the window's presence, not its pixels.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FoundCopy")
            .field("key", &self.key)
            .field("x", &self.x)
            .field("y", &self.y)
            .field("rms", &self.rms)
            .field("sig", &self.sig)
            .field("flat_std", &self.flat_std)
            .field("flat_max", &self.flat_max)
            .field("verdict", &self.verdict)
            .field("window", &self.window.is_some())
            .field("bg", &self.bg)
            .finish()
    }
}

/// The result of one page scan.
#[derive(Debug, Clone)]
pub struct PageScan {
    /// Copies kept by the suppression, best fit first.
    pub found: Vec<FoundCopy>,
    /// Positions that passed the prefilter.
    pub survivors: usize,
}

/// Scans one decoded page for copies of the template over uniform backgrounds. A page smaller
/// than the frame has no position and gives an empty scan.
///
/// # Errors
/// [`ScanError::Cancelled`] when `cancel` is set (checked per prefilter row and per 4096
/// survivors); [`ScanError::PrefilterIneffective`] past `MAX_SURVIVORS_PER_PAGE` survivors;
/// [`ScanError::PageTooWideForBudget`] when `INTEGRAL_BAND_BYTES` cannot hold the smallest
/// band; [`ScanError::OutOfMemory`] when a band cannot be allocated.
pub fn scan_page(t: &SearchTemplate, key: &PageKey, page: &RgbImage, cancel: &AtomicBool) -> Result<PageScan, ScanError> {
    scan_page_limited(t, key, page, cancel, &ScanParams { limit: MAX_SURVIVORS_PER_PAGE, band_bytes: INTEGRAL_BAND_BYTES, row_hook: None }).map(|(scan, _)| scan)
}

/// [`scan_page`] with explicit knobs; also returns the survivor positions `[x, y]` (tests
/// compare them with a brute-force search).
///
/// Memory: one band of integral images never exceeds `params.band_bytes` (the band height is
/// derived from it; a page too wide for even `h` rows is refused), and at most `limit + 1`
/// survivor positions are ever stored.
fn scan_page_limited(t: &SearchTemplate, key: &PageKey, page: &RgbImage, cancel: &AtomicBool, params: &ScanParams<'_>) -> Result<(PageScan, Vec<[usize; 2]>), ScanError> {
    let (page_w, page_h) = (widen(page.width()), widen(page.height()));
    if page_w < t.w || page_h < t.h {
        return Ok((PageScan { found: Vec::new(), survivors: 0 }, Vec::new()));
    }
    let raw = page.as_raw();
    let position_rows = page_h - t.h + 1;
    let position_cols = page_w - t.w + 1;
    // A band of `rows` page rows needs `(rows + 1) × (page_w + 1)` integral pixels; it must hold
    // at least `h` rows (one position row).
    let row_bytes = (page_w + 1).saturating_mul(INTEGRAL_BYTES_PER_PIXEL);
    let band_rows = (params.band_bytes / row_bytes).saturating_sub(1).min(page_h);
    if band_rows < t.h {
        return Err(ScanError::PageTooWideForBudget { width: page.width(), needed_bytes: (t.h + 1).saturating_mul(row_bytes), budget: params.band_bytes });
    }
    // Consecutive bands overlap by `h − 1` rows, so every position row is evaluated once.
    let step = band_rows - t.h + 1;
    let stored = AtomicUsize::new(0);
    let overflow = AtomicBool::new(false);
    let mut survivors: Vec<[usize; 2]> = Vec::new();
    for start in (0..position_rows).step_by(step) {
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        let rows = band_rows.min(page_h - start);
        let ii = Integrals::build(raw, page_w, start, rows)?;
        let band_positions = rows - t.h + 1;
        let found: Vec<Vec<[usize; 2]>> = (0..band_positions)
            .into_par_iter()
            .map(|py| {
                if let Some(hook) = params.row_hook {
                    hook(start + py);
                }
                // Cancel and overflow are checked per row, so neither waits for a whole band.
                if cancel.load(Ordering::Relaxed) || overflow.load(Ordering::Relaxed) {
                    return Vec::new();
                }
                let mut row = Vec::new();
                for px in 0..position_cols {
                    if t.prefilter.passes(&ii, py, px) {
                        // Only the first `limit + 1` survivors (over all rows and bands) are stored.
                        if stored.fetch_add(1, Ordering::Relaxed) > params.limit {
                            overflow.store(true, Ordering::Relaxed);
                            break;
                        }
                        row.push([px, start + py]);
                    }
                }
                row
            })
            .collect();
        survivors.extend(found.into_iter().flatten());
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        if overflow.load(Ordering::Relaxed) || survivors.len() > params.limit {
            return Err(ScanError::PrefilterIneffective { survivors: survivors.len(), limit: params.limit });
        }
    }

    let mut candidates = Vec::new();
    for chunk in survivors.chunks(FIT_CHUNK) {
        if cancel.load(Ordering::Relaxed) {
            return Err(ScanError::Cancelled);
        }
        let fits: Vec<(Fit, [usize; 2])> = chunk.par_iter().map(|&[x, y]| (fit_at(t, raw, page_w, x, y), [x, y])).collect();
        candidates.extend(fits.into_iter().filter(|(fit, _)| is_candidate(*fit)).map(|(fit, [x, y])| (Candidate { x, y, rms: fit.rms }, fit)));
    }
    let found = judge(t, key, page, &candidates);
    let count = survivors.len();
    Ok((PageScan { found, survivors: count }, survivors))
}

/// The candidate test of `G:216`.
fn is_candidate(fit: Fit) -> bool {
    fit.rms < FIT_RMS_MAX && fit.sig > FIT_SIG_MIN
}

/// Suppression and the flatness verdict (`G:build_pool`) over the candidates with their fits.
fn judge(t: &SearchTemplate, key: &PageKey, page: &RgbImage, candidates: &[(Candidate, Fit)]) -> Vec<FoundCopy> {
    let plain: Vec<Candidate> = candidates.iter().map(|(c, _)| *c).collect();
    let fits: HashMap<(usize, usize), Fit> = candidates.iter().map(|(c, fit)| ((c.x, c.y), *fit)).collect();
    let kept = suppress(&plain, t.h / 2, t.w / 2);
    kept.iter()
        .filter_map(|c| {
            let fit = *fits.get(&(c.x, c.y))?;
            // Positions come from the scan, so they fit `u32` and the window lies inside the page.
            let (x, y) = (u32::try_from(c.x).ok()?, u32::try_from(c.y).ok()?);
            let frame = (u32::try_from(t.w).ok()?, u32::try_from(t.h).ok()?);
            let window = image::imageops::crop_imm(page, x, y, frame.0, frame.1).to_image();
            let (flat_std, flat_max) = flat_stats(&window, &t.outside, fit.b);
            let bg = outside_median(&window, &t.outside)?;
            let verdict = if flat_std < FLAT_STD_MAX && flat_max <= FLAT_MAX { FoundVerdict::Pool } else { FoundVerdict::NotFlat };
            let window = match verdict {
                FoundVerdict::Pool => Some(window),
                FoundVerdict::NotFlat => None,
            };
            Some(FoundCopy { key: key.clone(), x, y, rms: fit.rms, sig: fit.sig, flat_std, flat_max, verdict, window, bg })
        })
        .collect()
}

#[cfg(test)]
mod tests;
