# Module: crates/ms-text-render/src (re-exported as `tabs::typing::render_next`)

## Purpose
This directory is the production text renderer used by the `Text` tab. It converts
`TextRenderParams` into a trimmed RGBA `RenderedTextImage` with optional rich inline
styles, wrapping, shape-aware layout, vertical text, formula/custom-line layouts, and
JSON-driven effects.

The renderer is pure rendering logic. It must not know about `CanvasView`, overlay
placement, `text_info.json`, project storage, or GUI widgets.

Architecture: glyph drawing is vector-first. Monochrome glyphs are rasterized
from font outlines (`vector.rs` + shared pivot helpers in `glyph_blit.rs`) on all
three draw paths — horizontal (`pipeline/`), vertical (`layout/vertical.rs`),
and on-path/formula (`formula/render/`). `SwashCache::get_image` is kept only
for color/emoji glyphs, the bitmap placement/bounds box that pins the outline
pivot, and bitmap ink measurement.
Shaping/layout/font matching stay on cosmic-text. History, the deferred
direct-HarfRust (`cosmic_text::harfrust`) Phase 4, and the decision not to build a `TextDocument` facade
are recorded in `VECTOR_ENGINE_REFACTOR.md`.

## Architecture
The public boundary is intentionally small:

- `types.rs` defines the stable caller-facing data contract.
- `render_next::render_text_to_image` is the normal entry point.
- `render_next::apply_effects_to_image` applies the same post-effect pipeline to an arbitrary
  RGBA image (no text layout), so callers can reuse stroke/glow/shadow/etc. on imported image
  overlays. It validates `width * height * 4`, treats empty/`[]` effects JSON as a no-op, and
  returns a `RenderedTextImage` that effects may grow for extra margin.
- `pipeline::smoke_render_text_to_image` is only a smoke/contract helper.

The main render flow is:

1. `pipeline/` prepares source text (`replace_ellipsis_with_dots`, `uppercase_text`,
   trimming, sentence newlines — in that order, so the expanded `...` is visible to
   sentence detection and wrapping), applies preprocess effects, parses inline style
   tags, and loads the selected font.
2. `font_registry.rs` registers the selected face and requested inline fonts in
   `cosmic-text`.
3. `wrap/` builds layout text for horizontal, vertical, and shape-aware modes, including
   hyphenation and emergency split rules.
4. `pipeline/` routes by `TextLayoutMode`:
   `Normal` uses the horizontal raster path, `Formula`/`Shape` use `formula::render`,
   `CustomRasterLines`/`CustomVectorLines` use drawn/vector line paths, and vertical
   text uses `layout::vertical`.
5. `raster.rs` handles swash glyph sampling, RGBA blending, scaled glyph drawing, bounds
   tracking, cancellation checks, and alpha trimming.
6. `effects/` parses and applies post-effects to the finished RGBA image.

`render_next` is still internally staged, but callers must treat it as the active
renderer contract. Internal modules may be reorganized as long as `types.rs` and
`render_text_to_image` keep their behavior.

## Files and submodules
- `../examples/`: renderer diagnostics as Cargo examples of this package (`render_gallery`
  golden harness, `text_render_test`, `test_text_shape`); see `../examples/MODULE_README.md`.
- `mod.rs`: module wiring, public re-export of `render_text_to_image`, and runtime smoke
  anchors that keep staged contracts compiled.
- `types.rs`: public render parameter/result types and enums shared with `typing/tab.rs`
  and `typing/panel.rs`.
- `pipeline/`: central orchestration, horizontal rendering, line metrics, inline glyph
  overrides, shape comparison, cancellation handling, and post-effect application. Also
  the ONE owner of the per-glyph inline lookups (`inline_*_for_glyph` / `_at_offset`,
  `compute_inline_line_aligns`, `compute_layout_line_offsets`) and of the wrap hyphen
  (`build_wrapped_hyphen_glyph`, `soft_hyphen_style_offset`, `trailing_hyphen_x`) that
  the formula / custom-line path imports instead of keeping copies, and of the shared
  run-walk context: `GlyphCaches` (swash / outline / optical-contour caches, created
  together per render), `GlyphStyle` (inline scale + faux style), `RunPen` (params,
  spans, line offsets, user kerning, font size) and `RunShaping` (`RunPen` + what the
  wrap hyphen re-shapes with). A directory module: `mod.rs` keeps the orchestration
  and the shared types, the children hold the pen (`run_layout.rs`), the glyph passes,
  text preparation, inline lookups, faux styles, line metrics, the hyphen and hanging
  punctuation; see `pipeline/MODULE_README.md`. Items other modules import keep their
  `pipeline::` path through re-exports.
- `font_provider.rs`: the caller-supplied font source. Fonts reach the render
  path by WORKING NAME through the `FontProvider` trait (`FontContent` payload,
  `FontContentSet` in-memory impl, `font_content_id` cache-key hash). The renderer
  NEVER reads a font file itself; the caller (typing tab) owns the provider (lazy
  file read today, virtual fonts later). Groundwork for virtual/composed fonts.
  `FontContent.data` is `FontBytes = Arc<dyn AsRef<[u8]> + Send + Sync>` — exactly
  what `fontdb::Source::Binary` takes — so a provider may hand over an owned
  `Vec<u8>` OR the `'static` bytes `ms-fonts` already holds for a bundled font,
  and neither is copied on the way into fontdb. It also owns
  `CustomKerningTable`, the per-font USER-AUTHORED kerning pair overrides a
  provider attaches to a `FontContent` (see the CUSTOM KERNING contract below).
- `font_registry.rs`: selected/inline font loading and inline-font registry
  construction. The core loader `load_font_content` takes a resolved `FontContent`
  (bytes + face + content id) and never touches the filesystem — it is the ONLY
  loader, there is no path-keyed entry point left (the app's forms-metric path
  resolves through its own `FontProvider` too). Loading is cache-gated through
  `FontFaceCache` (see `font_system_pool.rs`) keyed by `content_id` so a reused
  `FontSystem` does not accumulate duplicate faces. Owns `displace_bundled_faces`,
  which makes the caller's own font win over a bundled face of the same family, and
  the two guards every attrs MODIFICATION must pass — `family_has_matching_face`
  (style/stretch) and `family_has_face_of_requested_weight` (weight), both over the one
  real-style rule `face_serves_real_style`, see the
  UNSERVICEABLE-ATTRS GUARD contract below; all three are `pub` so out-of-crate render
  harnesses can apply the same rules. It also owns `CustomKerningMap`, the
  per-render `fontdb::ID` -> `CustomKerningTable` index: it is built from the load
  cache's face ids right after each `load_font_content`, and is the ONLY bridge from
  a `FontContent` to the `font_id` the layout paths actually see.
- `font_ligature_patch.rs`: the byte-level GSUB patcher behind
  `TextRenderParams.force_remove_ellipsis_glyph`. Finds the glyph `cmap` maps
  U+2026 to and removes every `LigatureSubst` rule that OUTPUTS it, so a font
  cannot fuse the `...` the pipeline substituted back into an ellipsis glyph.
  Owns the process-global patch cache (keyed by content id) and
  `EllipsisLigatureMode`, the pool's partition key. Edit it to change WHICH
  lookups are patched or how the result is memoized; see the ELLIPSIS PATCH
  contract below.
- `font_base.rs`: the renderer's OWN font database and fallback chain, built once
  per process from the bundled `fonts/ui` stack (`ms-fonts`). Owns
  `new_render_font_system` (the single `FontSystem` constructor, re-exported from
  the crate root for out-of-crate render harnesses such as
  `examples/text_render_test.rs`), the base `fontdb::Database` and `MsFallback`
  (`cosmic_text::Fallback`). Edit it to change which fonts back a render, the
  script -> font mapping, the forbidden list, or the weight fallback faces are
  registered under (`FALLBACK_FACE_WEIGHT`). Its test-only `test_bundle` submodule is
  how any test reaches the SHIPPED bundle (see Testing Guidance).
- `fallback_diag.rs`: the post-shaping font diagnostic. Turns the shaped
  `cosmic_text::Buffer` into `RenderedTextImage.font_fallbacks`
  (`types::FontFallbackReport`): which characters the fallback chain drew instead
  of the caller's own font (grouped by the FAMILY NAME that drew them) and which
  characters nothing could draw (`glyph_id == 0`, tofu). Edit it to change what
  counts as "the caller's font" or how the facts are aggregated.
- `font_system_pool.rs`: process-global checkout pool of reusable
  `cosmic_text::FontSystem` instances (+ their `FontFaceCache`), all built through
  `font_base::new_render_font_system`. Owns `with_leased_font_system` (used by
  `pipeline::render_text_to_image`) and `prewarm_font_system_pool` (re-exported for
  the app to call from a background thread).
- `inline_styles.rs`: parser/remapper for inline tags, attrs-compatible style spans, and
  line-level inline alignment markers. It owns the crate's SINGLE inline-tag vocabulary:
  `parse_inline_tag` decides what a `<…>` body means (value- and font-size-dependent), the
  style parser applies its payload, and `classify_inline_tag_body` exposes the same decision
  to `wrap/forms/`, which strips tags for the form search and puts them back on the applied
  form. Never grow a second dispatch table — the two would drift and the restored tags would
  land next to the wrong words.
- `raster.rs`: low-level swash sampling, alpha/source-over blending, glyph drawing,
  bilinear image sampling, and alpha-bounds trimming. Owns the buffer views every
  blit takes (`RgbaCanvasView` mutable, `RgbaView` read-only, also used by the effect
  layers; `SwashGlyphView`) and the Copy geometry `RotatedRect` / `RotatedGlyphPose`. Owns the color-glyph bitmap
  fallback and bitmap-based measurement/bounds only; monochrome glyphs on all
  three modes (horizontal, vertical, on-path/formula) are rasterized from outlines
  instead.
- `glyph_blit.rs`: shared outline-blit helpers (`hash_font_id`,
  `resolve_outline_for_glyph`, `glyph_outline_transform` over a Copy `GlyphBox`) used by the horizontal
  path (`pipeline/`), the vertical path (`layout/vertical.rs`), and the
  on-path/formula path (`formula/render/`) so the outline->world pivot lives in
  one place; and `raster_physical`, the only `LayoutGlyph::physical` caller.
- `drawn_lines.rs`: raster layout-line tracing and vector-line path normalization for
  custom line layout modes.
- `glyph_contour.rs`: representation and placement (affine transform + AABB) of glyph
  ink contours, plus the OMNIDIRECTIONAL Euclidean `min_placed_distance` used by the
  on-path advance search as a clearance floor, and `placed_aabb_gap`, the single owner
  of the cheap AABB lower bound in front of it (used both by `min_placed_distance`'s own
  per-component rejection and by the on-path clearance tests in `formula/render/`;
  never write a second copy of that formula). The contours themselves are produced by
  `vector::glyph_contour_from_outline`. It does NOT own the pair-gap metric — see
  `pair_gap.rs` and the MEASUREMENT CONTRACT below.
- `outline_warp.rs`: the ONE owner of the vector outline warp of a render
  (`OutlineWarp`): whether a path must capture its pre-rotation frame
  (`is_requested`), building the per-render warp chain over the path-supplied
  `WarpFrame` (`for_params`; `None` = byte-identical fast path), the per-vertex /
  per-sample warp (`warp_point`), the canvas growth for the warped ink
  (`grow_bounds`) and the placement anchor (`anchor_in_canvas`). The chain is the
  text's own mesh (`raster_transform`, private `MeshWarpContext`), then, in a page
  pass, the outer `PageStage` (subdivided edges, `warp_polygon`; bitmap-fallback
  report). Layout paths keep only their own frame capture.
- `page_warp.rs`: public contract of the page render (`PageWarp`, `PageWarpError`,
  `PageRenderOutcome`, `PageRenderedText`, `PageRenderRefusal`), re-exported from
  `types`. The render itself is `pipeline/page_render.rs`.
- `vector.rs`: vector-glyph layer for the `VECTOR_ENGINE_REFACTOR.md` move — swash
  outline extraction/flattening + cache, the single zeno coverage-mask rasterizer
  (monochrome tint contract + `blend_pixel_over`), the anti-aliasing coverage->alpha
  transfer table (`build_aa_lut`, applied inside `rasterize_outline_into` before the
  tint multiply), and `Outline`->`GlyphContour`. Allocation reuse: `OutlineCache`
  owns the reusable swash `ScaleContext` (extraction on a miss takes `&mut context`
  instead of building a fresh one), and `RasterScratch` holds the rasterizer's
  per-glyph buffers (subpath polylines, zeno commands, coverage mask). Each draw
  path creates ONE `RasterScratch` next to its `OutlineCache::new()` and threads
  `&mut scratch` into every `rasterize_outline_into` call. `RasterScratch` resets
  per glyph WITHOUT freeing capacity and re-zeroes the coverage mask, so buffer
  reuse is byte-identical to a fresh allocation.
  conversion. Wired into the on-path / formula / custom-line composite pass
  (`formula/render/`), the horizontal path (`pipeline/`, including the
  inline-rotated variant), and the vertical path (`layout/vertical.rs`) via the
  shared `glyph_blit.rs` helpers; only color-glyph fallbacks and bitmap
  measurement/bounds still use `raster.rs` bitmaps.
