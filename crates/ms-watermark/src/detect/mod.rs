/*
File: crates/ms-watermark/src/detect/mod.rs

Purpose:
Detection of a template's copies on ANY background, one page at a time (the prototype's
`G:detect`, `G:280-365`; port spec `dev-docs/watermark_blend_inversion/detect/
explore-algo-result.md`): matched high-pass response -> candidates -> cell verdict -> accept
tests -> overlap removal. The record of a copy carries everything a later cleaning step needs
(refined origin, per-cell scores and informative flags, verdict numbers); cleaning is not here.

Main items:
- `DetectTemplate` (`new`, `frame`, `cell_grid`): the template prepared once (high-passed
  channel means `M`, `A`, their frame sums, the cell grid and kept cells).
- `detect_page` -> `PageDetections` of `Detection` (with `CellVerdict` per kept cell);
  `DetectError`, `DetectSetupError`.
- `drop_seam_duplicates` (`seam.rs`): the earlier page wins a copy found on both sides of a seam.
- `gauss.rs` (scipy-exact high-pass), `matched.rs` (FFT matched map in row blocks),
  `peaks.rs` (candidates), `verdict.rs` (cell state and verdict).

Memory and threading:
The matched map is computed in FFT blocks bounded by `DETECT_BLOCK_BYTES` (the smallest block
up to `DETECT_BLOCK_HARD_BYTES`); the verdict tasks are bounded by `DETECT_VERDICT_BYTES`; the
page's f32 map, its row-maximum map, the raw peaks and every list are allocated with
`try_reserve` (`OutOfMemory`, never an abort). Rayon's global pool runs the FFT passes, the
high-pass rows, the peak search and the verdicts; `cancel` is checked per block, during the
peak search and per `DETECT_CANDIDATE_BATCH` candidates.

Deviations from the prototype:
- per page with the next page's top rows as context (`DETECT_CONTEXT_EXTRA_ROWS`), not a
  stitched strip; only copies whose final origin lies on the page are kept, and the seam rule
  (`drop_seam_duplicates`) replaces the strip-wide overlap pass across a seam;
- the high-pass of the matched map is taken over the whole extended page, not per 6000-row
  chunk (the prototype's chunk-edge artefacts are gone);
- candidate ties are ordered row-major; FFT and sums are f64 but not numpy's operation order
  (golden parity: identical copy sets, record numbers within 6e-8, the f32 rounding);
- a cell with `ΣAb² = 0` or `WW = 0` is not informative (undefined in the prototype).
*/

mod gauss;
mod matched;
mod peaks;
mod seam;
mod verdict;

use std::sync::atomic::{AtomicBool, Ordering};

use image::RgbImage;
use rayon::prelude::*;

use crate::constants::{
    AGREE_MIN, CELL_ENERGY_FLOOR, CELL_GREY, CELL_KEEP_SHARE, CELL_SIDE, DETECT_BLOCK_BYTES, DETECT_BLOCK_HARD_BYTES, DETECT_CANDIDATE_BATCH, DETECT_CONTEXT_EXTRA_ROWS, INFO_MIN, INFO_SHARE, MATCH_MIN, MED_MAX, MED_MIN,
    MIN_INFORMATIVE_CELLS, NMS_DIVISOR, PEAK_MIN, REFINE_SHIFT, SIDE_MAX, DETECT_VERDICT_BYTES,
};
use crate::geometry::{Frame, PxRect, widen};
use crate::template::Template;
use gauss::high_pass;
pub use seam::drop_seam_duplicates;
use verdict::{Verdict, median};

/// Why a template cannot be detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DetectSetupError {
    /// The template's opacity has no high-pass detail (`ΣA² = 0`) or no cell has any detail
    /// energy, so the matched response is undefined.
    #[error("the template has no detail to detect")]
    NoDetail,
    /// Fewer cells were kept than a window needs informative cells, so nothing could ever be
    /// accepted.
    #[error("the template keeps {kept} detection cells, at least {needed} are needed")]
    TooFewCells {
        /// Kept cells.
        kept: usize,
        /// `MIN_INFORMATIVE_CELLS`.
        needed: usize,
    },
}

