# Module: crates/ms-watermark/src/remove

## Purpose
The removal maths of ONE detected copy: its class (uniform or textured surroundings, cut or
not) and its restored pixels `R(P)` of the WORKING PAGE `P` (the clean over the source, as the
canvas shows the page; user decision: removal works on that page), by inverting the blend model `O = m + (1 − a)·bg`
or, on a uniform background, by a plain fill. Maths authority: the prototype's fast path
(`dev-docs/watermark_blend_inversion/fast/wmfast.py`, `F:228-230`) as measured on 516 golden
copies (explore-algo §1-§6 of the removal task).

## Architecture
GUI-free, no I/O, no logging, no threads (one copy is ~1-2 Mpx at most; the caller runs many
copies on its own worker). Inputs are a `Template` and a caller-cut `RemovalArea`; outputs are
plain values. Consumer: `ms-tab-cleaning` `watermark_templates/removal/` (job, layers, apply).

```text
caller: window ± REMOVAL_MARGIN, clipped to the page (or the two stacked pages of a seam copy)
  -> P = clean over source (ms_raster::straight_rgba_over_rgb rule, as detection)
  -> RemovalArea { page: P, window }
  -> classify(area, original: source under the clean?, own_rows)
       -> Classification { class: Uniform | Textured, cut, flat_std, flat_max }
  -> RemovalParams::default_for(class)  (user edits, validate)
  -> remove_copy -> RemovalPatch { restored = R(P), written }
caller (tool): final pixel = lerp(P, R(P), keep), opaque, on written pixels
```

## Files
- `mod.rs`: every type and both entry points (`classify`, `remove_copy`), area clipping, the
  fill. Edit here for any maths change.
- `tests.rs`: synthetic-mark tests (exact inverse, strength, cap, offsets, fill sizes and colour,
  clipping at the top and the bottom of a seam stack, fill and inversion on `P`, flatness
  thresholds, the cut rule — clean that visibly changes vs reproduces the mark, mark vs window
  margin past an edge, seam — errors).

## Contracts and invariants
- **Area**: `page` is the working page `P`; `classify`'s `original` has its size
  (`OriginalSizeMismatch`); the window ORIGIN lies
  inside the area (`WindowOutsideArea`); the window itself and its offset copy may reach past
  the area, and those template pixels are skipped (never an error, never a write outside).
  `REMOVAL_MARGIN` (= `OFFSET_MAX + FILL_DILATE_MAX`, pinned by a test) is the margin a caller
  needs so nothing a removal can write is cut by the area.
- **Classification** (no offset): flatness = the build's one rule (`initial::is_flat` over
  `flat_stats_of`, around the per-channel median) on `P` over the template's in-area outside
  pixels; none -> NaN -> `Textured`. `cut` is judged on the MARK pixels (`!outside_mask`, the
  set the inversion writes), never on the window: (a) the clean visibly changes one — `P`
  differs from `original` (the source under the clean) by more than `CUT_CLEAN_TOL` in some
  channel (a clean that reproduces the source, mark included, changes nothing and does not cut;
  `original = None` = no clean); or (b) one lies past the copy's own page — off the area (the
  caller clips the area to the page) or on an area row `>= own_rows` (the next page of a seam
  stack). The window's transparent margin may cross any edge. Detection never reports a window
  past the page's left / right edge, so (b) fires horizontally only for callers that do. The
  class and the cut flag are independent; the consumer derives its UI classes from both (and
  may let the user override the flag: it changes no pixel). A cut copy is where whole-mark
  subtraction on `P` leaves an inverse ghost (the mark is subtracted from clean pixels that had
  hidden it); the consumer lets the user restore those pixels with its brush.
- **Parameters** (`validate`, `BadParams`): strength `STRENGTH_MIN..=STRENGTH_MAX` (finite),
  `|dx|, |dy| <= OFFSET_MAX`, `fill_dilate <= FILL_DILATE_MAX`. `default_for`: fill iff
  `Uniform`, strength `STRENGTH_DEFAULT`, offset 0, dilation `FILL_DILATE_DEFAULT`.
- **Inversion**: window at `area.window + (dx, dy)`; every in-area `!outside_mask` pixel,
  per channel, `R = round_ties_even(clamp((O − k·m) / (1 − min(k·a, ALPHA_MAX)), 0, 255))`, f64
  from u8 `O` and f32 `m`, `a`. `O = P`. Written set = exactly the in-area mark pixels.
- **Fill**: colour = per-channel median of `P` over the shifted window's in-area outside
  pixels (`median::channel_medians`), rounded half to even (`NoBackground` when there is none);
  region = `!outside_mask` dilated by a `(2d+1)²` square on a window padded by `d`, so the
  dilation is not cut by the frame; clipped to the area.
- **Output**: `restored` equals `P` outside `written`; `written` is row-major, area size.
- **Final pixel is NOT owned here.** The consumer writes `lerp(P, R(P), keep)` opaque on
  written pixels (the layer is a cutout of `P` drawn at alpha `keep`); no clean is put back on
  top, since `P` already holds it. Owner: the cleaning tool's `removal/apply.rs` `final_pixel`,
  which also refuses a copy whose live clean changed since `P` was taken.

## Deviations from the prototype (deliberate)
- No sub-pixel phase search and no feather (explore-algo §1: integer (0, 0) best on 516/516).
- No "visible cells only" mode: whole-mark removal is better on all golden data (§2).
- Only `!outside_mask` is written by the inversion (the prototype writes the whole window, where
  `a = 0` gives `R = O` anyway).
- Everything (fill colour, inversion, flatness) works on the working page `P`, not the bare
  source: the user's model is "the clean over the page, then remove from that page".

## Known gaps
- Templates with opacity near `ALPHA_MAX` amplify noise up to ×50; no golden data above 0.335.
- A mid-tone occluder in the SOURCE over the mark leaves an inverse ghost under whole removal;
  only the clean layer's occlusion is known (`cut`).

## Editing map
- Formula, clipping, fill region: `mod.rs` (`remove_copy`, `fill`, `for_each_in_area`).
- Class and cut rule: `classify` here (the clean tolerance: `constants.rs` `CUT_CLEAN_TOL`); the
  flatness thresholds: `constants.rs` `FLAT_*` and
  `initial::is_flat` (shared with the build).
- Parameter ranges and margin: `constants.rs` removal section.
