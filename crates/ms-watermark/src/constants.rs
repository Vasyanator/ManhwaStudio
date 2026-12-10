/*
File: crates/ms-watermark/src/constants.rs

Purpose:
The engine's numeric constants, each with the rationale recorded for it. Values come from the
prototype (`dev-docs/watermark_blend_inversion/`: `G` = `ch41/wmgen.py`, `F` =
`fast/wmfast.py`) unless stated otherwise; "no recorded rationale" means the prototype's sources
and README give none for the VALUE, only for the mechanism.

Notes:
The first four are a library's OFFER semantics and are stored per library
(`LibraryConstants`); a stored library keeps the values it was built with. Every other constant
is an engine constant and is never stored.
*/

/// Default per-channel tolerance for grouping: a copy joins the first group whose running-mean
/// background differs from its own by at most this in every channel (`F:39`). Grouping is
/// lossless (the regression sums are exact), so it only bounds how many copies of one
/// background are kept. No recorded rationale for the value.
pub const BG_TOL: f64 = 8.0;

/// Default cap of copies per background group (`F:40`): "more copies of the same background
/// only average compression noise further" (prototype README, "Fast mode"), so further copies
/// of a full group are refused. No recorded rationale for the value.
pub const N_CAP: u32 = 8;

/// Default minimum standard deviation of the background over all copies, per channel, needed to
/// separate the mark colour from its opacity (`F:41`); below it `Library::template` refuses.
/// No recorded rationale for the value.
pub const MIN_BG_SPREAD: f64 = 30.0;

/// Default position tolerance in pixels: a copy offered at most this far (in both x and y) from
/// an accepted copy on the same page of the same chapter is that copy again (`F:42`). No
/// recorded rationale for the value.
pub const SAME_POS: u32 = 3;

/// Most background groups one library opens; a copy that would open another is refused
/// (`OfferOutcome::GroupLimit`). Every group holds two `h·w·3` f64 arrays (48 bytes per frame
/// pixel), so this bounds a library's memory. No recorded rationale for the value; real
/// chapters show 2-3 groups. An engine constant (not stored).
pub const MAX_GROUPS: usize = 32;

/// Upper clip of the opacity `a` (`G:estimate_template`, `F:template`). No recorded rationale;
/// it keeps `1 − a` away from zero.
pub const ALPHA_MAX: f64 = 0.98;

/// A template pixel lies OUTSIDE the mark when its largest channel opacity is below this
/// (`F:174-179`, the `outside` mask used for background medians and flatness). No recorded
/// rationale for the value.
pub const OUTSIDE_ALPHA: f64 = 0.005;

/// A template pixel belongs to the MARK when its largest channel opacity is above this (the
/// "a > 0.01" statistic of the prototype's golden runs). No recorded rationale for the value.
pub const MARK_ALPHA: f64 = 0.01;

/// Largest accepted frame side. Not from the prototype: set by the step-2 plan just above the
/// largest pick side (1024) plus alignment slack; it bounds one regression array at
/// `1100² · 3 · 8` bytes ≈ 29 MB.
pub const MAX_FRAME_SIDE: u32 = 1100;

/// Largest side of a rendered preview (`render_previews`). Not from the prototype: a UI list
/// size chosen by the step-2 plan; larger frames are box-downscaled by an integer factor.
pub const PREVIEW_MAX_SIDE: u32 = 256;

/// Fewest picks a build accepts. Not from the prototype (it needs one light pick and at least
/// one contrasting one, `F` docstring "2-4 manual picks"); the step-2 plan fixes 2..=4.
pub const PICKS_MIN: usize = 2;

/// Most picks a build accepts (`F` docstring "2-4 manual picks"; the step-2 plan).
pub const PICKS_MAX: usize = 4;

/// Smallest accepted pick side in pixels: the crop alignment needs an overlap of at least
/// [`MIN_OVERLAP`] in both directions (`G:107`), which a smaller pick can never give.
pub const MIN_PICK_SIDE: u32 = 50;

/// Largest accepted pick side in pixels. Not from the prototype: set by the step-2 plan; it
/// bounds the crop alignment cost (81² offsets × pick area) and, with the margin, the frame.
pub const MAX_PICK_SIDE: u32 = 1024;

/// Width of the crop border ring whose per-channel median is a pick's background (light / dark
/// classification and presence map). Not from the prototype, which takes the single pixel
/// `crop[0, 0]` (`G:92`); a ring median ignores a stray dot in the corner. Equal to `crop[0, 0]`
/// on every golden pick.
pub const BORDER_RING_PX: u32 = 2;

