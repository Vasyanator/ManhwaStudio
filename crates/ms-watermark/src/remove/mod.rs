/*
File: crates/ms-watermark/src/remove/mod.rs

Purpose:
The removal maths of one detected copy (explore-algo §1, §3, §6): how a copy is classified
(uniform or textured surroundings, cut or not) and how the pixels of the WORKING PAGE `P` (the
clean over the source, as the canvas shows the page) are restored, either by inverting the blend
model `O = m + (1 − a)·bg` with `O = P` or, on a uniform background, by a plain fill with the
outside median of `P`.

Main responsibilities:
- `RemovalParams` (+ `default_for`, `validate`): the user's per-copy parameters.
- `classify`: `Classification` of a copy over the caller's `RemovalArea` (flatness on `P`; cut
  when `P` visibly differs from the source under the clean on a mark pixel, or a mark pixel lies
  past the copy's own page: off the area or on the next page's rows of a seam stack).
- `remove_copy`: the restored pixels `R(P)` and the set of pixels the removal writes.

Notes:
Works on a caller-cut AREA (the window grown by `REMOVAL_MARGIN`, clipped to the page or the two
stacked pages of a seam copy); every template pixel falling outside the area is skipped, never an
error. The final pixel (`lerp(P, R(P), keep)`) is the consumer's (contract in
`MODULE_README.md`). GUI-free, no I/O, no logging, no threads.
*/

use std::fmt;

use image::{Rgb, RgbImage};

use crate::constants::{ALPHA_MAX, CUT_CLEAN_TOL, FILL_DILATE_DEFAULT, FILL_DILATE_MAX, OFFSET_MAX, STRENGTH_DEFAULT, STRENGTH_MAX, STRENGTH_MIN};
use crate::geometry::widen;
use crate::initial::{flat_stats_of, is_flat};
use crate::median::channel_medians;
use crate::template::Template;

/// The surroundings class of a copy (explore-algo §2-§3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyClass {
    /// The outside pixels pass the build's flatness test: a plain fill removes the mark.
    Uniform,
    /// Anything else, including a copy with no outside pixel inside its area.
    Textured,
}

/// What [`classify`] found for one copy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Classification {
    /// Uniform or textured surroundings (flatness of `P` around the outside median).
    pub class: CopyClass,
    /// The mark is cut (see [`classify`]): the clean visibly changes a mark pixel, or a mark
    /// pixel lies past the copy's own page.
    pub cut: bool,
    /// Population standard deviation of `P − median` over the in-area outside pixels
    /// (NaN when there is none).
    pub flat_std: f64,
    /// Largest `|P − median|` over the same pixels (NaN when there is none).
    pub flat_max: f64,
}

/// The per-copy removal parameters (explore-algo §4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RemovalParams {
    /// Fill the mark with the outside median instead of inverting the blend.
    pub uniform_fill: bool,
    /// Strength `k` of the inversion, `STRENGTH_MIN..=STRENGTH_MAX`: `m' = k·m`,
    /// `a' = min(k·a, ALPHA_MAX)`. Unused by the fill.
    pub strength: f32,
    /// Integer horizontal offset from the detected origin, `|dx| <= OFFSET_MAX`.
    pub dx: i8,
    /// Integer vertical offset from the detected origin, `|dy| <= OFFSET_MAX`.
    pub dy: i8,
    /// Square dilation of the fill region in pixels, `0..=FILL_DILATE_MAX`. Unused by the
    /// inversion.
    pub fill_dilate: u8,
}

impl RemovalParams {
    /// The defaults for a copy of `class`: fill on a uniform background, strength
    /// `STRENGTH_DEFAULT`, no offset, dilation `FILL_DILATE_DEFAULT`.
    #[must_use]
    pub fn default_for(class: CopyClass) -> Self {
        let uniform_fill = match class {
            CopyClass::Uniform => true,
            CopyClass::Textured => false,
        };
        Self { uniform_fill, strength: STRENGTH_DEFAULT, dx: 0, dy: 0, fill_dilate: FILL_DILATE_DEFAULT }
    }

