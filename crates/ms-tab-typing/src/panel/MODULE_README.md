# Module: crates/ms-tab-typing/src/panel (crate `ms-tab-typing`)

## Purpose
The typing tab's panel state and UI: the create / edit parameter and effects bodies of the dock tabs,
the font MODEL (discovery, identity, provider, per-font settings, custom fonts), coverage diagnostics,
create presets and local presets, color presets, the advanced-form window and the export block.
`TypingTopPanelState` (declared in `../panel.rs`) is the facade; its `impl` blocks and the free-fn slabs
live here. The renderer is `ms-text-render`; edit `render_next` there, not here.

## Architecture
`TypingTopPanelState` owns two `TypingCreatePanelState`s (`create_panel`, `edit_panel`), each with its
own font list, selection, provider and (create only) preview render, plus the per-tab color presets and
the hybrid-font dock state. The frame is bracketed by `facade::begin_frame` (font upkeep, background
polls, preview pump, debounce ticks) and `end_frame` (deep-link drain); the dock bodies run between.
Font loading, coverage, preset I/O, previews and the form search run on workers; the GUI thread polls.
Child modules are descendants of `panel` (`use super::*;`, private fields readable).

## Files and submodules
- `facade.rs` — `impl TypingTopPanelState`: dock tab bodies, request queues, frame bracket, coverage
  re-check, deep link, re-pagination warning expiry, centering-assist controls.
- `create_state.rs` — construction (no font I/O), background font loads, selection by identity, the one
  legacy door, group handling.
- `create_render_data.rs` — render-data / profile JSON, the font-mode profile layer rule, PSD name
  snapshot. `create_apply.rs` — apply a layer's data, font selection, preview queue, render-param builders.
- `create_main_text.rs` — the «Параметры» sections (`collapsing_param_section`, durable expansion), the
  identity-mode switch, the local-preset combo. `create_sections.rs` — preview / params / effects / actions
  sections, file dialogs, the two per-render diagnostic rows. `create_edit.rs` — edit section, inline
  selection / tag styling, character-table insertion. `create_advanced.rs` — advanced params, text
  accordion, the advanced-form window and its background search.
- `create_presets.rs` — global presets (picker, dirty flag, seed, legacy migration), the shared font
  combo, diagnostic colours / wording. `presets_store.rs` — the owner of `fonts/presets.json`.
- `local_presets.rs` — the parameter identity mode and its one dispatch; `local_preset_preview.rs` — the
  off-thread row previews and backdrop rule.
- `fonts.rs` — font discovery, one-pass parsing, merge, identity, imports, system-font name index,
  virtual groups, synthetic entries. `font_provider.rs` — `TabFontProvider` (render-side resolution,
  byte cache, custom kerning, custom fonts, `SourceResolver`). `font_coverage.rs` — pure language
  coverage. `fonts_data.rs` — `fonts/fonts_data.json` schema and I/O. `font_settings_store.rs` — the
  process-global per-font settings store.
- `custom_font_entry.rs` — custom fonts as list entries, previews; `custom_font_select.rs` — identity vs
  render name vs recipe, ad-hoc blocking and UI; `hybrid_dock.rs` — the «Гибридный шрифт» dock tab.
- `text_params_schema.rs` — the ONE owner of the persisted `text_params` schema.
- `color_presets_store.rs` — title-scoped color presets. `char_table/` — the symbol picker (own readme).
- `presets_io.rs` — `TextTab` members still in `user_config` (formula presets, effect defaults, identity
  mode, `TypingPanelSeed`). `effect_defaults.rs` — per-kind effect defaults + its Settings editor.
- `advanced_form_params.rs` — the eight form-search knobs; `text_forms.rs` — range rows, card order.
- `inline_tags.rs`, `effect_cards.rs`, `effect_parse.rs`, `ui_helpers.rs` — free-fn slabs.
- `tests.rs` — unit tests (header: why a filtered run can lie).

## Font model
- **Identity.** A font is named by its IDENTITY (`FontEntry::render_identity_name()`): the
  representative face's spec-valid PostScript name, compared through `normalize_font_identity`
  (trim + ASCII lowercase), `%{16 hex content hash}`-suffixed only on a same-name / different-bytes
  contest, a reserved name, or a fallback containing `%`. Assigned by `fonts::assign_font_identity_names`;
  only the COMBINED list (`build_combined_font_list`) is final. Every write site writes the identity and
  nothing else (schema-2 `font`, `TextRenderParams.font_name`, inline `<font=...>`, `presets.json`,
  `fonts_data.json`). Rules: `fonts.rs` header.
