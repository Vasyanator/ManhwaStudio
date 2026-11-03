# Module: tools

## Purpose
Offline developer/agent utilities that operate on the repository but are **not**
part of the shipped runtime. Nothing here is imported by `src/` or the `crates/`.

Several unrelated concerns live here:

- **i18n migration** (`i18n_extract.py`) — routing the ~4,800 hardcoded Russian UI
  string literals through the `ms-i18n` `t!` / `tf!` macros. Run by hand during
  migrations and audits.
- **font-bundle audit** (`check_font_bundle.py`) — checking `fonts/` against the app's
  font-IDENTITY rules before the identity code ever sees the files. Run by hand when
  the bundle changes.
- **fixture generation** (`make_ellipsis_ligature_fixture.py`,
  `make_text_detect_fixtures.py`, `make_baberu_fixtures.py`,
  `make_region_postprocess_fixtures.py`, `make_edit_model_fixtures.py`) — building committed test
  fixtures: the one test font of `ms-text-render`, the golden text-detector postprocess
  fixtures of `ms-text-detect` recorded from the Python backend, the Baberu OCR
  parity fixtures of `ms-onnx` recorded from Pillow and the upstream reference loop, and
  the region post-processing parity fixtures of `ms-region-postprocess` recorded from the
  former Python `region_imaging.py`, and the conformance fixtures of the Fibo 2.0 Edit and Qwen
  Image 2.1 ports recorded from the reference diffusers and transformers classes. Run by hand only
  when a fixture's contract changes.
- **large-model calibration** (`large_model_calibration/`) — measuring the backend's
  large-model manager on a real GPU (FLUX.3 / FLUX.2 / Fibo / Qwen Image runs under the real manager) and
  fitting / judging its cost tables `modules/ai_backend/runtime/large_models/calibration/`.
  Run by hand when a device class is (re)calibrated.
- **`run-dev/`** — the source-run entry point (update from git, provision Rust,
  `cargo run`). Unlike everything else here it is aimed at **users**, not agents,
  and is invoked through the launchers in the project root. It has its own
  `MODULE_README.md`; the algorithm is specified in `dev-docs/run_dev_plan.md`.

## Architecture
The i18n tool is pure Python 3 (stdlib only — no third-party deps) and is a
single-file pipeline. The font tools (audit and ligature fixture) depend on `fontTools`
because they read and write font tables. The text-detector fixture generator depends on the
backend's own stack (numpy, OpenCV, Torch, pyclipper, shapely, surya), because it runs the
backend code. All of these are already installed in the project's `venv/`. Migration is **two-step**: the tool finds and rewrites
deterministically; a human supplies the semantic key names. The tool never
invents a final key.

`run-dev/` is shell + PowerShell and shares nothing with the Python tooling.

```
find_rust_files -> lex_rust (strings + bracket-safe masked source)
               -> classify_literal (per-literal Action)
               -> KeyRegistry.allocate (deterministic *suggested* keys only)
               -> build_report                      (--dry-run)
               -> build_proposal / write_proposal   (--propose -o FILE)
               -> load_key_mapping + assign_keys_from_mapping
                  + apply_to_file + merge_catalog_file  (--apply --keys FILE)

compute_untranslated(<tag>.json, ru.json)            (--untranslated <tag>)
```

The lexer never uses a Rust parser: it tokenises just enough to find string
literals (raw / escaped / multi-line) and to produce a *masked* copy of the source
where comment and string content is blanked, so bracket matching and call-context
detection cannot be fooled by punctuation inside strings or comments.

### Two-step migration contract
1. `--propose <path> -o proposal.json` — classify (identical Action logic and
   exclusions as the dry run) and emit one entry per migratable hit:
   `{file, line, action, text, context_fn, suggested_key, format_args?}`.
   `suggested_key` is a transliterated **starting point only**; writes no `.rs`.