- `extra_info.rs`: pure geometry core for the optional "extra render info"
  payload (`RenderExtraInfoRequest` -> `RenderedTextExtraInfo`). Owns
  `ExtraInfoAccumulator` (collects per-glyph placement-box corner/center samples
  in content space; a true no-op when nothing is requested), the monotone-chain
  convex hull + polygon area centroid (mean center, point-average fallback for
  degenerate hulls), the per-LINE median (median center: each layout line collapses
  to the mean of its glyph centers, then a per-axis median over those line samples,
  so line length cannot skew the result), `finish` which maps
  the accumulated samples from content space to final-image pixels, and the shared
  `rotated_box_samples` helper (a scaled glyph box's rotated corners/center) used by
  the rotated draw paths. Knows nothing about fonts/layout/raster. Unit-tested in
  place.
- `optical.rs`: axis-agnostic pure numeric core for optical kerning
  (`median_of_gaps`, `optical_delta`, `optical_base_advance`), the
  `OpticalContourCache` type, and the simplify-tolerance / min-gap-floor
  constants. Exactly one source of truth for the optical spacing FORMULA, reused
  by the horizontal path (`pipeline/`), the vertical path
  (`layout/vertical.rs`) and the on-path `MinimumPreviousDistance` mode
  (`formula/render/`), which normalizes a line onto `median_of_gaps` of its
  straight-reference pairs and clamps each pair through `optical_delta`. The gap
  MEASUREMENT lives in `pair_gap.rs`;
  `OpticalAxis` + `optical_pair_gap` here are only the optical paths' adapter
  onto it (`OpticalAxis::Horizontal`/`Vertical` -> `GapAxis::HORIZONTAL`/
  `VERTICAL`). Why the generalization cost the two world axes nothing, EXACTLY:
  on `GapAxis::HORIZONTAL`/`VERTICAL` every projection is a dot product with a
  unit world axis, i.e. it returns the vertex coordinate itself, and
  `cross_extent` then reproduces the same AABB extents the per-axis code read off
  `PlacedContour` — so band, sample count, sample offsets and per-scanline gap are
  the same numbers, not merely close ones. The adapter's tests do NOT prove that:
  they are five rectangle cases asserted to `1e-3`, i.e. a behavioural check.
  Contour PLACEMENT (the exact draw-pass transform) stays in the axis-specific
  callers.
  Unit-tested in place.
- `pair_advance.rs`: THE single owner of "the advance between two adjacent glyphs" —
  the override guard (`PairAdvanceModel::override_delta_px`), the overridden magnitude,
  the `Fixed` own-advance step and the run-axis orientation (`resolve` -> `PairStep`,
  `StepDirection`), and the four tracking bases (`TrackingBasis`). Also home of
  `KerningSettings` / `effective_spacing_percent` / `single_char_cluster`. The pair
  DECISION lives here; accumulation loops stay with their consumers (the pen in
  `pipeline/`, the formula seeds in `formula/render/`, the vertical stack's
  tracking term in `layout/vertical.rs`), and optical normalization and faux growth
  are additive per-path terms on top of a `PairStep`. Never re-implement any part of
  the decision at a call site. Unit-tested in place.
- `characterization.rs` (`cfg(test)`): the recorded pen / seed characterization
  matrices of the pair advance — shared axes, the tracked fixture fonts and the
  bit-exact fixture compare (see Testing Guidance).
- `test_fixtures.rs` (`cfg(test)`): the one path of the tracked caller-font fixture the
  other unit tests load (Arimo Regular, `fonts/простой V2.ttf`; why not `fonts/ui`: its
  header).
- `pair_gap.rs`: THE single owner of "what is the gap between these two placed
  glyph contours" — `directional_pair_gap(prev, cur, GapAxis)`, the minimum
  directional projected ink whitespace along an arbitrary oriented axis. `GapAxis`
  carries the forward (advance) and cross (band) unit vectors, so a pair whose
  glyphs are ROTATED relative to the world axes (text on a path) is measured in
  its own local frame; `GapAxis::HORIZONTAL`/`VERTICAL` are the world-aligned
  special cases. Pure `[f32; 2]` math, no font/layout types. Unit-tested in place.
  See the MEASUREMENT CONTRACT below before adding a second gap metric anywhere.
- `wrap/`: text wrapping and hyphenation subsystem.
  See `wrap/MODULE_README.md`.
- `layout/`: layout-to-raster positioning code that is not generic wrapping.
  See `layout/MODULE_README.md`.
- `formula/`: formula and custom-line layout subsystem.
  See `formula/MODULE_README.md`.
- `effects/`: JSON effects subsystem.
  See `effects/MODULE_README.md`.

## Contracts and invariants
- HANGING PUNCTUATION IS A WEIGHT, NOT A FLAG. `TextRenderParams.hanging_punctuation`
  is an `f32` STRENGTH in `0.0..=1.0`: `0.0` = off, `1.0` = the historical full hang,
  and an intermediate `v` = the line's hanging edge run contributes only `1 - v` of
  its real width TO THE LINE. Both ends of the range reproduce the two historical
  behaviours exactly, which is the contract every consumer is written against.
  - It never moves a glyph. Shaped pen positions (`glyph_xs`) are identical at every
    strength; the weight only scales the alignment width and the origin of the whole
    line (`HorizontalRunLayout::align_width_px` / `origin_shift_px` over the raw
    `hanging_metrics_for_layout` edge-run widths).
  - Layout hangs EDGE RUNS only; the wrap unit model (`ms_text_util`'s
    `count_layout_units`) discounts EVERY hanging character of the line, interior ones
    included. That asymmetry predates the weight and is deliberate.
  - Two consumers cannot be weighted and are thresholded at
    `HANGING_EXTRA_INFO_THRESHOLD` instead: the extra-info centers and the formula
    glyph seeds that feed them (see the `extra_info` contract below). Read the
    threshold through `TextRenderParams::excludes_hanging_from_extra_info`.
  - Every consumer normalizes through `TextRenderParams::hanging_weight`
    (`ms_text_util::text_punctuation::clamp_hanging_weight`): out of range is clamped
    and `NaN` behaves as `0.0`, so a bad caller value can never reach the layout math.
  - `TextLineMode::Vertical` ignores the field entirely — vertical text never hangs.
- FONT BASE AND FALLBACK (`font_base.rs`) — the renderer does NOT use the operating
  system's fonts. Every `FontSystem` is built by `font_base::new_render_font_system`
  over one process-wide `fontdb::Database` holding exactly the bundled `fonts/ui`
  stack (`ms-fonts`) plus, per render, the font the caller registers through the
  `FontProvider`. `FontSystem::new()` (a full OS font scan) must never come back:
  a render has to look the same on every machine, and the OS database made the
  glyph chosen for a missing character depend on what that operator happened to
  have installed (`dev-docs/unicode_base_font_plan.md`, decision 1).
  - Tier storage IS the load-on-demand contract. `core`/`bold` are registered as
    `fontdb::Source::Binary` over the `&'static` bytes `ms-fonts` already holds, so
    the renderer shares ONE copy with the egui UI. `ext` (~80 MB, 44 files) is
    registered as `fontdb::Source::File`: fontdb maps such a file only to read its
    `name` table and drops the mapping at once, and the bytes enter the address
    space at the first `FontSystem::get_font`. Do not build a custom lazy loader.
  - RESIDENT REUSE — a caller may SELECT a bundled font as its own font (the typing
    panel's "built-in interface font", `dev-docs/unicode_base_font_plan.md` phase 5).
    `build_base_database` therefore indexes every resident buffer by its ADDRESS and
    length (`resident_face_ids`), and `font_registry::load_font_content` adopts the
    already-registered face instead of loading the bytes a second time. Registering
    them again would put a duplicate `(family, weight, style)` face into every pooled
    system for no benefit. The index is keyed by buffer identity, not by content
    hash, so an unrelated file that merely happens to be byte-identical is never
    rerouted; the loader additionally re-validates each id against the system it is
    loading into, because fontdb ids are database-local (the throwaway metric system
    in the typing panel has its own empty db). No taint check runs on that path —
    nothing was added, so no family became newly ambiguous.
  - SELECTED FONT WINS (`font_registry::displace_bundled_faces`) — when the caller's
    own font declares a family name the BUNDLED base also declares (a user's own copy
    of "Noto Sans", or of any of the ~40 bundled families), the bundled faces are
    REMOVED from that system's database. Without it the user's file is loaded, matched
    by name and then never used: cosmic-text resolves `Family::Name` to the first
    `weight_diff == 0` face of the family in its match order (fontdb's `db.query` pick,
    ties by face id — both prefer the lowest id), the base is registered first, so its
    ids always win — silently, with the wrong metrics. fontdb cannot
    reorder ids, so removal (`remove_face`) is the only lever. The scope is exactly
    the faces the system held BEFORE this cache loaded anything
    (`FontFaceCache::capture_preexisting_faces`), never a face an earlier render
    added. The system is then tainted and dropped (see the pool contract below):
    it no longer holds the base it was cloned from.
  - FALLBACK WEIGHT — every face of the base EXCEPT the `bold` tier is registered at
    `Weight::NORMAL`, whatever its `OS/2` table declares (`FALLBACK_FACE_WEIGHT`; such a
    face is removed and pushed back re-weighted, keeping its position — pinned by
    `base_face_order_follows_the_registration_order`). cosmic-text admits a candidate
    into the script and common passes only when `font_weight_diff == 0` (or a variable
    `wght` axis covers it), and `90-HanaMinB`/`91-HanaMinA` declare 500: as declared they
    would be unreachable at every normal-weight run AND through the final pass (they are
    forbidden). Only `bold` keeps its declared weight — that is its entire purpose.
  - `MsFallback` pins the three cosmic-text fallback lists. `common_fallback` is the
    whole permitted stack in `NN-` order (`core`, then every non-forbidden `ext`
    family), so at weight 400 the bundle serves a missing character in OUR order, not
    in the final pass's, which since 0.17 sorts emoji faces FIRST (pinned by
    `a_neutral_character_shipped_by_math_and_emoji_resolves_to_math`); on a run shaped
    at another weight the final pass still decides (accepted residual). `script_fallback` maps a writing system to the ONE
    bundled font that serves it (Han/Hiragana/Katakana -> Source Han Sans K, then
    the rare-plane fonts; Hangul -> Source Han Sans K; Arabic -> Noto Sans Arabic;
    and so on), which is what keeps the on-demand mapping targeted instead of a
    scan. `forbidden_fallback` holds the four large rare-CJK fonts (Plangothic
    P1/P2, HanaMin A/B, ~73 MB together) so cosmic-text's final "try every face in
    the database" pass can never mmap them; they stay reachable through the script
    chains only (a non-400 run's variable-`wght` probe maps every file face, forbidden
    ones included, transiently: ~0.4 ms per attrs set). The chain is LOCALE-BLIND and the system locale is replaced by a
    fixed `en-US`, for the same reproducibility reason.
  - The family names in those tables are matched against the bundled files' `name`
    tables, so they are a real coupling to `fonts/ui`. A name the resolved stack
    does not ship is dropped with one warning, and the unit test
    `the_shipped_bundle_backs_every_family_the_fallback_tables_name` fails on drift.
    A script NOT named in the table still works AS LONG AS a non-forbidden font
    covers it — it falls through to the common chain, which lists every such font —
    so dropping a new `30-NotoSans<Script>` file into `fonts/ui/ext` needs no
    code change; naming it only makes the choice precise and cheap.
  - A script whose ONLY coverage sits in a FORBIDDEN font is the exception, and it is
    unreachable (tofu, no diagnostic) until `SCRIPT_FAMILIES` names it, because the
    final pass skips forbidden families. Counted off the shipped `cmap` tables, 84 537
    codepoints in 78 writing systems exist ONLY inside the four forbidden fonts, and
    every one of those writing systems now has an entry — Han and the kana through the
    rare-plane chains, the `91-HanaMinA` group (Runic, Old Turkic, Carian, Lisu, Old
    Italic, Lycian, Lydian, part of Coptic and Linear B), and the Plangothic group
    (Tangut ~7 000 codepoints, SignWriting, Khitan Small Script, Jurchen, Nushu,
    Cuneiform, Proto-Cuneiform, Egyptian Hieroglyphs, Old Hungarian, Glagolitic and ~55
    more). Any font added to
    `FORBIDDEN_FAMILIES` must come with the script entries that keep its exclusive
    coverage reachable; the exhaustive guard
    `every_forbidden_only_codepoint_is_reachable_through_a_script_chain` walks the
    shipped `cmap` tables and fails on the first writing system that loses its chain.
  - A writing system that ALREADY had a profile face keeps it FIRST when a rare-plane
    font is appended (Arabic, Armenian, Balinese, Cyrillic, Devanagari, Ethiopic, Greek,
    Hebrew, Kannada, Lao, Mongolian, Myanmar, Oriya, Syriac, Tamil, Telugu — recent
    block extensions the profile Noto Sans has not caught up with). Ordinary text of those scripts is therefore
    unchanged and only the genuinely missing codepoints reach Plangothic; pinned by
    `appending_a_rare_plane_font_keeps_the_profile_face_first`.
  - Armenian, Greek, Hebrew, Oriya, Jurchen and Proto-Cuneiform (forbidden-only
    codepoints that appeared with Unicode 17) get their rare-plane font through
    `SCRIPT_TAILS`, not `SCRIPT_FAMILIES`: the builder puts the whole permitted stack
    (the common chain) between the script's own face and the tail. The script chain runs BEFORE the common chain, so a tail placed right after
    the profile face would capture the run's `Common` / `Inherited` characters (seen:
    `!?` in Hebrew text moving from `Noto Sans` to `Plangothic P2`); pinned by
    `a_tail_after_the_permitted_stack_keeps_neutral_characters_where_they_were`.
  - FOUR SCRIPT CLASSES CANNOT BE ADDRESSED THROUGH `SCRIPT_FAMILIES` AT ALL.
    cosmic-text derives a run's scripts from its characters and drops `Common`
    (`Zyyy`), `Inherited` (`Zinh`), `Latin` and `Unknown` while doing so
    (`cosmic-text-0.19.0/src/shape.rs:289-298`), so `script_fallback` is never called
    with any of them. Such characters are looked up through the OTHER scripts of the
    run they sit in — a combining mark or a shared punctuation sign inside an Arabic
    run goes through the Arabic chain — and in a run that has no other script they go
    straight to the common chain and then to the final whole-database pass, neither of
    which can reach a forbidden font. The bundle has 1 120 `Common`, 355 `Inherited`, 17 `Latin`
    and 2 370 `Unknown` (unassigned or newer than `unicode-script` 0.5.8) codepoints
    that only a forbidden font ships; they render when surrounded by text of a script
    whose chain reaches that font and stay tofu on their own. This is structural, not
    an omission — an entry for those four would be dead weight, and the exhaustive
    guard skips exactly them.
  - Accepted cost: a writing system `fonts/ui` does not ship renders as tofu where an
    installed system font used to cover it by accident. The fix is to extend
    `fonts/ui`. Coverage inside the named scripts is also PARTIAL by nature — the
    rare-plane fonts ship what they ship, and the rest of each block stays tofu.
  - UNSERVICEABLE-ATTRS GUARD (`font_registry::family_has_matching_face`) — a style the
    caller's family does not ship must never reach the shaper: cosmic-text ranks style,
    keeps the upright face and marks it `FAKE_ITALIC`, which the renderer strips (below),
    so the run would silently render upright. NO attrs modification is applied unless the
    family still has a face passing `font_registry::face_serves_real_style` (exact
    `style` + `stretch`; emoji faces admitted only to keep decisions byte-identical, so
    the FAMILY condition is mandatory). `stretch` is only ever copied FROM a registered
    face. WEIGHT has its own guard (below). The typing width metric uses the same rule.
  - FAKE-ITALIC SEAM (`glyph_blit::raster_physical`, the only `.physical(` caller,
    source-guarded) clears `FAKE_ITALIC`, which cosmic-text sets on any upright face
    under italic attrs (`shape.rs:616-626`), fallback glyphs of a real-italic run
    included; the swash bitmap would be skewed 14° and, as its box pins the outline,
    move the ink. The only slant is the renderer's faux italic; such fallback glyphs
    render upright.
    - Real ITALIC is the one modification the renderer synthesizes out of thin air, so
      it is the one that has to degrade. When the selected family (or an inline
      `<font=...>` family) ships no italic face, the request is rewritten into FAUX
      italic at `pipeline::faux::SYNTHESIZED_ITALIC_SLANT_DEG` (12°, the `italicAngle` the
      matching real Italic faces declare) — the whole-overlay case by setting
      `faux_italic_slant_deg` on a params copy before anything reads the flags, the
      inline case by rewriting the mapped `InlineStyleSpan`s in place before they feed
      either the attrs or the per-glyph faux resolution. Never silent: one
      `runtime_log::log_warn` plus one user-visible entry in
      `RenderedTextImage.warnings`. Loading the family's own Italic FILE, or setting an
      explicit `<i=slant>`, still wins over the synthesized default.
    - Real BOLD is guarded too, by the WEIGHT predicate
      `font_registry::family_has_face_of_requested_weight` (family + `face_serves_real_style` +
      EXACT weight equality). A `force_bold`/bare `<b>` request on a family that ships
      no face at `Weight::BOLD` costs twice, both silently: cosmic-text's primary pick
      requires `font_weight_diff == 0` and does NOT rank down inside the family
      (`font/fallback/mod.rs:279-287`), so the run jumps to whatever family DOES have a
      700 face — on the bundled base that is `Noto Sans Bold`, a different typeface;
      and the script/common fallback passes filter candidates the same way
      (`font_match_keys_iter(false)`, `fallback/mod.rs:299-303`), so at weight 700
      EVERY bundled fallback font (all `Weight::NORMAL`) drops out of the run and a
      rare glyph in the same text renders as tofu. The request is therefore rewritten
      into FAUX bold at `FauxBoldParams::default()` (the `<b=default>` strength, 3 % of
      the em, uniform `outward_only == false` counters) — the whole-overlay case in
      `pipeline::faux::synthesized_bold_params`, the
      inline case in `pipeline::faux::degrade_unavailable_inline_bold` — with one
      `runtime_log::log_warn` and one user-visible `RenderedTextImage.warnings` entry.
      Loading the family's own Bold FILE, or setting explicit faux bold parameters,
      still wins over the synthesized default.
    - Residual, by construction: a family that DOES ship a Bold face keeps the real
      face, and at weight 700 the weight-filtered fallback passes still cannot reach
      the bundle's 400-weight fallback fonts — a rare-plane CJK character inside such a
      bold run stays tofu. Pinned by
      `font_base::the_rare_han_chain_is_reachable_at_the_shaped_weight`. Removing it
      would need bold companions of the fallback fonts in `fonts/ui`; it cannot be
      fixed in matching code.