    /// Checks every parameter against its range.
    ///
    /// # Errors
    /// [`RemovalError::BadParams`] for a non-finite strength or one outside
    /// `STRENGTH_MIN..=STRENGTH_MAX`, an offset beyond `OFFSET_MAX` or a dilation above
    /// `FILL_DILATE_MAX`.
    pub fn validate(&self) -> Result<(), RemovalError> {
        let strength_ok = (STRENGTH_MIN..=STRENGTH_MAX).contains(&self.strength);
        let offset_ok = self.dx.unsigned_abs() <= OFFSET_MAX && self.dy.unsigned_abs() <= OFFSET_MAX;
        if strength_ok && offset_ok && self.fill_dilate <= FILL_DILATE_MAX {
            Ok(())
        } else {
            Err(RemovalError::BadParams { params: *self })
        }
    }
}

/// A copy's surroundings as cut by the caller: the window grown by `REMOVAL_MARGIN`, clipped to
/// the page (a seam copy stacks the rows of its two pages, which detection guarantees to have
/// one width). Area coordinates start at the area's top-left pixel.
pub struct RemovalArea<'a> {
    /// The WORKING PAGE `P` of the area: the clean over the source
    /// (`ms_raster::straight_rgba_over_rgb`, the composite detection searches), or the source
    /// itself without a clean. Every removal reads and restores these pixels.
    pub page: &'a RgbImage,
    /// The detected window origin `[x, y]` in area coordinates; must lie inside the area. The
    /// window itself may reach past the area: those template pixels are skipped.
    pub window: [u32; 2],
}

impl fmt::Debug for RemovalArea<'_> {
    /// Shows the sizes and flags, not the pixels.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemovalArea")
            .field("page", &self.page.dimensions())
            .field("window", &self.window)
            .finish()
    }
}

/// The result of [`remove_copy`], in area coordinates and of the area's size.
pub struct RemovalPatch {
    /// Restored pixels `R(P)`: the removal's value where `written`, the working page elsewhere.
    pub restored: RgbImage,
    /// Per area pixel (row-major): `true` where the removal wrote `restored`.
    pub written: Vec<bool>,
}

impl fmt::Debug for RemovalPatch {
    /// Shows the size and the written count, not the pixels.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let written = self.written.iter().filter(|&&w| w).count();
        f.debug_struct("RemovalPatch").field("size", &self.restored.dimensions()).field("written", &written).finish()
    }
}

/// Why a copy cannot be classified or removed. Every variant leaves nothing changed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RemovalError {
    /// A parameter is out of its range ([`RemovalParams::validate`]).
    #[error("removal parameters out of range: {params:?}")]
    BadParams {
        /// The parameters given.
        params: RemovalParams,
    },
    /// The source under the clean (`classify`'s `original`) does not have the area's size.
    #[error("original area is {original:?} px, working page area is {area:?} px")]
    OriginalSizeMismatch {
        /// Working page area size `[w, h]`.
        area: [u32; 2],
        /// Original area size `[w, h]`.
        original: [u32; 2],
    },
    /// The window origin does not lie inside the area.
    #[error("window origin {window:?} lies outside the {area:?} px area")]
    WindowOutsideArea {
        /// The window origin `[x, y]`.
        window: [u32; 2],
        /// The area size `[w, h]`.
        area: [u32; 2],
    },
    /// A fill was asked, but no outside template pixel of the (shifted) window lies inside the
    /// area, so there is no background to fill with.
    #[error("no outside pixel of the window lies inside the area: no fill colour")]
    NoBackground,
    /// The fill-region dilation refused its buffer (cannot happen for a valid template; kept
    /// typed rather than assumed).
    #[error("fill region dilation failed: {0}")]
    Raster(#[from] ms_raster::RasterError),
}

