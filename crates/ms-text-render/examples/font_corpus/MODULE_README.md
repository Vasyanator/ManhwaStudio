# Module: crates/ms-text-render/examples/font_corpus

## Purpose
Visual-regression corpus of the production text renderer for dependency upgrades
(cosmic-text, swash / skrifa, `cargo update`). A corpus is GENERATED once (fonts, frozen
hybrid faces, seeded case parameters), RENDERED any number of times under run labels with
the same command, and two runs are COMPARED on decoded pixels. The harness needs no edit
between runs; only `render_text_to_image` and the `FontContent` provider types are used, so a
renderer-internal migration does not touch it.

## Architecture
- `main.rs`: CLI (`generate` / `render` / `compare`, internal `render-group`), the
  repository-root and corpus-location checks, shared JSON / hash helpers.
- `spec.rs`: the manifest format. `ParamsSpec` is a serde mirror of `TextRenderParams`
  (the renderer types derive no serde); `to_render_params` is the one conversion.
- `slots.rs`: SplitMix64 per-case streams and the eight slot kinds x three variants per font
  subject (plain RU / EN, text shape, vertical, formula over the panel's six shape templates,
  custom vector lines, inline tags + faux styles + user kerning, fallback probe + effects /
  rotation / mesh warp).
- `generate.rs`: subjects (repo fonts deduplicated by SHA-256, five `fonts/ui` faces, five
  hybrids compiled with `ms-custom-fonts` and FROZEN into `<corpus>/fonts/`, the ellipsis
  fixture), the raster-line inputs and the fixed extras (RTL, custom raster lines, ellipsis).
- `render.rs`: one child process per case group; per-case PNG + JSON (`CaseResult`).
- `compare.rs`: metrics, `summary.md`, `cases.json`, `changed/` review images, `index.html`.
- `texts.rs`: EN / RU bubble phrases and paragraphs, RTL samples, the fallback probe.

## Corpus layout
`manifest.json`, `fonts/<hybrid>.ttf`, `inputs/raster_*.png`,
`runs/<label>/{cases/<id>.png|json, logs/, run.json}`,
`compare/<runA>__<runB>/{summary.md, cases.json, changed/, index.html}`.

## Contracts and invariants
- Determinism: each group renders in a FRESH process with a fixed case order (the pooled
  `FontSystem` keeps earlier faces, and real bold / italic resolve against registered
  siblings), and the typesetting language is set before every case. Two runs of one binary
  must compare 0 changed; any difference is a harness or renderer determinism defect.
- Inputs are frozen at `generate`: parameters in the manifest, hybrid bytes in
  `<corpus>/fonts/`, raster-line images in `<corpus>/inputs/`. A subject whose SHA-256 no
  longer matches renders as `skipped`, never as a silent change.
- A case error is recorded in its JSON, never fatal; a child failure fails the run.
- `compare` compares decoded RGBA, never file bytes; review images are OLD | NEW | DIFF in
  that fixed order, named `r<rank>_p<% pixels changed>__<font>__<slot>__<case id>.png`.
- Writes only under the corpus directory, which must lie outside the repository; the
  harness never opens `fonts/fonts_data.db` (its two user kerning tables are literals in
  `slots.rs`). Must be run from the repository root (the `fonts/ui` stack resolves there).
- `generate` refuses an existing manifest and `render` an existing run label.
- Bumping `spec::HARNESS_VERSION` invalidates every existing corpus; only do it when the
  manifest format or the meaning of a field changes.

## Editing map
- Run: `cargo run --release -p ms-text-render --example font_corpus -- generate <dir> [--seed N]`,
  `... -- render <dir> --run <label> [--reverse] [--jobs N]`, `... -- compare <dir> <a> <b>`.
- New render parameter: add it to `ParamsSpec` + `to_render_params`. A field missing from an
  existing manifest fails its parse, so give the new field `#[serde(default)]` with the old
  behaviour as default, or generate a new corpus.
- New slot kind or case distribution: `slots.rs`; new extras or subjects: `generate.rs`.
- Report contents: `compare.rs`.