- ELLIPSIS PATCH (`font_ligature_patch.rs`, `TextRenderParams.force_remove_ellipsis_glyph`)
  — a SUB-PARAMETER of `replace_ellipsis_with_dots`: the patch is applied only
  when BOTH flags are set, evaluated once in `pipeline::ellipsis_ligature_mode`.
  Substituting `…` -> `...` is undone at shaping time by any font whose `liga`
  feature maps three periods back to the ellipsis glyph, so the renderer instead
  registers a PATCHED COPY of the font in which every ligature rule producing
  `cmap(U+2026)` is gone.
  - The edit is in place and size-preserving: inside a `LigatureSet` the offending
    entry is removed from `ligatureOffsets` (survivors shift left,
    `ligatureCount--`). Those offsets are relative to the `LigatureSet`, which does
    not move, so the survivors stay valid. Blanking a record instead
    (`componentCount = 0xFFFF`, a zero offset) makes ttf-parser's lazy offset array
    stop at the broken entry and silently LOSE every later ligature of the same
    set — verified on a synthetic font; do not "simplify" the patch that way.
  - ONLY `LigatureSubst` (type 4, also inside Extension type 7) is touched.
    `SingleSubst`/`AlternateSubst` rules that emit the ellipsis are legitimate
    (`01-SourceHanSansK-Regular.otf` maps it to its full-width form via
    `aalt`/`fwid`); contextual lookups (5/6) emit nothing themselves and dispatch
    into the type 1-4 lookups the same walk already covers. `cmap`, outlines,
    metrics, glyph count and every other ligature are byte-identical, so a literal
    `…` still renders and `fi`/`ffl` still apply. Collections (`ttcf`) are refused
    (their faces share tables) and any malformed structure means "register the
    original", never a panic.
  - THE WALK IS BOUNDED AND TABLE-SCOPED, which is what makes the paragraph above
    true for a CORRUPTED font and not only for a well-formed one. Every offset is
    validated against the GSUB's own `[offset, offset + length)` range from the
    sfnt directory (`TableRange`), never merely against the file, and the single
    write seam (`TableRange::write_field_u16`) refuses anything outside it — an
    offset corrupted into `cmap`/`glyf`/`name` is neither followed nor written.
    The traversal is charged against `MAX_GSUB_WALK_STEPS` and the reachable
    `LigatureSet`s are DEDUPLICATED under `MAX_DISTINCT_LIGATURE_SETS` (both sized
    with ~30x headroom over the worst of 2 267 real faces measured). Several
    lookups may legally share a subtable and several subtables a set, so without
    the dedup the collected list grows as `lookups x subtables x sets`: a 5.5 KB
    crafted file reached 64 000 000 entries / 502 MB, and a slightly larger one
    aborted the process on a 4 GB allocation. Exceeding a ceiling is a normal
    `EllipsisPatchSkip` (logged, font registered unchanged), never a panic or a
    partial patch. The dedup is also what keeps `EllipsisPatch.removed_rules`
    honest — a shared set is one rule, not one per path reaching it.
  - The patch is a pure, deterministic, idempotent function of the bytes, which is
    what lets it coexist with the pool's byte-identical-output requirement. A font
    with no such rule is returned as THE SAME BUFFER (no copy) — the fast path, and
    also what keeps `font_base::resident_face_ids`' address-based identity intact.
  - WHERE it runs is load-bearing: `font_registry::load_font_content` patches
    strictly BETWEEN the resident short-circuit and the fontdb registration.
    Patching earlier would give the bundled buffers a new address, register a
    second copy of the built-in font, trigger `displace_bundled_faces` and taint
    the system on every such render. The bundled `fonts/ui` stack is therefore
    never patched — and needs no patch, pinned by
    `the_shipped_bundle_survives_the_patch_unchanged`.
  - POOL PARTITION (see `font_system_pool.rs`): the flag is per render, so both
    variants of one font live in the same process. `FontFaceCache` is keyed by
    content id ALONE — one system can hold only one variant, and widening the key
    would put two faces of the same `(family, weight, style, stretch)` into one
    database (the collision that taints and drops a system). The pool is therefore
    split by `EllipsisLigatureMode`; a system is created in one mode, loads only
    faces of that mode and is only leased to renders of that mode. The mode travels
    on the cache, so the loader reads it off the system it is loading into rather
    than taking a parameter — the wrong combination is unrepresentable. The two
    modes SHARE the `MAX_POOLED_SYSTEMS` ceiling (the feature must not double
    resident font memory); `MAX_POOLED_SYSTEMS_PER_MODE` only keeps one mode from
    starving the other.
  - Patched buffers are memoized process-wide by content id, bounded by BOTH
    `MAX_CACHED_PATCHED_FONTS` (entries) and `MAX_CACHED_PATCHED_BYTES` (resident
    patched bytes — the entry count alone is not a memory bound, since one entry
    can be a 16 MB CJK face), so one font is patched once and every pooled
    system in `Remove` mode shares one `Arc` instead of holding its own copy.
