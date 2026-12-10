/*
File: crates/ms-watermark/src/library.rs

Purpose:
The watermark LIBRARY: a fixed template frame, background groups carrying exact f64
regression sums, and the record of every accepted copy (the prototype's `Library`, `F:45-127`).
`offer` decides whether one window joins it; `template` (in `template.rs`) turns the sums into
the mark colour and opacity.

Main responsibilities:
- `Library::new` validates the frame; `offer` applies the S2 order exactly: frame and
  background checks, duplicate (same chapter and page, within `same_pos` px), the FIRST group
  in creation order within `bg_tol` (not the nearest), `Full` at `n_cap`, then accumulation.
- `BgGroup`: running-mean background, copy count, `Sx`, `Sxx` (3-vectors) and `Sy`, `Sxy`
  (`h·w·3`, row-major `y, x, c`) with `y = O − bg`, `x = bg`. Grouping loses nothing: the
  per-library least squares sums are the sums of the group sums.
- `warnings`: `SingleCopyBackgroundSide` when one background side rests on exactly one copy.

Notes:
`Library` is `Clone`: a trial extension grows a clone and the caller keeps or drops it. A copy
offered in memory carries its raw window (`RefRecord::window`) until the store writes it; a
library loaded from the store carries file names instead. Accumulation order and formulas
follow the prototype literally so the golden numbers reproduce.
*/

use std::fmt;
use std::sync::Arc;

use image::RgbImage;

use crate::constants::{BG_TOL, MAX_FRAME_SIDE, MAX_GROUPS, MIN_BG_SPREAD, N_CAP, SAME_POS};
use crate::geometry::{Frame, PageKey, PickBackground};
use crate::template::{Template, TemplateError, solve, template_from_solution};

/// A library's offer semantics. Stored with the library and used as stored, so a library built
/// with other values keeps behaving as it was built (`Default` = the engine defaults).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LibraryConstants {
    /// Per-channel grouping tolerance (see [`BG_TOL`]).
    pub bg_tol: f64,
    /// Copies per group before `Full` (see [`N_CAP`]).
    pub n_cap: u32,
    /// Minimum background standard deviation for `template` (see [`MIN_BG_SPREAD`]).
    pub min_bg_spread: f64,
    /// Duplicate position tolerance in pixels (see [`SAME_POS`]).
    pub same_pos: u32,
}

impl LibraryConstants {
    /// Whether the values describe a usable library: `bg_tol` and `min_bg_spread` finite and in
    /// `(0, 255]`, `n_cap ≥ 1`, `same_pos ≤ MAX_FRAME_SIDE`. A zero cap would refuse every copy,
    /// a non-positive tolerance would split every background into its own group, a
    /// non-positive spread would admit an unseparable template, and a duplicate radius beyond
    /// the largest frame would merge distinct copies.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let in_range = |value: f64| value.is_finite() && value > 0.0 && value <= 255.0;
        in_range(self.bg_tol) && in_range(self.min_bg_spread) && self.n_cap >= 1 && self.same_pos <= MAX_FRAME_SIDE
    }
}

impl Default for LibraryConstants {
    fn default() -> Self {
        Self { bg_tol: BG_TOL, n_cap: N_CAP, min_bg_spread: MIN_BG_SPREAD, same_pos: SAME_POS }
    }
}

/// One background group: copies whose backgrounds lie within `bg_tol` of the group's running
/// mean, with their summed regression terms.
#[derive(Clone)]
pub struct BgGroup {
    /// Running mean of the member backgrounds (per channel).
    pub(crate) bg: [f64; 3],
    /// Number of member copies (at least 1 in any reachable state).
    pub(crate) n: u32,
    /// Σ bg per channel.
    pub(crate) sx: [f64; 3],
    /// Σ bg² per channel.
    pub(crate) sxx: [f64; 3],
    /// Σ (O − bg), `h·w·3` values, row-major `y, x, c`.
    pub(crate) sy: Vec<f64>,
    /// Σ (O − bg)·bg, same layout as `sy`.
    pub(crate) sxy: Vec<f64>,
}

impl BgGroup {
    /// Running mean of the member backgrounds.
    #[must_use]
    pub fn bg(&self) -> [f64; 3] {
        self.bg
    }

    /// Number of member copies.
    #[must_use]
    pub fn n(&self) -> u32 {
        self.n
    }

    /// Σ bg per channel.
    #[must_use]
    pub fn sx(&self) -> [f64; 3] {
        self.sx
    }

    /// Σ bg² per channel.
    #[must_use]
    pub fn sxx(&self) -> [f64; 3] {
        self.sxx
    }

