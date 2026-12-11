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

// ---------------------------------------------------------------- detection (`detect/`)
// Prototype source: `G:26-35` and the literals of `G:280-365` (`make_cells`, `matched_map`,
// `nms2d`, `cell_state`, `verdict`, `detect`). Engine constants, never stored.

/// Side in pixels of one detection cell: the template frame is cut into a row-major grid of
/// `CELL_SIDE` squares, the last row / column partial (`G:27`, `CELL`). No recorded rationale
/// for the value.
pub const CELL_SIDE: u32 = 12;

/// A cell is KEPT when its detail energy `ΣM² + Σ(128·A)²` is at least this share of the median
/// energy of the cells with any energy (`G:280`, `min_share`). No recorded rationale for the
/// value.
pub const CELL_KEEP_SHARE: f64 = 0.25;

/// Cells with an energy at most this are left out of the median of `CELL_KEEP_SHARE`
/// (`G:289`, `e > 1e-6`): a fully transparent part of the frame has none.
pub const CELL_ENERGY_FLOOR: f64 = 1e-6;

/// The grey level that converts opacity detail into luminance units in the cell energy and the
/// informative test (`G:287`, `G:320`, "128").
pub const CELL_GREY: f64 = 128.0;

/// A matched-map position is a detection CANDIDATE when its value (the fraction of the
/// expected high-pass detail found there) is above this (`G:349`, `mm > 0.25`). No recorded
/// rationale for the value; golden copies score far above it.
pub const MATCH_MIN: f32 = 0.25;

/// The candidate suppression radii are the frame height and width divided by this (`G:349`,
/// `H//3, W//3`): a peak must be the maximum of its `(2·h/3 + 1) × (2·w/3 + 1)` neighbourhood.
pub const NMS_DIVISOR: u32 = 3;

/// Half-range in pixels of the verdict's origin refinement around a candidate, per axis
/// (`G:326-327`, `range(-2, 3)`): the matched map's peak can be a pixel or two off.
pub const REFINE_SHIFT: u32 = 2;

/// Shift in pixels of the four side windows the peak sharpness is measured against
/// (`G:337`, `(±5, 0), (0, ±5)`).
pub const SIDE_SHIFT: u32 = 5;

/// A cell AGREES with the mark when its score is above this (`G:333`, `s > 0.5`).
pub const CELL_AGREE_SCORE: f64 = 0.5;

/// Fewest informative cells a window needs to be judged at all (`G:329`, `G:339`). Also the
/// least number of kept cells a template needs to be detectable.
pub const MIN_INFORMATIVE_CELLS: usize = 6;

/// A cell is INFORMATIVE when the window's high-pass energy over it exceeds this share of the
/// energy the mark's own detail would have there over the grey `CELL_GREY` (`G:28`,
/// `INFO_SHARE`): a flat window shows nothing about the mark, so its cells do not vote.
pub const INFO_SHARE: f64 = 0.25;

/// Smallest accepted median cell score (`G:27`, `MED_MIN`): the window shows at least this
/// fraction of the mark's own amplitude.
pub const MED_MIN: f64 = 0.7;

/// Largest accepted median cell score (`G:27`, `MED_MAX`): far above 1 is a STRONGER
/// look-alike, e.g. a coloured variant of the mark (golden: 3.2-3.3).
pub const MED_MAX: f64 = 1.5;

/// Smallest share of the kept cells that must be informative (`G:27`, `INFO_MIN`).
pub const INFO_MIN: f64 = 0.4;

/// The median at the best origin must exceed the best side window's median by at least this
/// (`G:31-32`, `PEAK_MIN`): "a flat area plus one edge matches about as well shifted, so it is
/// no peak".
pub const PEAK_MIN: f64 = 0.9;

/// Largest accepted side-window median (`G:31-32`, `SIDE_MAX`).
pub const SIDE_MAX: f64 = 0.2;

/// Smallest accepted share of informative cells scoring above `CELL_AGREE_SCORE` (`G:31-32`,
/// `AGREE_MIN`): "text and lines that happen to match part of a small mark leave a mixed set of
/// informative cells".
pub const AGREE_MIN: f64 = 0.7;

/// Rows of the NEXT page appended below a page as detection context, beyond `h + h / 3`:
/// `context = h + DETECT_CONTEXT_EXTRA_ROWS + h / NMS_DIVISOR` (capped by the next page's
/// height). Not from the prototype, which scans one stitched strip. Derivation: a copy is the
/// page's own when its final origin `f < page_h`; refinement (±`REFINE_SHIFT`) puts its
/// candidate at `c ≤ page_h + 1`; the peak test at `c` reads map rows down to `c + h/3`; a map
/// row `r` equals the strip's when the high-pass rows down to `r + h − 1 + 6` (Gaussian radius)
/// are real page rows. Hence `page_h + 1 + h/3 + h − 1 + 6 + 1` rows: `h + 7 + h/3` of context.
/// The verdict windows alone (side shift +5) need only `h + 4`. The explorer measured `h + 7`
/// (no NMS term) exact on all four golden chapters; this adds the NMS term so the peak test
/// itself matches the strip.
pub const DETECT_CONTEXT_EXTRA_ROWS: u32 = 7;

