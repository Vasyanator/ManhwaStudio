# Module: crates/ms-text-render/src (re-exported as `ms_tab_typing::render_next`)

## Purpose
The production text renderer of the Typing tab: `TextRenderParams` in, a trimmed
straight-alpha RGBA `RenderedTextImage` out, with rich inline styles, wrapping,
shape-aware layout, vertical text, formula / custom-line layouts and JSON effects.
Pure rendering logic: it knows nothing of `CanvasView`, overlay placement, project
storage, the filesystem (fonts arrive through `FontProvider`) or GUI widgets.

Glyph drawing is vector-first: monochrome glyphs are rasterized from font outlines
(`vector.rs` + the pivot helpers of `glyph_blit.rs`) on all three draw paths —
horizontal (`pipeline/`), vertical (`layout/vertical.rs`) and on-path / formula
(`formula/render/`). `SwashCache::get_image` serves only color / emoji glyphs, the
bitmap box that pins the outline pivot, and bitmap ink measurement. Shaping, layout and
font matching stay on cosmic-text; the deferred direct-HarfRust phase and the decision
not to build a `TextDocument` facade are recorded in `VECTOR_ENGINE_REFACTOR.md`.

## Architecture
Public boundary: `types.rs` (the caller-facing data contract), `render_text_to_image`
(the entry), `pipeline::render_text_to_page` (the same text through an outer page warp),
`apply_effects_to_image` (the post-effect pipeline on an arbitrary RGBA image: validates
`width * height * 4`, empty / `[]` effects JSON is a no-op, effects may grow the image),
`prewarm_font_system_pool`, `new_render_font_system` (for out-of-crate harnesses) and
`pipeline::smoke_render_text_to_image` (smoke helper only).

Render flow:
1. `pipeline/` prepares the text (`replace_ellipsis_with_dots`, `uppercase_text`,
   trimming, sentence newlines — in that order, so the expanded `...` is visible to
   sentence detection and wrapping), applies preprocess effects, parses inline tags and
   resolves the render's fonts (the font plan).
2. Under a leased pooled `FontSystem`, `font_registry.rs` registers the selected font
   and then every inline face of the font plan, BEFORE the first font-dependent decision
   (real/faux choice, wrap, shaping); the text is shaped once and the fallback
   diagnostic is collected. The wrap measurement therefore sees the inline fonts and
   their custom kerning too, so line breaks match the drawn text and do not depend on
   pool history.
3. `wrap/` builds the layout text (horizontal, vertical, shape-aware; hyphenation).
4. `pipeline/` routes by `TextLayoutMode`: `Normal` -> horizontal path,
   `Formula` / `Shape` / `CustomRasterLines` / `CustomVectorLines` -> `formula::render`,
   vertical text -> `layout::vertical`.
5. `raster.rs` / `vector.rs` draw, track bounds, check cancellation and trim.
6. `effects/` applies post-effects to the finished image.

Internal modules may be reorganized as long as `types.rs` and `render_text_to_image`
keep their behaviour.

## Files and submodules
- `lib.rs`: crate root, public re-exports, compile-time and runtime smoke anchors.
- `types.rs`: public parameter / result types and enums (`TextRenderParams`,
  `KerningMode`, `RenderedTextImage`, ...).
- `pipeline/`: orchestration, the horizontal path, routing, the page render, and the ONE
  owner of the per-glyph inline lookups, the wrap hyphen, hanging punctuation and the
  line tables that `formula::render` / `layout::vertical` import. See
  `pipeline/MODULE_README.md`.
- `font_provider.rs`: `FontProvider` / `FontContent` (fonts by working name, never by
  path), `font_content_id`, and the render-side `CustomKerningTable`.
- `font_registry.rs`: the only font loader (`load_font_content`), the inline-font
  registry, `displace_bundled_faces`, the real-style predicates and `CustomKerningMap`.