    /// Σ (O − bg): `h·w·3` values, row-major `y, x, c`.
    #[must_use]
    pub fn sy(&self) -> &[f64] {
        &self.sy
    }

    /// Σ (O − bg)·bg: same layout as [`BgGroup::sy`].
    #[must_use]
    pub fn sxy(&self) -> &[f64] {
        &self.sxy
    }

    /// Background side of the group's running mean ([`PickBackground::from_background`]).
    #[must_use]
    pub fn side(&self) -> PickBackground {
        PickBackground::from_background(self.bg)
    }
}

impl fmt::Debug for BgGroup {
    /// Omits the large `sy` / `sxy` arrays (only their length is shown).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BgGroup").field("bg", &self.bg).field("n", &self.n).field("sx", &self.sx).field("sxx", &self.sxx).field("values", &self.sy.len()).finish_non_exhaustive()
    }
}

/// How a copy was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefKind {
    /// Dragged by the user.
    Pick,
    /// Found by the uniform-background search.
    Auto,
}

/// One accepted copy of the library.
#[derive(Clone)]
pub struct RefRecord {
    /// Page the copy lies on.
    pub key: PageKey,
    /// Window origin (left), decoded-page px.
    pub x: u32,
    /// Window origin (top), decoded-page px.
    pub y: u32,
    /// How the copy was found.
    pub kind: RefKind,
    /// Background colour the copy was offered with.
    pub bg: [f64; 3],
    /// Index of the group it joined.
    pub group: u32,
    /// Stored window file, relative to the template folder (`refs/NNNNN.png`); `None` until the
    /// store has written it.
    pub file: Option<String>,
    /// The raw window while it lives only in memory (set by `offer`, `None` for a loaded ref).
    pub(crate) window: Option<Arc<RgbImage>>,
}

impl RefRecord {
    /// The raw `h × w` window when it is held in memory (a copy offered in this session).
    #[must_use]
    pub fn window(&self) -> Option<&RgbImage> {
        self.window.as_deref()
    }
}

impl fmt::Debug for RefRecord {
    /// Shows the window's presence, not its pixels.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefRecord")
            .field("key", &self.key)
            .field("x", &self.x)
            .field("y", &self.y)
            .field("kind", &self.kind)
            .field("bg", &self.bg)
            .field("group", &self.group)
            .field("file", &self.file)
            .field("window", &self.window.is_some())
            .finish()
    }
}

/// One candidate copy for [`Library::offer`]: its raw window (exactly the library frame) and
/// the background colour it is offered with.
#[derive(Clone)]
pub struct CopyWindow {
    /// Page the copy lies on.
    pub key: PageKey,
    /// Window origin (left), decoded-page px.
    pub x: u32,
    /// Window origin (top), decoded-page px.
    pub y: u32,
    /// How the copy was found.
    pub kind: RefKind,
    /// The raw window, `frame.w × frame.h`.
    pub window: RgbImage,
    /// Background colour per channel, each in `0..=255` (the median over the outside mask).
    pub bg: [f64; 3],
}

impl fmt::Debug for CopyWindow {
    /// Shows the window's size, not its pixels.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopyWindow")
            .field("key", &self.key)
            .field("x", &self.x)
            .field("y", &self.y)
            .field("kind", &self.kind)
            .field("window", &self.window.dimensions())
            .field("bg", &self.bg)
            .finish()
    }
}

/// What [`Library::offer`] did with a copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferOutcome {
    /// The copy opened a new group (index `group`).
    NewGroup {
        /// Index of the new group.
        group: u32,
    },
    /// The copy joined an existing group.
    Merged {
        /// Index of the group it joined.
        group: u32,
    },
    /// The first matching group already holds `n_cap` copies: refused, nothing changed.
    Full {
        /// Index of the full group.
        group: u32,
    },
    /// No group matches and the library already holds [`MAX_GROUPS`] groups: refused, nothing
    /// changed. Callers count it like `Full`.
    GroupLimit,
    /// The same copy is already accepted: refused, nothing changed.
    Duplicate {
        /// Index (into [`Library::refs`]) of the accepted copy it repeats.
        of_ref: usize,
    },
}

