/*
FILE HEADER (crates/ms-tab-typing/src/lib.rs)
- Назначение: crate root вкладки `Текст`. Реэкспортируется бинарником из
  `src/tabs/mod.rs` как `crate::tabs::typing`, поэтому все существующие пути
  `crate::tabs::typing::…` продолжают работать.
- Слой: вершина библиотечного стека — выше canvas/models/widgets и ниже только
  `studio.rs`, который зовёт `TypingTabState::draw`. Крейт не имеет права называть
  `studio`, `launcher` или другую вкладку.
- Содержимое:
  - `custom_fonts`: runtime side of custom (hybrid) fonts — identity namespace, compile
    service (memory LRU + `fonts/custom_cache/` disk cache), ad-hoc recipe interner.
  - `hybrid_editor`: the shared hybrid-font editor widget (draft, live subset preview,
    coverage, full-face commit), hosted by the typing dock and Settings › Тайп through
    `font_admin`.
  - `auto_typing`: алгоритм авто-тайпа (оптический центр оверлея + поиск пузыря по
    composited-странице `src + clean overlay` из shared cache).
  - `tab`: основное состояние вкладки и логика работы с `CanvasView`/оверлеями.
  - `render_next`: текущий продовый путь рендера с публичным контрактом в `types.rs`
    и реализацией в `pipeline.rs`.
  - `panel`: верхняя фиксированная панель вкладки `Текст` (layout + режимы).
  - `mask`: бинарная маска обрезки страниц (загрузка/редактирование/сохранение/клип).
  - `segmentation`: сегментатор текста (разбивка на блоки + правила соединения при
    переносе) с языко-нейтральным `base` и реализациями языков (`ru`).
  - `image_encode`: pure RGBA8 -> PNG / JPEG / lossless WebP encoding (alpha policy, ICC) and
    the single owner of the single-image in-place writability rule.
  - `rotation_ctrl_wheel`: app-wide runtime-global выбор режима поворота Ctrl+колесо
    (Vector/Raster); пишется из Settings «Тайп», читается в Ctrl+wheel-хендлере.
    Сам модуль живёт в крейте `ms-config` (`crates/ms-config/src/rotation_ctrl_wheel.rs`) и здесь реэкспортируется.

  - `rotation_ctrl_wheel` детали: значение по умолчанию Vector; засевается при старте из
    `TextTab.rotation_ctrl_wheel_mode`; учитывает его только поворот ТЕКСТОВОГО слоя
    (`typing.layer.rotate`, `tab/selection_rasters.rs`), растровый слой всегда вращается обычным
    поворотом.
  - `advanced_form_params` реэкспортируется `pub(crate)`, потому что стартовый seed и писатель
    конфига живут вне typing (`seed_advanced_form_search_from_config` здесь).
*/

#![warn(clippy::all)]

// The `ms-i18n` UI-string macros (`t!` / `tf!` / `tp!`), mounted crate-wide exactly as
// `src/lib.rs` mounts them for the binary: this tab's localized labels use the bare
// macro names the extraction tool emits and the key-validation test scans for.
#[macro_use]
extern crate ms_i18n;