- `font_base.rs`: the renderer's own font database over the bundled `fonts/ui` stack and
  `MsFallback`; `new_render_font_system`; test-only `test_bundle`.
- `font_system_pool.rs`: the process-global pool of reusable `FontSystem`s, render
  admission, partition and growth bounds.
- `font_ligature_patch.rs`: GSUB patch behind `force_remove_ellipsis_glyph`;
  `EllipsisLigatureMode`.
- `fallback_diag.rs`: post-shaping report of fallback-drawn and missing characters.
- `inline_styles.rs`: the single inline-tag vocabulary, span parsing / remapping, attrs.
- `raster.rs`: blending, bitmap glyph draw, buffer views, bounds, cancellation, trim,
  the shared global-rotation pass.
- `vector.rs`: outline extraction / cache, the single zeno rasterizer (+ AA LUT,
  `RasterScratch`), faux-bold offset geometry, `Outline` -> `GlyphContour`.
- `glyph_blit.rs`: outline -> world pivot shared by the three paths; `raster_physical`.
- `outline_warp.rs`: the ONE owner of the vector outline warp (own mesh + page stage).
- `page_warp.rs`: public types of the page render (`PageWarp`, refusals).
- `extra_info.rs`: mean / median centre geometry (`ExtraInfoAccumulator`).
- `pair_advance.rs`: THE owner of the advance between two adjacent glyphs (below).
- `pair_gap.rs`: THE owner of the ink gap between two placed contours.
- `optical.rs`: the optical spacing formula and the world-axis adapter onto `pair_gap`.
- `glyph_contour.rs`: placed ink contours, `min_placed_distance` (clearance floor) and
  `placed_aabb_gap` (its single AABB lower bound).
- `drawn_lines.rs`: raster line tracing and vector line normalization for custom lines.
- `characterization.rs` (`cfg(test)`): shared axes and bit-exact compare of the recorded
  pair-advance matrices.
- `test_fixtures.rs` (`cfg(test)`): path of the tracked caller-font fixture and the
  font-surgery helper that derives its siblings (`with_table_u16`).
- `wrap/`, `layout/`, `formula/`, `effects/`: see each `MODULE_README.md`.
- `../examples/`: renderer diagnostics (`render_gallery` golden harness,
  `text_render_test`, `test_text_shape`); see `../examples/MODULE_README.md`.

## Contracts and invariants
General:
- `TextRenderParams` is the only caller-facing input. A new field or variant updates
  `types.rs`, the parent typing codec / panel, the smoke anchors in `lib.rs`, and tests.
- `RenderedTextImage.rgba` is always `width * height * 4` straight RGBA. Public errors
  are `Result<_, String>` naming the failing stage or field (callers show them as status).
- Cancellation is cooperative (`Option<(&Arc<AtomicU64>, u64)>`, `raster::is_cancelled`);
  long loops check it and return without applying stale work.
- Validate dimensions / buffer lengths before indexing; never panic on malformed fonts,
  effects JSON, layout images or buffer shapes.
- Keep coordinate spaces explicit: layout px, output image px, formula curve units, line
  arc length, char / style byte offsets. Inline spans use byte offsets after parsing and
  are remapped after normalization / wrapping, never applied from the tagged source.
  Inline alignment is per layout line, from the span at the line's start offset.
- `TextRenderParams::compare_shape_with` is a PRE-RASTER comparison: the layout text is
  built again with the compared wrap / shape parameters; identical line breaking pushes
  `UNCHANGED_LAYOUT_TEXT_WARNING`, and with `cancel_render_if_layout_text_unchanged` an
  empty 0x0 image returns before shaping (used by the typing shape-variant grid).
  Parameters that do not change layout (`anti_aliasing`, `global_rotation_deg`,
  `raster_transform`, `extra_info`) are excluded from it.
