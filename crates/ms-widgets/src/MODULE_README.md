# Module: crates/ms-widgets/src (crate `ms-widgets`)

## Purpose
Reusable egui widgets shared by the application UI: small typed wrappers over egui primitives,
the dockable-panel system, secondary windows, the UI font stack and the interface scale. Widgets
keep only UI state, delegate durable state to callers and keep long-running work off the GUI
thread. The catalogue of which widget to pick for what is `egui-docs/04-widgets.md`.

## Crate boundary
- `ms-widgets` knows NOTHING about the project domain. It may depend on `ms-config`, `ms-log`,
  `ms-i18n`, `ms-text-util`, `ms-sysprobe`, `ms-gifs`, `ms-thread`, `ms-theme`, `ms-docstore`,
  `ms-atomic-file`, `ms-platform` (`hf_access_hint` opens pages through `shell_open`), `ms-fonts` and `ms-download` (the last two native-only), the external `egui-large-image` (`tiled_image`) and `ms-sdcpp`
  (desktop only, not wasm, not Android: `AiButton`'s sd.cpp readiness). It may NOT depend on `ms-project`, `ms-models`,
  `ms-canvas`, `ms-input` or anything in `src/` — they depend on IT.
- The root package re-exports the crate as `crate::widgets` and the leaves `crate::ui_fonts`,
  `crate::bubble_status` (`input_util` has no root shim: `ms_widgets::input_util`).
- Configurable bindings and finger gestures are not a widget concern: they live in `ms-input`
  (`ms_input::touch`).
- Test-only helpers of `ms-config` reach this crate through its `test-support` feature, enabled
  only from `[dev-dependencies]`: `config_saver::test_harness` (`panel_dock/persist.rs` saver
  tests) and `locale_store::GLOBAL_LOCALE_LOCK` (held by `panel_dock/window.rs` tests while they
  install a UI locale).

## Files and submodules
Each file's header carries its full contract; one line each here.

**Subsystems (own `MODULE_README.md`)**
- `panel_dock/` — the dockable-panel system (`PanelDock`, `PanelTab`, `CollapsiblePanel`, solver,
  persistence, sub-windows). Read its readme before touching it.
- `embedded_window.rs` + `embedded_window/` — `EmbeddedWindow`: a secondary window shown as a
  separate OS window or embedded over its viewport; `effective_mode(ctx)` is the ONE
  Separate/Embedded decision; embedded windows stack per viewport and only the topmost draws
  (`covers_host`).
- `marked_scroll/` — `MarkedScrollArea`, vertical scroll with marks on the bar and an item gutter.
- `tiled_image/` — THE owner of images larger than one GPU texture: re-exports `egui-large-image`
  and adds `TiledImage` (with the one "tiling failed -> log once, draw nothing" policy and the
  `show` widget), `paint_mapped`, `paint_deformed` (`DeformPatch`), patch uploads and
  `fit_within` (bounded preview size).
- `../examples/` — widget demos as Cargo examples (own readme).

**Process-wide owners**
- `ui_fonts.rs` — sole owner of the bundled `fonts/ui` stack: every egui context installs it
  through `install*` exactly once, off the GUI thread; fonts only via `Context::add_font` over
  `FontData::from_static`; never `Context::set_fonts`, never `Context::fonts*` from the loader.
- `ui_scale.rs` — sole owner of the process-global interface scale (`General.ui_scale_percent`):
  seed, live read, live change (`apply_ui_scale`) and `apply_ui_scale_to_context`, called by every
  product `run_native` creator next to `ui_fonts::install*`. `ms-settings-ui` re-exports these from
  `general_settings_panel` and persists changes; the GUI-free rules stay in `ms-config`.
- `font_preview.rs` — own-typeface preview registration: family named by `(identity, content
  hash, face)`, file read on workers, `add_font` on the GUI thread; add-only, so callers bound how
  many families they register.
- `wheel_input_guard.rs` — the popup/wheel guard every wheel-aware widget shares, and THE wheel
  step rules (`wheel_steps_if_hovered`, `cycle_wrapped_index`); `combo_popup_open` is re-exported
  for wheel consumers outside this crate.
- `input_util.rs` — raw (unsmoothed) wheel delta, which egui removed after 0.31.

**Input widgets**
- `wheel_combo_box.rs`, `wheel_slider.rs`, `wheel_spin_box.rs` — the `Wheel*` replacements for
  `ComboBox` / `Slider` / `DragValue`: one step per wheel notch, parent scroll suppressed.
- `searchable_combo_box.rs` — two-line rows (main line optionally in its own font), search as a
  mode, `RowLayout::{Tall, Wide}`, uniform row height, baseline placement; product use: the typing
  font combo.
- `autocomplete_line.rs` — single-line input with segment-based inline completion and a ranked
  suggestion popup.
- `editable_combo_box.rs` — free text plus predefined values.
- `spellchecked_line.rs` — `SpellcheckedTextEdit` (`multiline` / `singleline`) with background
  Hunspell-compatible checking following the TYPESETTING language, dictionary download through
  `ms_download` (each `.aff` / `.dic` pinned to an upstream commit with size + sha256 in
  `dictionary_spec`; a mismatching body is never published), project word list through
  `ms_docstore`. `touch_select_when_unfocused(false)` hands a long press on the unfocused field
  to the caller's menu instead of Android touch selection (bubble fields of `ms-canvas`).
- `text_edit_plus.rs` — multiline editor with per-range text colour and ordered highlights.
- `seed_spin_box.rs` — seed input with random generation.
- `byte_cap_edit.rs` — `ByteCapEdit`, an optional byte cap in GiB on a 0.5 GiB grid (large-model
  limits of the cleaning AI editor and the AI-backend pane).
- `hangul_keyboard.rs` — on-screen jamo keyboard; draws content only and reports insertions,
  never touches text (jamo arithmetic in `ms_text_util::hangul`).

**Colour and presets**
- `viewport_color_selector.rs` — colour selector with a viewport eyedropper (`draw`, or
  `draw_with_presets` with `ColorPresetPicker`).
- `color_preset_picker.rs` — egui palette popup + hex field + preset grid + update/cancel;
  `ColorPresets` is caller-owned data.
- `preset_picker.rs` — `PresetPicker`, the named-preset block (combo, rename, «Save», «Delete»);
  draw only, reports one `PresetPickerAction`.
- `armed_delete_button.rs` — `ArmedDeleteButton`, THE two-click delete button; stateless.

**Buttons, hints, painting**
- `ai_button.rs` — `AiButton`, gating itself on the process-global AI capabilities (`AiCaps`,
  including sd.cpp readiness); `marker_badge_overhang` for width budgets.
- `help_hint.rs` — circled "?" with a text and/or streamed animated hint (`ms-gifs`), optional
  action button.
- `hover_card.rs` — `show_hover_card`: tooltip-like content that survives the wheel and pointer
  travel, for content a tooltip cannot hold.
- `hf_access_hint.rs` — gated Hugging Face access walkthrough; owner of the HF page URLs, opened
  through `ms_platform::shell_open` (a failed open is logged and shown in the tooltip).
- `warning_mark.rs` — painted warning triangle with hover text.
- `marquee.rs` — paint-only marquee for an overflowing single-line galley.
- `bubble_status.rs` — paints bubble status borders; the rule model is `ms_config::bubble_status`.
- `lib.rs` — export surface.

## Contracts and invariants
- No blocking file, network, model or parsing work while drawing; such work goes to workers.
- Public APIs take typed inputs (ranges, colours, ids, response structs), never parsed labels.
- Widgets wrapping `TextEdit` keep normal egui editing unless their contract says otherwise;
  custom painting survives wrapped rows, explicit newlines, empty text, invalid ranges and
  non-ASCII input.
- **Every floating panel of the studio is `CollapsiblePanel` + `PanelTab`** (`panel_dock/`); no
  hand-rolled `Area + Frame::popup` panel, no bare `egui::Window` used as a panel.
- **Wheel guard duty.** A widget that opens a popup publishes the guard while it is open
  (`publish_combo_popup_open` every frame, `publish_combo_popup_rect` inside the popup body) and
  does not react to the wheel meanwhile; wheel widgets consume only their intended events.
- **Popup open state comes from an id the widget CONTROLS.** `ComboBox::is_open` with an
  already-salted id answers `false` forever (defect carried by `wheel_combo_box.rs`, see its
  header); new popup widgets own a plain `bool`.
- **A popup whose content can GROW asks for its height every frame** with `Ui::set_min_height`,
  never `set_max_height` and never by salting the id (rationale and egui citations at the call
  site in `searchable_combo_box.rs`).
- **A per-item font resolver is called only for rows drawn this frame** (plus the selection on
  the button): `add_font` never evicts.
- **Caller-owned data stays caller-owned.** `ColorPresets`, `PresetPickerState`, an
  `ArmedDeleteButton`'s arm and a `ViewportColorSelector`'s colour are owned and persisted by the
  caller; the widgets report (`presets_changed`, `PresetPickerAction`, `ArmedDeleteStep`) and
  never grow a disk path. `ColorPresetPicker` re-verifies its selection every frame: `draw` runs
  once per shown frame, and a colour changed while `draw` is not reached is reported through
  `note_color_picked_by_user` when the user picked it. Its index APIs are total.
- **`PresetPickerState` is never re-synced at draw time**: the caller calls `reset_to` at every
  selection change; its child ids derive from `id_salt`, which must be language-independent.
- **Localized labels never seed ids**: chain `.id_salt("stable_key")` on `WheelComboBox::from_label`
  and similar (`dev-docs/i18n_exclusions.md` §C); user-visible text goes through `ms-i18n`.
- `paint_marquee_galley` allocates nothing, senses nothing, and repaints only while the text
  overflows a visible rect.
- `EmbeddedWindow` in Embedded mode never calls the viewport API; at most one embedded window
  draws per viewport and pass; a covered host skips its drawing and hotkeys but keeps polling
  workers and calling `show` on its windows (`embedded_window/MODULE_README.md`).

## Editing map
- New reusable widget: a focused source file with a header, re-exported in `lib.rs`, listed in
  `egui-docs/04-widgets.md` and here.
- Wheel behaviour: `wheel_input_guard.rs` and the specific `wheel_*` wrapper.
- Spellcheck: `spellchecked_line.rs`. Completion: `autocomplete_line.rs`.
- Font catalog combo: `searchable_combo_box.rs`; own-typeface registration: `font_preview.rs`.
- Secondary-window chrome, stacking, Separate/Embedded: `embedded_window.rs` /
  `embedded_window/stack.rs`.
- Text styling / highlights: `text_edit_plus.rs` (verify wrapped lines and newlines).
- Eyedropper: `viewport_color_selector.rs`; preset grid: `color_preset_picker.rs` (where a set
  lives is the caller's business); named presets: `preset_picker.rs`; two-click delete:
  `armed_delete_button.rs`.
- Jamo keyboard: `hangul_keyboard.rs` (syllable arithmetic: `crates/ms-text-util/src/hangul.rs`).
- UI fonts / scale: `ui_fonts.rs` / `ui_scale.rs`.
- An image that may exceed `max_texture_side`: `tiled_image/` (read its readme first).
- Panel docking: `panel_dock/` (read its readme first). Finger gestures on canvases:
  `crates/ms-input/src/touch/`, not this crate.
