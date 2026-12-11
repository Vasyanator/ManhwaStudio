/*
File: crates/ms-watermark/src/initial.rs

Purpose:
The initial template build from 2-4 user picks (explore-algo S1, the prototype's
`G:initial_template` plus the re-offer of `F:main`): it fixes the template FRAME and every
pick's window origin, then offers the picks to a new `Library`.

Pipeline (`build_initial`):
1. validate the picks (count, page, size, context) and classify each by its border-ring median;
   at least one light and one dark pick;
2. the reference is the FIRST light pick; its presence map `mean_c |crop − bg| > PRES_THRESHOLD`
   gives the mark box (refused when empty or cut by the crop border away from a page edge);
3. crop alignment: integer (dy, dx) in ±`ALIGN_SEARCH` maximizing the zero-mean NCC of the
   overlap, light picks on presence maps, dark picks on Sobel edge maps (scipy `reflect`);
4. frame = mark box + `FRAME_MARGIN`, trimmed so every pick's window lies inside its own page
   (refused when the trim cuts into the mark box);
5. re-alignment: light picks by the smallest MSE against the reference window
   (±`REALIGN_LIGHT`), each dark pick by the smoothest opacity estimated from the light picks
   plus itself (±`REALIGN_DARK`);
6. per-pixel least squares over the picks (`G:estimate_template`), fit rms per pick, light picks
   above `OUTLIER_RMS_FACTOR` × the median rms dropped (and reported) and the estimate redone;
   `outside0 = max_c a < OUTSIDE_ALPHA`;
7. every kept pick is offered to a new library with `bg` = the median of its window over
   `outside0`; the library must yield a template.

Deviations from the prototype (documented in `MODULE_README.md`):
- a pick's background is the per-channel median of its border ring, not `crop[0, 0]`; it
  drives the light / dark side, the presence map and the initial estimate (equal on every
  golden pick);
- per page instead of a stitched strip: each pick's window is trimmed to its own page;
- the reference mark checks run before the alignment, so a flat reference is
  `NoMarkInReference`, not a disagreement;
- the outlier light pick is still dropped, but reported as `PickFitOutlier`; a pick whose
  window surroundings are not flat is a warning (`PickBackgroundNoisy`).

Shared helpers (crate-internal, used by `search` and `remove` too): `outside_median`,
`flat_stats` / `flat_stats_of` and `is_flat`, the one flatness rule.
*/

use image::RgbImage;
use rayon::prelude::*;

use crate::constants::{ALIGN_SEARCH, DARK_EDGE_NCC_MIN, FLAT_MAX, FLAT_STD_MAX, FRAME_MARGIN, LIGHT_NCC_MIN, MAX_FRAME_SIDE, MIN_OVERLAP, OUTLIER_RMS_FACTOR, OUTSIDE_ALPHA, PICKS_MAX, PICKS_MIN, PRES_THRESHOLD, REALIGN_DARK, REALIGN_LIGHT};
use crate::geometry::{Frame, PageKey, PickBackground, PxRect, widen};
use crate::library::{CopyWindow, Library, LibraryConstants, LibraryError, LibraryWarning, OfferOutcome, RefKind};
use crate::median::channel_medians;
use crate::pick::{PickError, pick_context_rect, ring_background};
use crate::search::SearchSetupError;
use crate::template::TemplateError;

/// One pick of a build: the dragged rectangle on its page and the context the caller cut
/// around it (at least [`crate::pick_context_rect`]).
#[derive(Debug, Clone)]
pub struct PickInput {
    /// Page the pick lies on.
    pub key: PageKey,
    /// Width of that decoded page.
    pub page_w: u32,
    /// Height of that decoded page.
    pub page_h: u32,
    /// The dragged rectangle, decoded-page px.
    pub rect: PxRect,
    /// The page pixels of the context rectangle.
    pub context: RgbImage,
    /// Top-left corner of `context` on the page, `[x, y]`.
    pub context_origin: [u32; 2],
}

/// How one pick was aligned to the reference (diagnostics; not needed to use the result).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickAlignment {
    /// Crop-level offset `[dx, dy]` of the pick's mark relative to the reference crop.
    pub offset: [i32; 2],
    /// Its NCC score (presence maps for a light pick, edge maps for a dark one); `None` for the
    /// reference itself.
    pub score: Option<f64>,
    /// Window-level re-alignment `[dx, dy]` applied after the crop alignment.
    pub realign: [i32; 2],
    /// Fit rms of the pick's window against the initial estimate.
    pub fit_rms: f64,
}