- Effects JSON stays backward-compatible (missing `effect_type` = post-effect; aliases in
  `effects/parse.rs` are persisted contract). Preprocess effects run before tag parsing
  and may emit tags; post-effects never reach back into layout. Formula expressions stay
  finite and errors name the unknown variable / function or field. A custom raster-line
  PNG that fails to load is a clear error, never a fallback to normal text.

Fonts:
- FONT BASE AND FALLBACK: the renderer never uses OS fonts. Every `FontSystem` comes
  from `font_base::new_render_font_system` over the bundled `fonts/ui` stack plus the
  caller's fonts; `FontSystem::new()` must never return (reproducibility,
  `dev-docs/unicode_base_font_plan.md` decision 1). The locale is a fixed `en-US`; the
  fallback chain (common / script / forbidden lists), tier storage, fallback weight and
  coverage guards are in `font_base.rs`'s header.
- SELECTED FONT WINS: a caller font sharing a family with the bundle removes the bundled
  faces from that system (`displace_bundled_faces`); a bundled font the caller selects is
  adopted, not loaded twice (`resident_face_ids`). Detail: `font_registry.rs` header.
- UNSERVICEABLE-ATTRS GUARD: no attrs modification (style / stretch / weight) reaches the
  shaper unless the family has a face serving it (`family_has_matching_face`,
  `family_has_face_of_requested_weight`) among the faces the render sees — the selected
  file, the bundled base and every inline `<font=…>` font, all loaded before the decision;
  an unservable real italic / bold degrades to faux with a warning (`pipeline/faux.rs`).
  Synthetic switched on (faux params present) always synthesizes on the selected face. FAKE-ITALIC SEAM: `glyph_blit::raster_physical`
  strips cosmic-text's `FAKE_ITALIC`. Residual: a rare-plane CJK glyph inside a real-bold
  run stays tofu (`font_base.rs`).
- ELLIPSIS PATCH: with `replace_ellipsis_with_dots && force_remove_ellipsis_glyph`, the
  caller's font is registered as a patched copy without any ligature producing
  `cmap(U+2026)` (in place, size-preserving, bounded walk, the same buffer when nothing
  matches). Detail: `font_ligature_patch.rs`; the seam: `font_registry.rs`.
- FALLBACK DIAGNOSTIC: every render reports, as typed `RenderedTextImage.font_fallbacks`
  (never a `warnings` string), which characters another family drew and which are
  `.notdef`; collected once after shaping. Detail: `fallback_diag.rs`.
- FONTSYSTEM POOL: `render_text_to_image` runs inside `FontSystemPool::with_leased`,
  which must preserve BYTE-IDENTICAL output across reuse: loads go through the
  per-system `FontFaceCache` (keyed by content id), default families are set every render
  and restored to the captured pristine names for a nameless face (re-applied for the
  selected face after the inline loads), and a render is only leased a system that ADMITS
  its whole font plan (no earlier caller face OUTSIDE the plan sharing a match name with a
  font this render loads), else a fresh one. ORDER: the render loads its whole plan
  (selected font, then every inline font of the parsed text) right after the lease starts,
  checks for a refusal once, and only then makes a font-dependent decision; a resident
  planned font is therefore the render's own, and a selected font with an inline sibling
  of its family reuses its warm system. A load the plan missed restarts the run
  (`RENDER_RESTART_ERROR`, a safety net), so the leased body is repeatable and logs
  nothing before that check. A system that ends up with an ambiguous family (two contents
  declaring one face, or a displaced bundle) is tainted and dropped. The pool is
  partitioned by `EllipsisLigatureMode` and bounded (`MAX_CACHED_FILES`,
  `MAX_CACHED_FONT_BYTES`, `MAX_POOLED_SYSTEMS`, `MAX_POOLED_SYSTEMS_PER_MODE`; over
  budget the WHOLE system is dropped). Residual: cosmic-text's final whole-database pass
  can still reach a caller font of an unrelated family an earlier render left. No panic
  while leased (it leaks one system). Full protocol: `font_system_pool.rs` header.

