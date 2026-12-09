# Widgets: what egui 0.36 gives you, and what this project FORBIDS

Target: `egui`/`eframe` **0.36.2** from crates.io. All egui claims below are cited as
`egui-0.36.2/src/<path>:<line>` against
`~/.cargo/registry/src/index.crates.io-*/egui-0.36.2/src/`. Do not write egui code from
memory of 0.27-0.31 — several APIs on this page did not exist then.

## 0. The hard project rules (read first)

### 0.1 Floating panels belong to the panel dock

**Do NOT build a floating panel out of `Area` + `Frame::popup`, and do NOT use `egui::Window` as
one.** Every floating panel of the studio is declared as a **tab** of the panel dock — the two
widgets `CollapsiblePanel` (`crates/ms-widgets/src/panel_dock/panel.rs:232`) and `PanelTab`
(`crates/ms-widgets/src/panel_dock/tab.rs:43`) are **mandatory**, and you reach them through the frame driver
`PanelDock::begin` → `.tab(id)` → `.end(&mut cx)` (`crates/ms-widgets/src/panel_dock/mod.rs:1168`) rather than
constructing them yourself. Full call-site recipe and rationale: `01-app-shell.md` §3.1; the rule as
written: `PROJECT_RULES.md` ("egui: never write it from memory") and `crates/ms-widgets/src/panel_dock/MODULE_README.md`.

Why — a hand-rolled panel silently loses everything the user expects of a panel: docking with a
stable gap, snapping, collapse, a persisted position and size, tear-off into an OS sub-window, the
«Переместить в окно →» menu, and the shrink-instead-of-overflow behaviour when the viewport gets
small. None of that is visible in the type system either.

Legitimate `Area` users are decoration and transient surfaces the user cannot dock or persist —
toasts, tooltips, scene-anchored overlays, the tutorial blocker (`06-overlays.md`). Un-migrated
floating surfaces in cleaning / translation / ps_editor are debt on a phased migration, **not a
precedent**: new panels have no exemption.

### 0.2 No stock `Slider` / `ComboBox` / `DragValue`

**Do NOT use `egui::Slider` or `egui::ComboBox` directly in product UI** — use the `Wheel*`
replacements from `crates/ms-widgets/src/`. That is the rule as written in `PROJECT_RULES.md`. It
extends to `egui::DragValue`, which `WheelSpinBox` wraps for the same reason.

Why — two reasons, both invisible in the type system:

1. **Wheel semantics.** Stock egui `Slider`/`DragValue` do not change value on hover+wheel,
   and a wheel event over them scrolls the *parent* `ScrollArea` instead. Every settings
   panel in this app lives inside a `ScrollArea`, so stock widgets would make the panel jump
   under the cursor. The `Wheel*` widgets give one logical step per physical notch and
   consume the event locally (`crates/ms-widgets/src/wheel_slider.rs:12-21`,
   `crates/ms-widgets/src/wheel_combo_box.rs:12-20`).
2. **The process-global wheel guard.** An open combo-box popup floats *over* sliders and
   spin boxes. Without a guard, scrolling that popup's list also drags the slider
   underneath it. The `Wheel*` family shares `wheel_input_guard.rs` to suppress that
   (§2 below). A stock `egui::Slider` does not participate in the guard and will be driven
   by wheel events meant for the popup.

A `WheelComboBox` is not the only replacement. When the list is a CATALOG the user has to
search — hundreds of rows, each wanting its own typeface and per-row diagnostics — the
replacement is `SearchableComboBox` (`crates/ms-widgets/src/searchable_combo_box.rs:334`), which owns the
same wheel contract and adds a filtering search field. The typing tab's font combo is that case
and is built on it (`src/tabs/typing/panel/create_presets.rs::draw_font_combo`); it is the only
product call site so far, and it draws its own label, because unlike `ComboBox` the widget draws
none.

**Disabled `Wheel*` widgets must ignore the wheel themselves.** egui keeps a disabled widget in
the hit test and only strips its click/drag sense (`egui-0.36.2/src/hit_test.rs:131-138`), so
`Response::contains_pointer()` stays true over a disabled widget, while `Response::hovered()`
is set only for enabled ones (`egui-0.36.2/src/context.rs:1496-1500`) and a disabled widget
surrenders focus (`egui-0.36.2/src/context.rs:1256-1277`). A wheel widget that reacts on
`contains_pointer()` therefore checks `Response::enabled()` first: `WheelSlider` does
(`crates/ms-widgets/src/wheel_slider.rs`, `apply_hovered_wheel_delta`), so
`ui.add_enabled(false, WheelSlider::new(..))` neither changes nor reports `changed()`.