/// A reference-crop pixel shows the mark when its channel-mean absolute difference from the
/// background exceeds this (`G:126`, `pres(ref) > 1.5`). No recorded rationale for the value.
pub const PRES_THRESHOLD: f64 = 1.5;

/// Clear margin in pixels added around the reference mark's bounding box to form the template
/// frame (`G:89`, `margin=6`). No recorded rationale for the value.
pub const FRAME_MARGIN: u32 = 6;

/// Half-range in pixels of the integer crop alignment search, per axis (`G:101-102`,
/// `range(-40, 41)`). An optimum on the border of this range is reported as a disagreement.
/// No recorded rationale for the value.
pub const ALIGN_SEARCH: u32 = 40;

/// Smallest overlap in pixels (per axis) for one crop alignment offset to be scored (`G:107`).
/// No recorded rationale for the value.
pub const MIN_OVERLAP: u32 = 50;

/// Half-range in pixels of a light pick's re-alignment against the reference window, per axis
/// (`G:149`, "crop-based integer alignment can be 1 px off"). No recorded rationale for the
/// value; every golden re-alignment was (0, 0).
pub const REALIGN_LIGHT: u32 = 10;

/// Half-range in pixels of a dark pick's re-alignment by opacity smoothness, per axis
/// (`G:157-158`). No recorded rationale for the value.
pub const REALIGN_DARK: u32 = 3;

/// Smallest presence-map NCC of a light pick against the reference. Not from the prototype
/// (explore-algo failure 4, proposed): golden light picks score 0.992-0.994.
pub const LIGHT_NCC_MIN: f64 = 0.9;

/// Smallest edge-map NCC of a dark pick against the reference. Not from the prototype
/// (explore-algo failure 4, proposed): golden dark picks score 0.835-0.861.
pub const DARK_EDGE_NCC_MIN: f64 = 0.6;

/// A light pick whose fit rms exceeds this factor times the median fit rms of all picks is
/// dropped from the initial template (`G:177-178`): "a pick whose surroundings are not really
/// flat poisons the regression". No recorded rationale for the value.
pub const OUTLIER_RMS_FACTOR: f64 = 2.5;

/// A window position is a uniform-background CANDIDATE when the fit rms (constant background
/// under the template) is below this (`G:216`). Real copies measure 0-2.4. No recorded
/// rationale for the value.
pub const FIT_RMS_MAX: f64 = 4.0;

/// A window position is a uniform-background CANDIDATE only when its signal (how much better the
/// template fits than a flat constant, rms units) is above this as well (`G:216`). Real copies measure 16-25. No recorded rationale for the value.
pub const FIT_SIG_MIN: f64 = 3.0;

/// A candidate joins the pool when the standard deviation of its outside pixels around the
/// fitted background is below this (`G:33`, `FLAT_STD`). Rationale (prototype README "ch41
/// pool audit"): the worst pool copy has 0.42, the flattest copy found outside the pool 6.2.
pub const FLAT_STD_MAX: f64 = 1.0;

/// A candidate joins the pool only when, in addition, no outside pixel differs from the fitted
/// background by more than this (`G:33`, `FLAT_MAX`, inclusive). The golden ch41 run has accepted copies at exactly 10.0 and
/// rejects at 11.0, so the threshold is sensitive.
pub const FLAT_MAX: f64 = 10.0;

/// Most rectangles inside the template's outside mask the search prefilter tests (the frame
/// strips first, then the largest interior ones). Not from the prototype (explore-algo
/// "Prefilter replacing the FFT"): more rectangles prune more positions but cost more per
/// position.
pub const PREFILTER_MAX_RECTS: usize = 8;

/// Most prefilter survivors one page may have before `scan_page` gives up on it
/// (`ScanError::PrefilterIneffective`). Not from the prototype: the step-2 plan's bound on the
/// direct fit (golden chapters keep about 28,000 positions in total); a page past it is
/// skipped and reported instead of taking minutes.
pub const MAX_SURVIVORS_PER_PAGE: usize = 250_000;

/// Memory budget in bytes of one band of integral images in `scan_page` (u64 Σ O and Σ O² per
/// channel: 48 bytes per pixel). Not from the prototype: the step-2 plan's bound; a whole
/// 690 × 20000 page would need about 660 MB.
pub const INTEGRAL_BAND_BYTES: usize = 64 * 1024 * 1024;

/// Most pool copies `grow` offers (the flattest are kept). Not from the prototype: the step-2
/// plan's bound (a window of 177 × 147 is about 78 KB).
pub const MAX_POOL: usize = 4096;