Geometry and placement:
- HANGING PUNCTUATION IS A WEIGHT: `TextRenderParams.hanging_punctuation` is a strength
  in `0.0..=1.0` (`0` off, `1` full hang, `v` = the line's hanging edge run counts
  `1 - v` of its width TO THE LINE); both endpoints reproduce the historical behaviours
  exactly. It never moves a glyph: it scales only the alignment width and line origin
  (`HorizontalRunLayout::align_width_px` / `origin_shift_px` over the raw
  `hanging_metrics_for_layout` widths). Layout hangs EDGE runs only, while the wrap unit
  model (`ms_text_util` `count_layout_units`) discounts every hanging character —
  deliberate. Every consumer reads `TextRenderParams::hanging_weight`
  (`ms_text_util` `clamp_hanging_weight`: clamped, `NaN` -> `0`); the extra-info centres and formula seeds are thresholded instead
  (`excludes_hanging_from_extra_info`). Vertical text never hangs.
- GLYPH HEIGHT SCALE IS ANCHORED AT THE BASELINE: the global `glyph_height_percent` and
  the inline `<stretching=W%,H%>` map the pen baseline to itself.
  `GlyphScaleSettings::scaled_center_about_baseline` / `scaled_rect_about_baseline` is the
  single anchor every baseline-laid consumer uses (draw pivot, bitmap blit, canvas bounds,
  extra-info boxes, optical ink); `scaled_rect` (box-centre) is only for cell-placed
  glyphs (vertical columns) and size-only reads. A box-centre anchor on baseline text
  lifts each glyph by `(glyph_h / 2 - placement_top) * (1 - height_mul)` and breaks the
  shared baseline. Pinned by `inline_height_scale_keeps_glyphs_on_the_line_baseline` and
  `global_glyph_height_keeps_one_shared_baseline`. Only the GLOBAL scale enters line
  spacing; a tall inline span gets upward-only, real-ink, max-not-sum room (rules:
  `pipeline/line_metrics.rs` header).
- FAUX BOLD / ITALIC (FAUX STYLE): `faux_bold` / `faux_italic_slant_deg` act only with
  the matching `force_bold` / `force_italic`, on the VECTOR outline (signed offset, counter
  compensation, shear), keeping the selected face. INVARIANT: FAUX NEVER CHANGES FONT
  MATCHING — a faux span resolves to the same face as the surrounding text (or its inline
  `<font=...>`); only a REAL request may deviate. Geometry and cache keys: `vector.rs`
  header; advance growth, bounds pads, degrade: `pipeline/faux.rs` header; grammar and
  attrs resolution order: `inline_styles.rs` header; the strength range is
  `types::FAUX_THICKEN_PERCENT_MIN` / `_MAX`.
- GLOBAL ROTATION (`global_rotation_deg`): the whole laid-out block rotates rigidly while
  still vector, in every layout mode, through one shared pass (`raster.rs` header).
- MESH WARP (`raster_transform`, `VectorMeshWarp`): applied to OUTLINES at the single
  rasterizer seam, after per-glyph placement and before global rotation, over the
  pre-warp content box; `None` / identity / invalid stays byte-identical; the canvas grows
  so nothing clips; color-glyph bitmaps are not warped. PLACEMENT: the image is padded so
  the warp-box centre is the image centre (callers place by centre). Wired on every
  layout mode. Detail: `outline_warp.rs` header.