mod auto_typing;
// Custom fonts (recipes compiled by `ms-custom-fonts`): identity namespace, compile service,
// disk cache, ad-hoc interner. Used by the font list, provider, previews, settings and the
// hybrid editor.
mod custom_fonts;
// The shared hybrid-font editor widget; reached from outside the crate only through
// `font_admin` (re-exports), from the typing dock directly.
mod hybrid_editor;
mod gpu_tiles;
// The ONLY sanctioned entry point for non-typing code into font administration
// (loaders, imported-fonts store, display-name overrides, the `FontEntry` type). The
// settings font-settings UI (`src/tabs/settings/typesetting/`) imports this and nothing
// else from typing. See `font_admin.rs` for the contract.
pub mod font_admin;
mod mask;
mod panel;
mod psd_export;
// The one owner of the PSD / PSB / refuse decision of the PSD export (pure numbers).
mod psd_size;
// Pure page-re-pagination engine: stitches composed export pages into same-width ribbons
// and re-slices them into pages of a chosen aspect ratio / fixed height. GUI-free, no I/O.
mod export_repaginate;
// Pure RGBA8 -> PNG / JPEG / lossless WebP encoding (alpha policy, ICC) and the single owner of
// the single-image in-place writability rule; also the project PNG export's encoder.
pub mod image_encode;
// Multi-page PDF writer used by the `Pdf` export format: one full-page raster per page.
mod pdf_export;
// The Ctrl+wheel rotation-mode global now lives in `ms-config` (`ms_config::rotation_ctrl_wheel`) so that the config default tree can read its default without
// depending on `tabs`. This re-export keeps existing
// `ms_config::rotation_ctrl_wheel::…` paths valid.
pub use ms_config::rotation_ctrl_wheel;
// The text renderer now lives in the `ms-text-render` crate. Re-export keeps
// existing `crate::render_next::…` paths valid across the binary.
pub use ms_text_render as render_next;
// `segmentation` moved to the `ms-text-util` crate. Re-export keeps existing
// `crate::segmentation::…` paths valid.
pub use ms_text_util::segmentation;
mod tab;

pub use panel::TypingTopPanelState;
// The panels' `user_config.json` seed, read off the GUI thread for `TypingTabState::from_seed`.
pub use panel::TypingPanelSeed;
// Editor widget for per-effect-kind default parameters, rendered by the settings pane.
pub use panel::EffectDefaultsEditorState;
// Startup seeding of the runtime-global effect-defaults store from user config.
pub use panel::seed_effect_defaults_from_config;
// Startup seeding of the runtime-global imported-system-fonts store from user config.
pub use panel::seed_imported_system_fonts_from_config;
// The advanced text-form search knobs (`TextTab.advanced_form_search`). Re-exported
// because a config-owning site lives outside typing: the startup seed
// (`lib.rs::seed_advanced_form_search_from_config`). The knob object's PLACEMENT in
// `user_config.json` is `ms_config::save_advanced_form_search_params`; its SHAPE stays
// here, in `advanced_form_params`.
pub use panel::advanced_form_params;
pub use tab::TypingTabState;
// The single-image flatten-to-file API of `TypingTabState` (`prepare_flatten_to_file` /
// `request_flatten_to_file` / `poll_flatten_to_file`), driven by the app's single-image session
// controller. Native only.
#[cfg(not(target_arch = "wasm32"))]
pub use tab::{FlattenDestination, FlattenOutcome, FlattenReadiness, FlattenToFileError, FlattenToFileReport, FlattenToFileRequest};
// Per-frame inputs of `TypingTabState::draw`, built by `studio.rs` — it carries the
// app-owned `PanelDockState` borrow the tab draws its panels from.
pub use tab::TypingDrawParams;
// This tab's default panel arrangement, handed to the app-owned dock state as a
// `fn` pointer (restore before the first frame + `ensure_default_layout` per frame).
pub use tab::typing_default_dock_layout;
// Reason tag for `TypingTabState::flush_text_layers_if_dirty`; `studio.rs` names it at the tab-leave and
// exit flush points.
pub use tab::TypingSaveFlushReason;
// Failure of `TypingTabState::flush_text_layers` — a flush that could not run at all, as opposed to
// one that ran and owned no pages. `studio.rs` names it: its page-op quiesce gate treats an unwired text
// store (the Text tab was never opened) differently from a poisoned document lock.
// `tab::TypingTextFlushOutcome` stays unexported: callers match the `Ok` value without naming it, and
// an unused re-export is a warning.
pub use tab::TypingTextFlushError;
// Re-export the shared text-preview helper so other tabs (PS editor) reuse the same logic.
pub use tab::text_preview_label;
// The layer-rotation axis (`typing.layer.rotate`): Settings › Typesetting labels its rotation-mode
// chooser with this action's current binding (`InputRegistry::label`), never a spelled key.
pub use tab::input::LAYER_ROTATE as LAYER_ROTATE_ACTION;