/// The result of [`build_initial`].
#[derive(Debug, Clone)]
pub struct InitialBuild {
    /// The new library holding the kept picks.
    pub library: Library,
    /// Window origin `[x, y]` (decoded-page px, on the pick's page) of every pick, in pick
    /// order (dropped outliers included).
    pub pick_origins: Vec<[u32; 2]>,
    /// Offer outcome of every pick, in pick order: `None` for a light pick dropped as a fit
    /// outlier ([`BuildWarning::PickFitOutlier`]), which is not offered.
    pub pick_offers: Vec<Option<OfferOutcome>>,
    /// Non-blocking concerns.
    pub warnings: Vec<BuildWarning>,
    /// Alignment diagnostics of every pick, in pick order.
    pub pick_alignments: Vec<PickAlignment>,
}

/// Why a build from picks failed. Indices name picks in the caller's order.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum BuildError {
    /// Not `PICKS_MIN..=PICKS_MAX` picks.
    #[error("{got} picks given, {PICKS_MIN} to {PICKS_MAX} are needed")]
    PickCount {
        /// Number of picks given.
        got: usize,
    },
    /// No pick lies on this background side.
    #[error("no pick on a {missing:?} background")]
    MissingBackgroundSide {
        /// The side without a pick.
        missing: PickBackground,
    },
    /// A pick rectangle is invalid.
    #[error("pick {pick}: {source}")]
    Pick {
        /// The pick.
        pick: usize,
        /// What is wrong with it.
        source: PickError,
    },
    /// The context does not cover what the build needs (a caller bug; never cropped silently).
    #[error("pick {pick}: the context does not cover the required rectangle")]
    ContextMismatch {
        /// The pick.
        pick: usize,
    },
    /// The reference pick shows no mark.
    #[error("the reference pick {reference} shows no mark")]
    NoMarkInReference {
        /// The reference pick.
        reference: usize,
    },
    /// The reference pick's rectangle cuts through its mark.
    #[error("the reference pick {reference} cuts through the mark")]
    ReferenceCutsMark {
        /// The reference pick.
        reference: usize,
    },
    /// A pick does not match the reference mark.
    #[error("pick {pick} does not match the reference mark (score {score:.3}{})", if *at_search_border { ", at the search border" } else { "" })]
    PicksDisagree {
        /// The pick.
        pick: usize,
        /// Its best NCC score.
        score: f64,
        /// The best offset lies on the border of the search range.
        at_search_border: bool,
    },
    /// The page edge cuts into this pick's mark, so the frame cannot hold the whole mark.
    #[error("pick {pick}: the page edge cuts into the mark")]
    MarkTrimmedAtEdge {
        /// The pick.
        pick: usize,
    },
    /// The frame would exceed `MAX_FRAME_SIDE`.
    #[error("template frame {frame} is too large")]
    FrameTooLarge {
        /// The frame.
        frame: Frame,
    },
    /// Offering a pick failed.
    #[error(transparent)]
    Library(#[from] LibraryError),
    /// The picks yield no template (e.g. their backgrounds are too alike).
    #[error(transparent)]
    Template(#[from] TemplateError),
    /// The initial estimate leaves no pixel outside the mark.
    #[error(transparent)]
    Search(#[from] SearchSetupError),
}

/// A non-blocking concern about a build.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BuildWarning {
    /// A light pick fit the initial estimate more than `OUTLIER_RMS_FACTOR` times worse than the
    /// median pick and was left out of the library.
    PickFitOutlier {
        /// The pick.
        pick: usize,
        /// Its fit rms.
        rms: f64,
    },
    /// A pick's window surroundings fail the pool flatness test (`FLAT_STD_MAX`, `FLAT_MAX`).
    PickBackgroundNoisy {
        /// The pick.
        pick: usize,
        /// Standard deviation of the outside pixels around the background.
        flat_std: f64,
        /// Largest absolute deviation.
        flat_max: f64,
    },
    /// The library's composition warning.
    Library(LibraryWarning),
}

/// A row-major `w × h` f64 map.
struct Plane {
    w: usize,
    h: usize,
    data: Vec<f64>,
}

impl Plane {
    fn at(&self, x: usize, y: usize) -> f64 {
        self.data[y * self.w + x]
    }
}

/// Per-pick state while building.
struct PickState {
    /// Background (border-ring median).
    bg: [f64; 3],
    side: PickBackground,
    /// The dragged rectangle's pixels.
    crop: RgbImage,
    /// Crop offset `(dy, dx)`.
    offset: (i64, i64),
    score: Option<f64>,
    /// Window origin `(y, x)` on the page, after re-alignment.
    origin: (i64, i64),
    realign: (i64, i64),
}

/// Builds the initial library from 2-4 picks (see the file header for the pipeline).
///
/// # Errors
/// Every [`BuildError`] variant except `Library` through a frame refusal; see each variant.
pub fn build_initial(picks: &[PickInput], constants: LibraryConstants) -> Result<InitialBuild, BuildError> {
    if !(PICKS_MIN..=PICKS_MAX).contains(&picks.len()) {
        return Err(BuildError::PickCount { got: picks.len() });
    }
    let rects: Vec<PxRect> = picks.iter().map(|p| p.rect).collect();
    let mut states = Vec::with_capacity(picks.len());
    for (index, pick) in picks.iter().enumerate() {
        let required = pick_context_rect(&rects, index, pick.page_w, pick.page_h).map_err(|source| BuildError::Pick { pick: index, source })?;
        check_context(pick, required).ok_or(BuildError::ContextMismatch { pick: index })?;
        let crop = cut(pick, i64::from(pick.rect.y), i64::from(pick.rect.x), pick.rect.h, pick.rect.w).ok_or(BuildError::ContextMismatch { pick: index })?;
        let bg = ring_background(&crop);
        states.push(PickState { bg, side: PickBackground::from_background(bg), crop, offset: (0, 0), score: None, origin: (0, 0), realign: (0, 0) });
    }
    let reference = states.iter().position(|s| s.side == PickBackground::Light).ok_or(BuildError::MissingBackgroundSide { missing: PickBackground::Light })?;
    if !states.iter().any(|s| s.side == PickBackground::Dark) {
        return Err(BuildError::MissingBackgroundSide { missing: PickBackground::Dark });
    }

    // Mark box of the reference, in reference-crop coordinates.
    let ref_pres = presence(&states[reference].crop, states[reference].bg);
    let mark = mark_box(&ref_pres).ok_or(BuildError::NoMarkInReference { reference })?;
    let ref_pick = &picks[reference];
    let cuts = (mark.x0 == 0 && ref_pick.rect.x != 0)
        || (mark.y0 == 0 && ref_pick.rect.y != 0)
        || (mark.x1 == ref_pres.w && ref_pick.rect.x + ref_pick.rect.w != ref_pick.page_w)
        || (mark.y1 == ref_pres.h && ref_pick.rect.y + ref_pick.rect.h != ref_pick.page_h);
    if cuts {
        return Err(BuildError::ReferenceCutsMark { reference });
    }

    align_crops(&mut states, reference, &ref_pres)?;

    // Frame in reference-crop coordinates: mark box + margin, trimmed per pick page.
    let margin = i64::from(FRAME_MARGIN);
    let (bx0, by0, bx1, by1) = (as_i64(mark.x0), as_i64(mark.y0), as_i64(mark.x1), as_i64(mark.y1));
    let (mut x0, mut y0, mut x1, mut y1) = (bx0 - margin, by0 - margin, bx1 + margin, by1 + margin);
    for (index, (pick, state)) in picks.iter().zip(&states).enumerate() {
        let px = i64::from(pick.rect.x) + state.offset.1;
        let py = i64::from(pick.rect.y) + state.offset.0;
        let (lo_x, lo_y, hi_x, hi_y) = (-px, -py, i64::from(pick.page_w) - px, i64::from(pick.page_h) - py);
        if lo_x > bx0 || lo_y > by0 || hi_x < bx1 || hi_y < by1 {
            return Err(BuildError::MarkTrimmedAtEdge { pick: index });
        }
        x0 = x0.max(lo_x);
        y0 = y0.max(lo_y);
        x1 = x1.min(hi_x);
        y1 = y1.min(hi_y);
    }
    let side = |len: i64| u32::try_from(len).unwrap_or(u32::MAX);
    let frame = Frame { w: side(x1 - x0), h: side(y1 - y0) };
    if !(1..=MAX_FRAME_SIDE).contains(&frame.w) || !(1..=MAX_FRAME_SIDE).contains(&frame.h) {
        return Err(BuildError::FrameTooLarge { frame });
    }
    for (pick, state) in picks.iter().zip(&mut states) {
        state.origin = (i64::from(pick.rect.y) + y0 + state.offset.0, i64::from(pick.rect.x) + x0 + state.offset.1);
    }

    realign(picks, &mut states, reference, frame)?;

    // Initial estimate, fit rms, outlier drop (`G:169-182`).
    let windows = states.iter().zip(picks).enumerate().map(|(index, (state, pick))| cut(pick, state.origin.0, state.origin.1, frame.h, frame.w).ok_or(BuildError::ContextMismatch { pick: index })).collect::<Result<Vec<_>, _>>()?;
    let all: Vec<usize> = (0..picks.len()).collect();
    let (m, a) = estimate(&windows, &states, &all);
    let fits: Vec<f64> = windows.iter().zip(&states).map(|(window, state)| fit_rms(window, state.bg, &m, &a)).collect();
    let median_fit = median(&fits);
    let kept: Vec<usize> = all.iter().copied().filter(|&i| states[i].side == PickBackground::Dark || fits[i] <= OUTLIER_RMS_FACTOR * median_fit).collect();
    let mut warnings: Vec<BuildWarning> = all.iter().filter(|i| !kept.contains(i)).map(|&pick| BuildWarning::PickFitOutlier { pick, rms: fits[pick] }).collect();
    let a = if kept.len() < all.len() { estimate(&windows, &states, &kept).1 } else { a };
    let outside: Vec<bool> = a.as_chunks::<3>().0.iter().map(|px| px[0].max(px[1]).max(px[2]) < OUTSIDE_ALPHA).collect();
    if !outside.contains(&true) {
        return Err(SearchSetupError::NoOutsideFrame.into());
    }

    let mut library = Library::new(frame, constants)?;
    let mut pick_offers = Vec::with_capacity(windows.len());
    for (index, window) in windows.iter().enumerate() {
        let bg = outside_median(window, &outside).ok_or(SearchSetupError::NoOutsideFrame)?;
        let (flat_std, flat_max) = flat_stats(window, &outside, bg);
        if !is_flat(flat_std, flat_max) {
            warnings.push(BuildWarning::PickBackgroundNoisy { pick: index, flat_std, flat_max });
        }
        if !kept.contains(&index) {
            pick_offers.push(None);
            continue;
        }
        let state = &states[index];
        let (x, y) = (origin_u32(state.origin.1, index)?, origin_u32(state.origin.0, index)?);
        pick_offers.push(Some(library.offer(CopyWindow { key: picks[index].key.clone(), x, y, kind: RefKind::Pick, window: window.clone(), bg })?));
    }
    library.template()?;
    warnings.extend(library.warnings().into_iter().map(BuildWarning::Library));

    let pick_origins = states.iter().enumerate().map(|(index, state)| Ok([origin_u32(state.origin.1, index)?, origin_u32(state.origin.0, index)?])).collect::<Result<Vec<_>, BuildError>>()?;
    let pick_alignments = states
        .iter()
        .zip(&fits)
        .map(|(state, &fit_rms)| PickAlignment { offset: [to_i32(state.offset.1), to_i32(state.offset.0)], score: state.score, realign: [to_i32(state.realign.1), to_i32(state.realign.0)], fit_rms })
        .collect();
    Ok(InitialBuild { library, pick_origins, pick_offers, warnings, pick_alignments })
}

/// `Some(())` when `pick.context` is consistent with its origin, lies inside the page and
/// covers `required`.
fn check_context(pick: &PickInput, required: PxRect) -> Option<()> {
    let [cx, cy] = pick.context_origin;
    let (cw, ch) = pick.context.dimensions();
    let right = cx.checked_add(cw)?;
    let bottom = cy.checked_add(ch)?;
    let inside_page = right <= pick.page_w && bottom <= pick.page_h;
    let covers = cx <= required.x && cy <= required.y && right >= required.x + required.w && bottom >= required.y + required.h;
    (inside_page && covers).then_some(())
}

/// Cuts the `w × h` window at page position `(y, x)` out of the pick's context; `None` when it
/// does not lie fully inside the context.
fn cut(pick: &PickInput, y: i64, x: i64, h: u32, w: u32) -> Option<RgbImage> {
    let local_x = u32::try_from(x - i64::from(pick.context_origin[0])).ok()?;
    let local_y = u32::try_from(y - i64::from(pick.context_origin[1])).ok()?;
    if local_x.checked_add(w)? > pick.context.width() || local_y.checked_add(h)? > pick.context.height() {
        return None;
    }
    Some(image::imageops::crop_imm(&pick.context, local_x, local_y, w, h).to_image())
}

/// A page origin as `u32` (never negative after the frame trim; checked anyway).
fn origin_u32(value: i64, pick: usize) -> Result<u32, BuildError> {
    u32::try_from(value).map_err(|_| BuildError::ContextMismatch { pick })
}

/// Lossless `usize` -> `i64` for image dimensions (at most `u32::MAX`).
fn as_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// An alignment offset as `i32` (bounded by the ±`ALIGN_SEARCH` + re-alignment ranges).
fn to_i32(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// Presence map `mean_c |crop − bg|` (`G:96`).
fn presence(crop: &RgbImage, bg: [f64; 3]) -> Plane {
    let data = crop.pixels().map(|pixel| pixel.0.iter().zip(bg).map(|(&v, b)| (f64::from(v) - b).abs()).sum::<f64>() / 3.0).collect();
    Plane { w: widen(crop.width()), h: widen(crop.height()), data }
}

/// Edge map `hypot(sobel_y(L), sobel_x(L))` of the channel mean `L` (`G:97`), with scipy's
/// `ndi.sobel` semantics: derivative `[-1, 0, 1]` along the axis, smoothing `[1, 2, 1]` across
/// it, `reflect` boundary (index −1 reads 0, index n reads n − 1).
fn edges(crop: &RgbImage) -> Plane {
    let (w, h) = (widen(crop.width()), widen(crop.height()));
    let lum: Vec<f64> = crop.pixels().map(|pixel| pixel.0.iter().map(|&v| f64::from(v)).sum::<f64>() / 3.0).collect();
    let at = |x: isize, y: isize| -> f64 {
        let clamp = |v: isize, n: usize| usize::try_from(v.max(0)).unwrap_or(0).min(n - 1);
        lum[clamp(y, h) * w + clamp(x, w)]
    };
    let mut data = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let (xi, yi) = (isize::try_from(x).unwrap_or(0), isize::try_from(y).unwrap_or(0));
            // Axis 0 (rows): derivative along y, smoothing along x.
            let dy = |dx: isize| at(xi + dx, yi + 1) - at(xi + dx, yi - 1);
            let sy = dy(-1) + 2.0 * dy(0) + dy(1);
            let dx = |dy: isize| at(xi + 1, yi + dy) - at(xi - 1, yi + dy);
            let sx = dx(-1) + 2.0 * dx(0) + dx(1);
            data.push(sy.hypot(sx));
        }
    }
    Plane { w, h, data }
}