- PAGE RENDER (`pipeline::render_text_to_page`, a transformation layer's «Векторный» mode): own warp
  -> global rotation -> page mesh, effects after the warp in page px, output in page px
  with its page origin; anything it cannot draw exactly is a typed `PageRenderRefusal`,
  never silent. With no page render requested nothing changes. Detail:
  `pipeline/page_render.rs` header, types in `page_warp.rs`.
- LINE PLACEMENT (`line_placement_percent`, `line_placement_reference`): show-only on
  `Formula` / `CustomVectorLines`, gated by the router; `formula/render/MODULE_README.md`.
- EXTRA INFO (`extra_info`, `RenderedTextImage.extra`): optional mean (convex-hull area
  centroid) and median (per-axis median over per-LINE mean samples) centres in final-image
  px, every layout mode; nothing requested = a true no-op; not persisted in project JSON.
  Trim and effects move the centres. Per-path protocol: `extra_info.rs` header.
- AA: `anti_aliasing` is a coverage->alpha curve inside the outline rasterizer only
  (`vector::build_aa_lut`, once per render); `Smooth` is the identity.

## Pair advance: one owner
The advance between two adjacent glyphs has ONE owner, `pair_advance.rs`: the override
guard (`PairAdvanceModel::override_delta_px` / `is_overridden`), the overridden
magnitude, the `Fixed` own-advance step, the run-axis orientation (`resolve` ->
`PairStep`, `StepDirection`, `RunOrientation`) and the four tracking bases
(`TrackingBasis`; also `KerningSettings`, `effective_spacing_percent`,
`single_char_cluster`). Its five former copies now only accumulate its answer:
`pipeline::run_layout::horizontal_run_layout` (pen, metric branch),
`pipeline::run_layout::optical_horizontal_run_layout` (an override beats the optical
normalization for that pair), `formula::render::seeds::assign_formula_seed_advances`
(via `FormulaGlyphSeed::cluster_char`, captured at seed time), and the two WIDTH
MEASUREMENTS `wrap::horizontal::WrapScoringContext` and `wrap::forms::GlyphWidths::build`.
The vertical stack's tracking term also comes from it; the on-path
`MinimumPreviousDistance` walk consults the table again only to exempt an overridden pair
from normalization and from the line's median target. Optical normalization and faux
growth are additive per-path terms on top of a `PairStep`. Never re-implement any part of
the decision at a call site.

KERNING MODES (`KerningMode`, serialization in its declaration): `Auto` = shaped
GPOS/`kern` positions + tracking (byte-identical successor of legacy `Metric`); `Fixed` =
each glyph's own `hmtx` advance (`glyph_blit::nominal_glyph_advance_px`, since
cosmic-text bakes pair kerning into `LayoutGlyph.w`); `Optical` = ink-gap normalization,
implemented on the horizontal, vertical and on-path paths but not offered in the panel.
Vertical stacking is ink-height based, so `Fixed` and `Auto` coincide there.

CUSTOM KERNING (user-authored pairs, thousandths of an em, font file never touched):
- Travel: the app provider converts the persisted `font_admin::CustomKerningPair` list
  into `FontContent.custom_kerning`; `render_text_to_image` builds a
  `font_registry::CustomKerningMap` keyed by REGISTERED FACE (selected font and every
  inline font in `build_inline_font_registry`) and threads it to the pen loops.
- ONE FACE, ONE TABLE: faces are cached by byte identity; the typing panel folds
  byte-identical files into one entry (`panel::fonts::merge_duplicate_font_entries`)
  before resolving tables, and `CustomKerningMap::record` logs and keeps the later table
  if a face is ever rebound to a different one.
- REPLACE, NOT ADD: a matching pair steps by the spanning glyph's `hmtx` advance plus the
  authored delta under EVERY `KerningMode`; the font's own pair value is dropped, so `0.0`
  cancels a built-in pair. Uniform tracking is still added on top.
- DIRECTION: in an RTL run the step is negative and spanned by the visually LEFT glyph
  (`RunOrientation`: direction from the shaped step's sign, else `prev`'s bidi level);
  overrides, `Fixed`, `Optical` (facing sides) and faux growth all honour it; the delta's
  em basis stays `prev`'s font size; tracking is signed onto the run axis. The formula
  path steps by magnitude (`StepDirection::Magnitude`). `anchor_rtl_run_at_its_left_edge`
  shifts an RTL pen back so `line_width_px` is the real drawn extent. Not
  direction-aware, kept: the pen's percent-tracking basis floors `|step|` at `prev.w`.