/// Why a library could not be created or a copy could not be offered. Each refusal leaves the
/// library unchanged.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LibraryError {
    /// The window's size differs from the library frame.
    #[error("the copy window is {got}, the template frame is {expected}")]
    FrameMismatch {
        /// The library frame.
        expected: Frame,
        /// The offered window's size.
        got: Frame,
    },
    /// The frame is outside the accepted range: a zero side, or a side above
    /// [`MAX_FRAME_SIDE`].
    #[error("template frame {frame} is outside 1..={MAX_FRAME_SIDE} px per side")]
    FrameTooLarge {
        /// The refused frame.
        frame: Frame,
    },
    /// The offer semantics are out of range ([`LibraryConstants::is_valid`]).
    #[error("library constants {constants:?} are out of range")]
    BadConstants {
        /// The refused values.
        constants: LibraryConstants,
    },
    /// A background channel is not finite or outside `0..=255`.
    #[error("background colour {bg:?} is not a finite colour in 0..=255")]
    BadBackground {
        /// The refused background.
        bg: [f64; 3],
    },
}

/// A non-blocking concern about a library's composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryWarning {
    /// Exactly one copy lies on this background side, so the template on that side rests on a
    /// single copy's pixels (compression noise included). The golden ch41 run has it on the
    /// dark side, so it is a warning, not an error.
    SingleCopyBackgroundSide {
        /// The side with one copy.
        side: PickBackground,
    },
}

/// The template library: frame, offer semantics, background groups and accepted copies.
#[derive(Debug, Clone)]
pub struct Library {
    /// Template window size, immutable.
    frame: Frame,
    /// Offer semantics.
    constants: LibraryConstants,
    /// Groups in creation order.
    groups: Vec<BgGroup>,
    /// Accepted copies in acceptance order (append-only).
    refs: Vec<RefRecord>,
}

impl Library {
    /// An empty library with the given frame and offer semantics.
    ///
    /// # Errors
    /// [`LibraryError::FrameTooLarge`] when a frame side is zero or above [`MAX_FRAME_SIDE`];
    /// [`LibraryError::BadConstants`] when `constants` are out of range.
    pub fn new(frame: Frame, constants: LibraryConstants) -> Result<Self, LibraryError> {
        validate_frame(frame)?;
        if !constants.is_valid() {
            return Err(LibraryError::BadConstants { constants });
        }
        Ok(Self { frame, constants, groups: Vec::new(), refs: Vec::new() })
    }

    /// A library from already validated parts (the store's loader). The caller guarantees the
    /// frame is valid, every group's arrays have `frame.value_count()` values, every ref's
    /// group index is in range and every group's `n` equals its ref count.
    pub(crate) fn from_parts(frame: Frame, constants: LibraryConstants, groups: Vec<BgGroup>, refs: Vec<RefRecord>) -> Self {
        Self { frame, constants, groups, refs }
    }

    /// Offers one copy, in the prototype's order (`F:offer`):
    /// 1. the window must have the library frame and the background must be finite in `0..=255`;
    /// 2. `Duplicate` when an accepted copy lies on the same page of the same chapter with
    ///    `|Δx|` and `|Δy|` at most `same_pos`;
    /// 3. the FIRST group in creation order whose running-mean background is within `bg_tol`
    ///    in every channel is chosen (first match, not nearest);
    /// 4. `Full` when that group holds `n_cap` copies; `GroupLimit` when no group matches and
    ///    [`MAX_GROUPS`] groups exist;
    /// 5. otherwise the copy is accumulated into that group (or a new one) and recorded.
    ///
    /// # Errors
    /// [`LibraryError::FrameMismatch`], [`LibraryError::BadBackground`]; the library is then
    /// unchanged, as it is for `Duplicate` and `Full`.
    pub fn offer(&mut self, copy: CopyWindow) -> Result<OfferOutcome, LibraryError> {
        let got = Frame { w: copy.window.width(), h: copy.window.height() };
        if got != self.frame {
            return Err(LibraryError::FrameMismatch { expected: self.frame, got });
        }
        if !copy.bg.iter().all(|value| value.is_finite() && (0.0..=255.0).contains(value)) {
            return Err(LibraryError::BadBackground { bg: copy.bg });
        }
        if let Some(of_ref) = self.duplicate_of(&copy.key, copy.x, copy.y) {
            return Ok(OfferOutcome::Duplicate { of_ref });
        }
        let bg = copy.bg;
        let found = self.groups.iter().position(|group| max_abs_diff(group.bg, bg) <= self.constants.bg_tol);
        let (index, outcome) = if let Some(index) = found {
            let group = group_id(index);
            if self.groups[index].n >= self.constants.n_cap {
                return Ok(OfferOutcome::Full { group });
            }
            (index, OfferOutcome::Merged { group })
        } else {
            if self.groups.len() >= MAX_GROUPS {
                return Ok(OfferOutcome::GroupLimit);
            }
            let values = copy.window.as_raw().len();
            self.groups.push(BgGroup { bg, n: 0, sx: [0.0; 3], sxx: [0.0; 3], sy: vec![0.0; values], sxy: vec![0.0; values] });
            let index = self.groups.len() - 1;
            (index, OfferOutcome::NewGroup { group: group_id(index) })
        };
        let group = &mut self.groups[index];
        let n_old = f64::from(group.n);
        for (((mean, sx), sxx), &value) in group.bg.iter_mut().zip(&mut group.sx).zip(&mut group.sxx).zip(&bg) {
            // The prototype's running mean: (bg_g·n_old + bg) / (n_old + 1).
            *mean = (*mean * n_old + value) / (n_old + 1.0);
            *sx += value;
            *sxx += value * value;
        }
        group.n += 1;
        // The window is `h·w·3` interleaved bytes, the same row-major `y, x, c` layout as the
        // sums (its size was checked against the frame above).
        for ((pixel, sy), sxy) in copy.window.as_raw().as_chunks::<3>().0.iter().zip(group.sy.as_chunks_mut::<3>().0).zip(group.sxy.as_chunks_mut::<3>().0) {
            for (((&value, sy), sxy), &x) in pixel.iter().zip(sy).zip(sxy).zip(&bg) {
                let y = f64::from(value) - x;
                *sy += y;
                *sxy += y * x;
            }
        }
        let group_index = group_id(index);
        self.refs.push(RefRecord { key: copy.key, x: copy.x, y: copy.y, kind: copy.kind, bg, group: group_index, file: None, window: Some(Arc::new(copy.window)) });
        Ok(outcome)
    }