- **Resolution** accepts the identity and legacy forms with the same precedence in the provider and in
  `create_state::find_font_idx_by_name_forms` (seven ordered passes; `font_provider.rs` header). Legacy
  read sites are gated on the document's own schema.
- **The panel speaks IDENTITIES.** The list loads in the background, always (`create_state::new` reads no
  font file; one shared load for both panels); the selection key is the identity, restored by identity
  after a reload (a gone font is `missing_font`, never a neighbour; a failed restore keeps looking); a
  file path enters only through the ONE legacy door `create_state::match_font_by_legacy_reference`, where
  a NAME always beats a path and selection accepts name matches only; profile-key conversion is
  deterministic. Caches are keyed by identity + CONTENT, never by path (`combo_font_family_name(identity,
  content_hash, face)`, the editor font cache, the char-table coverage fingerprint,
  `AdvancedFormMetricSignature`): an uncontested font keeps its name when its file is replaced, egui never
  re-reads a registered font, so an identity-only key would show a stale typeface (`content_hash == 0` =
  unknown). Byte reads off the GUI thread: the provider's expiring byte cache, the forms metric
  (`create_advanced.rs`), the on-canvas editor font (`tab/create_upload.rs`). Display is unchanged
  (override -> virtual-group alias -> file stem); only the settings properties window shows the identity.
  An unreadable font file is logged with path and OS reason once; an unknown name is a silent `None`.
- **Built-in interface font.** ONE synthetic entry (`FontEntryKind::BundledUiStack`, identity
  `"ManhwaStudio-UI"`, legacy spelling `"ManhwaStudio UI"` kept as `original_name`) offers the bundled
  `fonts/ui` stack: it points at the first `core` file, the renderer's `common_fallback` supplies the
  rest; there is no "font chain" type (`FontContent` carries one file). Its label is the one localized
  shown name (`typing.fonts.bundled_ui_font_label`); coverage is reported `Full` without classification;
  panel lists only, never the default selection; bytes from `ms_fonts::bytes`. Details: `fonts.rs`,
  `font_provider.rs`, `create_advanced.rs` (metric chain) headers.