## 1. The project widget set (`crates/ms-widgets/src/`)

Public surface is `crates/ms-widgets/src/lib.rs:43-72`; the module contract is
`crates/ms-widgets/src/MODULE_README.md`.

| Widget | File | What it is / when to use |
|---|---|---|
| `WheelSlider` | `crates/ms-widgets/src/wheel_slider.rs:41` | `Slider` replacement: hover+wheel = one step (Shift = 5, `SHIFT_WHEEL_STEP_MULTIPLIER`, :39), parent scroll suppressed; ignores the wheel while disabled. Use for every bounded numeric in a panel. |
| `WheelComboBox` | `crates/ms-widgets/src/wheel_combo_box.rs:35` | `ComboBox` replacement for `show_index`-style enums. Wheel cycles the index when closed; when open it publishes the wheel guard. `new` / `from_label` / `from_id_salt`. |
| `SearchableComboBox` | `crates/ms-widgets/src/searchable_combo_box.rs:334` | `ComboBox` replacement for a CATALOG: two-line rows (`RowLayout::Tall`/`Wide`), the main line optionally in that row's own `FontFamily`, per-row colour + tooltip, wheel-cycling when closed. Search is a MODE — the popup opens as a plain list and reveals a filtering field when the user types into it or presses the square magnifier button the widget draws beside the combo button. `width(..)` covers both buttons (ask `search_button_overhang` for the difference) and so does the popup. Draws NO label — the caller must. Call site: the typing font combo. |
| `WheelSpinBox` | `crates/ms-widgets/src/wheel_spin_box.rs:31` | `DragValue` replacement: unbounded/precise numeric entry with the same wheel contract. |
| `SeedSpinBox` | `crates/ms-widgets/src/seed_spin_box.rs:21` | `u64` seed field + "random" button (`random_seed`, :63+). Self-contained; no `rand` dependency. |
| `ByteCapEdit` | `crates/ms-widgets/src/byte_cap_edit.rs:71` | Optional byte cap (`&mut Option<u64>`): caption + "no limit" checkbox + GiB `WheelSpinBox` on a 0.5 GiB grid, `max_bytes` bounds it. All texts come in (`new(value, id_salt, label, unlimited_label, unit_suffix)`). Use for any "at most N GiB / no limit" setting. |
| `AutocompleteLine` | `crates/ms-widgets/src/autocomplete_line.rs` | Single-line input with an inline-completion popup and a configurable suggestion limit. |
| `SpellcheckedTextEdit` | `crates/ms-widgets/src/spellchecked_line.rs` | Multiline `TextEdit` with async Hunspell-compatible spellcheck and misspelling underlines. Dictionary follows the **typesetting** language, never the UI language. |
| `TextEditPlus` | `crates/ms-widgets/src/text_edit_plus.rs` | Multiline editor with per-range text color and ordered rounded background highlights. |
| `PresetPicker` (+ `PresetPickerState`, `PresetPickerAction`, `PresetPickerResponse`) | `crates/ms-widgets/src/preset_picker.rs:143` | Named-preset block: a `WheelComboBox` with «None», an optional «+ Create preset» row and the presets (the wheel over the closed combo cycles «None» + presets only and never creates), then the rename field of the selection (`rename(false)`: disabled, showing the selection's name; «Save» then commits values only) with «Save» and a two-step red «Delete» (`ms_theme::status::DESTRUCTIVE_IDLE_FILL` / `DESTRUCTIVE_ARMED_FILL`; a double click never confirms), and an unsaved-changes line. Draw only: `show` returns at most one no-op-filtered `PresetPickerAction`; the caller owns the list, every decision, name validation and status text, and re-syncs `PresetPickerState::reset_to` at each selection change. Use it for any "pick / create / rename / delete a named preset" UI. Call sites: the typing tab's global presets (`crates/ms-tab-typing/src/panel/create_presets.rs`, `draw_create_presets_body`), the translation tab's composition presets (`crates/ms-tab-translation/src/panels/composition_presets.rs`, `CompositionPresets::draw`) and the Settings › «Лента и пузыри» layout presets (`src/tabs/settings/canvas_layout_presets.rs`, `LayoutPresetsPane::draw`); the last two use `rename(false)` for their built-ins. A preset combo that cannot be a picker (the typing tab's image-row local presets) still cycles through `ms_widgets::preset_wheel_target`. |
| `ArmedDeleteButton` (+ `ArmedDeleteStep`, `armed_delete_step`) | `crates/ms-widgets/src/armed_delete_button.rs:57` | The two-click delete button: the first plain click arms it (confirm caption, `ms_theme::status::DESTRUCTIVE_ARMED_FILL`), the next plain click confirms, a double click never confirms, an armed button the pointer leaves disarms; `idle_fill` optional, `enabled(false)` is never armed. Stateless: `show(ui, armed)` returns the response and the step; the caller owns what is armed. Use it for every inline destructive confirm. Call sites: `PresetPicker`'s «Delete», Settings › Тайп font groups (`src/tabs/settings/typesetting/font_groups.rs`) and custom fonts (`hybrid_fonts.rs`). |
| `EditableComboBox` | `crates/ms-widgets/src/editable_combo_box.rs:38` | Combo box whose value can also be typed freely. Stateful; takes an explicit id source in `new`. |
| `HfAccessHint` (+ `hf_repo_url`, `HF_JOIN_URL`, `HF_TOKEN_SETTINGS_URL`) | `crates/ms-widgets/src/hf_access_hint.rs:59` | Small underlined "How do I get access?" caption whose hover tooltip walks the user into a GATED Hugging Face model in four steps (account, licence on each `repo(name, id)` page, a Read token, paste it and press the caller-named save button), each page a clickable link. The links make the tooltip interactable, so it stays open while the pointer moves into it (`egui-0.36.2/src/containers/tooltip.rs:135`, `:274-291`). Owns the Hugging Face page URLs. Call site: the large-model engines' token row (`ms-tab-cleaning` `engines/shared/hf_download_ui.rs`). |
| `show_hover_card` (+ `HelpHint::icon`) | `crates/ms-widgets/src/hover_card.rs` | Tooltip-like card on any `Response` for content a tooltip cannot hold: a wheel-scrolled list (an egui tooltip closes on ANY wheel event, `egui-0.36.2/src/containers/tooltip.rs:256-264`) or text the user must select and copy (tooltips force `selectable_labels = false`, `tooltip.rs:142-149`). Opens on egui's tooltip timing (`Tooltip::should_show_tooltip`, :221), stays open while the pointer is on the anchor, on the card or moving toward it; an `egui::Popup` of kind `Tooltip` driven by `open(bool)`, so no popup memory state. `HelpHint::icon(ui)` (`crates/ms-widgets/src/help_hint.rs`) is the bare circled "?" to anchor one on. Call site: the New Project quick downloader's supported-sites row and download button (`ms-launcher` `new_project/window/left_panel.rs`). |
| `AiButton` | `crates/ms-widgets/src/ai_button.rs:175-186` | Button for an AI tool that gates itself on runtime capabilities (§3). |
| `ViewportColorSelector` | `crates/ms-widgets/src/viewport_color_selector.rs:28` | Color swatch + eyedropper that samples a viewport pixel through egui screenshot events. Stateful, owns a screenshot token. |
| `warning_mark` | `crates/ms-widgets/src/warning_mark.rs` | Painted warning triangle with a hover text, hover-only. Painted, not a `⚠` label: `fonts/ui` need not hold the glyph. |
| `paint_marquee_galley` | `crates/ms-widgets/src/marquee.rs` | Paint-only label helper: a single-line galley clipped to a rect; when it overflows it scrolls like a web marquee (rest, scroll, rest, jump back) and repaints only while overflowing and visible. Use for a fixed-width custom-painted button whose label may not fit (launcher settings sidebar). |
| `TiledImage` (+ `paint_mapped`, `paint_deformed`, `DeformPatch`, re-exported `egui_large_image` types) | `crates/ms-widgets/src/tiled_image/` | THE way to show an image that may exceed the backend's `max_texture_side` (raster layers, masks, previews, pages): a grid of textures at `min(preferred, max_texture_side)`, budgeted uploads of pending tiles only, fitted / affine / mesh-deformed paint, in-place partial patch uploads. Never one `load_texture` of such an image (egui_glow asserts the size, `02-painting.md`). Contract: its `MODULE_README.md`. |
| `MarkedScrollArea` | `crates/ms-widgets/src/marked_scroll/` | Vertical scroll area with marks painted on the bar and a gutter of items left of it (§4). |
| `PanelTab` + `CollapsiblePanel` | `crates/ms-widgets/src/panel_dock/` | The **only** way to make a floating panel (§0.1). Declared per frame through `PanelDock`, never constructed directly. Owns collapse, docking, resize, persistence and tear-off into an OS window. |
| `panel_dock::elastic::bottom_aligned` | `crates/ms-widgets/src/panel_dock/elastic.rs` | Draws a dock body's LAST section at the bottom of the scroll viewport while the body is shorter than it, else right after the content. Use it instead of `add_space`: egui counts a spacer in `ScrollAreaOutput::content_size` (`egui-0.36.2/src/containers/scroll_area.rs:1082`), so a content-sized panel would grow by it and never shrink back; this filler is reported to the dock and left out of the panel's request. One-frame lag on the section's own height (repaints on change; a growing section's overshoot is clipped, never allocated, so no scroll bar flashes during a collapse animation); stable `id_salt`, never inside a nested `ScrollArea`. |
| `EmbeddedWindow` (+ `EmbeddedWindowState`, `effective_mode`, `covers_host`) | `crates/ms-widgets/src/embedded_window.rs` | The **only** way to open a secondary window (New Project, PSD import, Wiki guide, batch processing): a separate OS window or, embedded, a frameless full-viewport window with a title strip (close X, optional collapse) that stacks per viewport — only the top one draws, the host checks `covers_host` and draws nothing while covered. Not for panels (dock) and not for transient dialogs (`egui::Window`). Contract: `01-app-shell.md` §5.1. |