/// Why a page detection stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DetectError {
    /// The caller's cancel flag was set.
    #[error("the detection was cancelled")]
    Cancelled,
    /// The smallest FFT block (frame height) at this page width exceeds
    /// `DETECT_BLOCK_HARD_BYTES`; the page is skipped.
    #[error("a page {width} px wide needs {needed_bytes} bytes per detection block, the budget is {budget}")]
    PageTooWideForBudget {
        /// Page width in pixels.
        width: u32,
        /// Bytes of the smallest block.
        needed_bytes: usize,
        /// The hard block cap.
        budget: usize,
    },
    /// A buffer could not be allocated; the page is skipped.
    #[error("cannot allocate {bytes} bytes for the detection")]
    OutOfMemory {
        /// Bytes requested.
        bytes: usize,
    },
}

/// One cell of the template's detection grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridCell {
    /// The cell in frame pixels (`CELL_SIDE` square; the last row / column may be smaller).
    pub rect: PxRect,
    /// Whether the cell takes part in the verdict (enough detail energy). Every
    /// [`Detection::cells`] has one entry per kept cell, in grid order.
    pub kept: bool,
}

/// A kept cell with its template sums.
#[derive(Debug, Clone, Copy)]
struct KeptCell {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    /// `ΣMb·Ab`.
    ma: f64,
    /// `ΣAb²`.
    aa: f64,
    /// `INFO_SHARE·Σ(Mb − 128·Ab)²`.
    info_threshold: f64,
}

/// A template prepared for detection. Built once per template; read-only and shareable across
/// threads.
pub struct DetectTemplate {
    frame: Frame,
    /// Frame width / height.
    w: usize,
    h: usize,
    /// `hp(mean_c m)` and `hp(mean_c a)`, `h·w` row-major.
    m_hp: Vec<f64>,
    a_hp: Vec<f64>,
    /// `ΣM²`, `ΣA²`, `ΣM·A` over the frame.
    mm: f64,
    aa: f64,
    ma: f64,
    grid: Vec<GridCell>,
    kept: Vec<KeptCell>,
}

impl std::fmt::Debug for DetectTemplate {
    /// Shows the frame and the cell counts, not the arrays.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetectTemplate").field("frame", &self.frame).field("cells", &self.grid.len()).field("kept", &self.kept.len()).finish_non_exhaustive()
    }
}

/// Per pixel, the f64 mean of the three channels of an `h·w·3` f32 array (`G:281`, `mean(2)`).
fn channel_mean(values: &[f32]) -> Vec<f64> {
    values.as_chunks::<3>().0.iter().map(|px| (f64::from(px[0]) + f64::from(px[1]) + f64::from(px[2])) / 3.0).collect()
}

/// Cell bounds along one axis: `[start, min(start + CELL_SIDE, len))` for `start = 0, 12, …`.
fn cell_spans(len: usize) -> impl Iterator<Item = (usize, usize)> {
    let side = widen(CELL_SIDE);
    (0..len).step_by(side).map(move |start| (start, (start + side).min(len)))
}

/// One cell's template sums and its detail energy `ΣM² + Σ(128·A)²`, for the cell spanning
/// `rows` and `cols` (half-open) of `w`-wide `M`, `A`.
fn cell_sums(m_hp: &[f64], a_hp: &[f64], w: usize, rows: (usize, usize), cols: (usize, usize)) -> (KeptCell, f64) {
    let (mut energy, mut ma, mut aa, mut info) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for row in rows.0..rows.1 {
        for at in row * w + cols.0..row * w + cols.1 {
            let (mv, av) = (m_hp[at], a_hp[at]);
            // One running total of both terms; the prototype sums them separately (rounding only).
            energy += mv * mv + (CELL_GREY * av) * (CELL_GREY * av);
            ma += mv * av;
            aa += av * av;
            let diff = mv - CELL_GREY * av;
            info += diff * diff;
        }
    }
    (KeptCell { x0: cols.0, y0: rows.0, x1: cols.1, y1: rows.1, ma, aa, info_threshold: INFO_SHARE * info }, energy)
}