2. A human replaces each entry's `suggested_key` with a semantic `key` field.
3. `--apply <path> --keys proposal.json` — rewrite call sites using **exactly** the
   supplied `key` per hit (matched by the `(file, line, text)` call site, stable
   across step 1→3 with no source edits), then emit/merge the catalogs. A migratable
   hit with no mapping entry, or an entry with no non-empty `key`, **aborts the run**
   (exit 2, nothing written) naming its `file:line`. This is the guard against a
   half-named migration; the tool never falls back to an invented key.

### Key naming convention (human-supplied)
- Shape: `<area>.<screen_or_module>.<meaning>` — e.g. `settings.canvas_ribbon.preset_label`,
  `settings.typesetting.hanging_punctuation_hint`, `widgets.spellcheck.add_to_dictionary`.
- Do **not** encode the enclosing `fn` name (an implementation detail that churns).
- Do **not** encode the Russian text (a copy-edit would rename the key and orphan the
  es/fr/pt translations).
- Lowercase `snake_case` segments, dot-separated, ASCII only.
- Name by **meaning and role** (`_label`, `_hint`, `_button`, `_title`, `_error`,
  `_tooltip`), not by the sentence. Identical labels reused in one role may share a key.
- The transliterated key scheme (`module.fn.slug`) survives only as `suggested_key`.

## Files and submodules
- `run-dev/`: the source-run entry point (Linux/macOS shell + Windows PowerShell)
  plus its contract tests. Boundary: it may read `Cargo.toml` and drive `git`,
  `rustup` and `cargo`, but must never import or be imported by anything in
  `src/`. See its own `MODULE_README.md`.
- `large_model_calibration/`: run as a directory
  (`venv/bin/python tools/large_model_calibration {flux3,flux2,fibo2,qwen_image21,fit,check} ...`).
  Drives the real model services under the real `LargeModelManager`, records every manager step
  (device and in-step host peaks, placements, phase work) into a report OUTSIDE the
  repository, fits `calibration/<device_class>.json` from reports (`fit`) and judges
  forecasts against measurements (`check`). Needs the backend's torch stack and a GPU;
  nothing in the backend imports it. See its `MODULE_README.md`.
- `model_pins/`: stdlib-only pin generator (`compute_pins.py` + `sources.json`). Downloads
  each pinned source once into a scratch dir OUTSIDE the repo, hashes it (zip members too)
  and prints catalog rows (size + sha256) for the Rust / Python download catalogs. Never
  runs in the app; never imports or unpickles what it downloads. See its `MODULE_README.md`.
- `i18n_extract.py`: the extraction tool. Modes: `--dry-run` (default, writes
  nothing except an optional `--report` under `docs/`), `--propose <path> -o FILE`
  (emit a key proposal, no `.rs` writes), `--apply <path> --keys FILE` (rewrite
  `.rs` sources with the human-supplied keys and merge `crates/ms-i18n/locales/*.json`),
  and `--untranslated <tag>` (print the keys of `<tag>.json` whose value still equals the
  Russian source — derived, writes nothing).
  The module docstring documents the two-step contract, the naming convention, the
  suggested-key scheme, and the classification actions. Edit here to change
  classification rules, the suggested-key scheme, or catalog emission.
- `check_font_bundle.py`: the font-bundle audit. Walks `fonts/` exactly as the panel's
  discovery does (`.ttf`/`.otf`/`.ttc`, top-level `ui/` skipped) and reports, per file,
  whether its representative face declares a SPEC-VALID PostScript name, and per shared
  name whether the claimants are byte-identical copies (they MERGE into one entry —
  normal, logged at INFO) or different fonts (each gets a `%hash`-suffixed identity —
  logged at WARNING, because that changes the name projects store). Also flags a claim of
  the reserved built-in-interface-font name and a fallback identity that itself contains
  the `%` separator. Run:
  `venv/bin/python tools/check_font_bundle.py [--fonts-dir fonts] [-v]`; exit `0` = the
  bundle is unambiguous, `1` = findings, `2` = no such directory. Edit it whenever
  `src/tabs/typing/panel/fonts.rs` changes an identity rule — the tool is only useful
  while it predicts what the loader does, and the constants it mirrors are named in its
  docstring.
