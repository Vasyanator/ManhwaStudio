# Module: crates/ms-raster/src (crate `ms-raster`)

## Purpose
Generic, GUI-free raster primitives that the project implements exactly ONCE: the even-odd polygon
scanline rasterizer, the square (Chebyshev) binary dilation, the enclosed-hole fill of a binary
mask, the Otsu threshold, integer-factor
replicate upscale / box downscale of interleaved `u8` rasters, the flattening
of straight RGBA8 over opaque white to RGB8, the straight-RGBA8 source-over composite and the exact
Euclidean distance transform. Every crate
that needs one of these rules calls this owner; a second implementation anywhere is a defect.

## Architecture
Level 0 (foundation): std plus `thiserror`, no `ms-*` dependency, no egui, no `image`, wasm-safe.
It sits this low so that `ms-tools`, the cleaning and translation tabs, the text-detection
domain (`ms-text-detect`), the text renderer (`ms-text-render`) and the region post-processing
can all share the rules without depending on each other.

The primitives work on plain slices and closures. Output formats that differ between callers
(0/1 vs 0/255 masks, in-place `GrayImage` updates keeping original values, `bool` masks, a
caller-specific Otsu default) are thin adapters at the call site, never variants here.

## Files and submodules
- `lib.rs`: crate root, re-exports, `RasterError`.
- `polygon.rs`: `fill_polygon_spans`, the even-odd scanline polygon rasterizer. Re-exported by
  `ms-tools` as `ms_tools::fill_polygon_spans`, the path the PS-editor selection, the cleaning
  tools and the patch core use.
- `morph.rs`: `dilate_square`, separable sliding-window square dilation with independent x/y radii.
- `fill.rs`: `fill_enclosed`, the hole fill of a binary mask (span flood of the background from
  the border); autoclean's letter interiors and the area editor's «Заполнить обведённое».
- `otsu.rs`: `otsu_threshold`, the 256-bin Otsu threshold.
- `scale.rs`: `upscale_replicate` / `downscale_box`, integer-factor nearest upscale and
  box-average downscale of interleaved 1..=4-channel `u8` rasters (the cloud image-edit pipeline
  in `ms-ai-api` sends `k*W x k*H` and maps the answer back with them).