/// `f64` -> `f32` for verdict numbers and map values (finite, small magnitudes; NaN stays NaN).
#[expect(clippy::cast_possible_truncation, reason = "verdict numbers and matched values are reported as f32; only precision below f32's is dropped")]
fn narrow(value: f64) -> f32 {
    value as f32
}

/// `usize` -> `u32` for positions bounded by a decoded page (`RgbImage` sides are `u32`).
fn to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

impl DetectTemplate {
    /// Prepares `t` for detection (`G:make_cells`): `M = hp(mean_c m)`, `A = hp(mean_c a)` over
    /// the frame alone, the frame sums, and the cell grid: a cell is kept when its energy
    /// `ΣM² + Σ(128·A)²` is at least `CELL_KEEP_SHARE` times the median energy of the cells above
    /// `CELL_ENERGY_FLOOR`.
    ///
    /// # Errors
    /// [`DetectSetupError::NoDetail`] when `ΣA² = 0` or no cell has energy;
    /// [`DetectSetupError::TooFewCells`] when fewer than `MIN_INFORMATIVE_CELLS` cells are kept.
    pub fn new(t: &Template) -> Result<Self, DetectSetupError> {
        let frame = t.frame();
        let (w, h) = (widen(frame.w), widen(frame.h));
        let m_hp = high_pass(&channel_mean(t.m()), w, h);
        let a_hp = high_pass(&channel_mean(t.a()), w, h);
        let (mut mm, mut aa, mut ma) = (0.0f64, 0.0f64, 0.0f64);
        for (&mv, &av) in m_hp.iter().zip(&a_hp) {
            mm += mv * mv;
            aa += av * av;
            ma += mv * av;
        }
        if aa.is_nan() || aa <= 0.0 {
            return Err(DetectSetupError::NoDetail);
        }
        let cells: Vec<(KeptCell, f64)> = cell_spans(h).flat_map(|rows| cell_spans(w).map(move |cols| (rows, cols))).map(|(rows, cols)| cell_sums(&m_hp, &a_hp, w, rows, cols)).collect();
        let mut energies: Vec<f64> = cells.iter().map(|(_, e)| *e).filter(|&e| e > CELL_ENERGY_FLOOR).collect();
        let med = median(&mut energies).ok_or(DetectSetupError::NoDetail)?;
        let grid: Vec<GridCell> = cells
            .iter()
            .map(|(c, e)| GridCell { rect: PxRect { x: to_u32(c.x0), y: to_u32(c.y0), w: to_u32(c.x1 - c.x0), h: to_u32(c.y1 - c.y0) }, kept: *e >= CELL_KEEP_SHARE * med })
            .collect();
        let kept: Vec<KeptCell> = cells.iter().filter(|(_, e)| *e >= CELL_KEEP_SHARE * med).map(|(c, _)| *c).collect();
        if kept.len() < MIN_INFORMATIVE_CELLS {
            return Err(DetectSetupError::TooFewCells { kept: kept.len(), needed: MIN_INFORMATIVE_CELLS });
        }
        Ok(Self { frame, w, h, m_hp, a_hp, mm, aa, ma, grid, kept })
    }

    /// The template frame (the window size of every detection).
    #[must_use]
    pub fn frame(&self) -> Frame {
        self.frame
    }

    /// Every cell of the detection grid, row-major, with its kept flag.
    #[must_use]
    pub fn cell_grid(&self) -> &[GridCell] {
        &self.grid
    }

    /// Number of kept cells (the length of every [`Detection::cells`]).
    #[must_use]
    pub fn kept_cell_count(&self) -> usize {
        self.kept.len()
    }

    /// The matched value from a window's `OM`, `OA` (`G:299-303`, operation order kept).
    fn matched_value(&self, om: f64, oa: f64) -> f32 {
        let bg = ((self.ma - oa) / self.aa).clamp(0.0, 255.0);
        let ww = self.mm - 2.0 * bg * self.ma + bg * bg * self.aa;
        narrow((om - bg * oa) / ww)
    }
}