- `make_ellipsis_ligature_fixture.py`: builds
  `crates/ms-text-render/tests/fixtures/ellipsis_ligature.ttf` — a ~3 KB subset of
  `fonts/ui/core/00-NotoSans-Regular.ttf`, renamed to a private family, carrying a
  hand-written `liga` feature with `period period period -> ellipsis` plus two
  ligatures that must SURVIVE the patch. It is the only reproducible source of the
  negative case for `ms-text-render`'s ellipsis patcher (`font_ligature_patch.rs`):
  no bundled or Git-tracked font carries such a rule. Needs `fontTools`
  (`venv/bin/python tools/make_ellipsis_ligature_fixture.py`). The OUTPUT is
  committed; regenerate and commit it together whenever the fixture contract
  changes. The output is BYTE-REPRODUCIBLE — `head.created`/`head.modified` are
  pinned to `FIXED_TIMESTAMP` and `recalcTimestamp` is off, so two runs produce
  the same sha256 and a rerun shows up in `git status` only when something real
  changed. Keep it that way when editing the script.
- `make_text_detect_fixtures.py`: records golden fixtures under
  `crates/ms-text-detect/fixtures/{ctd,paddle,surya}/` from the CURRENT Python
  postprocess, so the Rust ports can be parity-tested. It needs no model weights:
  it imports the backend as `modules.ai_backend.*` (repo root on `sys.path`, as the
  backend tests do) and calls the real service entry points with a fake network
  whose output is a stored u8 map. It captures intermediates through in-process
  wrappers, never by editing backend files. Run:
  `./venv/bin/python tools/make_text_detect_fixtures.py`. Exit `0` = written,
  `1` = a generated case broke a robustness or coverage rule, `2` = reference
  modules or packages are absent (after the backend became forward-only, the
  committed fixtures are final). Output is byte-deterministic, and
  `fixtures/manifest.json` records the git revision and library versions. The
  fixture format and the upstream quirks a port must replicate are documented in
  `crates/ms-text-detect/fixtures/README.md`; keep that file in sync with the
  script.
- `test_i18n_extract.py`: stdlib `unittest` suite. Covers lexing (raw strings,
  comments, char literals, escapes), classification precedence, `concat!` refusal,
  `format!`->`tf!` placeholder conversion, suggested-key stability/collisions, the
  mandated exclusion self-test, and the propose/apply-with-keys round trip (including
  the abort-on-missing-key guard). Run: `python3 -m unittest discover -s tools -p 'test_*.py' -v`.

## Contracts and invariants
- **No machine translation.** English catalog values are the Russian source text; a
  human fills the translations later. "Untranslated" is **derived, not stored**: a value
  still equal to the Russian source is untranslated. List them with
  `python3 tools/i18n_extract.py --untranslated <tag>` (`compute_untranslated`); `_meta`
  holds only `name`. The tool never writes a derived `untranslated` list into the catalog.
- **Migration scope is `src/`-only and absolute.** `in_migration_scope` gates
  every literal *before* any other rule: only `src/` (excluding `src/bin/`) is
  migrated. The GUI-free workspace crates (`crates/ms-*`, `ag-psd`, `puffin_egui`),
  build scripts, and standalone test trees classify as `SKIP_NON_UI_CRATE` and can
  never become `LOCALIZE_*`. This protects linguistic data — e.g. the Russian
  hyphenation word lists in `ms-text-util/.../cyrillic_slavic.rs` — from the
  `t!`-returns-key-on-miss trap that would silently corrupt behavior. `--apply`
  additionally refuses any path outside `src/` (or inside `src/bin/`). See
  `docs/i18n_exclusions.md` §F; enforced by `NonUiCrateScopeTest`.
  **Out of scope for the tool does not mean "needs no keys."** A GUI-free crate may
  still hand the binary a *label*; it returns a catalog key (e.g. `TextLanguage::name_key`)
  that the binary resolves via `src/i18n_resolve.rs`. Those keys are added to the five
  catalogs by hand, and the `ms-i18n` orphan guard scans `crates/` so a key returned by
  a crate but absent from `en.json` fails the build.