/// Classifies one copy over `area` (explore-algo §2-§3, §6).
///
/// Flatness: the working page `area.page` over the template's outside pixels that lie inside the
/// area, window at
/// `area.window` with NO offset; `Uniform` iff the build's flatness test passes around their
/// per-channel median (no such pixel -> NaN statistics -> `Textured`).
///
/// Cut, judged on the mark pixels (`!outside_mask`, the set the inversion writes) of the window at
/// `area.window`, no offset: (a) the clean visibly changes one: on an in-area mark pixel `P`
/// differs from `original` (the source under the clean) by more than `CUT_CLEAN_TOL` in some
/// channel (a clean that reproduces the source changes nothing); or (b) one lies past the copy's
/// own page: outside the
/// area (the caller clips the area to the page, so a window pixel off the area is off the page or
/// past the last stacked row) or on an area row `>= own_rows` (the next page of a seam stack).
/// The window's transparent margin may cross any edge without making the copy cut.
///
/// `original`: the SOURCE pixels under the clean, of the area's size; `None` when the area has no
/// clean (`P` is the source, nothing is covered). `own_rows`: how many area rows, from the top,
/// lie on the copy's own page (the area height for a copy without a seam; a larger value means
/// the same).
///
/// # Errors
/// [`RemovalError::OriginalSizeMismatch`], [`RemovalError::WindowOutsideArea`].
pub fn classify(template: &Template, area: &RemovalArea<'_>, original: Option<&RgbImage>, own_rows: u32) -> Result<Classification, RemovalError> {
    check_area(area)?;
    if let Some(original) = original
        && original.dimensions() != area.page.dimensions()
    {
        return Err(RemovalError::OriginalSizeMismatch { area: [area.page.width(), area.page.height()], original: [original.width(), original.height()] });
    }
    let outside = template.outside_mask();
    let origin = [i64::from(area.window[0]), i64::from(area.window[1])];
    let mut background: Vec<[u8; 3]> = Vec::new();
    let mut clean_over_mark = false;
    let mut mark_in_area = 0usize;
    let mut mark_past_own_page = false;
    for_each_in_area(template, area.page, origin, |t, [x, y]| {
        let Rgb(shown) = *area.page.get_pixel(x, y);
        if outside[t] {
            background.push(shown);
        } else {
            mark_in_area += 1;
            mark_past_own_page |= y >= own_rows;
            if let Some(original) = original {
                let Rgb(under) = *original.get_pixel(x, y);
                clean_over_mark |= shown.iter().zip(under).any(|(&shown, under)| shown.abs_diff(under) > CUT_CLEAN_TOL);
            }
        }
    });
    // Every mark pixel the window holds was visited unless some lie off the area (past the page).
    let mark_off_area = mark_in_area < outside.iter().filter(|&&is_outside| !is_outside).count();
    let (class, flat_std, flat_max) = match channel_medians(&background) {
        Some(bg) => {
            let (flat_std, flat_max) = flat_stats_of(&background.iter(), bg);
            let class = if is_flat(flat_std, flat_max) { CopyClass::Uniform } else { CopyClass::Textured };
            (class, flat_std, flat_max)
        }
        None => (CopyClass::Textured, f64::NAN, f64::NAN),
    };
    Ok(Classification { class, cut: clean_over_mark || mark_past_own_page || mark_off_area, flat_std, flat_max })
}

/// Restores the working-page pixels under one copy (explore-algo §1, §3); the window origin is
/// `area.window + (dx, dy)`.
///
/// Inversion (`uniform_fill == false`): every in-area mark pixel (`!outside_mask`) gets, per
/// channel, `R = round_ties_even(clamp((O − k·m) / (1 − min(k·a, ALPHA_MAX)), 0, 255))` with
/// `O = P`. Fill: the per-channel median of `P` over the shifted window's in-area outside
/// pixels, rounded half to even, written over `!outside_mask` dilated by `fill_dilate` (the
/// dilation reaches past the frame) and clipped to the area. Every other pixel is `P` and not
/// written. Where the clean had hidden part of the mark, whole-mark inversion of `P` leaves an
/// inverse ghost there (the caller marks such a copy cut; the user repairs it with the brush).
///
/// # Errors
/// [`RemovalError::BadParams`], [`RemovalError::WindowOutsideArea`], [`RemovalError::NoBackground`] (fill only),
/// [`RemovalError::Raster`].
pub fn remove_copy(template: &Template, area: &RemovalArea<'_>, params: RemovalParams) -> Result<RemovalPatch, RemovalError> {
    params.validate()?;
    check_area(area)?;
    let origin = [i64::from(area.window[0]) + i64::from(params.dx), i64::from(area.window[1]) + i64::from(params.dy)];
    let mut restored = area.page.clone();
    let mut written = vec![false; widen(area.page.width()) * widen(area.page.height())];
    let outside = template.outside_mask();
    if params.uniform_fill {
        fill(template, area.page, &outside, origin, params.fill_dilate, &mut restored, &mut written)?;
    } else {
        let strength = f64::from(params.strength);
        let (m, a) = (template.m(), template.a());
        let width = widen(area.page.width());
        for_each_in_area(template, area.page, origin, |t, [x, y]| {
            if outside[t] {
                return;
            }
            let Rgb(shown) = *area.page.get_pixel(x, y);
            let mut value = [0u8; 3];
            for (c, out) in value.iter_mut().enumerate() {
                let alpha = (strength * f64::from(a[t * 3 + c])).min(ALPHA_MAX);
                let mark = strength * f64::from(m[t * 3 + c]);
                *out = round_ties_even_u8((f64::from(shown[c]) - mark) / (1.0 - alpha));
            }
            restored.put_pixel(x, y, Rgb(value));
            written[widen(y) * width + widen(x)] = true;
        });
    }
    Ok(RemovalPatch { restored, written })
}

