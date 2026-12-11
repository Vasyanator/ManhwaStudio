//! The cell verdict of one candidate (`G:cell_state`, `G:verdict`, `G:307-342`).
//!
//! A window's cell state: `O = hp(luminance of the window ALONE)` (nearest padding at the
//! window's edges); per kept cell `bg = clip((ΣMb·Ab − ΣOb·Ab)/ΣAb², 0, 255)`,
//! `Wc = Mb − bg·Ab`, `WW = ΣWc²`, score `s = (2·ΣOb·Wc − WW)/WW` (1 = the mark at full
//! amplitude, 0 = nothing), informative when `ΣOb² > INFO_SHARE·Σ(Mb − 128·Ab)²`. A cell with
//! `ΣAb² = 0` or `WW = 0` (undefined in the prototype) is not informative, score 0.
//!
//! The verdict refines the origin over ±`REFINE_SHIFT` (rows outer, columns inner; the FIRST
//! strictly greater median wins), skipping windows outside the rows and windows with fewer than
//! `MIN_INFORMATIVE_CELLS` informative cells, then measures the four ±`SIDE_SHIFT` side windows
//! of the best origin (`side` = their largest median, −1 when none qualifies).

use super::gauss::high_pass_into;
use super::matched::try_zeroed;
use super::{DetectError, DetectTemplate, KeptCell, PageRows};
use crate::constants::{CELL_AGREE_SCORE, MIN_INFORMATIVE_CELLS, REFINE_SHIFT, SIDE_SHIFT};

/// The verdict of one candidate: refined origin and its numbers (f64, as in the prototype).
#[derive(Debug, Clone)]
pub(crate) struct Verdict {
    pub(crate) y: usize,
    pub(crate) x: usize,
    pub(crate) median: f64,
    pub(crate) side: f64,
    pub(crate) agree: f64,
    pub(crate) informative: usize,
    /// Score and informative flag of every kept cell at the refined origin.
    pub(crate) cells: Vec<(f64, bool)>,
}

/// Buffers of one verdict task, reused for every window it judges.
pub(crate) struct Scratch {
    luminance: Vec<f64>,
    hp: Vec<f64>,
    vertical: Vec<f64>,
    /// Cell state of the window judged last.
    cells: Vec<(f64, bool)>,
    /// Cell state of the best refined window so far.
    best: Vec<(f64, bool)>,
    /// Informative scores of the window judged last (median input).
    scores: Vec<f64>,
}

impl Scratch {
    /// Bytes [`Scratch::new`] allocates for `t` (the per-task verdict memory).
    pub(crate) fn bytes(t: &DetectTemplate) -> usize {
        let pixels = t.w.saturating_mul(t.h);
        let kept = t.kept.len();
        pixels.saturating_mul(2 * size_of::<f64>()).saturating_add(t.w * size_of::<f64>()).saturating_add(kept.saturating_mul(2 * size_of::<(f64, bool)>() + size_of::<f64>()))
    }

    /// Allocates the buffers for `t`.
    ///
    /// # Errors
    /// [`DetectError::OutOfMemory`] when a buffer cannot be allocated.
    pub(crate) fn new(t: &DetectTemplate) -> Result<Self, DetectError> {
        let kept = t.kept.len();
        Ok(Self {
            luminance: try_zeroed(t.w * t.h)?,
            hp: try_zeroed(t.w * t.h)?,
            vertical: try_zeroed(t.w)?,
            cells: try_zeroed(kept)?,
            best: try_zeroed(kept)?,
            scores: try_zeroed(kept)?,
        })
    }
}

/// numpy's median: the middle value, or the mean of the two middle values for an even count;
/// `None` for an empty slice. Values must not be NaN (scores of informative cells are finite).
pub(crate) fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 { values[mid] } else { f64::midpoint(values[mid - 1], values[mid]) })
}

/// The cell state of the window at `(y, x)` (may be negative) into `scratch.cells`; `false`
/// when the window leaves `rows`.
pub(crate) fn cell_state(t: &DetectTemplate, rows: &PageRows<'_>, y: isize, x: isize, scratch: &mut Scratch) -> bool {
    let (Ok(top), Ok(left)) = (usize::try_from(y), usize::try_from(x)) else { return false };
    if top + t.h > rows.height || left + t.w > rows.width {
        return false;
    }
    for (i, row) in scratch.luminance.chunks_exact_mut(t.w).enumerate() {
        rows.luminance_row(top + i, left, row);
    }
    high_pass_into(&scratch.luminance, t.w, t.h, &mut scratch.vertical, &mut scratch.hp);
    let hp = &scratch.hp;
    for (cell, out) in t.kept.iter().zip(scratch.cells.iter_mut()) {
        *out = cell_score(t, cell, hp);
    }
    true
}