- **Custom fonts in the font model.** A custom font is a RECIPE (saved in `fonts_data.json`
  `custom_fonts`, ad-hoc in a layer's `text_params.font_recipe`); its compiled face is a disposable
  derivative of `crate::custom_fonts::service`. In the list it is `FontEntryKind::Custom` (no file, one
  face, fixed identity); saved fonts join at the end of the combined list, the panel carries ONE ad-hoc
  entry (`MSCustom-adhoc-hybrid`). Reserved namespace `MSCustom…`: never a user font, never an alias
  key. One owner of persisted identity vs render name vs recipe: `custom_font_select::selected_font_ref`;
  an unconfigured / damaged / missing-source ad-hoc selection is a `missing_font` block, never persisted
  or rendered. Presets store the recipe (`presets.json` v3). Previews never compile. Headers:
  `custom_font_entry.rs`, `custom_font_select.rs`, `hybrid_dock.rs`, `font_provider.rs`.
- **Font model exposure** (`crate::font_admin`). The administration UI lives in
  `src/tabs/settings/typesetting/`; the MODEL stays here and non-typing code reaches it only through the
  facade (`FontEntry` opaque; add a wrapper, never widen an internal). ONE owner of "where are this
  font's bytes": `FontEntry::byte_source()` -> `FontByteSource` (`File` | `Bundled` | `Custom`), matched
  EXHAUSTIVELY by every byte reader (provider, previews, coverage probe, metric spec, catalog hashing,
  properties analysis); `FontByteSource::preview_source()` owns what an own-typeface preview draws from
  (`FontPreviewSource::request_family`); `FontEntry::file_path()` answers location questions only. egui
  preview registration is `ms_widgets::font_preview`, keyed `(identity, content hash, face)`.
  **Own-typeface rule:** wherever a font's name is shown or selectable, draw it in that font when it can
  be registered; fall back to the UI font only otherwise.
- **Per-font settings** (`fonts_data.json` v4 + `font_settings_store`): imports by name with a
  `last_path` hint (located by name when the hint fails, never pruned), display names (display only),
  custom kerning in ‰ em (applied by the renderer as if the font declared it; `0.0` cancels a built-in
  pair), virtual groups, saved custom fonts; versions 3 and 4 are gates; a deferred v1 migration runs only
  on the combined list; write guards against newer schemas and second instances; tests never reach the
  real document. Details: `fonts_data.rs`, `font_settings_store.rs` headers. The renderer side of custom
  kerning is the CUSTOM KERNING contract in `ms-text-render/src/MODULE_README.md`.
- **Coverage** (`font_coverage.rs`): follows the TYPESETTING language (`text_language()`), pure,
  `Full` / `Partial` / `Unsupported` (< 50 % of the script base); script chars from the `ScriptGroup`,
  extras from the `TextLanguage`; the Cyrillic base keeps `ъ`/`ы`/`э` and Russian extras are frozen
  (`Ё ё « » — – … №`), so other Cyrillic languages may read `Partial` (over-strict, never wrong about the
  script); exhaustive matches, no catch-all. Computed once per font at load (off-thread) and cached on
  `FontEntry.coverage`; `facade::begin_frame` reloads both panels when the language changed.
- **Two font diagnostics, two questions** (do not merge): STATIC coverage ranks the combo options per
  font and language before typing; the FACTUAL `FontFallbackReport` of the last preview render says which
  characters another font drew and which came out as tofu (drawn under the preview, `create_sections.rs`).
  Only `create_presets.rs` maps either to colours / wording.

## Documents and presets
- Every JSON document persisted here (`fonts_data.json`, `presets.json`, the title's
  `char_favorites.json` / `color_presets.json`) and every `user_config.json` read goes through
  `ms-docstore` (crash-safe write, per-document lock, `Fingerprint` / `SaveBaseline`, `quarantine`); no
  file here opens one with `std::fs`. `Durability::ContentsAndDirectory` is mandatory for a document
  whose previous home is DELETED once the write returned `Ok` (`presets.json`).
- **Create presets** (`fonts/presets.json` v3, `presets_store.rs` + `create_presets.rs`): names stored
  verbatim; font-mode presets carry `font` + their OWN per-font `profiles`, local-preset-mode presets their
  local set; the document also carries the DEFAULT local set; versions 2 and 3 are gates; additive merge
  with a second instance; read off-thread; one-shot migration out of `user_config` gated on the
  authoritative font list. The ownership split: an edit under an applied global preset updates the
  session map only, otherwise also the font's persisted default
  (`create_render_data::store_current_font_profile_by_idx`).
- **Parameter identity mode** (`local_presets.rs`): `Font` (parameters belong to the font) or
  `LocalPreset` (to the selected local preset; then nothing may touch `fonts_data.fonts.<identity>.profile`
  or `font_profiles_by_identity`). ONE dispatch (`store_current_params_snapshot`); the index is the cursor,
  the UUID `LocalPreset::id` the identity; the live-set invariant (global preset's set when one is applied,
  else the DEFAULT set). The default set is written debounced and stays dirty until a write SUCCEEDED.
  THE EXIT FLUSH WRITES SYNCHRONOUSLY, deliberately: studio teardown runs `StudioTab::
  flush_debounced_stores_blocking` -> `font_admin::flush_pending_saves` then
  `flush_pending_local_presets_save`, on the Closing-screen worker (inline only in `on_exit`). No studio
  frame follows and no thread outlives it, and the work is one atomic write of a small document. A
  deadline would trade a visible hang for a silent loss of the user's last edit on exactly the
  pathological filesystem where it matters, and cannot cancel a `write` / `fsync` in flight. Accepted
  risk: a stalled network / FUSE fonts directory holding the process open at quit.
- **`text_params` schema** (`text_params_schema.rs`): version, FROZEN per-version defaults
  (`defaults_are_frozen`), writer and reader; legacy font-key order; two-shape keys
  (`hanging_punctuation`); custom-font keys. Conversion of schema-1 payloads lives in `tab/codec.rs`.
- **Color presets** (`color_presets_store.rs`): 20 cells, ONE set per tab, title-scoped, premultiplied
  sRGBA, never written while not `Ready`, a newer version never written.

## Advanced form search
Window, search and knobs: `create_advanced.rs`, `advanced_form_params.rs`, `text_forms.rs` headers
(spec `dev-docs/text_forms_ranking_plan.md`). The search never runs on the GUI thread, takes the RAW text
with its inline tags (the engine strips and gives them back), is keyed by `AdvancedFormSearchKey`, and
its card order never re-runs the search. **Line height rule (whole-text, mirrored from the renderer):**
`spacing% = clamp(line_spacing_percent + (glyph_height_percent - 100), ±300)`,
`line_height_px = max(font_size_px + line_spacing_px + font_size_px * spacing% / 100, 1)`,
`em = line_height_px / font_size_px / (glyph_width_percent / 100)`. Only the GLOBAL
`glyph_height_percent` enters it: an inline `<stretching=W%,H%>` span does not change the line-height
metric (the renderer only adds grow-only room above a stretched line, GLYPH HEIGHT SCALE in
`ms-text-render/src/MODULE_README.md`). The horizontal glyph scale must be in the divisor.

## Contracts and invariants
- Font loading, coverage, preset / settings I/O and the form search stay off the GUI thread; `draw`
  only detects changes and dispatches.
- A missing font is never silently substituted: the edit panel blocks re-rendering until an available
  font is picked; a preset or a local-preset snapshot is never captured under `missing_font`.
- Faux bold / italic: controls and clamps use the renderer's own constants (`ui_helpers.rs`,
  `inline_tags.rs` headers); the frozen schema-2 `faux_bold_outward_only` default stays `true` while new
  layers write `false`. The advanced-form metric mirrors the renderer's real-face rule
  (`create_advanced.rs` header). The geometry is the renderer's (FAUX STYLE in
  `ms-text-render/src/MODULE_README.md`; `vector.rs` / `pipeline/faux.rs` headers).