- GUARDS (do not simplify): both glyphs from the SAME face, that face has a table, and
  each glyph's cluster is exactly one `char` (`single_char_cluster`).
- FAST PATH: `KerningSettings::custom_pairs` (from `CustomKerningMap::has_table`) makes
  `uses_default_metric_layout` false, so the shaped-position shortcuts of the pen and the
  formula seeds cannot swallow overrides.
- KNOWN GAP, intentional: the vertical path applies no pair kerning at all, so no custom
  pairs (`custom_pairs` stays `false`); defining a vertical "pair" is a separate decision.
- Why not patch the font binary: `font_provider.rs` header.

MEASUREMENT IS THE PEN, so a line breaks where it is drawn: `WrapScoringContext`
measures every candidate line and the per-unit capacity estimate through a
`wrap::RunWidthMeasure`, for which the render passes `pipeline::PenRunWidth` (each shaped
run laid out by `horizontal_run_layout` itself: block kerning mode incl. `Optical`,
tracking, the SAME `CustomKerningMap`, block faux bold; RTL = real drawn extent; inline
spans do not reach it). Without a font system its "width" is a unit count.
`GlyphWidths::build` (form search) takes `forms::MetricKerning`: an overridden pair
stores the authored per-mille offset under plain spacing; under `Fixed` or tracking every
pair stores `round(|resolve step| + tracking) - advance of the spanning glyph`, so the
sums equal the pen, RTL included; `Optical` is measured like `Auto` and faux bold is not
measured. `CustomKerningMap::record` is public so that metric binds tables like the
renderer. Pinned by `the_wrap_width_equals_the_pen_width_for_every_mode_and_tracking`,
`a_line_breaks_where_its_drawn_width_says_it_does` and
`the_form_metric_sums_to_the_pen_width_under_fixed_and_tracking` (+ `_on_an_rtl_line`).

RECORDED FIXTURES: two bit-exact (`f32::to_bits`) characterization matrices over texts x
modes x tracking x override tables x em sizes pin the decision —
`pen_layout_matches_the_recorded_characterization` (`pipeline`, `glyph_xs` +
`line_width_px`) and `seed_advances_match_the_recorded_characterization`
(`formula::render`, seed `advance_px`), stored in
`../tests/fixtures/pair_advance_{pen,seed}_matrix.json` (axes and compare:
`characterization.rs`), using only tracked `fonts/ui` fonts (Noto Sans, Noto Sans Hebrew).
A refactor keeps them green; a deliberate behaviour change (including a cosmic-text /
HarfRust bump, after the user reviewed the corpus diff) regenerates them with
`MS_TEXT_RENDER_REGEN_CHARACTERIZATION=1 cargo test -p ms-text-render
recorded_characterization` and names the moved rows; without the opt-in the tests only
read. The RTL contract is also pinned by name (`*_rtl_*` tests in `pipeline/` and
`pair_advance.rs`).

MEASUREMENT CONTRACT (pair gap): "how far apart are two placed glyphs" has ONE owner,
`pair_gap::directional_pair_gap` (minimum directional projected whitespace along a
`GapAxis`, signed, `INFINITY` = not kernable); `optical.rs` holds only the formula
(`median_of_gaps`, `optical_delta`, `optical_base_advance`) and the world-axis adapter.
`glyph_contour::min_placed_distance` is a clearance floor, never a pair gap. Never add a
second gap metric or formula; consumers and degenerate cases: `pair_gap.rs` /
`optical.rs` headers. Known exception, kept by the user's decision: the formula seed
advances under `Optical` use their own ink-profile heuristic.