- FALLBACK DIAGNOSTIC (`fallback_diag.rs` -> `RenderedTextImage.font_fallbacks`) —
  every render reports, as TYPED data and not as a `warnings` string, which
  characters of THIS text were drawn by a font other than the caller's own and by
  which family, plus which characters came out as `.notdef`. It is collected ONCE
  in `pipeline::render_text_to_image`, immediately after
  `Buffer::shape_until_scroll` and BEFORE the mode router, because every layout
  mode (horizontal normal/rotated, vertical, formula/shape, custom raster/vector
  lines) draws from that same shaped buffer; each mode's own image constructor
  leaves the field `default()` and the router assigns it on the way out.
  - The reference point is the set of FAMILY names the caller supplied — the
    selected face plus every registered inline `<font=...>` face. Family-level, so
    a real Bold/Italic of the same family in another FILE still counts as the
    caller's font. A caller face with no family name, or a name no registered face
    declares, silences the diagnostic entirely: without a reference point every
    glyph would look like a fallback, and a wrong report is worse than none.
  - HOT-PATH COST is the reason it is always on: resolving the expected face ids is
    one pass over the ~50 base faces per render, and the per-glyph test is then one
    `u16` compare plus a linear scan of 1-5 `fontdb::ID`s. NOTHING is allocated
    until the first glyph fails it, so a text fully served by the selected font
    returns two capacity-0 vectors. Do not move this into the per-glyph draw
    passes and do not turn it into a `warnings` string — the UI needs the
    structure (character, font), not prose to re-parse.
  - `warnings` stays what it was: prose about DEGRADATIONS the renderer performed
    (faux italic/bold substitution, unchanged layout text). A fallback is not a
    degradation, which is exactly why it got its own typed field.
  - `raster::trim_rendered_image_to_alpha_bounds` PROPAGATES the report: cropping
    changes pixels, not which font drew which character.
- FontSystem pool (`font_system_pool.rs`): `render_text_to_image` wraps its whole
  body in `with_leased_font_system`, which leases a reusable `FontSystem` + its
  `FontFaceCache` from a process-global pool instead of building a fresh
  `FontSystem` per render (the fresh build re-read and re-parsed the whole font
  base every call). The pool must preserve BYTE-IDENTICAL output across reuse: font loads go
  through `FontFaceCache` (keyed by content id), so a reused system reuses the
  already-loaded faces instead of re-registering duplicates, and default families
  are set every render for deterministic matching. Two determinism guards keep a
  reused system byte-identical to a fresh one:
  - Pristine default restoration: `FontFaceCache::for_system` captures the fresh
    system's five generic default-family names (sans-serif/serif/monospace/
    cursive/fantasy) once at creation — on the bundled base all five are seeded
    with the FIRST core face, so they always name a font that exists.
    `font_registry::apply_default_families`
    installs the selected face's family as all five defaults when it HAS a family
    name, and RESTORES the captured pristine names when it does NOT — so a
    no-family face never inherits a prior render's family from the reused db.
  - Taint-and-drop: font matching is by family name. If two DIFFERENT contents
    (different content id) declare the same `(family, weight, style, stretch)`,
    `Family::Name` resolution becomes history-dependent. The loader marks the
    cache `tainted` on such a collision (logged once via `runtime_log::log_warn`)
    and `return_to_pool`/`should_requeue` DROP a tainted system so it can never
    serve a future render. Documented residual: the single render that first
    triggers the collision may still mis-match before the system is dropped (rare,
    self-healing). A CALLER-vs-CALLER collision is NOT resolved by removing faces even
    though fontdb exposes `remove_face`, because both colliding files may be used
    together as inline fonts in one render, so removing one file's faces could break
    that file's own text; taint-drop is the safe bound. A CALLER-vs-BUNDLE collision
    IS resolved by removal (see SELECTED FONT WINS above) — the caller's font must
    win — and taints the system for the same reason: its database no longer equals the
    base.
  The pool is also PARTITIONED by `EllipsisLigatureMode` (see the ELLIPSIS PATCH
  contract above): `with_leased_font_system` takes the mode and never hands a
  render a system of the other partition.
  Growth is bounded — a leased system is dropped instead of requeued once its
  cache exceeds `MAX_CACHED_FILES` distinct contents or `MAX_CACHED_FONT_BYTES`
  (256 MiB) of resident CALLER font bytes, the pool holds `MAX_POOLED_SYSTEMS`, or
  this mode already holds `MAX_POOLED_SYSTEMS_PER_MODE` of them. The byte budget
  exists because a parked system pins every caller buffer it registered: superseded
  custom/hybrid faces (each «Apply» is a new content) and large CJK fonts would
  otherwise stay resident by the gigabyte under the count limit. Bytes are counted
  per content id once, at the length of the buffer handed to fontdb (the patched copy
  in the `Remove` partition); bundled base faces adopted by the loader count 0. Over
  budget the WHOLE system is dropped (never individual faces, which would make
  matching history-dependent) and logged via `runtime_log::log_info`. The
  renderer must not panic while a system is leased (a panic leaks that one system;
  the pool recreates it). `prewarm_font_system_pool` (re-exported) lets the app
  pay the first scan on a background thread. The pool is NOT used by the throwaway
  metric-measurement `FontSystem` in the typing panel, which passes its own
  one-shot `FontFaceCache::new()` (no pristine defaults captured — single-use, so
  no restore is needed).
- `TextRenderParams` is the only caller-facing input contract. When adding a field or
  enum variant, update `types.rs`, parser/serialization call sites in the parent
  `typing` module, the smoke anchor in `mod.rs`, and focused tests.
- `TextRenderParams.anti_aliasing` (`AntiAliasingMode`) selects a coverage->alpha
  transfer curve applied by the monochrome outline rasterizer only; it does NOT
  affect layout, so it is intentionally excluded from `TextRenderShapeCompareParams`.
  Each render builds the LUT once via `vector::build_aa_lut` next to its
  `OutlineCache` and passes it into every `rasterize_outline_into` call.
  `AntiAliasingMode::Smooth` is the identity table (byte-identical to the pre-AA
  renderer). The color-glyph bitmap fallback path does not go through the LUT.
- `TextRenderParams.global_rotation_deg` rotates the WHOLE laid-out block while
  still vector (glyph outlines), before rasterization — the crisp analog of the
  Ctrl+wheel overlay post-rotation. It applies in EVERY layout mode at the vector
  level, using one shared pass (`raster::RigidPlacement` +
  `rotate_placements_about_centroid`): every glyph placement is rotated rigidly
  about the layout centroid and the angle is added to each glyph's own rotation,
  then the canvas grows to the rotated bounds (no clipping). Per mode: horizontal
  routes through `render_horizontal_rotated`; formula/on-path/shape and custom
  raster/vector lines rotate their `transforms` in `formula/render/` (custom
  vector lines drop their fixed canvas and grow while rotated); vertical rotates
  its per-glyph placements in `layout/vertical.rs` (centroid via
  `vertical_layout_centroid`). The rotation matrix (`[cos -sin; sin cos]` on a
  positive angle, screen y-down) matches `tab.rs::default_overlay_quad_scene`
  (Ctrl+wheel), so a positive degree value turns text the same visual direction.
  It does NOT affect layout text, so it is excluded from
  `TextRenderShapeCompareParams` (like `anti_aliasing`).
- `TextRenderParams.raster_transform` (`Option<VectorMeshWarp>`) is a VECTOR
  mesh warp applied to glyph OUTLINES at the single rasterizer vertex seam
  (`vector::rasterize_outline_into`, `world = transform.apply(local)`), inserted
  AFTER per-glyph placement (path/formula/cell + group/inline rotation, already
  baked into the `GlyphTransform`) but BEFORE global rotation and rasterization.
  Normalization frame is the PRE-warp, PRE-global-rotation content AABB (`box`)
  the renderer already computes from the laid-out placements (the fixed canvas
  for custom vector lines without a global rotation). When the mesh carries
  stored source dims (`src_width_px`/`src_height_px`, the UN-WARPED output image
  size the typing tab normalizes its handles over), the box takes that SIZE and
  is CENTRED on the content box, so it coincides with the un-warped image the
  user edits (which is centred on its effect-padded ink); only a one-sided
  effect (shadow) or the trim rounding leaves a residual offset. `VectorMeshWarp`
  is a `cols x rows` lattice; `points_norm[i*cols+j]` is the warped normalized
  position of the node whose identity position is `(j/(cols-1), i/(rows-1))`.
  A point is bilinearly interpolated over `box` (points outside `[0,1]` clamp to
  the edge cell). Order at the seam is peel->warp->reapply:
  `world0 = R^-1(world about centroid C)` (peel global rotation), warp `world0`
  over `box`, `world = R(warped about C)` (reapply) — all via
  `outline_warp::OutlineWarp` (built once per render). `None`, an identity mesh,
  an invalid mesh, or a degenerate box take the BYTE-IDENTICAL fast path (`None`
  at the seam, no extra float work). Canvas bounds grow to the warped+rotated
  lattice-node extent (`OutlineWarp::grow_bounds` -> `PixelBounds::include_point`)
  so a strong outward warp never clips.
  PLACEMENT CONTRACT: callers place a text image by its CENTRE, and the centre of
  an un-warped image is the warp-box centre. A warped render is therefore NOT
  framed on its warped ink: each warp path stores the box centre in canvas px
  (`OutlineWarp::anchor_in_canvas` -> `RenderedTextImage::warp_anchor`,
  crate-private), the trim and the effects move it like the `extra` centres (the
  mirror effect mirrors it), and `render_text_to_image`'s single exit pads the
  image with transparent pixels so the anchor is the image centre within 0.25 px
  (`raster::center_on_warp_anchor`; never crops; refuses with a warning above
  16384 px per side). A whole-mesh translation and asymmetric growth thus keep
  their place against the un-warped image. Like
  `global_rotation_deg`/`anti_aliasing` it does not affect layout, so it is
  excluded from `TextRenderShapeCompareParams`. It is wired on EVERY layout mode:
  horizontal (Normal + `render_horizontal_rotated` in `pipeline/`), vertical
  (`layout/vertical.rs`), formula/on-path + `Shape` and custom raster/vector lines
  (`formula/render/`). Each path captures its OWN pre-global-rotation content
  box + rotation centroid BEFORE it applies the global rotation (as a
  `WarpFrame`), then passes `Some(&warp)` at its `rasterize_outline_into` seam and
  grows its bounds via `OutlineWarp::grow_bounds`; the centroid/angle in the
  frame are exactly the pivot/angle that path's
  `apply_global_rotation`/`rotate_placements_about_centroid`/vertical block
  rotation uses, so the peel/reapply is exact. Custom VECTOR lines normally emit a
  FIXED output canvas; a non-identity warp drops that fixed canvas (like a global
  rotation) and grows to the warped bounds so an outward warp never clips. The
  color-glyph BITMAP fallback on every path does NOT warp (only the monochrome
  outline seam does), matching the horizontal template. `raster_transform: None`
  or an identity mesh stays byte-identical on all paths (the pre-box capture is
  gated on `OutlineWarp::is_requested`, `OutlineWarp::for_params` returns `None`
  for identity/invalid/degenerate, and no anchor means no padding). Production overlays wire it through the on-canvas
  VECTOR transform mode (`crates/ms-tab-typing/src/tab/vector_transform.rs`).
- PAGE RENDER contract (`pipeline::render_text_to_page(params, &PageWarp, fonts,
  cancel)`, a transformation layer's «Векторный» mode). The outer warp arrives as
  data: a `PageWarp` mesh whose node `(i, j)` is the PAGE position of the plain
  render's image point `(j/(cols-1)*W, i/(rows-1)*H)`, `[W, H] = domain_size` (the
  size `render_text_to_image` returns for the same params), interpolated
  bilinearly, plus `effect_scale` (page px per text px). Order: own warp -> global
  rotation -> page mesh (outline edges subdivided to <= 1 page px and <= half a
  cell; the DRAWN outlines' bezier flattening tolerance is divided by the mesh's
  largest stretch, `outline_warp::draw_flatten_tolerance`, through a tolerance-keyed
  `OutlineKey` and `glyph_blit::resolve_draw_outline_for_glyph`, so curves keep a
  ~0.2 px chord error in PAGE px; every MEASUREMENT keeps the default tolerance, so
  the page pass lays out exactly like the plain pass; faux-bold round joins keep
  their default chord) -> EFFECTS AFTER THE WARP, in page px, every length scaled by
  `effect_scale` (`EffectSpec::scaled`; a stroke keeps a uniform page width,
  shadow offsets / gradient and motion directions are PAGE directions; the image
  is padded by `ceil(effect_scale * (font_size + 2))` first, because the paths
  trim before effects and the stroke does not grow its canvas). Output: a
  trimmed straight-alpha image in page px and its top-left page pixel
  (`PageRenderedText::origin_page_px`); no rotation, no scale, not centred. Two
  layout passes run per call: the plain pass fixes the domain size and the
  layout->image translation (`RenderedTextImage::layout_origin`, crate-private,
  moved by trim / effects / exit pad and cleared by the mirror), the page pass
  (`render_text_pass` with a `PageStage`) draws into the pseudo frame
  `page - shift` with every effects call site off. Every layout route supports
  it (Normal, rotated, vertical, formula, shape, vector lines, raster lines).
  REFUSALS (`PageRenderRefusal`, never silent; the caller draws the plain render
  through its raster mesh instead): `ColorGlyphs` (a glyph drawn from a bitmap
  with ink: colour / emoji / embedded-bitmap), `DomainMismatch` (stale mesh),
  `OutputTooLarge` (hull or padded canvas over 16384 px a side or 64 Mpx),
  `UnsupportedEffect { "reflect" }` (the mirror is not placement-preserving),
  `LayoutNotTrackable` (defensive). A malformed mesh is rejected earlier by
  `PageWarp::new` (`PageWarpError`). With no page render requested nothing in the
  ordinary render changes (bit-identical).