/// Half-open mark box `[x0, x1) × [y0, y1)` in crop coordinates.
struct MarkBox {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

/// Bounding box of `pres > PRES_THRESHOLD`, or `None` when no pixel exceeds it.
fn mark_box(pres: &Plane) -> Option<MarkBox> {
    let mut found: Option<MarkBox> = None;
    for y in 0..pres.h {
        for x in 0..pres.w {
            if pres.at(x, y) > PRES_THRESHOLD {
                let b = found.get_or_insert(MarkBox { x0: x, y0: y, x1: x + 1, y1: y + 1 });
                b.x0 = b.x0.min(x);
                b.y0 = b.y0.min(y);
                b.x1 = b.x1.max(x + 1);
                b.y1 = b.y1.max(y + 1);
            }
        }
    }
    found
}

/// Aligns every non-reference pick's crop to the reference (`G:99-124`) and checks agreement.
fn align_crops(states: &mut [PickState], reference: usize, ref_pres: &Plane) -> Result<(), BuildError> {
    let ref_edges = edges(&states[reference].crop);
    for (index, state) in states.iter_mut().enumerate() {
        if index == reference {
            continue;
        }
        let (fa, fb, minimum) = match state.side {
            PickBackground::Light => (ref_pres, presence(&state.crop, state.bg), LIGHT_NCC_MIN),
            PickBackground::Dark => (&ref_edges, edges(&state.crop), DARK_EDGE_NCC_MIN),
        };
        // Unreachable for validated picks (offset (0, 0) overlaps by at least MIN_PICK_SIDE).
        let (score, dy, dx) = align(fa, &fb).ok_or(BuildError::Pick { pick: index, source: PickError::TooSmall { w: state.crop.width(), h: state.crop.height(), min: MIN_OVERLAP } })?;
        let limit = i64::from(ALIGN_SEARCH);
        let at_search_border = dy.abs() == limit || dx.abs() == limit;
        // A NaN score disagrees too.
        let agrees = score.partial_cmp(&minimum).is_some_and(std::cmp::Ordering::is_ge);
        if !agrees || at_search_border {
            return Err(BuildError::PicksDisagree { pick: index, score, at_search_border });
        }
        state.offset = (dy, dx);
        state.score = Some(score);
    }
    Ok(())
}

/// Integer `(dy, dx)` in ±`ALIGN_SEARCH` such that `fb[y + dy, x + dx] ≈ fa[y, x]`, maximizing
/// the zero-mean NCC of the overlap (`G:99-114`); offsets whose overlap is under `MIN_OVERLAP`
/// in either direction are skipped. Ties keep the first offset in `dy`, then `dx` order.
/// Returns `(score, dy, dx)`, or `None` when no offset overlaps enough.
fn align(fa: &Plane, fb: &Plane) -> Option<(f64, i64, i64)> {
    let limit = i64::from(ALIGN_SEARCH);
    let offsets: Vec<(i64, i64)> = (-limit..=limit).flat_map(|dy| (-limit..=limit).map(move |dx| (dy, dx))).collect();
    let scores: Vec<Option<f64>> = offsets.par_iter().map(|&(dy, dx)| ncc_at(fa, fb, dy, dx)).collect();
    let mut best: Option<(f64, i64, i64)> = None;
    for (&(dy, dx), score) in offsets.iter().zip(scores) {
        if let Some(score) = score
            && best.is_none_or(|(b, _, _)| score > b)
        {
            best = Some((score, dy, dx));
        }
    }
    best
}

/// Zero-mean NCC of the overlap of `fa` and `fb` shifted by `(dy, dx)`; `None` when the overlap
/// is under `MIN_OVERLAP` in either direction.
fn ncc_at(fa: &Plane, fb: &Plane, dy: i64, dx: i64) -> Option<f64> {
    let (ya, yb) = (usize::try_from((-dy).max(0)).ok()?, usize::try_from(dy.max(0)).ok()?);
    let (xa, xb) = (usize::try_from((-dx).max(0)).ok()?, usize::try_from(dx.max(0)).ok()?);
    let h = fa.h.checked_sub(ya)?.min(fb.h.checked_sub(yb)?);
    let w = fa.w.checked_sub(xa)?.min(fb.w.checked_sub(xb)?);
    let min = widen(MIN_OVERLAP);
    if h < min || w < min {
        return None;
    }
    let count = as_f64(h * w);
    let (mut sum_a, mut sum_b) = (0.0, 0.0);
    for y in 0..h {
        for x in 0..w {
            sum_a += fa.at(xa + x, ya + y);
            sum_b += fb.at(xb + x, yb + y);
        }
    }
    let (mean_a, mean_b) = (sum_a / count, sum_b / count);
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for y in 0..h {
        for x in 0..w {
            let a = fa.at(xa + x, ya + y) - mean_a;
            let b = fb.at(xb + x, yb + y) - mean_b;
            ab += a * b;
            aa += a * a;
            bb += b * b;
        }
    }
    Some(ab / (aa * bb + 1e-9).sqrt())
}

/// `usize` -> `f64` for pixel and value counts (far below 2^53).
#[expect(clippy::cast_precision_loss, reason = "pixel counts are far below 2^53, so the conversion is exact")]
pub(crate) fn as_f64(value: usize) -> f64 {
    value as f64
}

/// Window-level re-alignment (`G:143-168`): light picks by the smallest MSE against the
/// reference window within ±`REALIGN_LIGHT`, then each dark pick by the smoothest opacity of
/// the light picks plus itself within ±`REALIGN_DARK`; only window positions inside the pick's
/// page are tried. Ties keep the first offset in `dy`, then `dx` order.
fn realign(picks: &[PickInput], states: &mut [PickState], reference: usize, frame: Frame) -> Result<(), BuildError> {
    let window_at = |index: usize, origin: (i64, i64)| cut(&picks[index], origin.0, origin.1, frame.h, frame.w);
    let inside = |index: usize, (y, x): (i64, i64)| y >= 0 && x >= 0 && y + i64::from(frame.h) <= i64::from(picks[index].page_h) && x + i64::from(frame.w) <= i64::from(picks[index].page_w);
    let reference_window = window_at(reference, states[reference].origin).ok_or(BuildError::ContextMismatch { pick: reference })?;
    let light: Vec<usize> = (0..states.len()).filter(|&i| states[i].side == PickBackground::Light).collect();
    let range = i64::from(REALIGN_LIGHT);
    for &index in &light {
        if index == reference {
            continue;
        }
        let base = states[index].origin;
        let mut best: Option<(f64, i64, i64)> = None;
        for dy in -range..=range {
            for dx in -range..=range {
                let origin = (base.0 + dy, base.1 + dx);
                if !inside(index, origin) {
                    continue;
                }
                let window = window_at(index, origin).ok_or(BuildError::ContextMismatch { pick: index })?;
                let mse = window.as_raw().iter().zip(reference_window.as_raw()).map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2)).sum::<f64>() / as_f64(window.as_raw().len());
                if best.is_none_or(|(b, _, _)| mse < b) {
                    best = Some((mse, dy, dx));
                }
            }
        }
        if let Some((_, dy, dx)) = best {
            states[index].origin = (base.0 + dy, base.1 + dx);
            states[index].realign = (dy, dx);
        }
    }
    let light_windows = light.iter().map(|&i| window_at(i, states[i].origin).ok_or(BuildError::ContextMismatch { pick: i })).collect::<Result<Vec<_>, _>>()?;
    let light_bgs: Vec<[f64; 3]> = light.iter().map(|&i| states[i].bg).collect();
    let range = i64::from(REALIGN_DARK);
    for (index, state) in states.iter_mut().enumerate() {
        if state.side != PickBackground::Dark {
            continue;
        }
        let base = state.origin;
        let mut best: Option<(f64, i64, i64)> = None;
        for dy in -range..=range {
            for dx in -range..=range {
                let origin = (base.0 + dy, base.1 + dx);
                if !inside(index, origin) {
                    continue;
                }
                let window = window_at(index, origin).ok_or(BuildError::ContextMismatch { pick: index })?;
                let mut set: Vec<(&[u8], [f64; 3])> = light_windows.iter().map(|w| w.as_raw().as_slice()).zip(light_bgs.iter().copied()).collect();
                set.push((window.as_raw().as_slice(), state.bg));
                let (_, a) = estimate_raw(&set);
                let rough = roughness(&a, frame);
                if best.is_none_or(|(b, _, _)| rough < b) {
                    best = Some((rough, dy, dx));
                }
            }
        }
        if let Some((_, dy, dx)) = best {
            state.origin = (base.0 + dy, base.1 + dx);
            state.realign = (dy, dx);
        }
    }
    Ok(())
}