## 2. `wheel_input_guard.rs` — the process-global popup guard

Contract (`crates/ms-widgets/src/wheel_input_guard.rs:21-86`):

- One `Context::data` temp entry under `Id::new("wheel_input_open_combo_popup_guard")`
  (`:21`) holding `{ frame_nr, rect: Option<Rect> }` (`:24-27`).
- A combo box with an **open popup** calls `publish_combo_popup_open` (`:29`) and, once the
  popup rect is known, `publish_combo_popup_rect` (`:42`).
- Wheel-aware widgets call `combo_popup_open(ctx)` (`:55`) — true when the guard was
  published this frame or the previous one (`:62`) — and skip their wheel reaction.
- They also call `combo_popup_blocks_pointer(ctx)` (`:65`) — true when the pointer is inside
  the published popup rect — and suppress their *hover visuals*, so a slider geometrically
  under an open list neither highlights nor reacts.

Invariant: the guard is valid for **the current frame and the next one only**
(`saturating_sub(guard.frame_nr) <= 1`). It is never persisted. If you write a new wheel-
aware widget, wire both calls; if you write a new popup widget, publish both.

Related egui 0.36 fact used by these widgets: **`InputState::raw_scroll_delta` no longer
exists**; the unsmoothed per-notch delta is recovered by summing `Event::MouseWheel` events
(`crates/ms-widgets/src/wheel_slider.rs:431-445`).