- `TextRenderParams.line_placement_percent` (`[-100, 100]`, default 0) places
  each glyph PERPENDICULAR to the line/path at the vector level: `0` centers the
  glyph ink on the line, `+100` rests it ABOVE (сверху, ink bottom on the line),
  `-100` BELOW (снизу, ink top on the line). It is a SHOW-only feature of the two
  line-based modes `Formula` and `CustomVectorLines`. Because those render
  functions are shared with a HIDE sibling (`Shape` reuses the formula path,
  `CustomRasterLines` reuses the drawn-lines path), the pipeline router
  (`effective_line_placement_frac` in `pipeline/`) is the single gating source:
  it feeds the real value only for `Formula`/`CustomVectorLines` and `0.0` for
  every other mode, so a stale panel value cannot leak into a HIDE mode. The
  offset is applied by one shared helper (`formula::render::apply_line_placement`,
  `offset = line_frac * scaled_ink_height / 2` toward the top side; the top side
  is the negation of the `normal_offset_px` "down" normal `(-sin, cos)`). Both
  formula spots and the vector-lines `drawn_line_glyph_destination_center_raw`
  chokepoint use it. COMPAT: the vector-lines path places the glyph INK
  CENTER (not the baseline) on the line at 0%, so both line modes share one
  meaning of 0 = center; projects saved before the key default to 0.0 = center.
  Like `global_rotation_deg`, it does not affect layout text.
  REFERENCE BAND (`TextRenderParams.line_placement_reference`,
  `LinePlacementReference`, `CustomVectorLines` only): `GlyphHeight` is the legacy
  per-glyph anchoring above (each glyph centered by its OWN scaled ink height, so
  glyphs of differing height float to different offsets). `LineBox` instead anchors
  every glyph to one SHARED baseline: `drawn_line_glyph_destination_center_raw`
  computes a per-render `ascent_scaled` (primary font ascent at the line size ×
  base vertical stretch) and offsets each glyph by its own scaled top bearing so
  the baseline is constant — the line is a clean, just-curved string. `line_frac`
  then snaps the shared band top(-1)/center(0)/baseline(+1). Gated to
  `CustomVectorLines`; the panel defaults NEW text to `LineBox`, old projects load
  as `GlyphHeight`. Unit-tested by `line_box_reference_shares_one_baseline_across_glyph_heights`.
- GLYPH HEIGHT SCALE IS ANCHORED AT THE BASELINE. The vertical glyph scale — the
  global `TextRenderParams.glyph_height_percent` and the per-character inline tag
  `<stretching=W%,H%>` alike — maps the run's pen BASELINE to itself: a scaled glyph
  keeps its baseline exactly where an unscaled glyph of the same run would sit and
  only its ink extent changes. `GlyphScaleSettings::scaled_center_about_baseline`
  (and its rect form `scaled_rect_about_baseline`) is the single source of that
  anchor; every baseline-laid consumer must use it — the outline draw pivot, the
  bitmap-fallback blit, the canvas bounds, the extra-info sample boxes and the
  optical ink measurement — or the canvas box drifts away from the drawn ink.
  `GlyphScaleSettings::scaled_rect` keeps the box-centre anchor and is for the
  paths that place a glyph in a CELL instead (the vertical columns, whose cell step
  already follows the scaled ink height) and for callers that read only the scaled
  SIZE. A box-centre anchor on baseline-laid text lifts each glyph by
  `(glyph_h / 2 − placement_top) · (1 − height_mul)`, which differs per glyph, so a
  partially scaled word floats and glyphs with unlike ink boxes (`H` vs `.`) end up
  on different baselines. Unit-tested by
  `inline_height_scale_keeps_glyphs_on_the_line_baseline` and
  `global_glyph_height_keeps_one_shared_baseline`.
  - LINE SPACING IS A WHOLE-TEXT RULE, NOT A PER-SPAN ONE. Only the GLOBAL
    `glyph_height_percent` is coupled to line spacing (`effective_spacing_percent`,
    `spacing% = clamp(line_spacing% + (glyph_height% − 100), ±300)`; specified in
    `ms-tab-typing/src/panel/MODULE_README.md` and mirrored by the form search).
    A per-character `<stretching>` span is NOT a statement about the line and must
    never enter `compute_line_extra_spacing_table` — letting it in re-spaced the
    whole line (and, on the vertical path, the whole COLUMN GAP) because one word
    was scaled. What a TALL span gets instead is grow-only room, added by
    `line_baseline_advance_table`, under three rules that are product decisions,
    not implementation accidents — do not "simplify" any of them away:
    - UPWARD ONLY. A tall span enlarges the gap ABOVE its own line and nothing
      else; the gap BELOW it is byte-identical to the untagged render. A large
      multiplier therefore pushes a stretched descender (`р`, `у`, `д`) further
      down, where it may crowd the following line. That is ACCEPTED: the author
      raises the line spacing if they want the room. Symmetric growth was tried
      and rejected — it moved text the author had not tagged.
    - REAL INK, NOT THE FACE `ascent`. The room is the glyph outline's own extent
      above the baseline (`Outline::local_bbox`, whose frame puts `y = 0` on the
      baseline), at the glyph's own em, from the glyph's OWN face and faux
      variant — the same resolvers the draw pass rasterizes, so the measured side
      is the drawn side. `ascent` carries headroom far above the ink of most
      lines (x-height glyphs top out near 0.53 em against a ~0.9 em ascent), and
      scaling it made the gap grow visibly faster than the letters did. An
      outline-less glyph (color/emoji, embedded bitmap) falls back to its face
      ascent: an over-allocation, the safe side of a grow-only rule, and cheaper
      than rasterizing it here just to measure.
    - MAXIMUM, NEVER A SUM. Several height tags on one line ask for the largest
      rise among them: two 150 % spans space exactly like one, and a 150 % span
      beside a 200 % one spaces exactly like the 200 % alone, wherever the larger
      one sits in reading order.
    The room is `max(0, height_mul − global_height_mul)` times that ink rise,
    maxed per line (`InlineHeightRoom::measure`, over the SHAPED buffer, looking
    up only the glyphs that actually carry an excess). A span asking for LESS
    height than the global parameter changes no spacing at all, so the line box
    can grow but never shrink. The vertical path reads the same entries as column
    gaps and therefore keeps the plain `compute_line_extra_spacing_table` — a cell
    there is sized by its own scaled ink extent, which is the cell WIDTH, not the
    gap.
  - Every consumer of `line_baseline_advance_table` must pass
    `compute_horizontal_line_baselines` the REAL default extra line spacing, never
    `table.first()`: grow room landing in entry 0 would otherwise be subtracted
    from every later gap in the `has_inline_size_overrides` branch, pulling lines
    closer and breaking the grow-only rule exactly when `<size>` and a tall
    `<stretching>` are mixed.