/// The rows a detection reads: the page, then (same width only) the first `context` rows of
/// the next page.
pub(crate) struct PageRows<'a> {
    page: &'a RgbImage,
    next: Option<&'a RgbImage>,
    page_h: usize,
    /// Width in pixels.
    pub(crate) width: usize,
    /// Page height plus the context rows.
    pub(crate) height: usize,
}

impl PageRows<'_> {
    /// The raw RGB bytes of row `y` (`y < height`).
    fn row(&self, y: usize) -> &[u8] {
        let stride = self.width * 3;
        let (image, row) = match self.next {
            Some(next) if y >= self.page_h => (next, y - self.page_h),
            _ => (self.page, y),
        };
        &image.as_raw()[row * stride..(row + 1) * stride]
    }

    /// Writes the luminance `(R + G + B)/3` (exact from u8) of row `y`, columns
    /// `x0..x0 + out.len()`, into `out`.
    pub(crate) fn luminance_row(&self, y: usize, x0: usize, out: &mut [f64]) {
        let row = &self.row(y)[x0 * 3..(x0 + out.len()) * 3];
        for (o, px) in out.iter_mut().zip(row.as_chunks::<3>().0) {
            *o = (f64::from(px[0]) + f64::from(px[1]) + f64::from(px[2])) / 3.0;
        }
    }
}

/// A kept cell's result in one detection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellVerdict {
    /// How much of the mark's own detail the window shows over the cell: about 1 where the mark
    /// is fully visible, about 0 where nothing of it is (hidden by art or absent).
    pub score: f32,
    /// Whether the window has enough detail over the cell to judge it; a flat cell says nothing
    /// and its score is not evidence either way.
    pub informative: bool,
}

/// One accepted copy of the template on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    /// Refined window origin (left), page px.
    pub x: u32,
    /// Refined window origin (top), page px; always below the page height. The window may
    /// extend below the page's last row into the next page (see `extends_below`): consumers
    /// clip it.
    pub y: u32,
    /// Median score of the informative cells (`MED_MIN..=MED_MAX`).
    pub median: f32,
    /// Largest median of the four ±`SIDE_SHIFT` side windows, −1 when none could be judged.
    pub side: f32,
    /// Share of informative cells scoring above `CELL_AGREE_SCORE`.
    pub agree: f32,
    /// Number of informative cells.
    pub informative: u32,
    /// Matched-map value of the candidate the copy was refined from.
    pub matched: f32,
    /// `y + frame.h` exceeds the page height: the window's lower part lies in the next page.
    pub extends_below: bool,
    /// One entry per KEPT cell of [`DetectTemplate::cell_grid`], in grid order.
    pub cells: Vec<CellVerdict>,
}

impl Detection {
    /// How sure the detection is that this window holds the mark, in `0..=1`: the copy's
    /// agreement (`agree`), the share of its informative cells whose score is above
    /// `CELL_AGREE_SCORE`, i.e. the share of the judged mark area where the mark's own detail
    /// is visible. An accepted copy always has at least `AGREE_MIN` (0.7); on the prototype's
    /// golden chapters the weakest accepted copy cleared it by about 0.027 (port spec
    /// `dev-docs/watermark_blend_inversion/detect/explore-algo-result.md`). It is the one
    /// number shown to the user as a copy's confidence; no other field is folded into it.
    #[must_use]
    pub fn confidence(&self) -> f32 {
        self.agree.clamp(0.0, 1.0)
    }
}

/// The result of one page detection.
#[derive(Debug, Clone, PartialEq)]
pub struct PageDetections {
    /// Accepted copies whose origin lies on the page, sorted by `(y, x)`, pairwise not
    /// overlapping.
    pub detections: Vec<Detection>,
    /// Candidates of the matched map (page and context).
    pub candidates: usize,
    /// Rows of the next page used as context (0 without a usable next page).
    pub context_rows: u32,
}

