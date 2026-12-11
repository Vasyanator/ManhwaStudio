/*
File: crates/ms-watermark/src/template.rs

Purpose:
The template maths: per pixel and channel, the ordinary least squares of `y = O − bg` on
`x = bg` over every accepted copy, computed exactly from the library's group sums
(`F:template`, `F:114-127`), and the `Template` it yields (mark colour `m`, opacity `a`).

Main responsibilities:
- `solve`: the f64 solution, with the two refusals (no copies; background spread below the
  library's `min_bg_spread`).
- `Template`: `m`, `a` as f32 (`h·w·3`, row-major `y, x, c`) and the mask derivations every
  consumer uses (`outside_mask`, `mark_mask`, `alpha_max`).

Notes:
The model of one copy is `O = m + (1 − a)·bg`, so `y = O − bg = m − a·bg`: the slope of `y`
on `bg` is `−a` and the intercept `m`. With `n`, `Sx`, `Sxx`, `Sy`, `Sxy` summed over the
groups: `var = Sxx − Sx²/n`, `slope = (Sxy − Sx·Sy/n) / var`, `a = clip(−slope, 0, ALPHA_MAX)`,
`m = clip(Sy/n + a·Sx/n, 0, 255·a)`. The operation order follows the prototype's numpy
expressions literally; the group sums are added in group order.
*/

use std::fmt;

use crate::constants::{ALPHA_MAX, MARK_ALPHA, MAX_FRAME_SIDE, OUTSIDE_ALPHA};
use crate::geometry::Frame;
use crate::library::BgGroup;

/// Why a library yields no template.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TemplateError {
    /// The library holds no copy.
    #[error("the template library holds no copy")]
    Empty,
    /// The backgrounds of the copies are too alike to separate the mark colour from its
    /// opacity: a copy on a contrasting background (e.g. black under a white majority) is
    /// needed.
    #[error("background standard deviation over the copies is {std_min:.1}, at least {required:.1} is required")]
    InsufficientBackgroundContrast {
        /// Smallest per-channel background standard deviation over the copies.
        std_min: f64,
        /// The library's `min_bg_spread`.
        required: f64,
    },
}

/// Why raw arrays do not form a template ([`Template::from_parts`]).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TemplatePartsError {
    /// A frame side is zero or above `MAX_FRAME_SIDE`.
    #[error("frame {frame} is outside 1..={max} px per side")]
    BadFrame {
        /// The frame given.
        frame: Frame,
        /// `MAX_FRAME_SIDE`.
        max: u32,
    },
    /// An array does not hold `h·w·3` values.
    #[error("the frame needs {expected} values per array, got m: {m}, a: {a}")]
    LengthMismatch {
        /// `h·w·3`.
        expected: usize,
        /// Length of `m`.
        m: usize,
        /// Length of `a`.
        a: usize,
    },
    /// A value is not finite or outside its range (`a` in `0..=1`, `m` in `0..=255`).
    #[error("value {index} of {array} is {value}, outside its range")]
    ValueOutOfRange {
        /// `"m"` or `"a"`.
        array: &'static str,
        /// Index into the array.
        index: usize,
        /// The value.
        value: f32,
    },
}

/// The f64 least-squares solution: `m` and `a`, `h·w·3` values each.
#[derive(Debug, Clone)]
pub(crate) struct Solution {
    /// Mark colour (premultiplied by opacity), `0..=255·a`.
    pub(crate) m: Vec<f64>,
    /// Opacity per channel, `0..=ALPHA_MAX`.
    pub(crate) a: Vec<f64>,
}