/// The uniform fill of [`remove_copy`]: colour from the working page's in-area outside pixels, region
/// `!outside` dilated by `dilate` on a window padded by `dilate` px.
fn fill(template: &Template, source: &RgbImage, outside: &[bool], origin: [i64; 2], dilate: u8, restored: &mut RgbImage, written: &mut [bool]) -> Result<(), RemovalError> {
    let mut background: Vec<[u8; 3]> = Vec::new();
    for_each_in_area(template, source, origin, |t, [x, y]| {
        if outside[t] {
            background.push(source.get_pixel(x, y).0);
        }
    });
    let bg = channel_medians(&background).ok_or(RemovalError::NoBackground)?;
    let colour = Rgb(bg.map(round_ties_even_u8));

    let frame = template.frame();
    let pad = usize::from(dilate);
    let (padded_w, padded_h) = (widen(frame.w) + 2 * pad, widen(frame.h) + 2 * pad);
    let mut region = vec![0u8; padded_w * padded_h];
    for (t, &is_outside) in outside.iter().enumerate() {
        if !is_outside {
            let (ty, tx) = (t / widen(frame.w), t % widen(frame.w));
            region[(ty + pad) * padded_w + tx + pad] = 1;
        }
    }
    let region = if pad == 0 { region } else { ms_raster::dilate_square(&region, padded_w, padded_h, pad, pad, 1)? };

    let (area_w, area_h) = (i64::from(source.width()), i64::from(source.height()));
    let pad_i = i64::from(dilate);
    for (p, _) in region.iter().enumerate().filter(|&(_, &on)| on != 0) {
        let (py, px) = (p / padded_w, p % padded_w);
        // Padded-window coordinates are below 1100 + 6, far inside `i64`.
        let (Ok(py), Ok(px)) = (i64::try_from(py), i64::try_from(px)) else { continue };
        let (ax, ay) = (origin[0] - pad_i + px, origin[1] - pad_i + py);
        if (0..area_w).contains(&ax) && (0..area_h).contains(&ay) {
            let (Ok(x), Ok(y)) = (u32::try_from(ax), u32::try_from(ay)) else { continue };
            restored.put_pixel(x, y, colour);
            written[widen(y) * widen(source.width()) + widen(x)] = true;
        }
    }
    Ok(())
}

/// Calls `visit(template_pixel_index, [x, y])` for every template pixel of the window at
/// `origin` (area coordinates, may be negative) that lies inside `source`'s area, row-major.
fn for_each_in_area(template: &Template, source: &RgbImage, origin: [i64; 2], mut visit: impl FnMut(usize, [u32; 2])) {
    let frame = template.frame();
    let (area_w, area_h) = (i64::from(source.width()), i64::from(source.height()));
    for ty in 0..frame.h {
        let ay = origin[1] + i64::from(ty);
        let Ok(y) = u32::try_from(ay) else { continue };
        if ay >= area_h {
            break;
        }
        for tx in 0..frame.w {
            let ax = origin[0] + i64::from(tx);
            let Ok(x) = u32::try_from(ax) else { continue };
            if ax >= area_w {
                break;
            }
            visit(widen(ty) * widen(frame.w) + widen(tx), [x, y]);
        }
    }
}

/// The `WindowOutsideArea` check shared by both entry points.
fn check_area(area: &RemovalArea<'_>) -> Result<(), RemovalError> {
    let size = [area.page.width(), area.page.height()];
    if area.window[0] >= size[0] || area.window[1] >= size[1] {
        return Err(RemovalError::WindowOutsideArea { window: area.window, area: size });
    }
    Ok(())
}

/// Clamps to `0..=255` and rounds half to even (numpy `np.round`, `F:230`).
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=255 and rounded just above; `as` saturates a NaN to 0")]
fn round_ties_even_u8(value: f64) -> u8 {
    value.clamp(0.0, 255.0).round_ties_even() as u8
}

#[cfg(test)]
mod tests;