/// `G:estimate_template` over the picks `which` (windows and backgrounds by pick index).
fn estimate(windows: &[RgbImage], states: &[PickState], which: &[usize]) -> (Vec<f64>, Vec<f64>) {
    let set: Vec<(&[u8], [f64; 3])> = which.iter().map(|&i| (windows[i].as_raw().as_slice(), states[i].bg)).collect();
    estimate_raw(&set)
}

/// Per pixel and channel least squares of `y = O − bg` on `x = bg` over the given windows
/// (`G:229-242`): `slope = Σ(x − x̄)(y − ȳ) / max(Σ(x − x̄)², 1e-9)`, `a = clip(−slope, 0,
/// ALPHA_MAX)`, `m = clip(ȳ + a·x̄, 0, 255·a)`. Returns `(m, a)`, `h·w·3` values each.
fn estimate_raw(set: &[(&[u8], [f64; 3])]) -> (Vec<f64>, Vec<f64>) {
    let n = as_f64(set.len());
    let values = set.first().map_or(0, |(w, _)| w.len());
    let xm: [f64; 3] = std::array::from_fn(|c| set.iter().map(|(_, bg)| bg[c]).sum::<f64>() / n);
    let sxx: [f64; 3] = std::array::from_fn(|c| set.iter().map(|(_, bg)| (bg[c] - xm[c]).powi(2)).sum::<f64>().max(1e-9));
    let mut m = Vec::with_capacity(values);
    let mut a = Vec::with_capacity(values);
    for v in 0..values {
        let c = v % 3;
        let ym = set.iter().map(|(w, bg)| f64::from(w[v]) - bg[c]).sum::<f64>() / n;
        let sxy: f64 = set.iter().map(|(w, bg)| (bg[c] - xm[c]) * (f64::from(w[v]) - bg[c] - ym)).sum();
        let alpha = (-(sxy / sxx[c])).clamp(0.0, crate::constants::ALPHA_MAX);
        a.push(alpha);
        m.push((ym + alpha * xm[c]).clamp(0.0, 255.0 * alpha));
    }
    (m, a)
}