- **Hard exclusions are absolute.** `EXCLUSION_RULES` encodes
  `docs/i18n_exclusions.md` sections A / A4 / A5 / A5b / B (each rule carries a
  `doc` back-reference). §A5/§A5b cover default layer/group/baked/clip **names** that
  round-trip to `layers.json` or are written into an exported `.psd` (ps_editor,
  psd_export, and the shared `layer_model` fallback node names); a web-only rule
  excludes the demo chapter's virtual-FS storage path. The exclusion check runs
  after the scope check and short-circuits, so a listed identifier-like literal can
  never be localized by accident. Changing the exclusion doc means updating
  `EXCLUSION_RULES` (and vice versa).
- **`--apply` never corrupts nested literals.** When a Cyrillic literal sits inside
  a `format!` argument whose whole macro is itself converted to `tf!`
  (`format!("x {}", if c { "да" } else { "нет" })`), the inner edit span is contained
  in the outer one. `apply_to_file` drops the contained edit (leaving the literal
  as-is, valid Rust, flagged again for manual migration) instead of splicing one
  replacement into the middle of the other; `run_apply` warns about each dropped
  site. See `apply_to_file`'s overlap guard.
- **Human names the keys; the tool never does.** Final keys are supplied by a human
  in the `--keys` mapping file (see the naming convention above). The transliterated
  `module.fn.slug` scheme survives only as the advisory `suggested_key` in a
  proposal; `--apply` ignores it. A migratable hit with no supplied key aborts
  `--apply` (exit 2, no writes) — never an invented key.
- **`concat!` is never rewritten.** A Cyrillic fragment of a multi-part
  `concat!("…", "…")` is `REVIEW`: emitting `concat!(t!(…), …)` would not compile, so
  a human must collapse it into one key by hand.
- **`--dry-run` / `--propose` write no `.rs`.** Dry run writes nothing outside an
  explicit `--report`; propose writes only its `-o` proposal file.
- **`--apply` output is best-effort text surgery** and must be compiled + reviewed
  (notably the §C `id_salt` insertions and any `REVIEW`-flagged sites).

- `make_baberu_fixtures.py`: records `crates/ms-onnx/fixtures/baberu/`. Always: the
  Pillow BICUBIC resize goldens (`resize_cases.json`, xorshift32 PRNG inputs, sha256 of
  the output); with `--vocab`: the reference non-content ids; with `--model-dir` +
  `--font`: four sample crops rendered with that font and the upstream `onnx_infer.py`
  loop's decode on the CPU EP (`e2e_cases.json`). The committed samples were rendered with
  the bundled `fonts/ui/core/01-SourceHanSansK-Regular.otf`. Needs Pillow (and numpy +
  onnxruntime for `--model-dir`), all in `venv/`. The docstring documents formats and the
  PRNG contract that the Rust test reimplements.

- `make_region_postprocess_fixtures.py`: records
  `crates/ms-region-postprocess/fixtures/` (layout and case list in its `README.md`). It
  loads the reference `modules/ai_backend/inpaint/region_imaging.py` from git revision
  `c11c4eb` (`git show`, never the working tree, where the module no longer has these
  helpers) and runs it twice on synthetic inputs: PATCHED with the Rust port's deliberate
  deviations (exact EDT feather, splitmix64 jitter, numpy-fallback low-pass helpers) as the
  parity target, and UNPATCHED as today's real output for the deviation report. Also
  writes the cv2 ellipse kernel table (r = 1..=64), dilation fixtures and splitmix64
  vectors. Needs numpy, OpenCV and Pillow from `venv/` and a git checkout holding the
  revision. Run: `venv/bin/python -I tools/make_region_postprocess_fixtures.py`; exit `0` =
  written, `1` = a case missed the branch it was built for or broke the outside-mask
  contract, `2` = git or the revision is unavailable. Output is byte-deterministic; the
  docstring documents the patches and the jitter rule.