    /// The least-squares template over every accepted copy (see [`crate::Template`]).
    ///
    /// # Errors
    /// [`TemplateError::Empty`] without copies; [`TemplateError::InsufficientBackgroundContrast`]
    /// when the background standard deviation over the copies is below `min_bg_spread` in
    /// some channel.
    pub fn template(&self) -> Result<Template, TemplateError> {
        let solution = solve(self.frame, &self.groups, self.constants.min_bg_spread)?;
        Ok(template_from_solution(self.frame, &solution))
    }

    /// The template frame.
    #[must_use]
    pub fn frame(&self) -> Frame {
        self.frame
    }

    /// The offer semantics this library was built with.
    #[must_use]
    pub fn constants(&self) -> LibraryConstants {
        self.constants
    }

    /// Background groups in creation order (indices are the `group` of refs and outcomes).
    #[must_use]
    pub fn groups(&self) -> &[BgGroup] {
        &self.groups
    }

    /// Accepted copies in acceptance order.
    #[must_use]
    pub fn refs(&self) -> &[RefRecord] {
        &self.refs
    }

    /// Composition warnings: `SingleCopyBackgroundSide` for each side (light first) whose
    /// groups hold exactly one copy in total.
    #[must_use]
    pub fn warnings(&self) -> Vec<LibraryWarning> {
        let (mut light, mut dark) = (0u64, 0u64);
        for group in &self.groups {
            match group.side() {
                PickBackground::Light => light += u64::from(group.n),
                PickBackground::Dark => dark += u64::from(group.n),
            }
        }
        [(PickBackground::Light, light), (PickBackground::Dark, dark)].into_iter().filter(|&(_, copies)| copies == 1).map(|(side, _)| LibraryWarning::SingleCopyBackgroundSide { side }).collect()
    }

    /// Index of an accepted copy on the same page of the same chapter within `same_pos` px.
    fn duplicate_of(&self, key: &PageKey, x: u32, y: u32) -> Option<usize> {
        let tolerance = self.constants.same_pos;
        self.refs.iter().position(|record| record.key == *key && record.x.abs_diff(x) <= tolerance && record.y.abs_diff(y) <= tolerance)
    }
}

/// Checks a frame side range (`1..=MAX_FRAME_SIDE`).
///
/// # Errors
/// [`LibraryError::FrameTooLarge`] otherwise.
pub(crate) fn validate_frame(frame: Frame) -> Result<(), LibraryError> {
    let side_ok = |side: u32| (1..=MAX_FRAME_SIDE).contains(&side);
    if side_ok(frame.w) && side_ok(frame.h) { Ok(()) } else { Err(LibraryError::FrameTooLarge { frame }) }
}

/// Largest per-channel absolute difference of two colours.
fn max_abs_diff(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] - b[0]).abs().max((a[1] - b[1]).abs()).max((a[2] - b[2]).abs())
}

/// A group index as the `u32` of the public records.
fn group_id(index: usize) -> u32 {
    // Invariant: every group holds at least one copy whose two regression arrays cost at least
    // 48 bytes, so 2^32 groups would need over 200 GB before this conversion could fail.
    u32::try_from(index).expect("group count is bounded far below u32::MAX by memory")
}

#[cfg(test)]
mod tests;