/// Solves the per-pixel least squares from the group sums.
///
/// `groups` must hold arrays of `frame.value_count()` values each (the library invariant).
///
/// # Errors
/// [`TemplateError::Empty`] when the groups hold no copy;
/// [`TemplateError::InsufficientBackgroundContrast`] when `min_c sqrt(var_c / n)` is below
/// `min_bg_spread`, zero, or not a number.
pub(crate) fn solve(frame: Frame, groups: &[BgGroup], min_bg_spread: f64) -> Result<Solution, TemplateError> {
    let n: f64 = groups.iter().map(|group| f64::from(group.n)).sum();
    if n <= 0.0 {
        return Err(TemplateError::Empty);
    }
    let mut sx = [0.0f64; 3];
    let mut sxx = [0.0f64; 3];
    for group in groups {
        for channel in 0..3 {
            sx[channel] += group.sx[channel];
            sxx[channel] += group.sxx[channel];
        }
    }
    let var: [f64; 3] = std::array::from_fn(|channel| sxx[channel] - sx[channel] * sx[channel] / n);
    // A rounding-negative variance is a zero spread; `max` keeps `sqrt` defined.
    let std_min = var.iter().map(|&v| (v.max(0.0) / n).sqrt()).fold(f64::INFINITY, f64::min);
    // Tested as `>=` (false for NaN) so a NaN spread is refused too. A zero spread is refused even
    // under a stored `min_bg_spread` of 0: the slope divides by the variance.
    let enough = std_min >= min_bg_spread && std_min > 0.0;
    if !enough {
        return Err(TemplateError::InsufficientBackgroundContrast { std_min, required: min_bg_spread });
    }

    let values = groups.first().map_or(0, |group| group.sy.len());
    debug_assert_eq!(Some(values), frame.value_count());
    let mut sy = vec![0.0f64; values];
    let mut sxy = vec![0.0f64; values];
    for group in groups {
        for (total, value) in sy.iter_mut().zip(&group.sy) {
            *total += value;
        }
        for (total, value) in sxy.iter_mut().zip(&group.sxy) {
            *total += value;
        }
    }

    let mut m = Vec::with_capacity(values);
    let mut a = Vec::with_capacity(values);
    for (sy_px, sxy_px) in sy.as_chunks::<3>().0.iter().zip(sxy.as_chunks::<3>().0) {
        for channel in 0..3 {
            let slope = (sxy_px[channel] - sx[channel] * sy_px[channel] / n) / var[channel];
            let alpha = (-slope).clamp(0.0, ALPHA_MAX);
            let mark = (sy_px[channel] / n + alpha * sx[channel] / n).clamp(0.0, 255.0 * alpha);
            a.push(alpha);
            m.push(mark);
        }
    }
    Ok(Solution { m, a })
}

/// Rounds the f64 solution to the stored f32 template.
pub(crate) fn template_from_solution(frame: Frame, solution: &Solution) -> Template {
    Template { frame, m: solution.m.iter().map(|&v| narrow(v)).collect(), a: solution.a.iter().map(|&v| narrow(v)).collect() }
}

/// `f64` -> `f32` for values in `0..=255`.
#[expect(clippy::cast_possible_truncation, reason = "template values lie in 0..=255; only precision below f32's is dropped, which is the stored format")]
fn narrow(value: f64) -> f32 {
    value as f32
}

/// A watermark template: per pixel and channel, the mark colour `m` (premultiplied by its
/// opacity, so a copy is `O = m + (1 − a)·bg`) and the opacity `a`. Arrays are `h·w·3` values,
/// row-major `y, x, c`. Never stored: rebuilt from the library's sums with
/// [`crate::Library::template`].
#[derive(Clone)]
pub struct Template {
    /// Window size.
    frame: Frame,
    /// Mark colour, `0..=255·a`.
    m: Vec<f32>,
    /// Opacity, `0..=ALPHA_MAX`.
    a: Vec<f32>,
}

impl Template {
    /// A template from raw arrays (tests only; production templates come from `solve`).
    #[cfg(test)]
    pub(crate) fn from_arrays(frame: Frame, m: Vec<f32>, a: Vec<f32>) -> Self {
        Self { frame, m, a }
    }

    /// A template from raw arrays (`h·w·3` values each, row-major `y, x, c`), e.g. one saved by
    /// a developer tool. Production templates come from [`crate::Library::template`]; this
    /// checks only what every consumer relies on, not that the arrays are a least-squares
    /// solution.
    ///
    /// # Errors
    /// [`TemplatePartsError::BadFrame`] for a side of 0 or above `MAX_FRAME_SIDE`;
    /// [`TemplatePartsError::LengthMismatch`] when an array is not `h·w·3` long;
    /// [`TemplatePartsError::ValueOutOfRange`] for a non-finite value, an opacity outside
    /// `0..=1` or a mark value outside `0..=255`.
    pub fn from_parts(frame: Frame, m: Vec<f32>, a: Vec<f32>) -> Result<Self, TemplatePartsError> {
        if frame.w == 0 || frame.h == 0 || frame.w > MAX_FRAME_SIDE || frame.h > MAX_FRAME_SIDE {
            return Err(TemplatePartsError::BadFrame { frame, max: MAX_FRAME_SIDE });
        }
        let expected = frame.value_count().unwrap_or(usize::MAX);
        if m.len() != expected || a.len() != expected {
            return Err(TemplatePartsError::LengthMismatch { expected, m: m.len(), a: a.len() });
        }
        let bad = |values: &[f32], max: f32| values.iter().position(|&v| !(0.0..=max).contains(&v));
        if let Some(index) = bad(&a, 1.0) {
            return Err(TemplatePartsError::ValueOutOfRange { array: "a", index, value: a[index] });
        }
        if let Some(index) = bad(&m, 255.0) {
            return Err(TemplatePartsError::ValueOutOfRange { array: "m", index, value: m[index] });
        }
        Ok(Self { frame, m, a })
    }