- `make_edit_model_fixtures.py`: records the conformance JSON files under
  `modules/ai_backend/inpaint/fibo2_edit/fixtures/` and `inpaint/qwen_image21/fixtures/` by running
  the REFERENCE classes of diffusers 0.42.1 and transformers 5.x on tiny seeded models; no weight of a
  real model is read or stored. The project venv pins older releases, so it runs only in an isolated
  scratch venv and its version gate refuses any other (commands in the docstring). It imports no
  project code, reads nothing from the repository, makes no network call and writes only the files of
  its `FIXTURES` table, each under `MAX_FIXTURE_BYTES`. The docstring documents the schema, the case
  list and the two places the tiny models differ from the real configs. The recorded `*_headers.json`
  of the same directories come from real files, not from this script.

## Editing map
- To add or change a Fibo or Qwen Image conformance case, edit `make_edit_model_fixtures.py`, rerun
  it in its scratch venv, and rerun the ports' `test_dit.py`, `test_text_encoder.py`, `test_vae.py`.
- To add or change a region post-processing fixture case, edit `build_cases()` in
  `make_region_postprocess_fixtures.py`, rerun it, and update
  `crates/ms-region-postprocess/fixtures/README.md` (case table / layout).
- To add a Baberu resize golden case or sample, edit `RESIZE_CASES` / `E2E_SAMPLES` in
  `make_baberu_fixtures.py` and rerun it (Pillow and onnxruntime versions are recorded).
- To add or change a text-detector fixture case, edit the `*_cases()` builders in
  `make_text_detect_fixtures.py`, rerun it, and update
  `crates/ms-text-detect/fixtures/README.md` if the case list or format changed.
- To change how the font bundle is audited (a validity rule, the merge key, the hash),
  see `check_font_bundle.py` — and mirror the change from
  `src/tabs/typing/panel/fonts.rs`, never the other way round.
- To change what counts as a UI string / how sites are classified, see
  `classify_literal` and the callee-category sets (`LOG_CALLEES`, `ASSERT_CALLEES`,
  `KEYLIKE_CALLEES`, `is_widget_id_call`).
- A whole external test-module file (`tests.rs`, i.e. `#[cfg(test)] mod tests;`) is
  covered as one test span in `scan_file` via `is_test_module_file`, so test-helper
  fns without their own `#[test]` marker classify as `SKIP_TEST` (the per-file
  `test_spans` alone cannot see the parent's `#[cfg(test)]`).
- To change the migration scope (which trees are eligible at all), see
  `in_migration_scope` / `NON_UI_CRATE_DIRS` and `_reject_out_of_src` in `main`.
- To change the *suggested*-key scheme, see `module_path_for`, `base_key_for`,
  `slugify`, and `KeyRegistry` (advisory only — never a final key).
- To change the proposal / keys-file shape, see `build_proposal`, `load_key_mapping`,
  and `assign_keys_from_mapping` (call-site matching + abort-on-missing-key).
- To change `format!`->`tf!` conversion, see `convert_format`.
- To add/adjust an exclusion, see `EXCLUSION_RULES` and mirror
  `docs/i18n_exclusions.md`.
- To change catalog output, see `build_catalog` / `merge_catalog_file` (both emit only
  `name` in `_meta`; no derived `untranslated` list).
- To change how untranslated keys are listed, see `compute_untranslated` /
  `values_equal_to_source` / `run_untranslated` (the `--untranslated <tag>` mode).
- The audit is a GENERATED artefact and is deliberately not kept in the tree — it goes
  stale the moment a key changes. Regenerate it on demand:
  `python3 tools/i18n_extract.py --dry-run --report dev-docs/i18n_migration_report.md`.