/// `mean|diff_y ā| + mean|diff_x ā|` of the channel-mean opacity `ā` (`G:163`).
fn roughness(a: &[f64], frame: Frame) -> f64 {
    let (w, h) = (widen(frame.w), widen(frame.h));
    let mean: Vec<f64> = a.as_chunks::<3>().0.iter().map(|px| (px[0] + px[1] + px[2]) / 3.0).collect();
    let mut ry = 0.0;
    for y in 1..h {
        for x in 0..w {
            ry += (mean[y * w + x] - mean[(y - 1) * w + x]).abs();
        }
    }
    let mut rx = 0.0;
    for y in 0..h {
        for x in 1..w {
            rx += (mean[y * w + x] - mean[y * w + x - 1]).abs();
        }
    }
    // A one-pixel side has no differences along it; numpy's mean of an empty array is NaN, which
    // would lose every comparison, so count it as perfectly smooth instead.
    let part = |sum: f64, count: usize| if count == 0 { 0.0 } else { sum / as_f64(count) };
    part(ry, (h.saturating_sub(1)) * w) + part(rx, h * w.saturating_sub(1))
}

/// `sqrt(mean((O − m − (1 − a)·bg)²))` of one window (`G:172`).
fn fit_rms(window: &RgbImage, bg: [f64; 3], m: &[f64], a: &[f64]) -> f64 {
    let raw = window.as_raw();
    let sum: f64 = raw.iter().enumerate().map(|(v, &o)| (f64::from(o) - m[v] - (1.0 - a[v]) * bg[v % 3]).powi(2)).sum();
    (sum / as_f64(raw.len())).sqrt()
}