    /// The template frame.
    #[must_use]
    pub fn frame(&self) -> Frame {
        self.frame
    }

    /// Mark colour values (`h·w·3`, row-major `y, x, c`).
    #[must_use]
    pub fn m(&self) -> &[f32] {
        &self.m
    }

    /// Opacity values (`h·w·3`, row-major `y, x, c`).
    #[must_use]
    pub fn a(&self) -> &[f32] {
        &self.a
    }

    /// Per pixel (`h·w`, row-major): `true` where the mark never covers it, i.e. the largest
    /// channel opacity is below [`OUTSIDE_ALPHA`]. Backgrounds are measured over these pixels.
    #[must_use]
    pub fn outside_mask(&self) -> Vec<bool> {
        self.a.as_chunks::<3>().0.iter().map(|alpha| f64::from(max3(alpha)) < OUTSIDE_ALPHA).collect()
    }

    /// Per pixel (`h·w`, row-major): `true` where the largest channel opacity is above
    /// [`MARK_ALPHA`].
    #[must_use]
    pub fn mark_mask(&self) -> Vec<bool> {
        self.a.as_chunks::<3>().0.iter().map(|alpha| f64::from(max3(alpha)) > MARK_ALPHA).collect()
    }

    /// Largest opacity per channel over the frame (`0.0` for a fully transparent channel).
    #[must_use]
    pub fn alpha_max(&self) -> [f32; 3] {
        self.a.as_chunks::<3>().0.iter().fold([0.0f32; 3], |acc, alpha| [acc[0].max(alpha[0]), acc[1].max(alpha[1]), acc[2].max(alpha[2])])
    }
}

impl fmt::Debug for Template {
    /// Shows the frame and the per-channel opacity maxima, not the arrays.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Template").field("frame", &self.frame).field("alpha_max", &self.alpha_max()).finish_non_exhaustive()
    }
}

/// Largest of one pixel's three channel values.
fn max3(values: &[f32; 3]) -> f32 {
    values.iter().copied().fold(0.0f32, f32::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_parts_validates_frame_lengths_and_ranges() {
        let frame = Frame { w: 2, h: 1 };
        let ok = Template::from_parts(frame, vec![10.0; 6], vec![0.5; 6]).expect("valid arrays");
        assert_eq!((ok.frame(), ok.m().len(), ok.a().len()), (frame, 6, 6));
        let zero = Frame { w: 0, h: 1 };
        assert_eq!(Template::from_parts(zero, Vec::new(), Vec::new()).err(), Some(TemplatePartsError::BadFrame { frame: zero, max: MAX_FRAME_SIDE }));
        let big = Frame { w: MAX_FRAME_SIDE + 1, h: 1 };
        assert!(matches!(Template::from_parts(big, Vec::new(), Vec::new()), Err(TemplatePartsError::BadFrame { .. })));
        assert_eq!(Template::from_parts(frame, vec![0.0; 5], vec![0.0; 6]).err(), Some(TemplatePartsError::LengthMismatch { expected: 6, m: 5, a: 6 }));
        let mut a = vec![0.5; 6];
        a[4] = 1.5;
        assert_eq!(Template::from_parts(frame, vec![0.0; 6], a).err(), Some(TemplatePartsError::ValueOutOfRange { array: "a", index: 4, value: 1.5 }));
        let mut m = vec![0.0; 6];
        m[1] = f32::NAN;
        assert!(matches!(Template::from_parts(frame, m, vec![0.0; 6]), Err(TemplatePartsError::ValueOutOfRange { array: "m", index: 1, .. })));
    }
}