- `alpha.rs`: `rgba_over_white_to_rgb`, straight RGBA8 over opaque white appended as RGB8 (the
  typing tab's PDF image streams; JPEG saves of alpha-less outputs); `straight_over_pixel` /
  `straight_rgba_over_rgba` / `straight_rgba_over_rgb`, straight RGBA8 source-over per pixel and in
  place over RGBA8 / opaque RGB8 buffers (the typing export, auto-typing and mask fill source; the
  watermark detection's page + clean composite).
- `page_limits.rs` (public module `page_limits`): the one owner of the page size —
  `MAX_PAGE_SIDE_PX` (65535), `MAX_PAGE_PIXELS` (200 M), `check_page_size` / `PageSizeError`.
- `distance.rs`: `squared_distance_to_mask` / `squared_distance_with_costs` + `EDT_COST_INF` / `EDT_MAX_DIMENSION`,
  the Felzenszwalb-Huttenlocher squared Euclidean distance transform in `f32` (the text
  renderer's glow / dry-media effects through its `image_ops.rs` adapters, the example
  `text_render_test`, the region post-processing feather). The one EDT of the project.

## Contracts and invariants
- `fill_polygon_spans` emits `span(y, x0, x1)` with an INCLUSIVE `x0..=x1`, clamped to the
  caller's `width`/`height`, in increasing `y`, never inverted; insideness is sampled at the
  scanline centre `y + 0.5` under the even-odd rule. This sampling rule is a contract: callers
  rasterizing the same polygon into differently sized buffers must agree pixel for pixel.
- `dilate_square` treats nonzero input as set, writes `on`/`0`, clips the window to the buffer
  (out-of-bounds neighbours are absent), costs O(w*h) for any radius and returns
  `RasterError::LengthMismatch` when `len != w*h` (overflow included). Radius `r` equals `r`
  iterated 3x3 passes; tests pin it against a brute-force reference and the pre-refactor copies'
  characterization vectors.
- `fill_enclosed` treats nonzero as set and sets to `255` exactly the unset pixels no
  4-connected path of unset pixels links to the border (outside the buffer is background, so a
  loop closed only by the edge encloses nothing; a diagonal-only wall still closes). Set pixels
  keep their value; the return is the number of newly set pixels; `LengthMismatch` (overflow
  included) leaves the mask untouched. Its stack grows with background runs, never recursion.
  A test pins it pixel for pixel against the pre-move per-pixel flood.
- `otsu_threshold` returns `None` when no split exists (empty input or one distinct value); ties
  keep the FIRST maximum. Each caller keeps its historical default with `unwrap_or` (the classic
  detector 127, the Paddle glyph mask 0).
- `upscale_replicate` / `downscale_box` take row-major interleaved buffers with `channels` in
  `1..=4`, `factor >= 1`, `len == width*height*channels`; channels are independent (no alpha
  premultiplication). `downscale_box` rounds the block mean half up and rejects sizes that are
  not multiples of `factor` (`NotDivisible`, never a silent crop), so
  `downscale_box(upscale_replicate(x, k), k) == x` bit for bit; tests pin that round trip.
- `rgba_over_white_to_rgb` APPENDS to `dst` (row-by-row streaming through one buffer) and rounds
  each component as `(c*a + 255*(255-a) + 127) / 255`; that rounding is a byte-level output
  contract (PDF/JPEG bytes), pinned by an exhaustive 256x256 test against the reference formula.
  A length that is not a multiple of 4 is `NotWholePixels` and leaves `dst` unchanged.
- **Straight source-over** (`straight_over_pixel`): `sa == 0` keeps `dst`; otherwise in `f32`
  `out_a = sa + da(1-sa)`, `c = round((s*sa + d*da*(1-sa)) / out_a)`, `a = round(out_a*255)`,
  clamped. The arithmetic and its operation order are a byte-level contract (typing PNG / PDF / PSD
  bytes), pinned over every `(sa, da)` pair against verbatim copies of the pre-move typing
  functions. The buffer forms reject a partial pixel (`NotWholePixels`) or unequal pixel counts
  (`PixelCountMismatch`) before touching `dst`; `straight_rgba_over_rgb` is by construction the
  RGBA path on an opaque base with the alpha dropped. Deliberately NOT on this owner (different
  rules on premultiplied input, so a move would change pixels by rounding — only on request):
  cleaning `tools/base.rs` `composite_source_over` (premultiplied `ColorImage` round trip, its
  region-loader numerics pinned by characterization tests), translation `adv_rec.rs` (premultiplied
  input, ignores the base alpha, RGB out), cleaning `stamp.rs` and the PS editor `composite.rs`
  (premultiplied `Color32`), the launcher PSD import (`image::imageops::overlay`), and the
  `ms-tools` `overlay_pixel.rs` test helper.
- `squared_distance_with_costs` returns `min_p (dx*dx + dy*dy + costs[p])` per pixel; a seed
  cost is valid in `[0.0, EDT_COST_INF)`, anything else (negative, NaN, infinite, `>= INF`) is a
  non-seed, and a pixel with no reachable seed is exactly `EDT_COST_INF`.
  `squared_distance_to_mask` is that transform over nonzero-is-seed `{0.0, INF}` seeding. Both
  are O(w*h), exact in real arithmetic, and their `f32` output bits are a contract: the text
  renderer pins them (`edt_characterization_is_bit_exact`, mirrored by
  `matches_pre_move_characterization_bits` here) because glow and dry-media pixels derive from
  them. A width or height above `EDT_MAX_DIMENSION` (2^24, where `f32` stops holding every
  scanline index distinctly) is `DimensionTooLarge`, checked before the length; a length mismatch
  (overflow included) is `LengthMismatch`; the renderer's historical all-INF fallback is its own
  adapter and covers both.
- **Page size (`page_limits`)**: a page is accepted exactly when each side is in
  `1..=MAX_PAGE_SIDE_PX` (65535, the JPEG side limit, so every accepted page can be saved as PNG
  and JPEG) and `width * height <= MAX_PAGE_PIXELS` (200 M, ~800 MB as RGBA8). `check_page_size`
  tests zero side, then side, then area, and reports the first failing rule with the rejected
  size. Every producer and reader of page-sized images takes its bound from here: the page
  decoder (`ms_page_ops::page_decode`, which turns these numbers into `image::Limits`), the
  stitch planner (`ms_page_ops::STITCH_MAX_SIDE_PX` / `STITCH_MAX_TOTAL_PX` are aliases), text
  detection and region masks (`ms_text_detect::mask::MAX_MASK_PIXELS`). A second page bound
  anywhere is a defect; a stricter dialog bound (`BLANK_MAX_SIDE_PX`) must assert that it is
  at most this one.
- Shape and parameter errors are typed `RasterError` variants; sizes use checked arithmetic and
  no public function panics.
- No I/O, no logging, no threads, no global state: callers log.

## Editing map
- To change polygon fill semantics, edit `polygon.rs` and re-verify the PS-editor selection, the
  cleaning tools and the patch core.
- To change the dilation rule, edit `morph.rs`; every caller's adapter test must stay green.
- To change what counts as enclosed, edit `fill.rs`; autoclean's candidate A and the area
  editor's fill both follow it.
- To change the threshold rule, edit `otsu.rs`; the classic detector and the glyph mask use it.
- To change integer scaling, edit `scale.rs`; the cloud image-edit pipeline's exact-size mapping
  depends on the bit-exact round trip, so keep that test green.
- To change alpha flattening or the straight source-over, edit `alpha.rs`; any rounding change
  alters exported PDF bytes (flattening) or typing export / auto-typing pixels (source-over).
- To change the distance transform, edit `distance.rs`; any arithmetic change alters rendered
  glow / dry-media pixels and the region feather, so both characterization digests must be
  re-pinned knowingly.
- To change the largest accepted page, edit `page_limits.rs`; the decoder limits, the stitch
  caps, text detection and region masks all follow, and their tests pin the agreement.
- A new primitive belongs here only if it is generic (no detector, tab or UI semantics) and has,
  or replaces, more than one implementation.