/// Knobs of a detection: the memory budgets (tests shrink them) and a hook run right after the
/// matched map (tests flip `cancel` there).
struct DetectParams<'a> {
    block_bytes: usize,
    block_hard_bytes: usize,
    verdict_bytes: usize,
    after_map: Option<&'a (dyn Fn() + Sync)>,
}

/// The production knobs.
const PRODUCTION: DetectParams<'static> = DetectParams { block_bytes: DETECT_BLOCK_BYTES, block_hard_bytes: DETECT_BLOCK_HARD_BYTES, verdict_bytes: DETECT_VERDICT_BYTES, after_map: None };

/// An empty vector with room for `len` items, or [`DetectError::OutOfMemory`].
fn try_vec<T>(len: usize) -> Result<Vec<T>, DetectError> {
    let mut list = Vec::new();
    list.try_reserve_exact(len).map_err(|_| DetectError::OutOfMemory { bytes: len.saturating_mul(size_of::<T>()) })?;
    Ok(list)
}

/// Detects the copies of `t` on `page`. `next` is the following page of the chapter: when it
/// has the same width, its first `h + DETECT_CONTEXT_EXTRA_ROWS + h / NMS_DIVISOR` rows are
/// appended as context, so a copy whose window crosses the seam is found on THIS page (its
/// origin lies here); copies whose origin lies in the context are left to the next page's own
/// detection. Only `next` is read, so a returned window lies within this page and `next`.
/// Run [`drop_seam_duplicates`] on consecutive pages' results. A page narrower than the frame,
/// or shorter together with its context, gives an empty result.
///
/// Memory: one FFT block (`DETECT_BLOCK_BYTES`, the smallest block up to
/// `DETECT_BLOCK_HARD_BYTES`), the page's f32 matched map, its row-maximum map and raw peaks,
/// and the verdict tasks (`DETECT_VERDICT_BYTES`); every buffer is allocated with `try_reserve`.
///
/// # Errors
/// [`DetectError::Cancelled`] when `cancel` is set (checked per FFT block, during the peak
/// search and per `DETECT_CANDIDATE_BATCH` candidates); [`DetectError::PageTooWideForBudget`]
/// when the smallest FFT block exceeds `DETECT_BLOCK_HARD_BYTES`; [`DetectError::OutOfMemory`]
/// when a buffer cannot be allocated.
pub fn detect_page(t: &DetectTemplate, page: &RgbImage, next: Option<&RgbImage>, cancel: &AtomicBool) -> Result<PageDetections, DetectError> {
    detect_page_with(t, page, next, cancel, &PRODUCTION)
}