- Built-in formula-preset names are persisted keys, never localized (`presets_io.rs` header).
- Section expansion: egui memory is LIVE, the `typing.params` tab's `TabExtras` is DURABLE
  (`create_main_text.rs` header; crate `../MODULE_README.md` for the key).
- Export block decisions are pure fns with one owner each (`../panel.rs` header); the re-pagination
  confirmation may not outlive the block's visibility (`facade.rs` header).
- Both quarantines (`color_presets_store.rs`, `char_table/favorites.rs`) share an accepted `*.bad` naming
  race between two instances (`color_presets_store.rs` header).

## Editing map
- Create-preset FILE (key, version, save guard): `presets_store.rs`; write recipe / concurrency of ANY
  document: `ms-docstore` only; what a preset captures, its seed or legacy conversion: `create_presets.rs`.
- WHICH owner a parameter edit goes to: `local_presets::store_current_params_snapshot`; the font-mode
  layer split: `create_render_data::store_current_font_profile_by_idx` + `panel::DefaultProfileWrite`.
- Local-preset operations / default-set persistence: `local_presets.rs`; row previews:
  `local_preset_preview.rs`.
- Persisted `text_params` FORMAT: `text_params_schema.rs` only (writer
  `create_render_data::build_render_data_json_with_font_recipe`, reader
  `create_apply::apply_render_data_json_with_options`, conversion `tab/codec.rs::upgrade_text_params_to_v2`).
- A form-search KNOB: `advanced_form_params.rs` only; its control:
  `create_advanced::draw_advanced_form_search_params_section`; card order:
  `text_forms::order_advanced_forms`; where values are written: `ms_config::save_advanced_form_search_params`,
  `lib.rs::seed_advanced_form_search_from_config`.
- WHEN the form search re-runs: `panel::AdvancedFormSearchBase` / `create_advanced::advanced_form_search_base`
  / `schedule_advanced_form_search`; what it measures with: `advanced_form_metric_spec` +
  `build_advanced_form_glyph_widths_from_spec`; the aspect-cap unit: `advanced_form_line_height_em`.
- Color presets: `color_presets_store.rs`; which pickers offer them: `ColorPresetsBinding` (`../panel.rs`)
  + `facade.rs`; the cells / popup: `ms_widgets::color_preset_picker`.
- Custom fonts: entries / previews `custom_font_entry.rs`; persisted vs rendered name and ad-hoc blocking
  `custom_font_select.rs`; layer rendering `tab/codec.rs::render_font_name`; provider branches
  `font_provider.rs`; reserved names `fonts::is_reserved_identity` (+ `custom_fonts::identity`); the row
  under the combo / inline refusal / group rule `custom_font_select.rs` / `ui_helpers::font_in_group`;
  the dock host `hybrid_dock.rs` (panel and anchor in `../tab.rs`).
- What a language requires: `font_coverage.rs`; when coverage is recomputed: `facade.rs::begin_frame` +
  `create_state.rs::spawn_font_reload`.
- The font combo (rows, caption, width, clamp, pick edge, colours, tooltip): `create_presets::draw_font_combo`
  + `FontComboSpec`, only there; per-render fallback rows: `create_presets.rs`
  (`font_fallback_status_lines`), drawn in `create_sections.rs::draw_preview_section`; what the renderer
  reports: `crates/ms-text-render/src/fallback_diag.rs`.
- The "applied form lost its inline tags" warning: `create_advanced.rs` (`advanced_form_tags_lost`) +
  `create_sections.rs::draw_preview_section`; never in `status_line` (the preview render owns it).