/// Memory budget in bytes of one FFT block of the matched map (complex block, its transpose,
/// the kernel spectrum: 48 bytes per FFT pixel, plus the f64 luminance band). Not from the
/// prototype (which takes 6000-row chunks of any width). FFT sides are 5-smooth: at page width
/// 690 (FFT width 720) a block holds 1620 rows, at 800 1458, at 1600 729. When not even the
/// smallest block (FFT height = smallest 5-smooth number ≥ the frame height) fits, that block is
/// still taken up to `DETECT_BLOCK_HARD_BYTES`. The page's f32 matched map and its row-maximum
/// map (4 bytes per window origin each) and the raw peaks are outside this budget.
pub const DETECT_BLOCK_BYTES: usize = 64 * 1024 * 1024;

/// Hard cap in bytes of the smallest FFT block (see `DETECT_BLOCK_BYTES`); a page whose
/// smallest block exceeds it is `DetectError::PageTooWideForBudget`. Not from the prototype:
/// chosen so that detection covers every page and frame the build search scans (its band of
/// `h + 1` rows at 48 bytes per pixel within `INTEGRAL_BAND_BYTES`): at the search's widest page
/// the smallest block is at most 1.6 times that band (5-smooth rounding of both sides plus the
/// luminance band), and the test `detection_covers_every_page_the_search_scans` checks every
/// frame height. Limits: a 177 px high frame up to page width 13122 (the search: 7853), the
/// largest frame (1100) up to 2048 (the search: 1268).
pub const DETECT_BLOCK_HARD_BYTES: usize = 128 * 1024 * 1024;

/// Memory budget in bytes of the verdict phase: every parallel verdict task holds one window's
/// luminance and high-pass (`2 · w · h` f64) plus small per-cell lists, reused for all the
/// windows it judges. At most `DETECT_VERDICT_BYTES / per-task bytes` tasks run at once (at
/// least one, at most rayon's thread count): e.g. 177 × 147 frames (~0.4 MB per task) are not
/// limited, the largest 1100 × 1100 frame (~19.4 MB) runs 3 tasks. Not from the prototype.
pub const DETECT_VERDICT_BYTES: usize = 64 * 1024 * 1024;

/// Candidates judged between two cancel checks of `detect_page`.
pub const DETECT_CANDIDATE_BATCH: usize = 64;

// ---- Removal (`remove`) ----

/// Smallest accepted removal strength `k` (`m' = k·m`, `a' = min(k·a, ALPHA_MAX)`). Explore-algo
/// §4: the zero-residual `k` of the golden copies has median 1.02-1.05 and p10-p90 0.98-1.10;
/// 0.80-1.30 brackets it with room on both sides.
pub const STRENGTH_MIN: f32 = 0.80;

/// Largest accepted removal strength `k` (see [`STRENGTH_MIN`]).
pub const STRENGTH_MAX: f32 = 1.30;

/// Default removal strength: the template as solved (explore-algo §4).
pub const STRENGTH_DEFAULT: f32 = 1.0;

/// Largest integer offset `|dx|`, `|dy|` of a removal from the detected origin. Explore-algo §1:
/// the best integer offset was (0, 0) on all 516 golden copies, so this is only a cosmetic
/// safety valve.
pub const OFFSET_MAX: u8 = 3;

/// Largest dilation in pixels of the uniform fill region (`!outside_mask` grown by a square).
/// Explore-algo §3: the 1 px ring around the mark carries JPEG ringing of up to 8-12 levels;
/// larger values are cosmetic.
pub const FILL_DILATE_MAX: u8 = 3;

/// Default dilation of the uniform fill region (explore-algo §3: `!outside_mask` dilated 1 px
/// leaves no residual on the golden flat copies).
pub const FILL_DILATE_DEFAULT: u8 = 1;

/// Largest per-channel difference between the composite (clean over source) and the source at
/// which a clean pixel over the mark still counts as NOT covering it: a clean that reproduces the
/// source (a copy of the page, mark included, seen on real chapters) hides nothing, so the mark is
/// not cut there. Small enough that any real paint (a fill, an earlier removal, text) differs by
/// more on a visible mark pixel; large enough for a re-encoded copy of the source.
pub const CUT_CLEAN_TOL: u8 = 8;

/// Pixels a caller adds around a copy's window when it cuts the removal area: every pixel a
/// removal can write lies within `OFFSET_MAX + FILL_DILATE_MAX` of the window (pinned by a test).
pub const REMOVAL_MARGIN: u32 = 6;