## 3. `ai_button.rs` — self-gating AI button

The process-global capability signals live in `crates/ms-sysprobe/src/ai_backend_capabilities.rs:66-71`
(`AtomicU8`, tri-state unknown/yes/no): backend, torch, onnxruntime (two slots), and the
sd.cpp ROUTE (`--no-ai` + platform), plus the "backend starting" flag (`AtomicBool`). sd.cpp
readiness itself is `ms_sdcpp::ready()`.

- `AiRequirement` (`crates/ms-widgets/src/ai_button.rs:35`): `Backend | Torch | Onnx | TorchOrOnnx
  | Sdcpp | TorchOrSdcpp`.
- `AiCaps::current()` (`:115`) snapshots the signals; its `sdcpp` is the route slot combined
  with `ms_sdcpp::ready()` (`combine_sdcpp`), a fixed `Some(false)` on wasm / Android;
  `backend_starting` is the supervisor's "a start is underway" flag (no requirement reads it).
- `AiRequirement::is_met(caps, unknown_ok)` (`:60`) is the pure, unit-testable gate;
  `satisfied` (`:51`) is the strict alias (`unknown_ok = false`).

**Rule:** do not hand-thread `ui.add_enabled(torch_available, egui::Button::new(...))` and
re-derive the tooltip text at each call site. Use `AiButton`: it disables itself, explains
why on hover, and stays correct when a capability flips at runtime.