/// numpy median of `values` (an even count averages the two middle values).
fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    if n == 0 {
        return f64::NAN;
    }
    f64::midpoint(sorted[(n - 1) / 2], sorted[n / 2])
}

/// Per-channel median of a window over the `outside` pixels (`F:bg_of`).
pub(crate) fn outside_median(window: &RgbImage, outside: &[bool]) -> Option<[f64; 3]> {
    channel_medians(window.as_raw().as_chunks::<3>().0.iter().zip(outside).filter(|&(_, &o)| o).map(|(px, _)| px))
}

/// `(std, max |·|)` of `O − bg` over the `outside` pixels, every channel value pooled
/// (`F:flat_stats`; population standard deviation).
pub(crate) fn flat_stats(window: &RgbImage, outside: &[bool], bg: [f64; 3]) -> (f64, f64) {
    flat_stats_of(&window.as_raw().as_chunks::<3>().0.iter().zip(outside).filter(|&(_, &o)| o).map(|(px, _)| px), bg)
}

/// `(std, max |·|)` of `O − bg` over `pixels`, every channel value pooled, in iteration order
/// (the one flatness statistic: [`flat_stats`] and the removal's clipped area); `(NaN, NaN)` for
/// no pixel.
pub(crate) fn flat_stats_of<'a>(pixels: &(impl Iterator<Item = &'a [u8; 3]> + Clone), bg: [f64; 3]) -> (f64, f64) {
    let deviations = || pixels.clone().flat_map(move |px| (0..3).map(move |c| f64::from(px[c]) - bg[c]));
    let count = deviations().count();
    if count == 0 {
        return (f64::NAN, f64::NAN);
    }
    let mean = deviations().sum::<f64>() / as_f64(count);
    let var = deviations().map(|d| (d - mean).powi(2)).sum::<f64>() / as_f64(count);
    let max = deviations().fold(0.0f64, |acc, d| acc.max(d.abs()));
    (var.sqrt(), max)
}

/// The one flatness predicate of the engine (`G:33`): surroundings with these [`flat_stats`] are
/// flat (build pool, pick check, removal's uniform class). `false` for NaN statistics.
pub(crate) fn is_flat(flat_std: f64, flat_max: f64) -> bool {
    flat_std < FLAT_STD_MAX && flat_max <= FLAT_MAX
}

#[cfg(test)]
mod tests;