- Faux bold/italic (`TextRenderParams.faux_bold: Option<FauxBoldParams>`,
  `faux_italic_slant_deg: Option<f32>`): synthetic styles applied to the VECTOR
  outline instead of switching faces. They take effect ONLY together with the
  matching `force_bold`/`force_italic` flag; `force_* && faux present` keeps the
  SELECTED face (no Bold/Italic font matching — `pipeline/`
  `base_attrs_real_bold_italic`), `force_*` without faux keeps the legacy
  real-face behavior byte-identically. Faux bold offsets the flattened outline
  by the SIGNED `d = thicken_percent/100 * glyph em`, `thicken_percent`
  clamped to `-5..=25` so a NEGATIVE strength THINS the glyph
  (`vector::offset_outline`: outer-vs-hole decided by the actual NonZero
  winding at a point just inside each ring — convention-free across
  TrueType/CFF; outer contours move AWAY from the ink (into it when `d < 0`),
  holes follow only when `outward_only == false`; a ring narrower than `2*|d|`
  inverts and is dropped, not emitted — a counter fills in when thickening, an
  ink stem vanishes when thinning; miter limit ~4 or round joins; offset
  self-intersections are absorbed by the NonZero fill). COUNTER COMPENSATION,
  `outward_only == true` only: an outer ring CONTAINING a retained counter
  moves by `2*d`, so О is as heavy as Н; the accepted cost is that a hybrid
  letter (Б, Я, Р) overshoots to `4*d` on its open-space stroke and a crossbar
  with counters on both sides (В, Ф) is not reached — the default
  `outward_only == false` has neither problem and is uniform by construction.
  PER-RING GEOMETRY vs PER-GLYPH FLAG: the compensation is decided PER RING
  (only an outer ring that actually contains a retained counter takes `2*d`),
  but the flag threaded into the advance and the bounds pads is PER GLYPH
  (`FauxGlyphStyle::bold_has_counter` = "some ring of this glyph bounds a
  counter") — the callers cannot see rings. They disagree in exactly one
  direction: flag `true` while one of that glyph's outer rings is uncompensated
  (`Ы`, `Ю` when drawn as two rings — the ink grows `3*d`, the pen `4*d`). The
  over-report is deliberate: it only loosens spacing and enlarges the pre-trim
  canvas (which the alpha trim gives back), while an under-report would crop
  drawn ink and collide the next letter with it. Only reachable in this
  non-default mode.
  A glyph whose EVERY ring collapsed yields `None` from `offset_outline`; the
  draw paths then draw nothing rather than falling back to the full-weight
  swash bitmap (`glyph_blit::glyph_needs_bitmap_fallback` separates that case
  from a genuinely outline-less color/space glyph). The horizontal pen step
  grows by `2*outer_delta + expand_px`, where `outer_delta` carries the same
  compensation and sign (`FauxGlyphStyle::outer_delta_px`; legitimately
  negative under thinning) — `Fixed`/`Auto`; the trailing glyph's extra is
  folded into the logical `line_width_px` so alignment never overshoots. BOTH
  the pen and that width combine the shaped advance with the faux delta through
  `pipeline::run_layout::faux_floored_advance`, which floors the pair at zero IN THE
  DIRECTION THE RUN ADVANCES (negative for an RTL run, where cosmic-text walks
  the pen leftwards): a thinning delta is up to `-0.20 * em` and would otherwise
  step a zero-advance combining mark — or narrow punctuation — BACKWARDS and
  place the next glyph before it. Explicit tracking stays outside the floor
  (negative letter-spacing is a request for overlap), and a zero delta returns
  the advance untouched, so non-faux runs stay bit-identical;
  `Optical` instead measures the offset outlines and normalizes the true ink
  gaps — no pen growth, and `expand` does not apply. Faux italic is a baseline
  shear `x' = x - tan(slant) * y` between scale and rotation in
  `GlyphTransform` (advances unchanged), wired once through
  `glyph_blit::glyph_outline_transform` so all three draw paths get it.
  Per-variant caching: `OutlineKey`, `OpticalContourCache`, and the formula ink
  cache all carry the quantized faux bits (`vector::FauxOutlineParams`,
  1/64 px SIGNED fixed point: bits 0..=28 magnitude, bit 29 sign, bit 30 sharp,
  bit 31 out; `0` = plain, so plain geometry keys are untouched). The per-glyph
  "outline has a counter" flag is NOT part of the key (it is a function of the
  glyph) — it is memoized in `OutlineCache::glyph_has_counter` and stamped onto
  `FauxGlyphStyle` by `pipeline::resolve_faux_counter_flag`, which does nothing
  and looks nothing up outside the `outward_only` mode. Bounds are widened by
  the faux pads (`pipeline::faux_bounds_pads`; miter overhang up to
  `4*|outer_delta|`, shear overhang `|shear| * dy`, keyed to the MAGNITUDE
  because a thinning offset strays outside the plain ink too — the miter apex
  at a reflex vertex of an outer ring is pushed up to `4*|d|` along the inward
  bisector and pierces any thinner material, and the NonZero fill inks that
  spike), the vertical ink-height stacking grows via
  the padded ink profile (a thinning delta deliberately does NOT shrink it —
  conservative) and the column visual width includes the same bold+shear
  overhangs, and per-glyph resolution follows the inline-span-over-global rule
  (`pipeline::faux_style_for_glyph`).
  Inline grammar: `<b=thicken[,sharp|round][,out|both][,expand]>` /
  `<b=default>` / `<i=slant_deg>` (machine keys `b=`/`i=` take the same value
  payload); bare `<b>`/`<i>`/valueless machine keys keep the real faces. Faux
  spans EXPLICITLY reset attrs to the SELECTED face's own weight/style
  (`inline_styles.rs`, `FauxFaceBaseline::from_registered_face`, threaded from
  `pipeline/`'s `selected_face` into every `apply_inline_style_to_attrs` call
  site — rich-text spans, the one `pipeline::hyphen::wrapped_hyphen_attrs` (wrap hyphen of
  every layout path), and the
  `FormulaRenderRequest`), so a global real bold/italic can never leak under the
  faux geometry. INVARIANT — FAUX NEVER CHANGES FONT MATCHING: a faux span must
  resolve to exactly the same face as the surrounding non-forced text (or, when
  the span also sets an inline `<font=...>`, that font's own face). Only a REAL
  bold/italic request (bare `<b>`/`<i>`, or `force_*` without faux) may deviate.
  Why it must be the selected face and not a hardcoded 400/upright: the app lists
  a family's Regular/Bold/Light FILES as separate selectable entries, cosmic-text
  matches weight EXACTLY (and abandons the family when nothing matches), and the
  pooled `FontSystem` carries the whole bundled `fonts/ui` base while the
  `FontProvider` registers only the selected file — so any deviation from the
  selected face's attrs can silently select a bundled fallback font. A face with no
  declared weight/style falls back to `Weight::NORMAL`/`Style::Normal`, so a
  Regular selected face is byte-identical to the historical hardcoded reset.
  RESOLUTION ORDER in `apply_inline_style_to_attrs` is BASELINE FIRST, then the
  bold/italic decision ON TOP: an inline `<font=...>` is resolved FIRST (its
  family/stretch always win, and its own `(weight, style)` become the span's
  EFFECTIVE baseline, replacing `FauxFaceBaseline` for that span); only then does
  `bold` pick `Weight::BOLD` (real, `faux_bold.is_none()`) or the effective
  baseline's weight (faux), and `italic` likewise on the style axis. Resolving
  the inline font LAST — as the code did before — made it overwrite `weight`/
  `style` unconditionally and SWALLOW a real bold/italic on the same span, so
  `<b><font=X>..</font></b>` rendered with no bold at all. An inline face that
  declares no weight/style leaves both attrs and the baseline untouched.
  A real `<b>`/`<i>` on an inline font whose FILE has no such face would deviate from
  the invariant by construction, so BOTH halves are degraded before the shaper sees
  them (see the UNSERVICEABLE-ATTRS GUARD above): the span is rewritten into a faux
  `<i>` / faux `<b>` span, with a warning, so it renders as the inline font sheared or
  thickened instead of as tofu, a panic, or a jump into `Noto Sans Bold`. Loading the
  family's own Bold/Italic FILE, or using the explicit faux `<b=...>`/`<i=...>` forms,
  still wins over the synthesized defaults.
- `TextRenderParams.extra_info` (`RenderExtraInfoRequest`) selects which optional
  "extra render info" items the renderer computes alongside the pixels — today the
  MEAN center (area centroid of the convex hull of all included glyphs'
  placement-box corners) and the MEDIAN center (per-axis median over LINE samples:
  each layout line — a COLUMN in vertical mode — contributes one sample, the mean of
  its included glyphs' box centers, so a long line does not outvote a short one),
  returned in `RenderedTextImage.extra` (`RenderedTextExtraInfo`, two
  `Option<[f32; 2]>` in FINAL-IMAGE pixels, fractional and possibly outside the
  image). The DEFAULT (nothing requested) is a true no-op with the byte-identical
  fast path and zero per-glyph sampling. Like `anti_aliasing`, it does NOT affect
  layout, so it is excluded from `TextRenderShapeCompareParams`; it is a per-render
  compute request and is NOT persisted in project JSON (codec/panel construction
  sites pass `default()`). Samples are taken at the VECTOR stage from the same
  placement box the draw pass uses (scaled/rotated, then mesh-warped through the
  same `OutlineWarp::warp_point`); glyphs in a line's leading/trailing
  hanging-punctuation runs are excluded when the hanging STRENGTH reaches
  `HANGING_EXTRA_INFO_THRESHOLD` (same edge-run semantics as
  `hanging_metrics_for_layout`). That consumer is thresholded, not weighted, and it
  is the ONLY one: the mean center is the area centroid of a convex HULL, and hull
  membership is binary — a glyph cannot be a fraction inside it. Read it through
  `TextRenderParams::excludes_hanging_from_extra_info`, never by comparing the field. Offset consistency: the
  `finish` offset maps content->canvas, `raster::trim_rendered_image_to_alpha_bounds`
  shifts the centers by the crop origin, and `effects::apply_effects_pipeline`
  shifts them by the `content_origin_x/y` delta at its single exit (so effect
  order vs trim no longer matters). The contract now covers EVERY layout mode:
  horizontal Normal + `render_horizontal_rotated` (`pipeline/`), vertical
  (`layout/vertical.rs`), and formula/on-path + `Shape` + custom raster/vector
  lines (`formula/render/`). The shared accumulator API: build one
  `ExtraInfoAccumulator::new(params.extra_info)` per render, gate work on
  `is_active()`, call `add_glyph(corners, center, warpable, line_idx)` per drawn glyph AFTER all
  placement transforms (post block/group/global rotation), apply the mesh warp once
  via `map_points(|p| ctx.warp_point(p))` when a warp is active, then
  `finish(x_offset, y_offset)` with that path's content->canvas offset and store the
  result into the image's `extra` before trim/effects. The `warpable` flag mirrors
  the draw branch: outline glyphs pass `true`, but color-glyph BITMAP-fallback glyphs
  pass `false` so `map_points` leaves their samples UNWARPED — matching the "bitmap
  fallback is not warped" pixel contract, so a bitmap-fallback sample contributes
  unwarped, aligned with its unwarped pixels. Each call site resolves the flag the
  same way the draw code does (`placement.outline.is_some()` on the horizontal
  Normal/rotated paths; the resolved outline `Option` on the vertical and
  formula/on-path + `Shape` + custom-line paths). A glyph that draws NO INK is
  excluded from the sampling on every path — the one case is a glyph whose every
  contour a faux THINNING offset consumed, which has neither an outline nor a
  bitmap fallback yet keeps a non-zero box; the centers report where the ink IS,
  so a glyph drawing nothing must not move them (horizontal/rotated:
  `HorizontalGlyphPlacement::draws_ink` / `RotatedGlyphPlacement::draws_ink`;
  vertical and formula/custom-line: the local `draws_ink`, which is also what
  their draw branch skips on). Pinned by
  `a_fully_consumed_glyph_does_not_vote_on_the_extra_info_centers`. The rotated
  draw paths build
  their per-glyph box via the shared `extra_info::rotated_box_samples` (scaled box
  half-extents rotated by the glyph's total rotation). Hanging-punctuation exclusion
  applies to every mode whose WRAP actually hangs punctuation: the horizontal paths
  (`pipeline/`, per-glyph inline) and the formula/custom-line paths (`formula/render/`,
  marked once per seed in `collect_formula_glyph_seeds` as `hanging_excluded`). Vertical
  is deliberately EXCLUDED from the exclusion: `VerticalWrapRequest` carries no
  `hanging_punctuation` weight, so nothing hangs there and its centers must not react to
  the setting. The shared predicates (`glyph_is_hanging_punctuation`,
  `hanging_edge_run_bounds`, `is_edge_run_hanging`) live in `pipeline/` next to
  `hanging_metrics_for_layout` so the exclusion and the visual hang always agree on what
  hangs. Both formula render functions accumulate INSIDE their
  `_once` body, so the formula retry loop (`render_margin_pad` growth) naturally
  rebuilds a FRESH accumulator every iteration and the stored extras always match
  the accepted image.
- `RenderedTextImage.rgba` must always be `width * height * 4` bytes in unmultiplied
  RGBA order. Empty/transparent output must still use valid dimensions where possible.
- Public renderer errors are `Result<_, String>` because callers surface them directly
  in UI status. Include the failing stage or field name in error strings.
- Cancellation is cooperative through `Option<(&Arc<AtomicU64>, u64)>`. Long loops and
  multi-stage operations must check `raster::is_cancelled`; cancellation returns early
  without applying stale work.
- All raster and image helpers must validate dimensions/buffer lengths before indexing.
  Do not add panics for malformed fonts, malformed effects JSON, invalid layout images,
  or bad buffer shapes.
- Keep coordinate units explicit: glyph layout pixels, output image pixels, formula
  curve coordinates, line arc length, and character/style offsets are different spaces.
- Inline style spans use byte offsets after parsing and must be remapped after text
  normalization/wrapping. Do not apply spans from the original tagged text directly to
  reshaped layout text.
- Inline alignment is resolved per layout line from the style span at the line's start
  offset. It affects horizontal placement only; glyph attrs do not carry alignment.
- `TextRenderShapeCompareParams` is a pre-raster optimization contract. It compares
  prepared `layout_text` for shape/wrap parameters and may cancel rendering only when
  `cancel_render_if_layout_text_unchanged` is set.
- Effects JSON is backward-compatible: missing `effect_type` means post-effect, and
  aliases in `effects/parse.rs` are part of the persisted contract.
- Preprocess effects run before inline-style parsing and may generate inline tags.
  Post-effects mutate the final image and must not reach back into layout state.
- Formula expressions must remain finite. Parser/evaluator errors must identify
  unknown variables/functions or the failing `TextFormulaLayoutParams` field.
- Custom raster-line layout reads a PNG path from `TextDrawnLinesLayoutParams`; failures
  should be clear errors, not silent fallback to normal text.
- `TextRenderParams::compare_shape_with` (`TextRenderShapeCompareParams`) is a PRE-RASTER
  shape comparison: `pipeline/` builds the layout text a second time with the compared
  width/wrap/shape parameters and, when both line breakings are identical, pushes
  `UNCHANGED_LAYOUT_TEXT_WARNING`; with `cancel_render_if_layout_text_unchanged` it returns an
  empty 0x0 image before shaping. The typing tab's shape-variant preview grid
  (`ms-tab-typing/src/tab/render_store.rs`) uses it to skip variants that look like the current one.

## External Dependencies
- `cosmic-text` 0.19 provides shaping (HarfRust, `cosmic_text::harfrust`), layout runs,
  font matching over a `fontdb` 0.23 database, and swash cache access. A version bump
  re-derives every `cosmic-text-*/fontdb-*` citation in this crate and `ms-fonts`.
- `ms-fonts` owns the bundled `fonts/ui` stack (paths, `NN-` order, family names,
  `'static` bytes) that `font_base.rs` turns into the render database. The renderer
  never resolves that directory itself.
- `ms-raster` owns the exact Euclidean distance transform (`squared_distance_*`) that the
  glow and dry-media effects use through the adapters in `effects/image_ops.rs`; a second EDT
  copy in this crate (or its examples) is a defect.
- `unicode-script` supplies the `Script` type of the `cosmic_text::Fallback` trait;
  cosmic-text does not re-export it, so it is a direct dependency.
- `hyphenation` provides the embedded per-language hyphenation dictionaries; the
  language is chosen by `ms_text_util::language::text_language`, and break
  boundary rules come from `ms_text_util::segmentation::rules` (group-dispatched).
- `image` provides RGBA/gray image containers and blur operations used by effects and
  drawn-line layout.
- `serde_json` is used only inside the effects parser; renderer callers pass effects as
  a JSON string through `TextRenderParams.effects_json`.

## Editing map
- To change the vector outline warp (how a mesh is normalized, peeled / reapplied
  around the global rotation, how the canvas grows, where the warped image is
  anchored), edit `outline_warp.rs` only; the five layout paths (`pipeline/mod.rs`
  Normal, `pipeline/rotated.rs`, `layout/vertical.rs`,
  `formula/render/formula_layout.rs`, `formula/render/drawn_lines_layout.rs`) only
  capture their `WarpFrame` and pass the pass's `page_stage` (carried by
  `RunShaping`, `VerticalRasterRequest`, `FormulaRenderRequest`). A new stage is a
  field of `OutlineWarp` built in `OutlineWarp::build`, composed in `warp_point` /
  `warp_polygon` / `grow_bounds` / `anchor_in_canvas`. The page stage's math and
  subdivision live in `PageStage`; its passes, pad, budget and refusals in
  `pipeline/page_render.rs`; the page contract types in `page_warp.rs`. A new
  bitmap-fallback draw site must call `OutlineWarp::note_unwarped_bitmap`, or the
  page render would silently draw that glyph unwarped.
- To change which fonts back a render, the script -> font chains, or the forbidden
  list, edit `font_base.rs` only. Adding a font to the bundle is a `fonts/ui`
  change, not a code change; naming its family in `SCRIPT_FAMILIES` is the optional
  follow-up that makes the choice precise — optional EXCEPT for a font that is also
  added to `FORBIDDEN_FAMILIES`, where the entries are the only thing that keeps its
  exclusive coverage reachable. The common chain follows the bundle's `NN-` order by
  construction (`build_fallback_tables`). Run
  `every_forbidden_only_codepoint_is_reachable_through_a_script_chain` after any such
  change: it re-derives the answer from the shipped `cmap` tables.
- To change what the fallback diagnostic reports (what counts as "the caller's
  font", how facts are aggregated, which characters are skipped), edit
  `fallback_diag.rs`. To change WHERE it is collected, edit the single call in
  `pipeline::render_text_to_image` right after `shape_until_scroll` — not the
  per-mode draw passes. To change how it is SHOWN, edit
  `crates/ms-tab-typing/src/panel/create_presets.rs` (`font_fallback_status_lines`).
- To change WHICH attrs modifications are legal, edit the predicates
  `font_registry::family_has_matching_face` (style/stretch) and
  `font_registry::family_has_face_of_requested_weight` (weight). To change how an
  illegal one degrades (today: real italic -> faux italic at
  `SYNTHESIZED_ITALIC_SLANT_DEG`, real bold -> faux bold at
  `FauxBoldParams::default()` — 3 %, sharp, uniform counters), edit `pipeline::faux::synthesized_italic_slant_deg` /
  `pipeline::faux::synthesized_bold_params` (whole overlay) and
  `pipeline::faux::degrade_unavailable_inline_italic` /
  `pipeline::faux::degrade_unavailable_inline_bold` (inline spans). Any NEW code that
  writes `attrs.style(..)`/`attrs.stretch(..)`/`attrs.weight(..)` with a value it did
  not read off a registered face must go through the matching predicate first.
- To change WHICH GSUB lookups the ellipsis patch rewrites, how the patched bytes
  are memoized, or the skip reasons, edit `font_ligature_patch.rs`. To change
  WHERE the patch is applied in a load, edit the single seam in
  `font_registry::load_font_content` (between the resident short-circuit and
  `fontdb::Source::Binary`) — nowhere else. To change how the flag maps to a pool
  partition, edit `pipeline::ellipsis_ligature_mode` and
  `font_system_pool::checkout`/`return_to_pool`.
- To change caller-visible render parameters or result shape, start in `types.rs`, then
  update `mod.rs` smoke anchors and parent typing serialization/parsing.
- To change the mean/median extra-info math (hull centroid, median, degenerate
  fallbacks, offset mapping, or the shared `rotated_box_samples` corner geometry),
  edit `extra_info.rs`. To change WHERE it is sampled per layout mode, edit that
  mode's draw pass (`pipeline/` for horizontal Normal/rotated; `layout/vertical.rs`
  for vertical; `formula/render/` for formula/on-path + custom raster/vector
  lines). The trim/effects center-shift seams live in
  `raster::trim_rendered_image_to_alpha_bounds` and
  `effects::apply_effects_pipeline`.
- To change what a hanging-punctuation STRENGTH does, the sites are: the visual hang
  (`pipeline/`: `hanging_metrics_for_layout` + `HorizontalRunLayout`), the wrap unit
  model (`ms_text_util::segmentation::count_layout_units` and its `wrap/` callers), the
  form-search metrics (`wrap/forms/`), and the thresholded extra-info exclusion
  (`pipeline/`, `formula/render/`). Keep the `0.0`/`1.0` endpoints exact.
- To change normal horizontal rendering, glyph scaling, kerning, hanging punctuation,
  line spacing, shape comparison, or routing, edit `pipeline/`. The normal
  horizontal path is SINGLE-PASS: `horizontal_run_layout` + `get_image` run once per
  glyph, collecting each into a `HorizontalGlyphPlacement`
  (`build_horizontal_placement`) reused for both the bounds box (via
  `include_scaled_rect_bounds` on the swash bitmap placement box) and the draw pass
  (`draw_horizontal_placement`); the inline-rotated path collects
  `RotatedGlyphPlacement` the same way. Both take their scaled box from
  `GlyphScaleSettings::scaled_rect_about_baseline` /
  `scaled_center_about_baseline` — bounds, blit and pivot must never pick different
  vertical anchors (see the GLYPH HEIGHT SCALE contract). Horizontal monochrome glyphs rasterize from
  outlines via `glyph_blit::glyph_outline_transform`; the outline->world pivot lives
  in `glyph_blit.rs`, not here.
- Kerning-mode contract (`KerningMode`, `types.rs`): `Auto` (user label "Авто")
  applies font GPOS/`kern` pair kerning — the shaped cosmic-text positions plus
  manual tracking; it is the byte-identical successor of the historical `Metric`
  mode. `Fixed` (user label "Метрический") drops font pair kerning by stepping on
  each glyph's OWN nominal advance (`glyph_blit::nominal_glyph_advance_px`, read
  from the font `hmtx` table since cosmic-text bakes pair kerning into
  `LayoutGlyph.w`). `Optical` normalizes true ink-to-ink gaps; it is implemented
  but NOT offered in the panel UI (only ever set via a loaded/legacy value).
  Serialization: `Fixed`->`"fixed"`, `Auto`->`"auto"`, `Optical`->`"optical"`; the
  legacy token `"metric"` deserializes to `Auto` so old overlays render
  identically. On the vertical path the stacking is ink-height based (no font pair
  kerning), so `Fixed` and `Auto` coincide there; only `Optical` differs.
- CUSTOM KERNING (user-authored pair overrides). A font may carry a table of
  `(left, right) -> offset` pairs the USER authored in the font settings, in
  THOUSANDTHS OF AN EM (`delta_px = offset / 1000 * font_size_px`). The font FILE is
  never touched.
  - HOW IT TRAVELS: the app-side provider converts the persisted
    `ms_tab_typing::font_admin::CustomKerningPair` list into a
    `font_provider::CustomKerningTable` once per font-list revision and hangs it on
    `FontContent.custom_kerning` (`Arc`, so the content stays cheap to clone into
    render threads). `pipeline::render_text_to_image` turns that into a
    `font_registry::CustomKerningMap` keyed by REGISTERED FACE — for the selected
    font and, inside `build_inline_font_registry`, for every inline `<font=…>` font —
    and threads the map into the pen loops. The persistence type and the runtime type
    are deliberately separate; the provider is the only seam between them.
    `custom_kerning` is NOT part of `content_id`: it changes no byte fontdb
    registers, so the face load cache must still hit.
  - ONE FACE, ONE TABLE. The map is keyed by `fontdb::ID`, and faces are cached by
    `content_id` (an identity of BYTES only), so two fonts can only collide on a face
    when their bytes are identical. The panel list is what rules out two tables in
    that case: `panel::fonts::merge_duplicate_font_entries` folds byte-identical
    files into ONE entry (key: normalized PostScript name + content hash) before
    `apply_custom_kerning` resolves any table, and the entries that skip the fold —
    the synthetic bundled-UI stack entry, an unreadable/unparsable file — carry no
    table and register no face. That invariant lives in another crate, so
    `CustomKerningMap` does not trust it silently: rebinding a face to a DIFFERENT
    table logs a warning naming both fonts and keeps the later table
    (deterministically), instead of rendering one font's text with another font's
    pairs unnoticed.
  - REPLACE, NOT ADD. When a pair matches, the pen steps by
    `nominal_glyph_advance_px(left)` — the raw `hmtx` advance `Fixed` already uses —
    plus the authored delta, under EVERY `KerningMode` (`Auto`, `Fixed`, `Optical`
    alike). The font's own GPOS/`kern` contribution for that pair is dropped and the
    user's number stands in its place; that is what makes an authored pair
    indistinguishable from a built-in one. An entry of `0.0` is therefore MEANINGFUL
    — it cancels a built-in pair — and must never be filtered out anywhere.
    Uniform tracking (`KerningSettings::extra_spacing_px`) is a separate setting and
    is still added on top, unchanged.
  - DIRECTION. cosmic-text lays a right-to-left run out by subtracting each
    advance: the next glyph lands at `cur.x = prev.x - cur.w`, so the step is
    NEGATIVE and it is spanned by the advance of the visually LEFT glyph (`cur`),
    not of `prev` as left-to-right. `pair_advance::RunOrientation` owns both facts
    (direction from the shaped step's sign, falling back to `prev`'s bidi level
    when that step is degenerate; `spanning_glyph`; `sign`), and every run-axis
    step honours them: an override (spanning glyph's `hmtx` advance + delta, so a
    `0.0` entry on an un-kerned pair is a no-op and a negative delta TIGHTENS in
    both directions), `KerningMode::Fixed` (spanning glyph's `hmtx` advance),
    `KerningMode::Optical` (spanning glyph's shaped advance + the normalization
    delta, with the ink gap measured between the sides that FACE each other:
    `cur`'s right against `prev`'s left), and faux-bold growth (the spanning
    glyph's extra, so thickening widens the pair). The delta's em basis stays the
    `prev` glyph's font size in both directions. The formula path has no
    counterpart (`StepDirection::Magnitude`): its `advance_px` is a magnitude along
    the drawn line, floored positive at every consumer. LINE EXTENT: the pen walks an
    RTL run from its first (rightmost) glyph, so whatever changes the line's length
    lands on its LEFT end; `pipeline::run_layout::anchor_rtl_run_at_its_left_edge` shifts the pen
    back by `min(pen x) - min(shaped x)` (an exact `0.0` when nothing changed), so
    `line_width_px` (`max(x + w)`) is the RTL line's real drawn extent and alignment
    and the wrap follow it. Manual tracking is a distance too: the pen signs it onto
    the run axis (`RunOrientation::sign`), so positive tracking spreads an RTL run and
    negative tracking tightens it, as left-to-right; the form metric adds it to the
    step's magnitude, which is the same thing. NOT direction-aware (kept, see
    `TrackingBasis`): the pen's percent-tracking basis floors `|step|` at `prev.w`
    in both directions.
  - GUARDS (conservative on purpose; do not "simplify" them away). A pair applies
    only when both glyphs come from the SAME face (`font_id`) — a pair across a
    font-fallback boundary belongs to no typeface's design — that face carries a
    table, and EACH glyph's source cluster is exactly one `char`
    (`pair_advance::single_char_cluster`). The settings UI accepts exactly two
    characters, so a ligature/multi-char cluster has no authored meaning.
  - FAST PATH. `KerningSettings::custom_pairs` (stamped per glyph by
    `with_custom_pairs` from `CustomKerningMap::has_table`) makes
    `uses_default_metric_layout` return `false`, which is what keeps both the
    horizontal (`horizontal_run_layout`) and formula
    (`formula::render::seeds::assign_formula_seed_advances`) byte-identical shaped-position
    shortcuts from swallowing the overrides.
  - OWNER. `pair_advance.rs` (`PairAdvanceModel::resolve` / `is_overridden`,
    `TrackingBasis`) is the one owner of the pair decision; every site below calls
    it. The recorded matrices (`characterization.rs`) pin the result bit for bit.
  - SITES. `pipeline::run_layout::horizontal_run_layout` (metric branch),
    `pipeline::run_layout::optical_horizontal_run_layout` (an override wins over the optical
    normalization for that one pair; the rest of the run stays optical), and
    `formula::render::seeds::assign_formula_seed_advances` via `FormulaGlyphSeed::cluster_char`
    (seeds are detached from their `LayoutRun`, so the source character is captured
    at seed time). The on-path `MinimumPreviousDistance` walk consults the table a
    SECOND time, for the same reason the optical branch does: an overridden pair is
    exempt from the uniform-ink normalization and excluded from the line's median
    target, while the rest of the line is still normalized.
  - MEASUREMENT IS THE PEN, so a line breaks where it is drawn.
    `wrap::horizontal::WrapScoringContext` measures every candidate line — AND the
    per-unit capacity estimate the candidates are cut by — through a
    `wrap::RunWidthMeasure`; the render passes `pipeline::PenRunWidth`, which lays each
    shaped run out with `horizontal_run_layout` itself (block kerning mode incl.
    `Optical`, manual tracking px/percent, user-authored pairs bound by the SAME
    `CustomKerningMap`, block faux bold) and returns its `line_width_px` — for an RTL
    line its real drawn extent (see DIRECTION). Inline spans do not reach it (the wrap
    shapes plain lines). `wrap::forms::GlyphWidths::build` (per-char advances + per-pair kerns,
    the typing tab's form search) takes `forms::MetricKerning`: an overridden pair
    stores the authored per-mille offset (`override_per_mille` over the two glyphs the
    pair shapes into) under plain spacing, and under `Fixed` or tracking every pair
    stores `round(|resolve step| + tracking) - advance of the spanning glyph`, so the
    sums equal the pen's width, RTL included; its `Optical` is measured like `Auto` (a
    per-pair metric cannot express the line's median gap) and faux bold is NOT
    measured (its growth depends on each glyph's outline — counters — which the
    per-character metric does not extract). `CustomKerningMap::record` is public
    so that metric binds tables exactly like the renderer. Pinned by
    `pipeline::tests::the_wrap_width_equals_the_pen_width_for_every_mode_and_tracking`,
    `a_line_breaks_where_its_drawn_width_says_it_does` and
    `the_form_metric_sums_to_the_pen_width_under_fixed_and_tracking`.
    `WrapScoringContext` without a font system measures no px at all: its "width" is
    a unit count.
  - REJECTED: patching the font BINARY. A legacy `kern` table is consulted by
    HarfRust ONLY when the font has no GPOS `kern` feature (and not at all in Indic /
    USE / Khmer / Myanmar / Thai runs; `harfrust-0.5.2/src/hb/ot_shape.rs:237-243`), so injecting one would silently do
    nothing on most modern fonts; patching GPOS instead means growing the table and
    rewriting the LookupList/FeatureList offsets; and no font-WRITING dependency
    exists in the tree (`ttf-parser`/`read-fonts`/`skrifa` are read-only). That is
    also why `font_ligature_patch.rs` is not a precedent: it is removal-only and
    strictly size-preserving, which is exactly what makes it safe.
  - KNOWN GAP, INTENTIONAL: the VERTICAL path applies no pair kerning of any kind
    today (stacking is ink-height based, `layout/vertical.rs`), so it applies no
    custom pairs either. `KerningSettings::custom_pairs` is left `false` there. Adding
    them means first defining what a "pair" is for a vertical column, which is a
    separate decision.
- Horizontal glyph pen positions live in `horizontal_run_layout`. `Auto` (and the
  `Optical` fallback when a run cannot be optically kerned) is byte-identical to
  the shaped positions plus manual tracking; `Fixed` uses the nominal own advance.
  `KerningMode::Optical` is IMPLEMENTED for the horizontal path:
  `optical_horizontal_run_layout` measures true ink-to-ink gaps between adjacent
  inked glyphs (outline contours placed through the same
  `glyph_blit::glyph_outline_transform` pivot as the draw pass) and normalizes
  them toward the run's median gap. It is gated entirely on `KerningMode::Optical`
  and shares the bounds/draw/rotated passes' `OutlineCache` plus a per-render ink
  contour cache. MVP limitation: optical pairs are considered only WITHIN a
  cosmic-text layout run (pairs straddling a run boundary keep the shaped
  advance). The pure numeric core (`median_of_gaps`, `optical_delta`,
  `optical_base_advance`) lives in the shared `optical.rs` module, and the gap
  measurement in `pair_gap.rs`.
- The optical spacing math (`median_of_gaps`, `optical_delta`,
  `optical_base_advance`, the `OpticalContourCache` type, the simplify tolerance
  and min-gap floor) is axis-agnostic and lives in `optical.rs`. Three paths
  reuse it — horizontal (`pipeline/`), vertical (`layout/vertical.rs`)
  and on-path `MinimumPreviousDistance` (`formula/render/`, whose target is the
  median of a line's STRAIGHT-REFERENCE gaps rather than of its on-curve ones, so
  the spacing does not follow the curve's geometry); do not duplicate the
  formula. It is unit-tested in `optical.rs`. KNOWN EXCEPTION, kept on purpose
  (the user declined unifying it): the formula SEED advances under
  `KerningMode::Optical` (`formula::render::seeds::assign_formula_seed_advances`) use
  their own ink-profile heuristic, `optical_horizontal_pair_adjustment`, not
  `optical.rs`.
  MEASUREMENT CONTRACT — read this before writing any code that asks how far apart
  two adjacent glyphs are:
  * There is exactly ONE owner of that question: `pair_gap::directional_pair_gap`.
    It takes the two placed contours and a `GapAxis` (forward/cross unit vectors)
    and returns the MINIMUM DIRECTIONAL projected whitespace along `forward` over
    the pair's overlap band on `cross` — the closest facing points. Do not add a
    second gap metric; extend this one (that is what the axis vectors are for).
  * `OpticalAxis` + `optical_pair_gap` in `optical.rs` are a thin adapter onto it
    for the two world-aligned axes (horizontal: shared vertical band,
    gap = `cur_left - prev_right`; vertical: shared horizontal band,
    gap = `cur_top - prev_bottom`). No measurement logic lives there.
  * The THIRD consumer is on-path spacing: `formula/render/` measures a
    `MinimumPreviousDistance` pair on the CHORD between the two glyphs' ink
    placement centers (`pair_chord_axis` -> `on_path_pair_gap`). The chord, not
    either glyph's path tangent, because the measure must be symmetric under
    swapping the pair. This is the case the vector-carried axis was generalized
    for: both glyphs are rotated, and by different amounts. It consumes the metric
    twice: once per line in the straight reference, to derive that line's median
    target, and once per candidate position while solving for it.
  * Because the axis is carried as VECTORS rather than as an array index, the
    metric works on a pair whose glyphs are rotated relative to the world axes:
    `PlacedContour` vertices are world-space with the rotation already baked in,
    so no axis-aligned geometry is required.
  * Degenerate results, relied on by the callers: `f32::INFINITY` when either
    contour has no components, when a contour has components but no vertices, when
    the projected bands do not overlap (a zero-width touching band counts as NO
    overlap), or when no sampled scanline crosses ink on both sides — `f32::INFINITY`
    means "not kernable" and yields `optical_delta == 0.0`. The result is SIGNED and
    goes NEGATIVE when the two inks overlap on some scanline; it is never clamped at
    zero.
  * That single min gap is both the target for median normalization (so the
    tightest points become uniform) and the collision floor.
  * It is NOT the Euclidean minimum distance. `glyph_contour::min_placed_distance`
    is omnidirectional and clamped at `0.0`; it is used by the on-path advance
    search as a clearance floor ("do these shapes come closer than X anywhere"),
    which covers the one thing the directional metric cannot see — an overhang
    reaching a neighbour on scanlines that neighbour has no ink on. Never as a
    pair gap. The directional projection is what removes the
    sign-inversion on slanted/overhanging pairs (e.g. Cyrillic "ст"/"кс") that a
    diagonal min-distance produced.
  Optical spacing is exact on the measured layout but sub-pixel-approximate on the
  rendered pixels: the provisional measurement pen's `SubpixelBin` can differ from
  the accumulated draw pen by up to ~0.75px/axis. Since `delta` is now applied along
  the same axis the gap is measured on, the "final gap >= 0.5px" / "gaps converge to
  the median" contracts hold on the measured layout and are only sub-pixel-approximate
  on screen.
- To change faux bold/italic, the geometry (signed polyline offset, counter
  compensation, joins, shear) lives in `vector.rs` (`offset_outline`,
  `outline_has_counter`, `GlyphTransform.shear_x`, `FauxOutlineParams`);
  per-glyph resolution, advances, and bounds pads live in `pipeline/`
  (`FauxGlyphStyle`, `faux_style_for_glyph`, `resolve_faux_counter_flag`,
  `faux_advance_extra_px_for_glyph`, `faux_bounds_pads`); the strength range is
  one pair of constants (`types::FAUX_THICKEN_PERCENT_MIN`/`_MAX`) honoured by
  BOTH the pipeline clamps and the `<b=...>` parser; the inline
  `<b=...>`/`<i=...>` grammar lives in `inline_styles.rs`. Anything that derives
  a distance from `FauxGlyphStyle` must use `outer_delta_px()`, never the raw
  `FauxOutlineParams::d_px()` — the raw value ignores the counter compensation.
- To change wrapping behavior, edit `wrap/`; keep measurement/scoring in
  `horizontal.rs`, dictionary/safety rules in `hyphenation.rs`, shape profiles in
  `shape.rs`, and vertical pre-layout in `vertical.rs`.
- To change vertical text positioning or optical spacing, edit `layout/vertical.rs`.
  `KerningMode::Optical` is IMPLEMENTED for the vertical path too: it measures the
  true top-to-bottom ink whitespace of adjacent inked glyphs in a column and
  normalizes it toward the column median, gated strictly on Optical (`Fixed`/`Auto`
  and every non-Optical mode stay byte-identical). It reuses `optical.rs` (spacing
  formula) and `pair_gap.rs` (gap measurement) and shares the vertical
  render's `OutlineCache` + `OpticalContourCache`.
- To change formula, shape-path, or custom raster/vector line placement, edit
  `formula/` and `drawn_lines.rs`.
- To change a JSON effect, update `effects/parse.rs`, the concrete effect module, and
  tests for parsing plus image math.
- To change low-level blending, sampling, trimming, or cancellation semantics, edit
  `raster.rs` and audit every caller because those helpers are shared across modes.

## Testing Guidance
- Keep tests close to the helper or subsystem they protect. This module already has
  local unit tests for wrapping, hyphenation, inline styles, formula parser/evaluator,
  raster helpers, effects math, vertical layout, and render routing.
- Anything asserting FONT BASE behaviour must go through `font_base::test_bundle`
  (test-only). A cargo test binary runs with its package root as the working
  directory, so `ms_fonts::stack()` never resolves the repository bundle and a test
  built on `new_render_font_system()` silently measures an EMPTY database — that is
  how "the base holds exactly the bundle" once compared 0 with 0. `test_bundle`
  addresses `fonts/ui` through `CARGO_MANIFEST_DIR` and feeds it through the very
  builders production uses (`build_base_database`, `build_fallback_tables`,
  `MsFallback`), and `test_bundle::shaped_glyphs` reports `(glyph_id, family)` per
  glyph so a reachability test can tell "drawn by font X" from `.notdef` tofu. Keep
  the production-constructor assertion next to it where it still proves something
  (an empty database proves nothing scanned the OS fonts).
- A unit test that needs a real "caller" font (an upright-only family outside the
  bundled base, Latin/Cyrillic/Greek/Hebrew, GPOS pair kerning) loads
  `test_fixtures::caller_font_path()` (tracked Arimo Regular). Never point a test at an
  untracked file: a fresh clone must run the whole suite.
- A test that needs a font which actually carries a `... -> ellipsis` ligature uses
  `font_ligature_patch::test_fixture` (`tests/fixtures/ellipsis_ligature.ttf`, a
  ~3 KB committed subset built by `tools/make_ellipsis_ligature_fixture.py`). No
  bundled or Git-tracked font has such a rule, so the fixture — not a display font
  from `fonts/` — is the only reproducible source of the negative case. Change the
  fixture only through the script, and commit the regenerated file with it.
- The advance between two adjacent glyphs is pinned by two RECORDED characterization
  matrices: `pipeline` test `pen_layout_matches_the_recorded_characterization`
  (`horizontal_run_layout` `glyph_xs` + `line_width_px`) and `formula::render` test
  `seed_advances_match_the_recorded_characterization` (seed `advance_px`), each a
  bit-exact (`f32::to_bits`) snapshot over texts x modes x tracking x override tables x
  em sizes, stored in `tests/fixtures/pair_advance_{pen,seed}_matrix.json` (shared
  axes and compare: `characterization.rs`). They use only TRACKED fonts of the
  `fonts/ui` stack (Noto Sans, Noto Sans Hebrew). A refactor must keep them green;
  a deliberate behaviour change (including a cosmic-text / HarfRust bump that moves
  rows, after the user reviewed the corpus diff) regenerates them with
  `MS_TEXT_RENDER_REGEN_CHARACTERIZATION=1 cargo test -p ms-text-render
  recorded_characterization` and names the rows it moved. Without that opt-in the
  tests only read the fixtures. The right-to-left contract they contain is also
  pinned by name (`*_rtl_*` tests in `pipeline/` and `pair_advance.rs`), so a
  regenerated fixture cannot hide a regression there.
- Add golden or property-style tests for new layout contracts where exact pixels are
  fragile. Use explicit tolerances for floating-point geometry and alpha math.
- After Rust changes, run `cargo check-all` and
  `cargo clippy --all-targets -- -D warnings`.