Drawing invariant (`crates/ms-widgets/src/ai_button.rs:16-18`): the optional marker badge is painted
with the **painter only** — it must never allocate a second interactive rect, which would
carve a hole in the button's hitbox.

## 4. `marked_scroll/` — a PORT, not a wrapper

`crates/ms-widgets/src/marked_scroll/bar.rs:9-13`:

> PORT SOURCE: egui 0.33.3, `src/containers/scroll_area.rs`, the per-axis bar block of
> `ScrollArea::show_viewport_dyn` (roughly lines 1200-1443). That code is private, so the
> geometry (`calculate_handle_rect`), handle drag math, floating opacity/width logic, and
> track/handle painting are reproduced here for the vertical axis only.

The host `egui::ScrollArea` is still the scroll *engine* (wheel, drag, momentum, clipping);
its native bars are hidden and the ported bar is painted on top
(`crates/ms-widgets/src/marked_scroll/MODULE_README.md`).

**Warning:** this is a copy of *private* egui internals from a **different version** (0.33.3)
than the one the app links (0.36.2). Do not "modernize" it against 0.36's current
`scroll_area.rs` on sight. It is an explicit upgrade boundary: change it only with a visual
check of handle geometry, floating-bar opacity, and drag anchoring.

## 5. egui 0.36: the widget primitives you actually get

### `Widget`

```rust
// egui-0.36.2/src/widgets/mod.rs:62-81
#[must_use = "You should put this widget in a ui with `ui.add(widget);`"]
pub trait Widget {
    fn ui(self, ui: &mut Ui) -> Response;
    fn boxed<'a>(self) -> BoxedWidget<'a> where Self: Sized + 'a { … }   // new in 0.36, :75
}
// :13 — pub type BoxedWidget<'a> = Box<dyn FnOnce(&mut Ui) -> Response + 'a>;
```

Consumes `self` (widgets are builders, not state). `|ui: &mut Ui| -> Response` also
implements `Widget` (`widgets/mod.rs:61`), and `impl Widget for &mut YourThing` is the
sanctioned escape hatch for stateful widgets (`widgets/mod.rs:59`).

### Adding widgets

| Call | Cite |
|---|---|
| `ui.add(widget) -> Response` | `egui-0.36.2/src/ui.rs:1521` |
| `ui.add_sized(max_size, widget) -> Response` | `egui-0.36.2/src/ui.rs:1538` |
| `ui.add_enabled(enabled, widget) -> Response` | `egui-0.36.2/src/ui.rs:1588` |
| `ui.add_enabled_ui(enabled, add_contents)` | `egui-0.36.2/src/ui.rs:1620` |
| `ui.add_visible(visible, widget)` | `egui-0.36.2/src/ui.rs:1647` |

### Layout containers

- `Ui::scope_builder(UiBuilder, add_contents) -> InnerResponse<R>`
  (`egui-0.36.2/src/ui.rs:2194`). `UiBuilder` carries the id salt
  (`ui_builder.rs:56`) or an explicit id (`ui_builder.rs:72`); this is the modern
  replacement for the old `Ui::child_ui` style.
- `Ui::with_layout(Layout, ...)` (`ui.rs:2470`); `Layout::left_to_right(Align)`
  (`layout.rs:141`), `Layout::top_down(Align)` (`layout.rs:171`).
- `Frame::group(style)` (`containers/frame.rs:178`), `Frame::canvas(style)` (`:227`),
  `Frame::show(ui, add_contents)` (`:404`).
- `Grid::new(id_salt)` (`grid.rs:341`) — note the parameter is an **id salt**, so a
  localized string must not be used as it (see `05-ids-and-i18n.md`).

### `ScrollArea` (has genuinely new API)

- `ScrollArea::vertical()` (`containers/scroll_area.rs:375`), `ScrollArea::new(Vec2b)` (`:394`).
- `ScrollArea::id_salt(...)` (`:482`).
- **`ScrollSource`** (`:192`) — a struct with `scroll_bar: bool`, `mouse_wheel: bool`,
  `drag: DragScroll`; set with `ScrollArea::scroll_source(...)` (`:582`).
