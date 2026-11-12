# Module: src/tabs/settings

## Purpose
Settings tab implementation for user and project options that affect the editor runtime: general
launcher settings, global memory profile, shared canvas/ribbon behavior, AI backend process/device
controls, and hotkey overrides.

## Architecture
`SettingsTabState` in `mod.rs` owns the active-section id, shared settings snapshots, the
hot-applicable `MemoryManager` binding, and bindings to shared models. Section identity, the
studio section list, and the tab-bar order come from the cross-surface registry
`crate::settings_shared` (`SettingsSectionId`, `sections_for(Studio)`, `title_key(id, Studio)`),
so the launcher and studio share one source of truth for section metadata.

The four cross-surface "double-interface" sections (General / AiBackend / Models / Tutorials) are owned by
a single `crate::settings_shared::SharedSettingsPanels` embedded on `SettingsTabState` and rendered
via `shared.draw(id, ui, Studio, &ai_backend_handle)`; the studio-only sections
(CanvasRibbon / Typesetting / Hotkeys) render through this module's own methods (Hotkeys through
the `hotkeys::HotkeysPane` it owns). The AI backend
section does not own the backend process: `SettingsTabState` holds a cloned `AiBackendHandle`,
passed by reference into `shared.draw`. Pane files render focused UI sections through methods on
`SettingsTabState`.

Settings writes are offloaded to worker threads or a coalescing save worker. The GUI thread updates
the in-memory `SharedCanvasSettings`, sends save requests, polls shared snapshots, and forwards
backend process/probe commands through the `AiBackendHandle`.

The `ai_backend.py` process and the health/device probe are owned **app-globally** by
`crate::ai_backend_supervisor` (created in `startup::run_native` before the launcher/studio loop), so the
backend starts in the launcher (per the autostart toggle) and survives launcher↔studio transitions.
Both the studio settings tab and the launcher settings page render the same
`ai_backend_panel::draw_ai_backend_panel` against that shared handle. The backend speaks the framed
IPC protocol over the AF_UNIX socket at `backend_ipc::backend_socket_path()`; the supervisor passes
that path to Python with `--socket`. There is no free-port reservation and no HTTP server.