/// [`detect_page`] with explicit knobs.
fn detect_page_with(t: &DetectTemplate, page: &RgbImage, next: Option<&RgbImage>, cancel: &AtomicBool, params: &DetectParams<'_>) -> Result<PageDetections, DetectError> {
    let (width, page_h) = (widen(page.width()), widen(page.height()));
    let next = next.filter(|n| n.width() == page.width() && n.height() > 0);
    let wanted = t.h + widen(DETECT_CONTEXT_EXTRA_ROWS) + t.h / widen(NMS_DIVISOR);
    let context = next.map_or(0, |n| widen(n.height()).min(wanted));
    let rows = PageRows { page, next, page_h, width, height: page_h + context };
    let empty = PageDetections { detections: Vec::new(), candidates: 0, context_rows: to_u32(context) };
    if page_h == 0 || width < t.w || rows.height < t.h {
        return Ok(empty);
    }
    let map = matched::matched_map(t, &rows, params.block_bytes, params.block_hard_bytes, cancel)?;
    if let Some(hook) = params.after_map {
        hook();
    }
    let peaks = peaks::candidates(&map, t.h / widen(NMS_DIVISOR), t.w / widen(NMS_DIVISOR), MATCH_MIN, cancel)?;
    drop(map);
    // A candidate at row `page_h + REFINE_SHIFT` or below cannot be refined onto the page.
    let own_limit = page_h + widen(REFINE_SHIFT);
    let mut own: Vec<peaks::Peak> = try_vec(peaks.iter().filter(|p| p.y < own_limit).count())?;
    own.extend(peaks.iter().copied().filter(|p| p.y < own_limit));
    let verdicts = judge_all(t, &rows, &own, params.verdict_bytes, cancel)?;
    let kept_cells = f64::from(to_u32(t.kept.len()));
    let mut accepted: Vec<(Verdict, f32)> = try_vec(verdicts.len())?;
    accepted.extend(verdicts.into_iter().filter(|(v, _)| v.y < page_h && accepts(v, kept_cells)));
    // Overlap removal (`G:360-363`): most informative cells first, then the lowest side; stable.
    accepted.sort_by(|(a, _), (b, _)| b.informative.cmp(&a.informative).then(a.side.total_cmp(&b.side)));
    let mut found: Vec<(Verdict, f32)> = try_vec(accepted.len())?;
    for (v, matched) in accepted {
        let at = (i64::from(to_u32(v.y)), i64::from(to_u32(v.x)));
        if !found.iter().any(|(f, _)| seam::overlaps(t.frame, at, (i64::from(to_u32(f.y)), i64::from(to_u32(f.x))))) {
            found.push((v, matched));
        }
    }
    found.sort_by_key(|(v, _)| (v.y, v.x));
    let mut detections = try_vec(found.len())?;
    for (v, matched) in found {
        let mut cells = try_vec(v.cells.len())?;
        cells.extend(v.cells.iter().map(|&(score, informative)| CellVerdict { score: narrow(score), informative }));
        detections.push(Detection {
            x: to_u32(v.x),
            y: to_u32(v.y),
            median: narrow(v.median),
            side: narrow(v.side),
            agree: narrow(v.agree),
            informative: to_u32(v.informative),
            matched,
            extends_below: v.y + t.h > page_h,
            cells,
        });
    }
    Ok(PageDetections { detections, candidates: peaks.len(), context_rows: to_u32(context) })
}

/// The verdicts of `candidates` in their order (those that qualify), with each candidate's
/// matched value. Batches of `DETECT_CANDIDATE_BATCH` (cancel checked between them) are split
/// into at most `verdict_bytes / Scratch::bytes` contiguous groups (at least one, at most
/// rayon's thread count); each group runs on one task with one reused `Scratch`, so at most
/// that many scratches exist at once.
///
/// # Errors
/// [`DetectError::Cancelled`]; [`DetectError::OutOfMemory`] when a scratch or a list cannot be
/// allocated.
fn judge_all(t: &DetectTemplate, rows: &PageRows<'_>, candidates: &[peaks::Peak], verdict_bytes: usize, cancel: &AtomicBool) -> Result<Vec<(Verdict, f32)>, DetectError> {
    let tasks = (verdict_bytes / verdict::Scratch::bytes(t).max(1)).clamp(1, rayon::current_num_threads().max(1));
    let mut verdicts = try_vec(candidates.len())?;
    for batch in candidates.chunks(DETECT_CANDIDATE_BATCH) {
        if cancel.load(Ordering::Relaxed) {
            return Err(DetectError::Cancelled);
        }
        let parts: Vec<Result<Vec<(Verdict, f32)>, DetectError>> = batch
            .par_chunks(batch.len().div_ceil(tasks))
            .map(|group| {
                let mut scratch = verdict::Scratch::new(t)?;
                let mut out = try_vec(group.len())?;
                for p in group {
                    if let Some(v) = verdict::verdict(t, rows, p.y, p.x, &mut scratch)? {
                        out.push((v, p.value));
                    }
                }
                Ok(out)
            })
            .collect();
        for part in parts {
            verdicts.extend(part?);
        }
    }
    Ok(verdicts)
}

/// The accept tests of `G:357-358`.
fn accepts(v: &Verdict, kept_cells: f64) -> bool {
    (MED_MIN..=MED_MAX).contains(&v.median)
        && v.median - v.side >= PEAK_MIN
        && v.side <= SIDE_MAX
        && v.agree >= AGREE_MIN
        && f64::from(to_u32(v.informative)) >= INFO_MIN * kept_cells
}


#[cfg(test)]
mod tests;