- **`DragScroll`** (`:147`) — `Never | OnTouch (default) | Always` (`:150-158`).
  `DragScroll::enabled(ctx)` checks `InputState::has_touch_screen` for `OnTouch` (`:165`).

- `ScrollArea::content_margin(impl Into<Margin>)` (`:631`), default from
  `style.spacing.scroll.content_margin` (`style.rs:509`, `Margin::ZERO`). The old
  `Visuals::clip_rect_margin` is `#[deprecated]` and **has no effect** in 0.36
  (`style.rs:1086-1087`); scroll areas clip exactly to their inner rect (`scroll_area.rs:816-817`).

Older models will reach for `ScrollArea::drag_to_scroll(bool)`. In 0.36 the knob is
`scroll_source(ScrollSource { drag: DragScroll::Always, ..Default::default() })`.

## 6. Atoms — the system older models have never seen

egui 0.36 has an **atomics** layer (`egui-0.36.2/src/atomics/`): `atom.rs`, `atoms.rs`,
`atom_kind.rs`, `atom_layout.rs`, `atom_ext.rs`, `sized_atom.rs`, `sized_atom_kind.rs`.

- `Atom<'a>` (`atomics/atom.rs:32`) — "a low-level ui building block ... a piece of text, an
  image, or even a custom widget" (`atom.rs:7-9`), decorated with layout hints
  (`grow`/`shrink`/`align`/`size`).
- `Atoms<'a>` (`atomics/atoms.rs:16`) — an ordered list of them.
- `IntoAtoms<'a>` (`atomics/atoms.rs:209`) — implemented for tuples, so
  `ui.button((image, "Click me!"))` works (`atoms.rs:202-207`).
- `AtomLayout` (`atomics/atom_layout.rs:60`) lays them out and returns
  **`AtomLayoutResponse`** (`atom_layout.rs:701`), which *wraps* a `Response`:

```rust
// egui-0.36.2/src/atomics/atom_layout.rs:701-705
pub struct AtomLayoutResponse {
    pub response: Response,
    custom_rects: SmallVec<[(Id, Rect); 1]>,
}
```

Widgets built on atoms include `Button::new(atoms: impl IntoAtoms<'a>)`
(`widgets/button.rs:45`), `Checkbox::new(checked, atoms: impl IntoAtoms<'a>)`
(`widgets/checkbox.rs:31`), `RadioButton`, `DragValue`, `TextEdit`, and even
`Window::new(title: impl IntoAtoms<'a>)` (`containers/window.rs:102`).

### The practical consequence you WILL hit

`TextEditOutput::response` is **not** a `Response` any more:

```rust
// egui-0.36.2/src/widgets/text_edit/output.rs:6-8
pub struct TextEditOutput {
    pub response: crate::AtomLayoutResponse,
    ...
}
```

So `TextEdit::show(ui).response.rect` does not compile — you need
`.response.response.rect`. The project's wrappers all do exactly that, with the reason
comment inline:

- `crates/ms-widgets/src/text_edit_plus.rs:210-212` — `self.show(ui).response.response` in `Widget::ui`.
- `crates/ms-widgets/src/spellchecked_line.rs:399-401` — same shape.
- `crates/ms-widgets/src/autocomplete_line.rs:86-88` —
  `let text_response = &text_output.response.response;`

If you add a widget that calls `TextEdit::show`, follow the same pattern and keep the
comment: the double `.response.response` looks like a typo otherwise.

New in 0.36: `TextEdit::event_filter(EventFilter)` (`widgets/text_edit/builder.rs:357`)
chooses which keys the focused edit captures (default: arrows yes, tab/escape no) — the
hook for completion popups that need Tab/Escape themselves.

## 7. The "double-interface pane" pattern

A settings pane is written **once** as a free function taking `&mut egui::Ui` plus its own
state, and is rendered from **both** surfaces: the studio Settings tab and the launcher
settings page. `crates/ms-settings-ui/src/settings_shared.rs:8` names them "double-interface" panels.

Shared panes today:

| Pane | Renderer |
|---|---|
| General | `draw_general_settings_panel(ui, &mut GeneralSettingsPanelState, Option<&WarningSet>) -> GeneralSettingsOutcome` — `crates/ms-settings-ui/src/general_settings_panel.rs:257` |
| AI backend | `draw_ai_backend_panel(ui, &AiBackendHandle, &mut AiBackendPanelState, Option<&WarningSet>) -> AiBackendPanelOutcome` — `crates/ms-settings-ui/src/ai_backend_panel/mod.rs:401` — its body is three sub-tabs drawn with the house strip (`ui.horizontal` + `selectable_label`, `draw_tab_strip` in the same file), each listed only where its platform feature exists |
| Models | `draw_models_panel(ui, &mut ModelsPanelState, &AiBackendHandle)` — `crates/ms-settings-ui/src/models_panel/mod.rs` — native only; a collapsing tree (`CollapsingState`) of every registry model, no `ScrollArea` of its own |
| Tutorials | `draw_tutorials_pane(ui, &TutorialProgressHandle)` — `crates/ms-settings-ui/src/tutorial/settings_pane.rs:31` (behind the `tutorial` feature) |

Glue (`crates/ms-settings-ui/src/settings_shared.rs`): `SettingsSurface { Launcher, Studio }`,
`SettingsSectionId` (the union of sections), the `SECTIONS` registry + `sections_for(surface)`
+ `title_key(id, surface)`, and `SharedSettingsPanels` which **owns the four pane states** so
each surface embeds exactly one instance. Dispatch is `SharedSettingsPanels::draw(id, ui,
surface, &AiBackendHandle, Option<&WarningSet>) -> SharedSectionOutcome`
(`crates/ms-settings-ui/src/settings_shared.rs:355`). The `WarningSet` draws the inline
settings-warning badges: the launcher passes its set, the studio passes `None` (exact
pre-badge widget tree). Each outcome carries `changed_settings` (writes that landed);
`SharedSettingsPanels::take_landed_changes` (`:335`) drains the AI pane's landed writes
without a draw.

Consumers:
- Studio: `src/tabs/settings/mod.rs:353` (tab bar from `sections_for(Studio)`), `:378`/`:391`
  and `src/tabs/settings/general.rs:64` (`self.shared.draw(...)`, `warnings: None`).
- Launcher: `crates/ms-launcher/src/pages/settings_page.rs:498` (tab bar from
  `sections_for(Launcher)`), `:428`/`:443` (`self.shared.draw(...)` with its warning set).

**To add a new shared pane:** (1) write `draw_<name>_pane(ui, &mut State, ...)` in its own
`src/<name>_panel.rs` — no `StudioApp`/launcher types in the signature; (2) add a
`SettingsSectionId` variant and a `SECTIONS` descriptor listing the surfaces and order;
(3) add the state field to `SharedSettingsPanels` and an arm in its `draw`; (4) add the
localized title keys via `title_key`. Do not route a surface-local section through
`SharedSettingsPanels::draw` — it is debug-asserted against
(`crates/ms-settings-ui/src/settings_shared.rs:395`).

## 8. `egui_extras` is NOT available in app code

`egui_extras` is **not** a dependency of the `manhwastudio_rs` binary. The only reference in
the workspace is `crates/puffin_egui/Cargo.toml:23`
(`egui_extras = { version = "0.36.2", default-features = false, features = ["serde"] }`), and
`puffin_egui` itself is only pulled in behind the `profiling` feature
(`Cargo.toml:106`).

Therefore **`egui_extras::TableBuilder`, `DatePickerButton`, `Table`, and the `image`
loaders are not in scope in `src/`**. Building a table means hand-rolling `Grid`
(`grid.rs:341`) or a custom layout — or getting sign-off to add the dependency, which is an
architectural change, not a drive-by.

## Editing map

- To add a reusable widget: new file in `crates/ms-widgets/src/`, re-export in `crates/ms-widgets/src/lib.rs`,
  update `crates/ms-widgets/src/MODULE_README.md`.
- To change wheel behaviour or popup suppression: `crates/ms-widgets/src/wheel_input_guard.rs` plus the
  specific `wheel_*.rs` wrapper.
- To gate a new AI tool on runtime availability: `crates/ms-widgets/src/ai_button.rs` +
  `src/ai_backend_capabilities.rs`; never re-derive the gate at the call site.
- To touch the scrollbar port: `crates/ms-widgets/src/marked_scroll/bar.rs` (upgrade boundary — read
  its PORT SOURCE header first).
- To add a settings pane shown in both launcher and studio: `src/settings_shared.rs` +
  a new `src/<name>_panel.rs`; wire both consumers.
- For ids and localization of any of the above: `05-ids-and-i18n.md`.