## Files and submodules
- `mod.rs`: `SettingsTabState` (`from_seed` over a `SettingsTabSeed` — the typing panel layout,
  font-list name modes and `SharedSettingsPanels` read once by `read_blocking`, on the studio's
  open worker; `new` reads it inline), the canvas binding's pre-read `SpellcheckWordsSeed`,
  section routing (over `settings_shared::sections_for(Studio)`),
  canvas settings binding, the shared `AiBackendHandle`, the `SharedSettingsPanels` container for
  the General / AiBackend / Models / Tutorials sections, the `user_config.json` section writers, and the coalesced
  canvas settings save worker. The AiBackend, Models and Tutorials sections are rendered inline in `draw` via
  `shared.draw(...)` (AiBackend and Models inside their own scroll areas); the General section goes through `general.rs`.
  The projects-dir + memory-profile editing and persistence belong to the shared
  `crate::general_settings_panel` widget, the backend process worker + autostart persistence to
  `crate::ai_backend_supervisor`.
  The `user_config.json` writers for the AI runtime selector, the unified ONNX selection and the
  typesetting-language / hanging-punctuation keys are DECLARED in `ms-config` (next to
  `save_advanced_form_search_params`), together with their round-trip tests. They sit in `ms-config` because
  four of them are driven from `ms-settings-ui`'s AI-backend and General panes, which are shared
  with the launcher's settings page and may not depend on this tab. This module re-exports only
  `save_hanging_punctuation`, the one its own typesetting pane calls. What they write:
  `save_ai_runtime` (writes `General.ai_runtime` and sets
  `General.ai_runtime_configured=true`, marking the runtime as an explicit user choice so the native
  default does not apply),
  `save_onnx_provider_device` (writes `General.ai_onnx_provider`/`ai_onnx_device_id` + the
  `*_configured` flags, the SAME keys the backend uses, so one selection drives both runtimes),
  `save_onnx_build` (writes `General.ai_onnx_build`, the native-only build slug picking the onnxruntime
  binary; wired to the "Билд" selector),
  `save_max_loaded_models` (writes `General.ai_max_loaded_models` as an integer), and, in `ms-config`'s `ort_load_guard`,
  `mark_ort_load_attempted` / `mark_ort_load_succeeded` / `reset_ort_load_guard` (mutate
  `General.ort_load_state[scope]`, where `scope` is `provider[:device]@version`). The three guard writers fsync the file after writing so the
  aborted-attempt marker survives an uncatchable SIGILL during onnxruntime load (and the marker write
  also fsyncs the parent directory on a first-ever create, Unix-only); all are synchronous
  read-modify-write helpers meant to run off the GUI thread. EVERY `user_config.json` RMW writer of
  the settings surfaces (`save_*` + `write_ort_load_state`) serializes on the `ms_docstore`
  document lock of `user_config.json`, so concurrent background/GUI-thread savers cannot interleave
  read/write and lose an update (which could drop the just-written `attempted:true` SIGILL marker or
  clobber settings). `save_ai_runtime` is wired to the
  "Рантайм ИИ" selector in `ai_backend_panel`; the guard writers are wired to `native_runtime`'s ORT
  load path and the "Повторить попытку ORT" reset control, which calls
  `ms_config::ort_load_guard::reset_ort_load_guard` directly.
  `ms-config` also hosts `save_advanced_form_search_params` (`TextTab.advanced_form_search`, ONE JSON
  object). Unlike its `TextTab` siblings this one is NOT driven from a settings pane: the knobs live
  in the typing tab's advanced-form window, which spawns the write on its own named thread. Only the
  placement of the object lives here; its SHAPE belongs to `tabs::typing::advanced_form_params`.
  Every `user_config.json` writer of this surface — the `ms-config` savers AND this module's own
  `save_font_name_display_mode` / `save_rotation_ctrl_wheel_mode`
  (one shared `upsert_user_config_string` helper in `mod.rs`) — is ONE call to
  `config::update_user_config_file` (serialized `ms_docstore::update`, atomic replace). Callers
  must not hold that document lock (`ms_docstore::with_lock`) themselves: it is taken inside and
  is not reentrant. A malformed `user_config.json` is REPORTED and left untouched, never degraded to an
  empty object. The matching readers go through `config::ort_load_guard::read_user_config_root`
  and fall back to their defaults on a missing or malformed document.
- `general.rs`: thin studio wrapper for the general section. Renders the shared
  General section through `SettingsTabState.shared.draw(General, ..)` (projects-directory editor,
  global memory-profile combo, UI-language selector, typesetting-language selector) and applies the
  memory-profile runtime effect from its outcome. Projects-dir + memory-profile + UI-language
  persistence live inside the shared `crate::general_settings_panel` widget, not here. The
  UI-language selector (a `WheelComboBox`) lists the locales found in the on-disk
  `locale/` folder — scanned ONCE at widget construction, never per frame — each shown by its
  `_meta.name`; changing it persists `General.ui_language` (synchronously, like the memory-profile
  write) and live-installs that locale's catalog via `crate::locale_store::install_ui_locale`
  (no restart). The shared widget also renders a SECOND surface for the typesetting-language
  selector that `typesetting.rs` owns (so both languages are chosen side by side, and the setting is
  reachable from the launcher). Both surfaces read/write the `ms_text_util::language` process-global
  and persist through the same `save_text_language`, so they cannot drift apart.