## External dependencies
- `cosmic-text` 0.19 (shaping via HarfRust, layout runs, matching over `fontdb` 0.23,
  swash cache). A bump re-derives every `cosmic-text-*/fontdb-*` citation here and in
  `ms-fonts`, and may move the recorded fixtures.
- `ms-fonts` owns the bundled `fonts/ui` stack (paths, `NN-` order, names, `'static`
  bytes); the renderer never resolves that directory itself.
- `ms-raster` owns the exact Euclidean distance transform used by glow and dry-media
  (adapters in `effects/image_ops.rs`); a second EDT here is a defect.
- `unicode-script` supplies the `Script` type of `cosmic_text::Fallback`.
- `hyphenation` (dictionaries; language from `ms_text_util::language`, break rules from
  `ms_text_util::segmentation::rules`); `image` (containers, blur); `serde_json` only in
  the effects parser.

## Editing map
- Caller-visible parameters or result: `types.rs`, then `lib.rs` smoke anchors and the
  typing codec / panel.
- Which fonts back a render, script chains, forbidden list: `font_base.rs` (a new bundled
  font is a `fonts/ui` change; naming it in `SCRIPT_FAMILIES` is optional except for a
  forbidden font; rerun `every_forbidden_only_codepoint_is_reachable_through_a_script_chain`).
- Legal attrs modifications: the `font_registry.rs` predicates; how an illegal one
  degrades: `pipeline/faux.rs`. New code writing `attrs.style/stretch/weight` with a value
  not read off a registered face goes through a predicate first.
- Ellipsis patch lookups / memo: `font_ligature_patch.rs`; where it runs:
  `font_registry::load_font_content` only; flag -> partition:
  `pipeline::ellipsis_ligature_mode` and the pool.
- Pool lease, admission, bounds: `font_system_pool.rs`.
- Fallback report content: `fallback_diag.rs`; where collected: the single call after
  `shape_until_scroll` in `pipeline::render_text_to_image`; display:
  `ms-tab-typing/src/panel/create_presets.rs` (`font_fallback_status_lines`).
- Outline warp stages: `outline_warp.rs` only (paths just capture their `WarpFrame` and
  pass the pass's `page_stage`); page passes / pad / refusals: `pipeline/page_render.rs`.
- Extra-info math: `extra_info.rs`; where sampled: each mode's draw pass.
- Hanging strength: the visual hang (`pipeline/hanging.rs` + `HorizontalRunLayout`), the
  wrap unit model (`ms_text_util` + `wrap/`), `wrap/forms/`, and the thresholded
  extra-info exclusion. Keep `0.0` / `1.0` exact.
- The pair decision: `pair_advance.rs`; accumulation: the five sites above.
- Optical formula: `optical.rs`; gap metric: `pair_gap.rs`; vertical optical:
  `layout/vertical.rs`.
- Horizontal rendering, glyph scale, line spacing, routing: `pipeline/`; faux geometry:
  `vector.rs`; inline grammar: `inline_styles.rs`.
- Wrapping: `wrap/`; vertical positioning: `layout/`; formula / custom lines:
  `formula/` + `drawn_lines.rs`; a JSON effect: `effects/parse.rs`, the effect module and
  tests.
- Blending, sampling, trimming, cancellation: `raster.rs` (audit every caller).

## Testing Guidance
- Keep tests next to the helper they protect; use explicit tolerances for float geometry
  and alpha math; golden or property tests where exact pixels are fragile.
- Font-base tests go through `font_base::test_bundle` (why: `font_base.rs` header).
- A test needing a real caller font (upright-only, outside the bundle, GPOS kerning) loads
  `test_fixtures::caller_font_path()` (tracked Arimo Regular); never an untracked file.
- A font with a `... -> ellipsis` ligature: `font_ligature_patch::test_fixture` only.
- Verification: `cargo check-all`, `cargo clippy -p ms-text-render --all-targets -- -D
  warnings`, `cargo test -p ms-text-render`.