/// Score and informative flag of one kept cell over the window high-pass `hp`.
fn cell_score(t: &DetectTemplate, cell: &KeptCell, hp: &[f64]) -> (f64, bool) {
    let mut oa = 0.0f64;
    let mut oo = 0.0f64;
    for cy in cell.y0..cell.y1 {
        for cx in cell.x0..cell.x1 {
            let at = cy * t.w + cx;
            oa += hp[at] * t.a_hp[at];
            oo += hp[at] * hp[at];
        }
    }
    let bg = ((cell.ma - oa) / cell.aa).clamp(0.0, 255.0);
    if cell.aa == 0.0 || bg.is_nan() {
        return (0.0, false);
    }
    let mut ow = 0.0f64;
    let mut ww = 0.0f64;
    for cy in cell.y0..cell.y1 {
        for cx in cell.x0..cell.x1 {
            let at = cy * t.w + cx;
            let wc = t.m_hp[at] - bg * t.a_hp[at];
            ww += wc * wc;
            ow += hp[at] * wc;
        }
    }
    if ww == 0.0 {
        return (0.0, false);
    }
    ((2.0 * ow - ww) / ww, oo > cell.info_threshold)
}

/// The median over the informative cells of the window at `(y, x)` (its state left in
/// `scratch.cells`), when the window lies in `rows` and has at least `MIN_INFORMATIVE_CELLS`
/// informative cells.
fn judged(t: &DetectTemplate, rows: &PageRows<'_>, y: isize, x: isize, scratch: &mut Scratch) -> Option<f64> {
    if !cell_state(t, rows, y, x, scratch) {
        return None;
    }
    scratch.scores.clear();
    scratch.scores.extend(scratch.cells.iter().filter(|(_, info)| *info).map(|(s, _)| *s));
    if scratch.scores.len() < MIN_INFORMATIVE_CELLS {
        return None;
    }
    median(&mut scratch.scores)
}

/// The verdict of the candidate at `(cy, cx)`, `Ok(None)` when no refined window qualifies.
///
/// # Errors
/// [`DetectError::OutOfMemory`] when the verdict's cell list cannot be allocated.
pub(crate) fn verdict(t: &DetectTemplate, rows: &PageRows<'_>, cy: usize, cx: usize, scratch: &mut Scratch) -> Result<Option<Verdict>, DetectError> {
    let refine = isize::try_from(REFINE_SHIFT).unwrap_or(0);
    let (Ok(cy), Ok(cx)) = (isize::try_from(cy), isize::try_from(cx)) else { return Ok(None) };
    let mut best: Option<(isize, isize, f64)> = None;
    for dy in -refine..=refine {
        for dx in -refine..=refine {
            let Some(med) = judged(t, rows, cy + dy, cx + dx, scratch) else { continue };
            if best.is_none_or(|b| med > b.2) {
                best = Some((cy + dy, cx + dx, med));
                std::mem::swap(&mut scratch.cells, &mut scratch.best);
            }
        }
    }
    let Some((by, bx, med)) = best else { return Ok(None) };
    let shift = isize::try_from(SIDE_SHIFT).unwrap_or(0);
    let mut side: Option<f64> = None;
    for (sy, sx) in [(shift, 0), (-shift, 0), (0, shift), (0, -shift)] {
        if let Some(m) = judged(t, rows, by + sy, bx + sx, scratch) {
            side = Some(side.map_or(m, |s| s.max(m)));
        }
    }
    let informative = scratch.best.iter().filter(|(_, info)| *info).count();
    let agreeing = scratch.best.iter().filter(|(s, info)| *info && *s > CELL_AGREE_SCORE).count();
    let agree = f64::from(u32::try_from(agreeing).unwrap_or(u32::MAX)) / f64::from(u32::try_from(informative).unwrap_or(u32::MAX));
    let mut cells = Vec::new();
    cells.try_reserve_exact(scratch.best.len()).map_err(|_| DetectError::OutOfMemory { bytes: scratch.best.len().saturating_mul(size_of::<(f64, bool)>()) })?;
    cells.extend_from_slice(&scratch.best);
    let (Ok(y), Ok(x)) = (usize::try_from(by), usize::try_from(bx)) else { return Ok(None) };
    Ok(Some(Verdict { y, x, median: med, side: side.unwrap_or(-1.0), agree, informative, cells }))
}

#[cfg(test)]
mod tests {
    use super::median;

    #[test]
    fn median_is_numpy_median() {
        assert_eq!(median(&mut []), None);
        assert_eq!(median(&mut [3.0]), Some(3.0));
        assert_eq!(median(&mut [5.0, 1.0, 3.0]), Some(3.0));
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), Some(2.5));
    }
}
