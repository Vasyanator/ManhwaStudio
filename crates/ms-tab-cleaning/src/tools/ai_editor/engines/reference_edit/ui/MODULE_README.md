# Module: crates/ms-tab-cleaning/src/tools/ai_editor/engines/reference_edit/ui

## Purpose
The parameter panel of the reference-edit engine — the scrolled body of «Редактор области». The
ONLY part of `reference_edit` that draws. The progress bar and the run line are drawn by
`AiEngine::draw_progress` (`../engine/mod.rs`, the shared `draw_stream_progress_staged` with
`ref_edit_stage_label`), pinned above this body by the host.

## Architecture
`mod.rs` owns `RefEditPanelCtx` (the one-frame borrow) and `RefEditPanelIntents` (what the controls
ask for, folded by `ReferenceEditEngine::apply_intents` after the frame), and the body ORDER:

```
settings-file notice -> runtime switch (PyTorch / Stable-Diffusion.cpp)
-> prompt (any language) -> «через энкодер» switches (region; references when the model takes them)
-> preset name + «Кэшировать» / «Переименовать»
-> the ONE cache line (the images-in-the-encoder line in its place) -> «Библиотека промптов» toggle + fold
-> «Референсы» (N of 9, add / remove / remove all)
-> steps + seed (blank = random; the last seed with «Повторить этот сид»)
-> the ONE readiness line («Установить» / «Обновить»)
-> the licence note of a model that has one -> «Установка модели» (install.rs) -> «Память и скорость» (shared widget + encoder rows)
-> «Для экспертов»
   (advanced.rs) -> the mask note
-> «Постобработка» (shared `draw_postprocess_section`, LAST, bottom-docked, collapsed)
```

What is touched per edit is never folded; what is set once per machine always is; no section
nests another. A capability the descriptor lacks removes its block: no library -> the prompt field
alone; no extra references -> no «Референсы»; fixed steps -> no slider; `expert` all off -> no
«Для экспертов»; no `encoder_images` -> no «через энкодер» switch; no sd.cpp -> no runtime switch.
The «через энкодер» switches are PyTorch-only (`draw_encoder_images`) and are closed, showing off,
while `RefEditSettings::encoder_images_allowed` is false. `RefEditPanelCtx::desc` is the one source of model facts.

On Stable-Diffusion.cpp the same order with what that runtime has: the prompt field alone (no
library), the shared runtime readiness line and then the files line (`ref_edit_sdcpp_readiness_line`)
in place of the `.status` line, «Установка модели» with the sd.cpp DiT formats and bundle and the
shared «Выгрузить модель» instead of the residency block, the shared «Stable-Diffusion.cpp»
options (`draw_sdcpp_options`) instead of «Память и скорость», and «Для экспертов» with
«Ограничить референсы» only. Hidden controls keep their stored values.

## Files and submodules
- `mod.rs`: the body, the runtime switch (`draw_runtime_row`, the shared `draw_runtime_switch`
  under `desc.salt("runtime")`, drawn where the sd.cpp route is available or while it
  is selected; its PyTorch side is closed while PyTorch is unavailable, `pytorch_unavailable`), the readiness block per runtime (`draw_readiness` / `draw_sdcpp_readiness_block`,
  one `draw_readiness_line`), `install_verdict` (the fold seeding of either runtime), the prompt block (the field, then the shared prompt-cache block of
  `../../shared/prompt_cache_ui.rs` fed with `ref_edit_cache_context`, `ref_edit_encoder_caption`, the
  id salts `desc.salt("prompt_cache_name")` / `desc.salt("prompt_library")` and
  no notes; `track_uncached` keeps the «Нет» stash, raising `uncached_changed`), references,
  steps/seed, readiness and memory blocks (the
  shared widget with the DiT format rows and «Энкодер на CPU», then the shared encoder format
  rows; a picked encoder row goes through `ref_edit_apply_encoder_pick`, known wire ids only, and
  raises `settings_changed`), and the
  catalog test over every `cleaning.tools.reference_edit.*` and `.flux3_klein.*` key and the shared section's
  `cleaning.region_postprocess.*` keys (en and ru).
- `install.rs`: the licence note (`draw_licence_note`: the descriptor's `LicenceNote` as a small
  line and a link, drawn above the fold so it stays visible with the section folded and in either
  source mode) and «Установка модели» — the two format pickers («Формат весов», «Веса текстового
  энкодера»; rows from `decisions.rs`: name, catalog size, ✓), source-mode switch, the package
  folder row (manual) or the catalog block (repository + licence page, destination, the parts
  present, the token row with `ms_widgets::HfAccessHint` while a gated spec of the bundle is not
  installed, the shared `draw_ocr_model_download` drawn only while its snapshot is the current
  bundle's; a model with a licence note draws no second licence link here), the residency line and «Выгрузить из памяти» (sd.cpp: the DiT rows of
  `Flux3DitFormat::offered_on`, the format a run uses shown with one fallback line, the
  sd.cpp «Выгрузить модель»). It opens itself once on the first definite non-ready verdict
  (`install_verdict`) unless the user already moved the fold.
- `advanced.rs`: «Для экспертов» — «Автоэнкодер в bfloat16», the fp8 path (drawn for
  fp8r only) and «Ограничить референсы» (the only one drawn on sd.cpp). Feather and colour
  match are the shared «Постобработка» section (`../../shared/postprocess_section.rs`, body owned
  by `ms_region_postprocess`), drawn last by `mod.rs` under the stable id `desc.salt_stem`; its edits raise
  `RefEditPanelIntents::postprocess_changed` (a save, no forecast question), never `settings_changed`.

## Contracts and invariants
- **No literals**: every text is a `cleaning.tools.reference_edit.*` key or the descriptor's
  `EngineTexts` where it names the model; a `cleaning.tools.flux3_klein.*` key is read here only
  behind a capability only FLUX.3 declares (`ExpertCaps`, the prompt library, `encoder_images`
  without a vision file) (shared parts use
  `cleaning.tools.prompt_library.*` (the prompt library),
  `cleaning.tools.hf_download.*`, `translation.ocr_model.*` (the catalog block), `large_models.*`,
  `cleaning.common.*`, `cleaning.region_postprocess.*`); the quant tokens and the ✓ glyph are
  technical literals (`dev-docs/i18n_exclusions.md`); glyph buttons carry
  their meaning on hover. Localized collapsibles and the mode buttons carry stable salts; the
  whole body sits under `push_id(desc.id)`; every salt derives from `EngineDescriptor::salt`.
- **A licence link opens through `ms_platform::shell_open`**, never `hyperlink_to`: a failure is
  logged and shown under the line until a later click succeeds (egui temp data). No acceptance
  step: the note informs, it gates nothing.
- **Project widgets only** (`WheelSlider`, `WheelComboBox`; no `egui::Slider` / `ComboBox` /
  `DragValue`).
- **Nothing blocking**: presence marks come from the last `.status` answer, never a filesystem
  probe; file dialogs and reads are intents the engine runs on workers.
- **Decides nothing**: lines and gates come from `../decisions.rs` and the shared
  `prompt_cache_gates` / `prompt_cache_line`; a library press is returned as
  `RefEditPanelIntents::prompt_cache_action` for the engine to start.

## Editing map
- Order or content of the body: `mod.rs`; installation and download: `install.rs`; expert
  switches: `advanced.rs`; what a line says: `../decisions.rs`.
- Feather / colour-match controls: `ms_region_postprocess::draw_postprocess_body` (never here).