- `canvas_ribbon.rs`: shared ribbon/canvas pane for bubble type defaults, aside/on-top layout,
  spellcheck word lists, bubble status rules, and related `SharedCanvasSettings` fields. It also
  hosts `hint_show_outside_default` — the initial value of a NEW hint bubble's
  `hint_show_outside_translation` flag (existing hints keep their own per-bubble value). Like
  `cache_pages` it is a cross-project USER preference: written to both the user and project canvas
  files by `crates/ms-canvas/src/settings.rs`, but loaded user-file-primary with a project fallback in
  `crates/ms-project/src/lib.rs::canvas_settings_from_config`.
  Without `SessionCapabilities::project_settings` (a single-image session;
  `SettingsTabState::set_session_capabilities`, pushed once by `StudioApp::new`) it hides the
  title-kind row, the layout preset row and the project word list: their "project" is the
  throwaway scratch chapter, and the spellcheck menu loses its project-dictionary target.
  The two title rows are independent: «Тип тайтла» edits the title KIND (`comic_type`; written by
  the canvas-settings saver, handed to the studio's in-memory project through
  `take_title_kind_change`), the layout preset picker (`canvas_layout_presets.rs`) applies and
  edits presets and stores the selection (`canvas.layout_preset`, written by the same saver
  through `save_layout_preset_selection`). The pane never derives the kind or the selection from
  the values. The saver writes the canvas values through ms-canvas'
  `save_newest_canvas_settings_to_*` (the model's newest snapshot under the file lock, ordered
  with every canvas' saver), so `publish_canvas_settings` must set `BubblesModel` BEFORE it queues
  the request. The first-open prompt's choice reaches the pane through
  `SettingsTabState::apply_title_kind_layout`, which applies that kind's preset with its
  EFFECTIVE (override-aware) values. Before drawing, the pane re-reads `BubblesModel`'s canvas
  snapshot when its canvas revision moved (`refresh_canvas_settings_from_model`): canvases
  publish their own edits there (the ribbon dock tab's «show bubbles» / opacity), and the pane
  publishes its whole snapshot, so a stale copy would revert them.
- `canvas_layout_presets.rs`: the layout preset block (`LayoutPresetsPane`, an
  `ms_widgets::PresetPicker` over «Pages», «Webtoon» and the user presets) and its ordered
  writer thread (`ms_config::preset_store::OrderedWriter`, shared with the other preset stores). The store and its rules (override / revert, version guard, JSON codec) belong to
  `ms_project::canvas_layout` (`CanvasLayoutPresets`, `LayoutPresetOp`); this file decides what
  each action means: Select applies the effective values; «None» keeps the values; Create stores
  the current values under a free default name; Save commits values (built-ins: an override,
  name fixed via `rename(false)`; user presets: verbatim, unique non-empty rename); Delete removes
  a user preset (title goes to «None», values kept) or reverts a modified built-in (factory values
  applied, selection kept); an unmodified built-in has no Delete. Unsaved = the title's layout
  differs from the selection's effective values, a pending rename, or the entry's last write
  failed (kept until a later write of that entry succeeds; the write-error line stays while any
  entry is failed). The store path comes in `TitleLayoutSeed::layout_preset_store` (`None` in
  tests: no test writes the real `user_config`). Every operation is one
  read-modify-write of `user_config` `Canvas.layout_presets` on the writer thread, in order
  (joined on drop, on the teardown worker); the store is decoded from the pre-read `user_config`
  in `StudioApp::new` and handed over in `TitleLayoutSeed`. A title whose selected user preset was
  renamed or deleted elsewhere reads as «None» when bound (known, accepted).
- `studio_tab.rs`: the tab's empty `impl ms_studio_tab::StudioTab` (every hook keeps its no-op
  default), so the studio's `Tabs` can iterate all ten program tabs.
- `typesetting/`: "Тайп" pane SUBMODULE (see its own `MODULE_README.md`). `mod.rs` is the
  orchestrator; `font_settings.rs` + `font_properties_window.rs` are the settings-local
  font-administration UI. The pane hosts the app-wide
  hanging-punctuation list editor (`TextTab.hanging_punctuation`, applied live via
  `crate::text_punctuation` and persisted through `save_hanging_punctuation`, re-exported by `mod.rs` from `ms-config`)
  the rotation-mode chooser (`TextTab.rotation_ctrl_wheel_mode`, applied live
  via the `crate::tabs::typing::rotation_ctrl_wheel` global and persisted through
  `save_rotation_ctrl_wheel_mode` in `mod.rs`; read by the typing tab's rotate axis; its
  label names that axis' current binding from the input registry, never a spelled key),
  the typesetting-language selector — the SHARED
  `crate::general_settings_panel::draw_text_language_setting(ui, id_salt)` function (two
  `WheelComboBox`es: `ScriptGroup` then the concrete `TextLanguage` within it; changing the group
  selects that group's first language), the SAME selector the general-settings widget renders. It
  applies live via `ms_text_util::language::set_text_language` (the typing tab's `panel/facade.rs`
  observes `text_language()` each frame and re-runs font-coverage classification off-thread) and
  persists `TextTab.text_language` (the `lang.tag()`) through `ms_config::save_text_language` on a
  background thread; the process-global atomic is the single source of truth, so no selection state is
  stored on `SettingsTabState`. `mod.rs` passes the id-salt prefix
  `"settings.typesetting.text_language"` so its egui ids stay distinct from the general widget's,
  the per-effect-kind default-parameter editor (`crate::tabs::typing::EffectDefaultsEditorState`
  held on `SettingsTabState`, rendered via its `ui()`; a self-contained typing-panel widget that
  owns its own persistence to `TextTab.effect_defaults`, so settings needs no access to the private
  effect model), and the "Настройки шрифтов" block
  (`typesetting::FontSettingsEditorState`, same double-interface pattern): it lists the app's
  fonts in three categories rendered in their own typefaces and imports/removes system fonts, loading
  font lists off the GUI thread. Each folder/imported font
  row is a button that opens a per-font PROPERTIES window (identity, display-name override editor,
  own-typeface preview, off-thread glyph/kerning inspection via `ttf-parser`). The font UI is UI only:
  it reaches the font MODEL exclusively through the `crate::tabs::typing::font_admin` facade (loaders,
  imported-fonts store, display-name overrides, the opaque `FontEntry` type); the store persists the
  app-level per-font settings (imported system font paths + per-font `display_name` overrides) to
  `fonts/fonts_data.json` inside the typing subtree, NOT to `user_config.json`. The ONE
  font-block setting that does live in `user_config.json` is the name-display switch
  (`TextTab.font_list_name_mode_folder` / `…_imported` / `…_group`, `FontNameDisplayMode`): which
  NAME the folder list, the imported list and the virtual-group editor's ADD-MEMBER picker show —
  the user-facing display label or the font's identity (that window's member TABLE needs no
  switch: it shows both names in adjacent columns). It is an
  INTERFACE preference, not a font property, so it belongs to the user config and not to
  `fonts_data.json`; `mod.rs` owns its `load_font_name_display_modes` /
  `save_font_name_display_mode` and seeds the widget at construction. All
  blocks are wrapped in collapsed `CollapsingHeader`s.
- `hotkeys/`: the Hotkeys pane SUBMODULE (own `MODULE_README.md`): `HotkeysPane`, a field of
  `SettingsTabState`, drawn as `draw(ui, &mut ms_input::InputRouter)` over the studio's input
  router — every declared action grouped by scope, unlimited alternatives with rebind / remove /
  add / reset, binding capture, axis and gesture editors, conflict and shadow display, and
  ordered off-thread persistence into `user_config` -> `Hotkeys` (`ms_input::write_override`).

The AI backend and tutorials sections have no studio-local file: they are rendered inline in
`mod.rs::draw` through `SharedSettingsPanels::draw`, which forwards to the shared
`ms_settings_ui::ai_backend_panel::draw_ai_backend_panel` and `crate::tutorial::draw_tutorials_pane`. The
`SharedSettingsPanels` container (in `crate::settings_shared`) owns the panel scratch state and the
tutorial progress handle; the studio passes its `AiBackendHandle` in by reference. The AI backend
panel hosts the "ONNX-инференс" runtime selector, the OFFLINE-capable RUNTIME-BRANCHED ONNX
selection (Native build/EP/device combos vs Backend unified provider/device combos), and the shared
model-limit slider; its persistence writers (`save_ai_runtime` / `save_onnx_build` /
`save_onnx_provider_device` / `save_max_loaded_models`) and the ORT load-guard writers live in
`ms-config` (see above).

## In-app deep links (`navigate_to`)
- `SettingsTabState::navigate_to(SettingsDeepLink)` is the crate-public entry point for in-app
  deep links (e.g. the typing panel's font-group "?" help icon). It selects the target section
  (`active_pane`) and stashes a `pending_reveal`; it does NOT switch the app tab (the caller,
  `StudioApp::apply_app_request` in `src/studio.rs`, flips `active_tab` to `Settings`). The target section's draw force-opens its collapsed
  blocks and issues the scroll while the reveal is pending, consuming the flag on the first frame
  the target block actually renders (async content may need a few frames; a bounded
  `pending_reveal_expires` wait prevents a stuck force-open) and arming a ~2 s highlight
  (`reveal_highlight_until`, a `web_time::Instant`) — see the typesetting submodule for the
  `TypesettingFontGroups` implementation. After consumption the user can collapse the revealed
  blocks again. Add a `SettingsDeepLink` variant + a `navigate_to` arm per new target.
- Rejected alternative (do not re-propose): driving deep links through the tutorial engine
  (`crates/ms-settings-ui/src/tutorial/`). It is feature-gated (`tutorial` in the root `Cargo.toml`, forwarded to `ms-settings-ui/tutorial` and `ms-launcher/tutorial`, off by default, so the reveal
  would vanish in a normal build) and step-scripted rather than addressable, i.e. it is a guided-tour
  player, not a general "reveal this setting" bus. `navigate_to` + `pending_reveal` is the vehicle,
  and the reveal highlight is painted by the pane itself (`paint_reveal_highlight` in the
  typesetting submodule), independent of the tutorial overlay.

## Contracts and invariants
- Do not block the GUI thread with file writes, Python process work, backend probes, or command
  output reads. Use the existing workers and command channels.
- Runtime path and Python command construction must go through `config` and `python_manager`.
- The canvas-settings save request carries a spellcheck word list only when the editor's text
  differs from what it last loaded or sent (`words_to_send`); the spellcheck context menu writes the
  same lists through its own worker, and re-sending an unchanged copy would drop its words. A
  failed word-list write is reported back by the saver and makes the baseline unknown, so the
  next save retries it. A shutdown/rebind signal (`None`) found while coalescing queued requests
  stops the saver only after the coalesced request was written.
- When that context-menu worker bumps the words revision, the pane re-reads both lists on a
  short-lived worker (`refresh_spellcheck_words_if_needed` -> `SpellcheckWordsReload`) and installs
  the answer whole on a later frame; the GUI thread never reads them.
- Shared canvas settings changes must update the local snapshot, publish to bound shared models,
  and persist through the settings save worker.
- Memory profile changes must update the shared `MemoryManager` immediately and persist
  `General.memory_profile` in `user_config.json` without editing project canvas settings.
- AI backend controls must respect `AiBackendHandle::local_ai` (`--no-ai`, platform): an off
  backend is never started or commanded, and health/probe UI shows the fixed unavailable snapshot.
- Hotkey capture records `Esc` like any key (it is bindable); a capture ends only by the pane's
  Done / Cancel buttons, and mouse buttons are recorded only inside the pane's capture zone.
- Persisted settings errors should be surfaced or logged with context; do not silently replace real
  failures with fake success.
- UI-visible strings are localized through the `ms-i18n` `t!` / `tf!` macros (crate-wide via
  `#[macro_use] extern crate ms_i18n;` in `lib.rs`); the Russian source lives in
  `crates/ms-i18n/locales/{ru,en}.json`. Enum wire tokens (`AsideBubbleCompactMode::as_str`, …),
  serde field names, and `user_config.json` keys stay byte-identical English/serde and must NOT be
  routed through `t!` (see `dev-docs/i18n_exclusions.md`). Any `WheelComboBox::from_label` /
  `egui::CollapsingHeader::new` / `ui.collapsing` whose label is localized MUST carry a stable
  `.id_salt(...)` (or be built as `CollapsingHeader::new(...).id_salt(...).show(...)`) so the widget
  id does not follow the translated text (`dev-docs/i18n_exclusions.md` §C).

## Editing map
- To add or rename a settings section, edit the registry `crate::settings_shared`
  (`SettingsSectionId`, `SECTIONS`, `title_key`), then the dispatch `match` in `mod.rs::draw`
  (exhaustive, no `_ =>`), and add a focused renderer if it grows beyond trivial UI. The tab bar and
  order come from `sections_for(Studio)`; do not hand-list sections in `mod.rs`.
- To change what a layout preset action does, edit `canvas_layout_presets.rs`; to change the
  store's format, override rules or a built-in's factory values, `crates/ms-project/src/canvas_layout.rs`.
- To change shared canvas/ribbon settings, edit `canvas_ribbon.rs` and the save/apply helpers in
  `mod.rs`. `SharedCanvasSettings` has NO serde derives, so ADDING a field means threading it by
  hand through: `crates/ms-models/src/bubbles_model.rs` (struct + `Default`), `crates/ms-project/src/lib.rs::CanvasSettings`
  (struct + `Default`) and its loader `canvas_settings_from_config`, the `canvas_snapshot` bridges in `src/studio.rs`,
  the two writers in `crates/ms-canvas/src/settings.rs`
  (`save_newest_canvas_settings_to_project_file` / `save_newest_canvas_settings_to_user_file`),
  `CanvasView::apply_canvas_snapshot` / `canvas_snapshot` plus the `CanvasState` field in
  `crates/ms-canvas/src/types.rs`, and finally the widget here. The struct literals carry no
  `..Default::default()`, so the compiler flags every construction site.
- To change AI backend process controls, process logs, autostart, or device/probe commands, edit the
  shared `ms_settings_ui::ai_backend_panel` widget and the `save_*` writers in `ms-config`; the studio
  renders it inline in `mod.rs::draw` (scroll area + `shared.draw(AiBackend, ..)`).
- To change the projects directory, the memory profile, or the UI-interface language, edit the shared
  `crate::general_settings_panel` widget (used by both the studio pane and the launcher); the studio
  `general.rs` is only a thin wrapper that adds the typing-panel-layout enforcement and applies the
  memory-profile runtime effect. The UI-language list is scanned from `locale/` once at construction;
  installation goes through `crate::locale_store::install_ui_locale`.
- To change text-typesetting options (hanging punctuation, Ctrl+wheel rotation mode, typesetting
  language), edit `typesetting/mod.rs` and the matching persistence helper in `mod.rs`
  (`save_text_language` for the language). Runtime globals for these live outside settings
  (`crate::text_punctuation`, `crate::tabs::typing::rotation_ctrl_wheel`,
  `ms_text_util::language`). The typesetting-language selector is duplicated in
  `crate::general_settings_panel`; a change to its behavior must be mirrored there (both share the
  catalog keys, the process-global, and `save_text_language` — only the egui `id_salt`s differ).
- To change the collapsed effect-defaults block, edit `crates/ms-tab-typing/src/panel/effect_defaults.rs`;
  `typesetting/mod.rs` only wraps its `ui()` in a `CollapsingHeader`. To change the font-settings
  block or the per-font properties window, edit `typesetting/font_settings.rs` /
  `typesetting/font_properties_window.rs` (settings-local UI); any new font MODEL access must go
  through the `crate::tabs::typing::font_admin` facade, never a fresh typing internal.
- To change the hotkeys pane, edit `hotkeys/` (see its `MODULE_README.md`); the binding model,
  matching, conflicts, labels and the on-disk format belong to `crates/ms-input`.
