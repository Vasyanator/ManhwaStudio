/*
File: region_edit_v2/host.rs

Purpose:
The GENERIC host of the on-canvas region-editing framework: one `CleaningTool` that puts a
`RegionFrame` in front of a catalog of AI engines (`super::engine::AiEngine`). The host owns the
rectangle, the mask stack, the pending generation variants and the apply path; an engine owns its
parameters, its settings file, its wire protocol and its worker threads. Everything that makes
one hosted tool differ from another — its id, its title, its egui id salts, its log tag and its
engine catalog — is a `HostSpec` the consumer tool declares (`../ai_editor/` is one).

Main responsibilities:
- own the frame and hand it the dock-panel rects and the page count every frame
- own the engine catalog, the selected engine, and the frame state that follows from it:
  mask layers (pushed on construction and on `select_engine`), and the size constraints and
  whether an empty mask is a legal run (both re-read every frame, `push_engine_rules`)
  (D15/D16)
- own the ONE engine-switch rule (`engine_switch_refusal`, over the pure `switch_refusal`), read
  by every picker button and by `select_engine`: refused while work is in flight (`Processing`)
  or while the selected engine calls a switch unsafe, and — on a frame that holds work — when the
  target declares another number of mask layers. An equal count keeps the masks, their undo, the
  marks and the marks brush, and is allowed with results pending: the variants stay and record
  their engine, and the switcher names the engines while they are mixed
- push the per-frame facts an engine may not cache: backend/Torch availability and the frame
  rectangle
- gate «Обработать» (`run_block_reason`: the engine's reason, the host's PyTorch rule, the
  variant memory budget) and the tool button (`ai_requirement`: the union of the catalog's engine requirements,
  `catalog_requirement`)
- tell the selected engine when the user starts working with it (`AiEngine::on_selected`: the
  picker's switch and the tool's activation), so FLUX can leave an unavailable PyTorch
- run one job: load the source region on a worker, hand it to the engine, poll it, and turn
  the answer into a new variant of the frame or into a user-facing failure (D14)
- hold the generation variants (`variants.rs`): a repeated «Обработать» keeps what is pending and
  adds a generation, the switcher shows one, «Применить» merges the shown one, «Отменить» stops a
  run or, with none running, drops them all
- drive the sequence of one «Обработать» (`RunSequence`): the engine's `variant_count()` frozen at
  the press, one captured input, one `start` per variant, each after the last one landed
- run mask generation into the selected mask layer through the same region load
- fill what the selected mask layer encloses («Заполнить обведённое», `fill_enclosed_in_frame`,
  gated by `fill_enclosed_block_reason`)
- refuse a result whose size is not exactly the frame rect (D7), with a message and a log
- finish a RAW engine answer (`EnginePoll::DoneRaw`): keep the unmarked region from the
  hand-off, run the post-process on one latest-wins worker (`postprocess.rs`) and keep the shown
  variant derived from the HOST's live post-process settings (`reconcile_postprocess` retargets
  the one worker; `request_postprocess` before the frame pass, `poll_postprocess` after the
  engine poll)
- own those settings: ONE `PostprocessStore` per hosted tool (its own file, migrated once from
  the engines' legacy files, `postprocess_store.rs`), whichever engine produced a raw variant,
  and its «Постобработка» section under the engine's parameters (`postprocess_section.rs`,
  shown while `postprocess_section_shown`); a generation whose first variant lands raw arms the
  section's attention (open, scroll to it, flash), cleared with the variants and kept across an
  engine switch
- own the marks mode (how the marks layer reaches the engine), keep it inside the selected
  engine's `marks_support()` and package the marks into each run (`prepare_run_marks`)
- own the marks colour selector, and keep its eyedropper click from also painting

Key structures:
- `HostSpec`: what a consumer tool declares to get a host of its own
- `RegionEditHost`: the `CleaningTool` implementation
- `PendingLoad`: the region-load job in flight, and the rectangle it was started for
- `ApplyError`: why a pending result could not be merged into the clean overlay
- `CaptureError`: why the clean-overlay pixels under the frame could not be captured

Key functions:
- `RegionEditHost::new()`: builds the host for one `HostSpec`
- `draw_main_panel_top()` / `draw_main_panel()` / `draw_main_panel_bottom()`: the three
  sections of the «Редактор области» panel — engine progress (pinned), engine parameters
  (scrolled), host actions + engine run options (pinned)
- `run_options_ctx()`: the host facts handed to `AiEngine::draw_run_options`
- `start_run()`, `poll_region_load()`, `poll_engine()`: the three steps of one run
- `land_variant()`: where every finished run becomes a variant, and the sequence goes on or ends
- `advance_sequence()`, `end_run()`: the next run of a sequence; the one way a run ends
- `accept_raw_result()`, `request_postprocess()` / `poll_postprocess()`: a raw answer's start
  and the two halves of its per-frame drive
- `cancel_work()`, `discard_results()`, `cancel_run()`: the two meanings of «Отменить» and both
- `apply_pick()`: a variant pick, with the settling it causes in the same frame
- `apply_result()`: the only `&mut CanvasView` action
- `engine_switch_refusal()` / `switch_refusal()`: the one switch rule (D15), and its pure table
- `select_engine()`: applies an engine's constraints and mask layers to the frame
- `capture_clean_overlay()`: the clean chunk that is composited over the page crop
- `check_result_fits()`: the D7 size check, pure and unit-tested
- `reconcile_marks_mode()`, `prepare_run_marks()`: the marks-mode rules, pure and unit-tested

Notes:
The `CleaningTool` panel entry points (`draw_ui`, `draw_main_panel` and its pinned
`draw_main_panel_top` / `draw_main_panel_bottom`) stay here as short dispatchers; the section
helpers they call (engine picker, brush, layers, mask generation and actions, the
`draw_host_actions` «Обработать» section) live in the sibling `host_panels.rs`, which is why the
fields and helpers those read are `pub(super)`: nothing else in the framework touches them. NOTHING here decodes an image on the GUI thread: the source region is produced by
the shared region loader worker of `base.rs` (`spawn_region_loader_thread`, reused rather than
copied, D10/D14), and the engine runs its own workers. Input (D5, `crate::input`): the host
publishes `REGION_FRAME` + `BRUSH_ACTIVE` and never the editor-window context, so the canvas zoom
and the clean-overlay undo stay on for the whole session; while the frame is up its own
`cleaning.frame.undo_stroke` (Ctrl+Z) shadows the clean-overlay undo. The frame takes its gestures
from its own `Response`s (`frame.rs`); `apply_input` runs the brush-size actions on the brush in
use and the stroke undo. The canvas never sees a press over the frame: the frame's `Area` occludes
the canvas view for the router.

Contracts (the pass order and the panel split are in `MODULE_README.md`, "The generic host"):
- Only the spec differs between hosted tools: `tool_id`, `title`, `log_tag`, both id salts,
  `catalog` and `postprocess` (file, legacy files, section salt). A salt and a post-process file
  are unique per tool (two tools sharing one share stored widget state) and frozen once shipped.
- What is pushed when: mask layers on construction (engine 0) and on `select_engine` ONLY (a
  declaration of another count is refused on a locked frame); `constraints()` and
  `allows_empty_mask()` every frame (`push_engine_rules`, free because `set_constraints` only
  re-validates); the backend / Torch flags and the rectangle every frame after the pass.
  `set_region` carries `geometry_settled` = `!drag_active()`: an engine may DISPLAY an unsettled
  rectangle but must not start work off it. The engine is polled every frame, panel visible or
  not (`poll` drains its channels and runs its settings saver; a test pins it).
- Main panel: `RunOptionsCtx::mask_painted` is `!MaskStack::is_empty()` (marks never count);
  `RunOptionsCtx::marks_reference` is "marks drawn AND the mode in force is «Отдельный
  референс»", i.e. exactly when `prepare_run_marks` would build `RunMarks::Reference`.
  `draw_parameters` gets a `ParametersCtx` (`parameters_ctx`: marks drawn, mode in force, marks
  colour, the `cleaning.frame.marks_rect` label from `CleaningLabels::frame_marks_rect`); its
  `ParametersRequest` is applied right after the draw (`apply_parameters_request`): a mode outside
  the engine's `marks_support()` is refused and logged, a colour first cancels a pending
  eyedropper sampling; neither is persisted.
- The host owns the marks mode and packages the marks: `select_engine` sets the new engine's
  preferred mode, the per-frame re-read moves an unsupported mode to the preferred one (logged),
  otherwise the user's choice stands. `prepare_run_marks`: nothing drawn -> region unchanged and
  `RunMarks::None`; Overlay -> composited over the region; Reference -> region unchanged plus a
  composited copy; Layer -> region unchanged plus the straight-alpha layer. An engine never
  composites. Marks colour presets are the shipped palette, not persisted; an eyedropper sampling
  is cancelled whenever the selector is not drawn (mask mode, hidden panel, deactivation).
- Marks are instructions, never content: after an Overlay run `accept_result` restores every
  marked pixel the engine handed back UNTOUCHED (`restore_untouched_marked_pixels`); a pixel the
  engine changed is its answer and is kept.
- Apply validates the size and refuses (D7): `check_result_fits` rejects a wrong size or an
  out-of-overlay rectangle before `replace_overlay_region_px` could rescale or clip; the same check
  runs on the engine's answer (`accept_result`) and on the loaded region (`hand_region_to_engine`).
  Never relax any of them into a rescale.
- One engine-switch rule (D15): `engine_switch_refusal` over the pure `switch_refusal`, read by
  every picker button (its refusal as the disabled tooltip) and by `select_engine` (refuses,
  logs). In order: `Processing` refuses (a run, a sequence gap, a landing derivation, a mask
  generation or its load: only the selected engine is polled and cancelled;
  `engine_switch_busy_hint`); then the selected engine's `switch_block_reason()`; then, on a frame
  that is not `Free`, a target with ANOTHER mask-layer count (`engine_switch_layers_hint`).
  `ResultPending` is allowed. An equal-count switch keeps layers, undo, marks and the marks brush;
  the marks mode moves to the new engine's preferred one (every `MarksSupport` holds it, so marks
  are never dropped). Every catalog engine declares one layer today
  (`every_catalog_engine_declares_one_mask_layer` in `../ai_editor/`). A switch never resizes the
  frame: a refused rectangle turns red and the main panel spells the rules out
  (`constraint_lines`, plus the nearest legal size from `snap_size` when one exists). A
  one-engine catalog draws no picker (`engine_picker_shown`); the empty-catalog error still shows.
- `AiEngine::cancel` ends the run for the host at once; an engine whose worker cannot be
  interrupted keeps it until it ends (drained in `poll`, answer never reported) and refuses a new
  start meanwhile through `run_block_reason` (the cloud engine does).
- Runtime gating has three levels: each engine's `ai_requirement()` (default `Torch` when
  `requires_torch()`; FLUX answers `TorchOrSdcpp`); the tool button's requirement is their UNION
  (`catalog_requirement`: met as soon as one engine is; `None` for an empty catalog, a
  runtime-free engine or a mix no single `AiRequirement` expresses); the picker draws each engine
  as an `AiButton` with strict `AiCaps`, and a selected engine whose runtime goes away stays
  selected. The SELECTED configuration is enforced at «Обработать» by `run_block_reason()` (the
  engine's own reason, then `requires_torch()` against the pushed flag,
  `cleaning.region_edit.torch_required_error`), read by the button AND `start_run`.
- `AiEngine::on_selected` fires on user events only (`select_engine`, `CleaningTool::activate`)
  with the strict `AiCaps` of that moment, never per frame; an engine whose settings still load
  defers the decision until they land.
- Mask generation belongs to the host, the mask's MEANING to the engine. The block is drawn for
  every engine; `../mask_generation.rs` owns sources, rules, worker and validation. A generated
  mask enters the SELECTED layer through `MaskStack::set_active_from_alpha` (one undo step) and is
  refused, never rescaled, on a size mismatch. `mask_generation_block_reason` is read by the button
  AND the click; a detection locks the frame for its whole duration and `cancel_run` drops its
  receiver; it starts through the `spawn_detection` field (`MaskGenerationSpawner`) so tests stub
  the real detector.
- The loader has one slot for both purposes: a stale load answer is dropped on its job id, and
  `PendingLoad::purpose` says run or detection. A missing clean overlay is `None`, never a
  fabricated chunk; once an overlay exists, a failed or wrong-size capture is a `CaptureError`
  with a user message and a log.
- `report_error` shows a localized sentence and logs `"{log_tag} {text} | {detail}"`; a technical
  reason never enters a translated string.
- GUI-thread work of a job is bounded: capturing the in-memory overlay chunk at start, at most ONE
  per-pixel pass at hand-off when marks are drawn (`prepare_run_marks`), one region copy for a
  raw-answer engine (`RunCapture`), the same order of work once on accept. They stay here because
  moving them into the shared loader would widen `base.rs`'s `RegionLoadRequest` for every tool.
  The post-process runs on its own worker; the GUI thread only re-uploads each finished derivation
  (`replace_image` shares the pixels), up to once per frame while a dial is dragged.
- `t!` keys: the host's own under `cleaning.tools.area_editor.*`; the frame vocabulary it repeats
  is `cleaning.region_frame.*` (`button.*`, `status.result_settling`), the brush-size label
  `cleaning.common.size_label`, generation-block keys `cleaning.mask_editor.*`, the dock caption
  `cleaning.tab.area_editor_tab`.
Design and the decisions behind it: `dev-docs/region_edit_v2_plan.md` (§13).
*/

use super::engine::{
    AiEngine, EnginePoll, EngineRunRequest, MarksMode, MarksSupport, ParametersRequest, RawRegionResult, RunMarks, RunOptionsCtx, composite_marks_over,
};
use super::frame::{FrameHost, FrameLock, RegionFrame, page_source_size};
use super::geometry::FrameConstraints;
use super::layers::{Lineage, ResultLayer};
use super::postprocess::{Derived, PendingRaw, PostprocessFailure, RawSource, RunCapture};
use super::postprocess_section::PostprocessAttention;
use super::postprocess_store::{PostprocessStore, PostprocessStoreSpec};
use super::variants::{RunKeeps, RunSequence, SequenceInput, Variant, VariantPick, VariantStore, next_run_bytes, normalize_variant_count, resolve_actions, run_fits_budget};
use crate::tools::base::{
    CleaningTool, RegionLoadRequest, RegionLoadResult, capture_overlay_chunk, overlay_rect_to_scene_rect,
    spawn_region_loader_thread,
};
use crate::tools::mask_generation::{self, GeneratedMask, MaskGenerationJob, MaskGenerationPoll, MaskGenerationSpawner, MaskGenerationState};
use crate::input::{self, CleaningLabels};
use ms_input::{ContextId, InputFrame};
use ms_canvas::{CanvasView, OverlayRectPx};
use ms_memory::{MemoryBudget, MemoryProfile};
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_project::ProjectData;
use ms_region_postprocess::PostprocessSettings;
use ms_widgets::{AiCaps, AiRequirement, ColorPresets, PresetDefaults, ViewportColorSelector};
use eframe::egui;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, TryLockError};
use std::thread::JoinHandle;
use web_time::Instant;

/// Size requirements a frame carries while NO engine could be selected.
///
/// Reachable only when the spec's catalog returns no engine, which is a build mistake rather
/// than a runtime state — the constructor logs it. The values impose nothing, so the frame
/// stays grey and «Обработать» is refused for want of an engine, not for its size.
const NO_ENGINE_CONSTRAINTS: FrameConstraints = FrameConstraints::UNCONSTRAINED;

/// Bytes per MiB, for the budget sentence.
const BYTES_PER_MIB: usize = 1024 * 1024;

/// What a consumer tool declares to get a `RegionEditHost` of its own.
///
/// Exactly the parts of a hosted tool that differ between tools; everything else — the frame,
/// the run and mask-generation pipelines, the apply path and both panel bodies — is the host's
/// and is shared. A consumer keeps one `static` spec and builds its tool with
/// [`RegionEditHost::new`].
#[derive(Debug)]
pub(in crate::tools) struct HostSpec {
    /// `CleaningTool::tool_id`: stable, never shown to the user.
    pub tool_id: &'static str,
    /// `CleaningTool::title`. A function rather than a key because `t!` takes only a literal
    /// key, so the consumer's function is where that literal lives.
    pub title: fn() -> &'static str,
    /// Prefix of every log line this host writes, e.g. `"[cleaning/ai_editor]"`.
    pub log_tag: &'static str,
    /// `id_salt` of the mask-generation parameter section and of its source picker.
    ///
    /// Both captions are localized, so egui would otherwise derive their persistent ids from
    /// the translated text and lose the folded state and the open popup on a language switch
    /// (`egui-docs/05-ids-and-i18n.md` §2). One host instance draws each control once, so a
    /// constant per tool is enough — and it must differ BETWEEN tools, or two hosted tools
    /// would share one folded state. Changing a tool's value loses its stored state.
    pub mask_generation_section_salt: &'static str,
    pub mask_source_picker_salt: &'static str,
    /// Builds the tool's engines, in picker order; the engine at index 0 is selected on
    /// creation. Called once per host: engines hold live channels and worker state.
    pub catalog: fn() -> Vec<Box<dyn AiEngine>>,
    /// The tool's «Постобработка» settings: its own file, the legacy files it adopts once, and
    /// the frozen id salt of its section. Unique per tool, like the salts above.
    pub postprocess: PostprocessStoreSpec,
}

/// Why a pending result could not be merged into the clean overlay.
///
/// Both variants exist because `CanvasView::replace_overlay_region_px` would otherwise
/// SUCCEED at something wrong: it nearest-rescales a chunk of the wrong size into the target
/// and clips a target that leaves the overlay, in both cases overwriting alpha wholesale
/// (D7). The tool refuses instead of letting either happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum ApplyError {
    /// The result does not have exactly the frame's size.
    #[error("the result is {result_w}x{result_h}, the frame region is {region_w}x{region_h}")]
    SizeMismatch {
        result_w: usize,
        result_h: usize,
        region_w: usize,
        region_h: usize,
    },
    /// The frame rectangle does not lie inside the page's clean overlay.
    #[error("the region {x};{y} {w}x{h} does not fit the {overlay_w}x{overlay_h} overlay")]
    OutOfBounds {
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        overlay_w: usize,
        overlay_h: usize,
    },
}

/// Whether `result_size` may be written into `rect` of an overlay of `overlay_size`.
///
/// `overlay_size` is `None` while the page has no clean overlay allocated yet; the write then
/// creates one at the page size and the bounds check has nothing to compare against, so only
/// the size equality is enforced.
///
/// # Errors
/// [`ApplyError::SizeMismatch`] when the result is not exactly the region size, and
/// [`ApplyError::OutOfBounds`] when the region leaves the existing overlay.
fn check_result_fits(
    result_size: [usize; 2],
    rect: OverlayRectPx,
    overlay_size: Option<[usize; 2]>,
) -> Result<(), ApplyError> {
    if result_size != [rect.w, rect.h] {
        return Err(ApplyError::SizeMismatch {
            result_w: result_size[0],
            result_h: result_size[1],
            region_w: rect.w,
            region_h: rect.h,
        });
    }
    if let Some([overlay_w, overlay_h]) = overlay_size
        && (rect.x.saturating_add(rect.w) > overlay_w || rect.y.saturating_add(rect.h) > overlay_h)
    {
        return Err(ApplyError::OutOfBounds {
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
            overlay_w,
            overlay_h,
        });
    }
    Ok(())
}

/// Why the clean-overlay pixels under the frame could not be captured.
///
/// A capture failure is a real error, never a silent fallback: a page whose clean overlay is
/// not allocated at all simply HAS no clean pixels, and the loader composites nothing over the
/// page crop for it. Every other outcome would mean handing the engine a region that does not
/// show what the user is looking at, unnoticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum CaptureError {
    /// The page is not laid out, or the region does not map onto its overlay.
    #[error("page {page} is not laid out, or the region {x};{y} {w}x{h} does not map onto its overlay")]
    NotMapped {
        page: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    },
    /// The captured chunk does not cover the region exactly.
    #[error("page {page}: the captured chunk is {chunk_w}x{chunk_h}, the region {x};{y} is {w}x{h}")]
    ChunkSize {
        page: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        chunk_w: usize,
        chunk_h: usize,
    },
}

/// The marks mode to use under `support`: `current` while the engine supports it, otherwise
/// the engine's preferred mode.
///
/// The per-frame half of the auto-switch rule (`select_engine` sets the preferred mode
/// outright): the user's choice stands as long as it stays legal, and an engine that stops
/// accepting it — a different API model picked in its own panel — moves it to its preference
/// rather than leaving a mode the run cannot honour.
#[must_use]
pub(super) fn reconcile_marks_mode(current: MarksMode, support: MarksSupport) -> MarksMode {
    if support.supports(current) { current } else { support.preferred() }
}

/// Whether a run under `mode` composites the marks INTO the region it sends: the one fact behind
/// `prepare_run_marks`' overlay branch, what such a run keeps, and what the budget charges for it.
/// `mode` is the mode in force (`reconcile_marks_mode`).
#[must_use]
fn marks_composited_into_region(mode: MarksMode, marks_empty: bool) -> bool {
    mode == MarksMode::OverlayOnRegion && !marks_empty
}

/// Why the marks could not be packaged for a run. Each is a broken internal invariant (the
/// marks layer always has the frame's size), reported rather than papered over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
enum MarksError {
    /// The marks layer does not hold `4 * w * h` bytes for the region.
    #[error("the marks layer holds {len} bytes, a {w}x{h} region needs {expected}")]
    Shape { len: usize, w: usize, h: usize, expected: usize },
}

/// Packages the marks for one run: the region the engine edits and what travels beside it.
///
/// - nothing drawn (`marks_empty`): the region unchanged and `RunMarks::None`, whatever `mode`;
/// - `OverlayOnRegion`: the marks composited onto the region ("over", straight alpha), and
///   `RunMarks::None`;
/// - `SeparateReference`: the region unchanged, and a composited copy as `RunMarks::Reference`;
/// - `TransparentLayer`: the region unchanged, and the marks alone as `RunMarks::Layer`.
///
/// `mode` must already be one the engine supports (`reconcile_marks_mode`). `marks_rgba` is the
/// frame's straight-alpha marks layer, 4 bytes per region pixel.
///
/// # Errors
/// [`MarksError::Shape`] when `marks_rgba` is not exactly the region's size, so a layer of
/// another shape is never stretched over the picture.
fn prepare_run_marks(mode: MarksMode, region: egui::ColorImage, marks_rgba: &[u8], marks_empty: bool) -> Result<(egui::ColorImage, RunMarks), MarksError> {
    if marks_empty {
        return Ok((region, RunMarks::None));
    }
    let [w, h] = region.size;
    let shape = MarksError::Shape { len: marks_rgba.len(), w, h, expected: w.saturating_mul(h).saturating_mul(4) };
    match mode {
        MarksMode::OverlayOnRegion => {
            let composited = composite_marks_over(&region, marks_rgba).ok_or(shape)?;
            Ok((composited, RunMarks::None))
        }
        MarksMode::SeparateReference => {
            let reference = composite_marks_over(&region, marks_rgba).ok_or(shape)?;
            Ok((region, RunMarks::Reference(reference)))
        }
        MarksMode::TransparentLayer => {
            let (Ok(w32), Ok(h32)) = (u32::try_from(w), u32::try_from(h)) else {
                return Err(shape);
            };
            let layer = image::RgbaImage::from_raw(w32, h32, marks_rgba.to_vec())
                .filter(|layer| layer.as_raw().len() == marks_rgba.len())
                .ok_or(shape)?;
            Ok((region, RunMarks::Layer(layer)))
        }
    }
}

/// What a run that composited the marks INTO its region keeps, so the marks can be taken back
/// out of the engine's answer (`restore_untouched_marked_pixels`).
#[derive(Debug)]
pub(super) struct MarksRestore {
    /// The region as loaded, without the marks.
    original: egui::ColorImage,
    /// The region exactly as the engine received it, marks composited.
    sent: egui::ColorImage,
}

/// Takes the user's marks back out of an engine's answer: every pixel the marks changed in the
/// SENT region (`sent != original`) that the engine returned UNTOUCHED (`result == sent`) is
/// restored to the original, unmarked pixel. Returns how many pixels were restored.
///
/// Marks are instructions, never content. An inpainting engine composites its output only
/// inside the mask and hands every other pixel back as it got it, so without this a mark drawn
/// outside the mask would be merged into the clean overlay by «Применить». A pixel the engine
/// CHANGED is kept: that is the engine's answer, whatever it replaced. A mark whose colour
/// equals the pixel under it changed nothing, so testing `sent != original` is the same as
/// testing the mark's alpha, without keeping a copy of the marks layer.
///
/// Changes nothing and returns `0` when the three images are not the same size — the caller
/// has already refused a result of the wrong size, so this is a guard, not a path.
fn restore_untouched_marked_pixels(result: &mut egui::ColorImage, original: &egui::ColorImage, sent: &egui::ColorImage) -> usize {
    if result.size != original.size || result.size != sent.size {
        return 0;
    }
    let mut restored = 0usize;
    for ((out, before), sent) in result.pixels.iter_mut().zip(&original.pixels).zip(&sent.pixels) {
        if sent != before && out == sent {
            *out = *before;
            restored += 1;
        }
    }
    restored
}

/// The fixed colour set the marks colour picker offers. Not persisted in this version: the
/// shipped palette is already a set of clearly distinct colours, which is what marks need.
#[must_use]
fn marks_color_presets() -> ColorPresets {
    ColorPresets::from_defaults(PresetDefaults::Palette)
}

/// A line the tool shows under its main panel's status line.
#[derive(Debug, Clone)]
pub(super) struct ToolMessage {
    /// Already localized text. Stored resolved because it carries run-time numbers; it is
    /// replaced on the next action, so a language switch cannot leave it stale for long.
    pub(super) text: String,
    /// Whether it reports a failure, which is the only thing that decides its colour.
    pub(super) error: bool,
}

/// What a finished region load is FOR.
///
/// Both consumers need exactly the same pixels — the page crop composited with the clean
/// overlay — and the loader is single-slot, so the purpose travels with the job instead of
/// being guessed from the tool's state when the answer lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadPurpose {
    /// The region goes to the selected engine (`hand_region_to_engine`).
    Run,
    /// The region goes to a backend mask detector (`start_mask_detection`).
    MaskGeneration,
}

/// The region-load job in flight, and what it was started for.
///
/// The rectangle is captured HERE rather than re-read from the frame when the load lands: the
/// frame is locked for the whole run, so the two cannot diverge, and carrying it makes the
/// size validation of the arriving region a comparison against the job's own contract.
#[derive(Debug, Clone, Copy)]
pub(super) struct PendingLoad {
    job_id: u64,
    page_idx: usize,
    rect: OverlayRectPx,
    purpose: LoadPurpose,
}

/// A hosted region-editing tool: an on-canvas `RegionFrame` in front of the engine catalog of
/// one [`HostSpec`].
///
/// The fields the panel bodies read are `pub(super)` because those bodies live in the sibling
/// `host_panels.rs`; no other framework file touches them.
pub struct RegionEditHost {
    /// What the consumer tool declared: its id, title, id salts, log tag and catalog.
    pub(super) spec: &'static HostSpec,
    pub(super) frame: RegionFrame,
    /// Every hosted engine, built once at construction: they hold live channels and worker
    /// state, so they are kept for the session rather than rebuilt per frame.
    pub(super) engines: Vec<Box<dyn AiEngine>>,
    /// Index into `engines` of the engine the panels and the run path address. Out of range
    /// only for an empty catalog, which every accessor treats as "no engine".
    pub(super) selected: usize,
    /// Dock-panel rects of THIS frame, handed over by the tab before `draw_overlay_ui`. They
    /// are cut out of the viewport so the frame never hides behind a panel.
    panel_rects: Vec<egui::Rect>,
    pub(super) message: Option<ToolMessage>,
    /// Last availability the tab pushed, forwarded to the selected engine every frame.
    pub(super) backend_available: bool,
    pub(super) torch_available: bool,
    /// The shared region loader (`base.rs`), reused rather than copied (D10/D14): it decodes
    /// the page off the GUI thread and composites the clean overlay over the crop.
    load_tx: Sender<Option<RegionLoadRequest>>,
    load_rx: Receiver<RegionLoadResult>,
    load_thread: Option<JoinHandle<()>>,
    next_job_id: u64,
    /// `Some` between «Обработать» and the moment the region reaches the engine. Clearing it
    /// abandons the job: the answer is then dropped on its job id.
    pub(super) pending_load: Option<PendingLoad>,
    /// Mask-generation parameters and the watermark catalog state, shared with the classic
    /// mask-inpaint editors through `crate::tools::mask_generation` — the sources, their
    /// requirement rules and the detection call have exactly one implementation.
    pub(super) mask_generation: MaskGenerationState,
    /// How a detection is started. Always `mask_generation::spawn_mask_generation` in the
    /// product; the field exists so this host's unit tests can drive `start_mask_detection`
    /// itself without the real detector, which performs a backend round trip and, for the
    /// Torch sources, a model download into the runtime data root — neither belongs in a unit
    /// test. A test must opt OUT explicitly; the default is always the real spawner.
    ///
    /// Injection rather than a `#[cfg(test)]` override inside `mask_generation.rs`: an override
    /// there would have to be reconfigurable, i.e. mutable process- or thread-global state,
    /// which this project forbids (`CLAUDE.md` §5), and it would be invisible at the call site.
    /// This field is per-instance, needs no crate feature — `ms-tab-cleaning` has none — and
    /// leaves `start_mask_detection` with ONE code path, so the test drives exactly what ships.
    spawn_detection: MaskGenerationSpawner,
    /// `Some` while a detector is running on a worker. The frame is `Processing` for as long,
    /// so its rectangle and its mask cannot move under the job. Dropping the job (cancel, host
    /// drop) stops a model download the detection runs.
    pub(super) mask_generation_rx: Option<MaskGenerationJob>,
    /// Raised by «Сгенерировать маску» in the compact panel and consumed by the next
    /// `draw_overlay_ui`. A panel body may mutate only the tool, and starting the job needs
    /// the canvas and the project — the same reason «Обработать» goes through the frame.
    pub(super) generate_mask_requested: bool,
    /// How the marks layer reaches the selected engine. Always one the engine supports: set to
    /// its preferred mode on `select_engine`, kept legal every frame by `push_engine_rules`.
    pub(super) marks_mode: MarksMode,
    /// The marks colour widget of the compact panel; it owns the eyedropper state.
    pub(super) marks_color_selector: ViewportColorSelector,
    /// The colour cells the marks picker offers (`marks_color_presets`). Edits live for the
    /// session only.
    pub(super) marks_presets: ColorPresets,
    /// Whether the compact panel drew the marks colour selector in THIS frame. Painting is
    /// suppressed for the eyedropper only then: a selector that is not drawn cannot sample or
    /// end its sampling, and must not keep the brush disabled from behind a closed panel.
    pub(super) marks_selector_drawn: bool,
    /// `Some` while a run that composited the marks into its region is in flight: what
    /// `accept_result` needs to take them back out of the answer. Dropped with the run; shared by
    /// the runs of a sequence. Never set for an engine whose answer is raw: `run_capture` covers
    /// the marks there.
    marks_restore: Option<Arc<MarksRestore>>,
    /// `Some` while a run of an engine that answers RAW pixels (`answers_raw()`) is in flight: the unmarked region (the composite base) and the marked one it was
    /// sent (the colour-match reference). Taken by `accept_raw_result`; dropped with the run.
    run_capture: Option<Arc<RunCapture>>,
    /// The ONE post-process worker: on a raw answer that has not landed yet, or on the shown
    /// variant while its derivation is wanted. A worker whose lineage is not in `variants` is
    /// LANDING: its first derivation creates the variant (`show_derived`).
    pending_raw: Option<PendingRaw>,
    /// The id of the newest raw answer, one per answer: it names that answer's variant, and a
    /// result layer uploads only a patch for a re-derivation of the SAME variant
    /// (`ResultLayer::replace_image`).
    raw_lineage: u64,
    /// The finished generation variants of the frame. Empty while the frame holds no result.
    variants: VariantStore,
    /// The «Обработать» in flight, from the moment its region load is queued until `end_run`.
    /// `None` for a mask generation, which shares the load.
    sequence: Option<RunSequence>,
    /// What `variants` may hold before a new run is refused, bytes: the memory profile's answer,
    /// re-read every frame (`push_variant_budget`).
    variant_budget_bytes: usize,
    /// Whether the poisoned-model warning of `push_variant_budget` was written: it runs per frame.
    budget_poison_logged: bool,
    /// The binding texts of the brush hints (`set_input_labels`).
    pub(super) labels: Arc<CleaningLabels>,
    /// The tool's live «Постобработка» settings, persisted to the spec's own file. Every raw
    /// variant follows them, whichever engine produced it.
    pub(super) postprocess: PostprocessStore,
    /// The «Постобработка» "look here": armed when a generation's first RAW variant lands,
    /// cleared with the variants (`discard_results`), run by the section's draw.
    pub(super) postprocess_attention: PostprocessAttention,
}

impl std::fmt::Debug for RegionEditHost {
    /// Hand-written: `Box<dyn AiEngine>` is not `Debug`, and an engine's state is pixel and
    /// channel data that would drown the frame's own fields anyway.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegionEditHost")
            .field("tool_id", &self.spec.tool_id)
            .field("frame", &self.frame)
            .field("engines", &self.engines.iter().map(|engine| engine.id()).collect::<Vec<_>>())
            .field("selected", &self.selected)
            .field("pending_load", &self.pending_load)
            .field("generating_mask", &self.mask_generation_rx.is_some())
            .finish()
    }
}

impl RegionEditHost {
    /// Builds the host of the tool `spec` describes: its engines, a frame shaped by the first of
    /// them, and its own region-loader worker (joined on drop).
    ///
    /// An empty catalog is logged and yields a host that can paint a mask but run nothing.
    #[must_use]
    pub(in crate::tools) fn new(spec: &'static HostSpec) -> Self {
        let engines = (spec.catalog)();
        let (constraints, layers, marks_mode) = match engines.first() {
            Some(engine) => (engine.constraints(), engine.mask_layers(), engine.marks_support().preferred()),
            None => {
                ms_log::runtime_log::log_error(format!(
                    "{} the engine catalog is empty: the tool can paint a mask but can run nothing",
                    spec.log_tag
                ));
                (NO_ENGINE_CONSTRAINTS, Vec::new(), MarksSupport::OVERLAY_ONLY.preferred())
            }
        };
        let (load_tx, load_rx, load_thread) = spawn_region_loader_thread();
        Self {
            spec,
            frame: RegionFrame::new(constraints, &layers),
            engines,
            selected: 0,
            panel_rects: Vec::new(),
            message: None,
            backend_available: false,
            torch_available: false,
            load_tx,
            load_rx,
            load_thread: Some(load_thread),
            next_job_id: 1,
            pending_load: None,
            mask_generation: MaskGenerationState::default(),
            spawn_detection: mask_generation::spawn_mask_generation,
            mask_generation_rx: None,
            generate_mask_requested: false,
            marks_mode,
            marks_color_selector: ViewportColorSelector::default(),
            marks_presets: marks_color_presets(),
            marks_selector_drawn: false,
            marks_restore: None,
            run_capture: None,
            pending_raw: None,
            raw_lineage: 0,
            variants: VariantStore::default(),
            sequence: None,
            variant_budget_bytes: MemoryBudget::for_profile(MemoryProfile::default()).region_variant_bytes_usize(),
            budget_poison_logged: false,
            labels: Arc::default(),
            postprocess: PostprocessStore::new(&spec.postprocess),
            postprocess_attention: PostprocessAttention::default(),
        }
    }
}

impl Drop for RegionEditHost {
    /// Stops the region loader worker. Without it the thread outlives the tool and holds the
    /// last decoded page — tens of megabytes — for the rest of the session.
    fn drop(&mut self) {
        // The worker is already gone if the send fails; there is nothing to report and nothing
        // to recover, so the error is deliberately discarded here and only here.
        let _ = self.load_tx.send(None);
        if let Some(thread) = self.load_thread.take() {
            let _ = thread.join();
        }
    }
}

impl RegionEditHost {
    /// The selected engine, or `None` when the catalog is empty.
    #[must_use]
    pub(super) fn engine(&self) -> Option<&dyn AiEngine> {
        self.engines.get(self.selected).map(AsRef::as_ref)
    }

    /// The selected engine, mutably. `None` when the catalog is empty.
    fn engine_mut(&mut self) -> Option<&mut (dyn AiEngine + 'static)> {
        self.engines.get_mut(self.selected).map(AsMut::as_mut)
    }

    /// The host facts the engine's pinned run options depend on this frame.
    ///
    /// `mask_painted` is the MASK stack's answer, never the marks': it is exactly the question
    /// «Обработать» and an engine's working mode ask (FLUX.2 klein's whole-region mode is "no
    /// mask pixel painted"), and the marks never act as a permission mask.
    ///
    /// `marks_reference` answers what `prepare_run_marks` would build: marks drawn AND the mode
    /// in force (`reconcile_marks_mode` over the engine's support) a separate reference.
    pub(super) fn run_options_ctx(&self) -> RunOptionsCtx {
        let masks = self.frame.masks();
        let mode = reconcile_marks_mode(self.marks_mode, self.marks_support());
        RunOptionsCtx { mask_painted: !masks.is_empty(), marks_reference: !masks.marks_is_empty() && mode == MarksMode::SeparateReference }
    }

    /// Why the selected engine says a switch is unsafe right now; `None` when it is free.
    ///
    /// One input of [`Self::engine_switch_refusal`], independent of the frame lock: the lock
    /// covers a run, this covers work an engine owns that no frame state describes — a model job
    /// on the FLUX klein bundle, whose progress and cancel live in that engine's panel.
    #[must_use]
    pub(super) fn switch_block_reason(&self) -> Option<String> {
        self.engine().and_then(AiEngine::switch_block_reason)
    }

    /// Why «Обработать» must refuse right now, localized; `None` when the host side allows a
    /// run (the frame's own rules are checked by the frame).
    ///
    /// ONE rule, read by the button AND by [`Self::start_run`], so a greyed-out button and a
    /// refused click cannot disagree: [`Self::engine_block_reason`], then the variant memory
    /// budget. Runs per frame, so neither half may touch a file.
    #[must_use]
    pub(super) fn run_block_reason(&self) -> Option<String> {
        self.engine_block_reason().or_else(|| self.budget_block_reason())
    }

    /// Why the selected engine cannot run now; `None` with no engine. The engine's own reason
    /// wins — it is the more specific one ("no model selected") — and only then the host's
    /// PyTorch rule: the tool button is gated on the UNION of its engines' requirements
    /// (`ai_requirement`) and an engine's picker button on what it OFFERS, so a Torch-needing
    /// configuration can still be selected and is refused here, by name.
    #[must_use]
    fn engine_block_reason(&self) -> Option<String> {
        let engine = self.engine()?;
        engine.run_block_reason().or_else(|| {
            (engine.requires_torch() && !self.torch_available)
                .then(|| tf!("cleaning.region_edit.torch_required_error", engine = engine.title()))
        })
    }

    /// Why the variants held leave no room for another run; `None` while they do.
    ///
    /// The variants are user work, so the budget refuses the next run and never drops one. The
    /// charge is what the frame's size, the engine's kind of answer and the whole count will
    /// add: a sequence is charged at its start and never checked again. With nothing held the
    /// refusal can only be the count, so the sentence names that way out.
    #[must_use]
    fn budget_block_reason(&self) -> Option<String> {
        let rect = self.frame.rect_px()?;
        let count = self.run_variant_count();
        let planned = usize::try_from(count).unwrap_or(usize::MAX);
        let held = self.variants.bytes();
        let budget = self.variant_budget_bytes;
        if run_fits_budget(held, next_run_bytes(rect.w, rect.h, self.run_keeps(), planned), budget, planned) {
            return None;
        }
        Some(if held == 0 {
            tf!("cleaning.tools.area_editor.variants_budget_count_error", count = count, budget = budget / BYTES_PER_MIB)
        } else {
            tf!("cleaning.tools.area_editor.variants_budget_error", used = held / BYTES_PER_MIB, budget = budget / BYTES_PER_MIB)
        })
    }

    /// What a run started now would keep: the same facts `hand_region_to_engine` decides by.
    #[must_use]
    fn run_keeps(&self) -> RunKeeps {
        if !self.engine().is_some_and(AiEngine::answers_raw) {
            return RunKeeps::FinalPixels;
        }
        let mode = reconcile_marks_mode(self.marks_mode, self.marks_support());
        if marks_composited_into_region(mode, self.frame.masks().marks_is_empty()) {
            RunKeeps::RawMarked
        } else {
            RunKeeps::Raw
        }
    }

    /// How many variants one «Обработать» of the selected engine runs now.
    #[must_use]
    fn run_variant_count(&self) -> u32 {
        normalize_variant_count(self.engine().map_or(1, AiEngine::variant_count))
    }

    /// Opens the sequence of the «Обработать» just queued, freezing the engine's count and
    /// naming the engine every variant of it records.
    fn open_sequence(&mut self) {
        self.sequence = Some(RunSequence::new(self.run_variant_count(), self.selected));
    }

    /// The catalog index of the engine whose run is landing: the open sequence's, or the selected
    /// one for a run without a sequence (a test's direct hand-off). The two agree, because a
    /// switch is refused while work is in flight.
    #[must_use]
    fn run_engine(&self) -> usize {
        self.sequence.as_ref().map_or(self.selected, RunSequence::engine)
    }

    /// The title of catalog engine `idx`, for the variant switcher; empty for an index the
    /// catalog does not hold (it never shrinks, so this is a guard, not a path).
    #[must_use]
    fn engine_title(&self, idx: usize) -> String {
        self.engines.get(idx).map(|engine| engine.title()).unwrap_or_default()
    }

    /// Re-reads the variant budget from the memory profile the clean-overlay model was told
    /// about, which follows the user's setting live. Keeps the last value with no model.
    fn push_variant_budget(&mut self, canvas: &CanvasView) {
        if let Some(model) = canvas.clean_overlays_model_handle() {
            self.read_variant_budget(&model);
        }
    }

    /// [`Self::push_variant_budget`] from `model`. Runs per frame on the GUI thread, and a worker
    /// may hold this mutex across a whole page clone (the region loader's cache store), so it
    /// never waits: a busy model keeps the last value for this frame, which is no error. A
    /// poisoned one keeps it too (logged once).
    fn read_variant_budget(&mut self, model: &Mutex<CleanOverlaysModel>) {
        let profile = match model.try_lock() {
            Ok(model) => model.memory_profile(),
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(error)) => {
                if !std::mem::replace(&mut self.budget_poison_logged, true) {
                    ms_log::runtime_log::log_warn(format!("{} the clean-overlay model is poisoned, the variant budget stays at {} bytes: {error}", self.spec.log_tag, self.variant_budget_bytes));
                }
                return;
            }
        };
        self.variant_budget_bytes = MemoryBudget::for_profile(profile).region_variant_bytes_usize();
    }

    /// Whether the mask may still be edited: no result waits and nothing is running.
    ///
    /// Editing the mask under a pending result would make that result describe a mask that no
    /// longer exists, which is the same rule the frame applies to painting.
    #[must_use]
    pub(super) fn mask_editable(&self) -> bool {
        match self.frame.lock() {
            FrameLock::Free | FrameLock::MaskPainted => true,
            FrameLock::ResultPending | FrameLock::Processing => false,
        }
    }

    /// Records a message the main panel shows as ordinary text.
    pub(super) fn report_info(&mut self, text: String) {
        self.message = Some(ToolMessage { text, error: false });
    }

    /// Records a failure: `text` is what the user reads, `detail` is the technical
    /// reason that goes to the log alone.
    ///
    /// The two are separate on purpose. `detail` is an English `Display` of a typed error and
    /// must not leak into a message shown under a French interface, while the user-facing
    /// half must not carry indices and buffer lengths nobody outside the code can act on.
    fn report_error(&mut self, text: String, detail: &dyn std::fmt::Display) {
        ms_log::runtime_log::log_warn(format!("{} {text} | {detail}", self.spec.log_tag));
        self.message = Some(ToolMessage { text, error: true });
    }

    /// Why switching to engine `idx` must be refused now, localized; `None` while it may happen
    /// (and for the selected engine itself, which is no switch, or an index the catalog does
    /// not hold, which `select_engine` rejects on its own).
    ///
    /// THE switch rule (D15), read by every picker button (its disabled tooltip) and by
    /// [`Self::select_engine`], so a closed button and a refused click cannot disagree. The
    /// order is [`switch_refusal`]'s. What the rule protects:
    /// - work in flight (`FrameLock::Processing`: a run, a sequence between two variants, a
    ///   landing derivation, a mask generation or the region load before either) belongs to the
    ///   selected engine alone — only it is polled and cancelled — so a switch would strand it;
    /// - painted work: a target with another mask-layer count would re-create the stack, which
    ///   is legal only on a `Free` frame. An equal count keeps the masks, their undo history, the
    ///   marks and the marks brush (`RegionFrame::set_mask_layers`), so it is allowed while a
    ///   mask or marks are painted and while results are pending: the held variants stay, and
    ///   a later run of the new engine adds its generation to them.
    #[must_use]
    pub(super) fn engine_switch_refusal(&self, idx: usize) -> Option<String> {
        if idx == self.selected {
            return None;
        }
        let target_layers = self.engines.get(idx)?.mask_layers().len();
        let engine_reason = self.switch_block_reason();
        let refusal = switch_refusal(self.frame.lock(), engine_reason.is_some(), self.frame.masks().layer_count(), target_layers)?;
        Some(match refusal {
            SwitchRefusal::WorkInFlight => t!("cleaning.tools.area_editor.engine_switch_busy_hint").to_string(),
            // `engine_busy` was `engine_reason.is_some()`, so the default is never taken.
            SwitchRefusal::EngineBusy => engine_reason.unwrap_or_default(),
            SwitchRefusal::LayerCountDiffers => t!("cleaning.tools.area_editor.engine_switch_layers_hint").to_string(),
        })
    }

    /// Selects engine `idx` and re-shapes the frame around it (D15/D16).
    ///
    /// Refused, with a log line, whenever [`Self::engine_switch_refusal`] refuses: the picker
    /// closes the button in that state, and this is the same rule stated where it is
    /// enforceable — a switch must not depend on a control having been drawn this frame. An
    /// allowed switch keeps the frame's contents: the mask layers are re-tinted in place for an
    /// equal count, re-created only on a free frame for another; the held variants, the
    /// «Постобработка» settings (the host's) and the marks layer are never touched.
    ///
    /// The new constraints are applied WITHOUT resizing the frame: a rectangle the new engine
    /// refuses turns the frame red and blocks «Обработать», which is the designed way for the
    /// user to see that this engine wants a different size.
    pub(super) fn select_engine(&mut self, idx: usize) {
        if idx == self.selected || idx >= self.engines.len() {
            return;
        }
        if let Some(reason) = self.engine_switch_refusal(idx) {
            ms_log::runtime_log::log_info(format!(
                "{} engine switch {} -> {idx} refused (frame {:?}): {reason}",
                self.spec.log_tag,
                self.selected,
                self.frame.lock()
            ));
            return;
        }
        // No run can be in flight (`Processing` is refused), but a load job might have been
        // abandoned by a cancel that has not been polled yet; dropping it here keeps its answer
        // from reaching the newly selected engine.
        self.pending_load = None;
        self.selected = idx;
        self.message = None;
        let Some(engine) = self.engines.get(idx) else {
            return;
        };
        let constraints = engine.constraints();
        let layers = engine.mask_layers();
        let allows_empty = engine.allows_empty_mask();
        // A switch always starts from the new engine's own preference; the user's choice
        // under the previous engine says nothing about what this one handles best.
        self.marks_mode = engine.marks_support().preferred();
        self.frame.set_constraints(constraints);
        self.frame.set_mask_layers(&layers);
        self.frame.set_allows_empty_mask(allows_empty);
        self.notify_engine_selected();
    }

    /// Tells the selected engine the user now works with it (`AiEngine::on_selected`), with
    /// this moment's strict capability snapshot. Called on the two user events only — a picker
    /// switch and the tool's activation — never per frame.
    fn notify_engine_selected(&mut self) {
        let caps = AiCaps::current();
        if let Some(engine) = self.engines.get_mut(self.selected) {
            engine.on_selected(&caps);
        }
    }

    /// The marks modes the selected engine accepts; the default set with no engine.
    #[must_use]
    pub(super) fn marks_support(&self) -> MarksSupport {
        self.engine().map_or(MarksSupport::OVERLAY_ONLY, AiEngine::marks_support)
    }

    /// Re-reads the answers of the selected engine that may change with its own parameters —
    /// `allows_empty_mask()` and `constraints()` into the frame, `marks_support()` into the
    /// marks mode — and pushes the eyedropper's claim on the next click. Pass step 1, every frame.
    ///
    /// `set_constraints` re-validates and never resizes, so pushing an unchanged declaration
    /// every frame is free and a changed one turns a refused rectangle red. Mask layers are
    /// deliberately NOT re-pushed: a declaration of another count re-creates the stack and is
    /// refused on a locked frame, so it stays a `select_engine`-time push under the switch rule.
    fn push_engine_rules(&mut self) {
        let allows_empty = self.engine().is_some_and(AiEngine::allows_empty_mask);
        self.frame.set_allows_empty_mask(allows_empty);
        let constraints = self.engine().map_or(NO_ENGINE_CONSTRAINTS, AiEngine::constraints);
        self.frame.set_constraints(constraints);
        let support = self.marks_support();
        let mode = reconcile_marks_mode(self.marks_mode, support);
        if mode != self.marks_mode {
            ms_log::runtime_log::log_info(format!(
                "{} the engine no longer accepts marks as {:?}; switched to its preferred {:?}",
                self.spec.log_tag, self.marks_mode, mode
            ));
            self.marks_mode = mode;
        }
        // The panel body ran earlier this frame; only a selector it actually drew can hold the
        // click, and the flag is consumed so a closed panel releases the brush next frame.
        let drawn = std::mem::take(&mut self.marks_selector_drawn);
        if !drawn {
            // A selector that was not drawn (mask mode, a hidden panel) cannot finish a sampling;
            // left pending it would eat the first click after it reappears.
            self.cancel_marks_eyedropper();
        }
        let selector = &self.marks_color_selector;
        self.frame.set_painting_suppressed(drawn && (selector.eyedropper_active() || selector.primary_click_consumed_this_frame()));
    }

    /// Ends a pending marks-colour sampling, as Escape would, and puts back the colour the
    /// sampling previews overwrote. A no-op when nothing is pending.
    pub(super) fn cancel_marks_eyedropper(&mut self) {
        if let Some(color) = self.marks_color_selector.cancel_eyedropper() {
            self.frame.set_marks_color(color);
        }
    }

    /// The clean-overlay pixels under `rect` of page `page_idx`, or `None` when the page has
    /// no clean overlay allocated at all.
    ///
    /// `None` is the page's TRUE clean state, not a stand-in: the loader then composites
    /// nothing over the page crop, which is exactly right. Once an overlay EXISTS, a capture
    /// that fails or comes back the wrong size is an error — handing the engine the bare page
    /// there would hide every clean edit the user already made.
    ///
    /// # Errors
    /// [`CaptureError::NotMapped`] when the page is not laid out or the region does not map
    /// onto its overlay, and [`CaptureError::ChunkSize`] when the captured chunk is not exactly
    /// the region size.
    fn capture_clean_overlay(
        canvas: &CanvasView,
        page_idx: usize,
        rect: OverlayRectPx,
    ) -> Result<Option<egui::ColorImage>, CaptureError> {
        let not_mapped = CaptureError::NotMapped {
            page: page_idx,
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
        };
        let Some([overlay_w, overlay_h]) = canvas.overlay_size(page_idx) else {
            return Ok(None);
        };
        let page_rect = canvas.page_scene_rect(page_idx).ok_or(not_mapped)?;
        let scene_rect = overlay_rect_to_scene_rect(page_rect, overlay_w, overlay_h, rect).ok_or(not_mapped)?;
        let chunk = capture_overlay_chunk(canvas, page_idx, scene_rect).ok_or(not_mapped)?;
        if chunk.size != [rect.w, rect.h] {
            return Err(CaptureError::ChunkSize {
                page: page_idx,
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: rect.h,
                chunk_w: chunk.size[0],
                chunk_h: chunk.size[1],
            });
        }
        Ok(Some(chunk))
    }

    /// Step 1 of a run: refuses what the selected engine refuses, then queues the region load
    /// (D14) and opens the sequence, which freezes the variant count. The load mechanics
    /// themselves are [`Self::request_region`], shared with mask generation.
    fn start_run(&mut self, canvas: &CanvasView, project: &ProjectData) {
        let Some(engine) = self.engine() else {
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_engine").to_string(),
                &"the engine catalog is empty",
            );
            return;
        };
        if let Some(reason) = self.run_block_reason() {
            let detail = format!("engine {} refused the run (torch available: {})", engine.id(), self.torch_available);
            self.report_error(reason, &detail);
            return;
        }
        self.request_region(canvas, project, LoadPurpose::Run);
        if self.pending_load.is_some() {
            self.open_sequence();
        }
    }

    /// Step 1 of a mask generation: asks the loader worker for the same source region a run
    /// would get, so the detector sees the page WITH the user's clean edits (D14).
    ///
    /// Every refusal the button already encodes is restated here, where it is enforceable: a
    /// panel must not be able to start a job by having been drawn one frame late. Nothing is
    /// decoded or encoded on the GUI thread — the load is a worker and so is the detection.
    fn start_mask_generation(&mut self, canvas: &CanvasView, project: &ProjectData) {
        if let Some((text, detail)) = self.mask_generation_block_reason() {
            self.report_error(text, &detail);
            return;
        }
        self.request_region(canvas, project, LoadPurpose::MaskGeneration);
    }

    /// Why «Сгенерировать маску» must refuse right now: `(the sentence the user reads, the
    /// technical detail for the log)`, or `None` while a generation may start.
    ///
    /// ONE rule, read by both the control and the action, so a greyed-out button and a refused
    /// click can never disagree — the same pairing `switch_block_reason` gives the engine
    /// picker. The order runs most-specific first: an unplaced frame, then a job already in
    /// flight, then a frame holding work, then the source's own unavailability.
    #[must_use]
    pub(super) fn mask_generation_block_reason(&self) -> Option<(String, String)> {
        if !self.frame.is_placed() {
            return Some((
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                "the frame has no page anchor or no rectangle".to_string(),
            ));
        }
        if self.mask_generation_rx.is_some() || self.pending_load.is_some() {
            return Some((
                t!("cleaning.mask_editor.background_op_running_status").to_string(),
                "a region load or a detection is already in flight".to_string(),
            ));
        }
        if !self.mask_editable() {
            return Some((
                t!("cleaning.tools.area_editor.generate_mask_locked_hint").to_string(),
                "a result waits or the engine is running".to_string(),
            ));
        }
        let source = self.mask_generation.params.source;
        if !source.is_available(self.backend_available, self.torch_available) {
            return Some((
                mask_generation::generate_button_hover_text(source, self.backend_available, self.torch_available),
                format!("mask source {source:?} is unavailable (backend: {}, torch: {})", self.backend_available, self.torch_available),
            ));
        }
        None
    }

    /// Why «Заполнить обведённое» must refuse right now: `(the sentence the user reads, the
    /// technical detail for the log)`, or `None` while the active layer may be filled.
    ///
    /// ONE rule, read by the button's enablement and tooltips AND by
    /// [`Self::fill_enclosed_in_frame`], so a greyed-out button and a refused click cannot
    /// disagree. Most-specific first: an unplaced frame, then a frame holding work (a pending
    /// result, a run or a detection in flight: the mask then describes work already handed
    /// over), then an active layer with nothing painted that could enclose anything.
    #[must_use]
    pub(super) fn fill_enclosed_block_reason(&self) -> Option<(String, String)> {
        if !self.frame.is_placed() {
            return Some((
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                "the frame has no page anchor or no rectangle".to_string(),
            ));
        }
        if !self.mask_editable() {
            return Some((
                t!("cleaning.tools.area_editor.generate_mask_locked_hint").to_string(),
                "a result waits or work is running".to_string(),
            ));
        }
        let masks = self.frame.masks();
        if masks.layer_set_px(masks.active()) == 0 {
            return Some((
                t!("cleaning.tools.area_editor.fill_enclosed_empty_hint").to_string(),
                format!("mask layer {} is empty", masks.active()),
            ));
        }
        None
    }

    /// Performs «Заполнить обведённое»: fills what the selected mask layer fully encloses
    /// (`MaskStack::fill_enclosed_in_active`, one undo step) and reports the outcome — the
    /// filled pixel count, or a hint that a closed loop is needed when nothing was enclosed.
    ///
    /// Called straight from the compact panel, like «Отменить мазок» and «Стереть маску»: it is a
    /// mask-only edit of the tool's own frame that needs neither the canvas nor the project.
    /// It runs on the GUI thread on purpose — a single O(w*h) flood of the frame's mask (tens of
    /// milliseconds for the largest frames) after one click, the same class of work as a brush
    /// stroke. The lock follows from the layer counters, so nothing else needs notifying; a
    /// pending result cannot exist here (the block reason refuses it).
    pub(super) fn fill_enclosed_in_frame(&mut self) {
        if let Some((text, detail)) = self.fill_enclosed_block_reason() {
            self.report_error(text, &detail);
            return;
        }
        match self.frame.masks_mut().fill_enclosed_in_active() {
            Ok(0) => self.report_info(t!("cleaning.tools.area_editor.fill_enclosed_nothing_hint").to_string()),
            Ok(count) => self.report_info(tf!("cleaning.tools.area_editor.fill_enclosed_status", count = count)),
            Err(error) => self.report_error(t!("cleaning.tools.area_editor.error_fill_enclosed").to_string(), &error),
        }
    }

    /// Queues one region load for `purpose` and locks the frame for its duration.
    ///
    /// Shared by the run and by mask generation because both need the identical pixels and the
    /// identical guarantees: the frame is marked as processing immediately, so the rectangle the
    /// answer is validated against cannot move under the job. Nothing is decoded here — the GUI
    /// thread only captures the clean-overlay chunk it already has in memory.
    fn request_region(&mut self, canvas: &CanvasView, project: &ProjectData, purpose: LoadPurpose) {
        let (Some(page_idx), Some(rect)) = (self.frame.page_idx(), self.frame.rect_px()) else {
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                &"the frame has no page anchor or no rectangle",
            );
            return;
        };
        let Some(page) = project.pages.iter().find(|page| page.idx == page_idx) else {
            self.report_error(
                tf!("cleaning.tools.area_editor.error_page_missing", page = page_idx + 1),
                &format!("page {page_idx} is not in the project"),
            );
            return;
        };
        let page_path = page.path.clone();
        let Some(source_size) = page_source_size(canvas, page_idx, canvas.zoom()) else {
            self.report_error(
                tf!("cleaning.tools.area_editor.error_page_missing", page = page_idx + 1),
                &format!("page {page_idx} is not laid out, so its source size is unknown"),
            );
            return;
        };
        let overlay_chunk = match Self::capture_clean_overlay(canvas, page_idx, rect) {
            Ok(chunk) => chunk,
            Err(error) => {
                self.report_error(tf!("cleaning.tools.area_editor.error_no_overlay", page = page_idx + 1), &error);
                return;
            }
        };

        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        let request = RegionLoadRequest {
            job_id,
            page_idx,
            source_rect: rect,
            source_size,
            page_path,
            overlay_chunk,
            shared_overlays_model: canvas.clean_overlays_model_handle(),
        };
        if self.load_tx.send(Some(request)).is_err() {
            self.report_error(
                t!("cleaning.tools.area_editor.error_region_load").to_string(),
                &"the region loader worker is gone",
            );
            return;
        }
        self.pending_load = Some(PendingLoad { job_id, page_idx, rect, purpose });
        self.frame.set_processing(true);
        self.report_info(t!("cleaning.tools.area_editor.loading_region_status").to_string());
    }

    /// Step 2: drains the loader and hands a finished region to the engine.
    ///
    /// A result whose job id is not the awaited one belongs to an abandoned run and is dropped.
    /// A dead worker is reported once, against the job it stranded, rather than leaving the
    /// frame locked on a run that can never finish.
    fn poll_region_load(&mut self) {
        loop {
            match self.load_rx.try_recv() {
                Ok(result) => {
                    if self.pending_load.map(|pending| pending.job_id) != Some(result.job_id) {
                        continue;
                    }
                    let Some(pending) = self.pending_load.take() else {
                        continue;
                    };
                    match result.image {
                        Ok(region) => match pending.purpose {
                            LoadPurpose::Run => self.hand_region_to_engine(pending, region),
                            LoadPurpose::MaskGeneration => self.start_mask_detection(pending, region),
                        },
                        Err(error) => {
                            self.end_run();
                            self.report_error(t!("cleaning.tools.area_editor.error_region_load").to_string(), &error);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.pending_load.take().is_some() {
                        self.end_run();
                        self.report_error(
                            t!("cleaning.tools.area_editor.error_region_load").to_string(),
                            &"the region loader worker died with a job in flight",
                        );
                    }
                    break;
                }
            }
        }
    }

    /// Validates a loaded region against the job's rectangle and starts the engine run.
    ///
    /// Every size the trait promises an engine is checked HERE, because the loader derives its
    /// crop from the decoded FILE and a page file whose dimensions disagree with the overlay
    /// yields a region of a different size. Handing that on would make the engine refuse a
    /// request the host was supposed to guarantee.
    fn hand_region_to_engine(&mut self, pending: PendingLoad, region: egui::ColorImage) {
        let rect = pending.rect;
        let expected = [rect.w, rect.h];
        if region.size != expected {
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_region_size").to_string(),
                &format!(
                    "the loaded region is {}x{}, the frame region is {}x{}",
                    region.size[0], region.size[1], rect.w, rect.h
                ),
            );
            return;
        }
        let masks = self.frame.masks();
        let mask_bytes = rect.w.saturating_mul(rect.h);
        if masks.size() != (rect.w, rect.h) {
            let (mask_w, mask_h) = masks.size();
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_region_size").to_string(),
                &format!("the mask stack is {mask_w}x{mask_h}, the frame region is {}x{}", rect.w, rect.h),
            );
            return;
        }
        let masks: Vec<Vec<u8>> = (0..masks.layer_count()).map(|idx| masks.bytes(idx).to_vec()).collect();
        if masks.iter().any(|layer| layer.len() != mask_bytes) {
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_region_size").to_string(),
                &format!("a mask layer does not hold {mask_bytes} bytes: {:?}", masks.iter().map(Vec::len).collect::<Vec<_>>()),
            );
            return;
        }

        // The mode is legal by `push_engine_rules`; re-checked here because a run must never
        // hand an engine a form it refuses, and the fallback is logged rather than silent.
        let support = self.marks_support();
        let mode = reconcile_marks_mode(self.marks_mode, support);
        if mode != self.marks_mode {
            ms_log::runtime_log::log_warn(format!(
                "{} run requested with marks as {:?}, which the engine does not accept; sending {:?}",
                self.spec.log_tag, self.marks_mode, mode
            ));
        }
        let frame_masks = self.frame.masks();
        let marks_empty = frame_masks.marks_is_empty();
        let marked_overlay = marks_composited_into_region(mode, marks_empty);
        // Decided at hand-off and frozen for the run (`AiEngine::answers_raw`).
        let raw_answer = self.engine().is_some_and(AiEngine::answers_raw);
        // Overlay mode puts the marks INTO the picture the engine edits; the unmarked region is
        // kept so `accept_result` can take every untouched mark back out of the answer. A raw
        // answer always keeps it: it is the base the host composites the model output over.
        let original = (marked_overlay || raw_answer).then(|| region.clone());
        let (region, marks) = match prepare_run_marks(mode, region, frame_masks.marks_rgba(), marks_empty) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.end_run();
                // An internal invariant broke (the marks layer always has the frame's size): say
                // so, rather than blame the loaded region.
                self.report_error(t!("cleaning.tools.area_editor.error_marks_shape").to_string(), &error);
                return;
            }
        };
        let (restore, capture) = match original {
            Some(original) if raw_answer => (None, Some(Arc::new(RunCapture::new(original, marked_overlay.then(|| region.clone()))))),
            Some(original) => (Some(Arc::new(MarksRestore { original, sent: region.clone() })), None),
            None => (None, None),
        };
        let request = EngineRunRequest {
            page_idx: pending.page_idx,
            rect_px: rect,
            region,
            masks,
            marks,
            variant_index: 0,
        };
        // One capture per generation: the later runs reuse this very input, so they need no new
        // load, and the mask and the marks are locked or frozen here for all of them.
        if let Some(sequence) = self.sequence.as_mut().filter(|sequence| sequence.planned() > 1) {
            sequence.keep_input(SequenceInput { template: request.clone(), capture: capture.clone(), restore: restore.clone() });
        }
        if self.start_engine(request, capture, restore) {
            self.report_info(t!("cleaning.tools.area_editor.run_started_status").to_string());
        }
    }

    /// Hands one prepared run to the engine and keeps what its answer will need. Returns whether
    /// it started; a refusal ends the run and says why.
    fn start_engine(&mut self, request: EngineRunRequest, capture: Option<Arc<RunCapture>>, restore: Option<Arc<MarksRestore>>) -> bool {
        let outcome = match self.engine_mut() {
            Some(engine) => engine.start(request),
            None => Err(t!("cleaning.tools.area_editor.error_no_engine").to_string()),
        };
        match outcome {
            Ok(()) => {
                self.marks_restore = restore;
                self.run_capture = capture;
                true
            }
            Err(reason) => {
                self.end_run();
                self.report_error(reason, &"the engine refused the run request");
                false
            }
        }
    }

    /// Starts the next run of a sequence when one is due. Runs after every poll, so the next
    /// variant follows a landing in the same frame; because a landing is counted only after its
    /// derivation, one landing at most exists.
    ///
    /// The engine's gate is asked again and a refusal stops the sequence: nothing closes it
    /// transiently between two runs, so waiting would be waiting for the user. The budget is not
    /// asked, the whole sequence was charged at its start.
    fn advance_sequence(&mut self) {
        if !self.sequence.as_ref().is_some_and(RunSequence::next_due) {
            return;
        }
        if let Some(reason) = self.engine_block_reason() {
            self.end_run();
            self.report_error(reason, &"the engine's gate closed between two variants");
            return;
        }
        match self.sequence.as_mut().and_then(RunSequence::next_request) {
            Some(SequenceInput { template, capture, restore }) => {
                self.start_engine(template, capture, restore);
            }
            None => self.end_run(),
        }
    }

    /// The one way a run ends, whatever ended it: closes the generation at what landed (Y
    /// shrinks to it), forgets the sequence and releases the frame. No generation is touched
    /// when nothing of this run landed.
    fn end_run(&mut self) {
        if self.sequence.take().is_some_and(|sequence| sequence.landed() > 0) {
            self.variants.seal_last();
        }
        self.frame.set_processing(false);
    }

    /// Step 2 of a mask generation: hands the loaded region to the detector worker.
    ///
    /// The frame stays `Processing` across the handover, so the mask cannot be painted and no
    /// run can start while a detector is about to overwrite the active layer. The worker is
    /// started through `self.spawn_detection`, which is the real spawner everywhere except in
    /// this module's own tests.
    fn start_mask_detection(&mut self, pending: PendingLoad, region: egui::ColorImage) {
        let rect = pending.rect;
        if region.size != [rect.w, rect.h] {
            self.frame.set_processing(false);
            self.report_error(
                t!("cleaning.tools.area_editor.error_region_size").to_string(),
                &format!(
                    "the loaded region is {}x{}, the frame region is {}x{}",
                    region.size[0], region.size[1], rect.w, rect.h
                ),
            );
            return;
        }
        let params = self.mask_generation.params;
        // Through the stored spawner, never `mask_generation::spawn_mask_generation` by name:
        // the indirection is this host's only test seam for the detection (see the field).
        self.mask_generation_rx = Some((self.spawn_detection)(
            region,
            params,
            Arc::clone(&self.mask_generation.watermark_progress),
        ));
        self.report_info(t!("cleaning.mask_editor.generating_mask_status").to_string());
    }

    /// Step 3 of a mask generation: drains the detector and writes its answer into the frame.
    ///
    /// Runs every frame, panel visible or not — the same rule the engine poll follows: a panel
    /// the user closed mid-detection must not strand the job. A running detector repaints, so
    /// the streaming watermark progress bar advances without any input.
    fn poll_mask_generation(&mut self, ctx: &egui::Context) {
        match mask_generation::poll_mask_generation(&mut self.mask_generation_rx) {
            MaskGenerationPoll::Idle => {}
            MaskGenerationPoll::Running => ctx.request_repaint(),
            MaskGenerationPoll::Done(mask) => self.accept_generated_mask(mask),
            MaskGenerationPoll::Failed(text) => {
                self.frame.set_processing(false);
                self.report_error(text, &"the mask-generation worker reported a failure");
            }
        }
    }

    /// Writes a finished detection into the SELECTED mask layer of the frame's stack.
    ///
    /// It goes through `MaskStack::set_active_from_alpha`, which snapshots the layer first, so
    /// the whole generated mask is one undo step and erases exactly like a brush stroke — the
    /// host never touches a layer's pixels itself. Which layer receives it is the user's
    /// choice in the layer picker, and what the mask MEANS there is the engine's business: the
    /// detector only marks the text or the watermark it found.
    ///
    /// A mask whose size is not exactly the frame rectangle is REFUSED rather than rescaled,
    /// for the same reason a result is (D7): the stack and the region share one stride.
    fn accept_generated_mask(&mut self, mask: GeneratedMask) {
        self.frame.set_processing(false);
        let Some(rect) = self.frame.rect_px() else {
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                &"a generated mask arrived for a frame that has no rectangle",
            );
            return;
        };
        let size = mask.size();
        if size != [rect.w, rect.h] {
            self.report_error(
                tf!("cleaning.mask_editor.mask_gen_size_error", mask_w = size[0], mask_h = size[1], expected_w = rect.w, expected_h = rect.h),
                &"the detector answered about a region of a different size",
            );
            return;
        }
        let (stack_w, stack_h) = self.frame.masks().size();
        if !self.frame.masks_mut().set_active_from_alpha(mask.alpha()) {
            self.report_error(
                tf!("cleaning.mask_editor.mask_gen_size_error", mask_w = size[0], mask_h = size[1], expected_w = stack_w, expected_h = stack_h),
                &format!("the mask stack is {stack_w}x{stack_h} and refused a {}x{} mask", size[0], size[1]),
            );
            return;
        }
        self.report_info(t!("cleaning.mask_editor.mask_generated_status").to_string());
    }

    /// Step 3: polls the selected engine and turns a terminal answer into frame state.
    ///
    /// Runs EVERY frame, panel visible or not: an engine drains its channels here, so skipping
    /// it would strand a finished run — and, for FLUX.2 klein, would also stop the settings
    /// saver that runs inside `poll`, silently losing model paths and prompts.
    fn poll_engine(&mut self, ctx: &egui::Context) {
        let Some(engine) = self.engine_mut() else {
            return;
        };
        let poll = engine.poll(ctx);
        match poll {
            // A run that is still going, or none at all: the frame's own lock already says so.
            EnginePoll::Idle | EnginePoll::Running => {}
            EnginePoll::Done(image) => {
                if self.run_capture.take().is_some() {
                    // The engine said at hand-off that it answers raw pixels and then answered
                    // final ones: whichever half is wrong, the host cannot tell which picture it
                    // got, so the answer is refused rather than shown.
                    self.end_run();
                    self.report_error(
                        t!("cleaning.tools.area_editor.error_postprocess").to_string(),
                        &"contract violation: an engine that answers raw pixels answered final pixels (Done)",
                    );
                    return;
                }
                self.accept_result(ctx, image);
            }
            EnginePoll::DoneRaw(raw) => self.accept_raw_result(ctx, raw),
            EnginePoll::Failed(reason) => {
                self.marks_restore = None;
                self.run_capture = None;
                self.end_run();
                self.report_error(reason, &"the engine reported a failed run");
            }
        }
    }

    /// Stores a finished run as a new variant of the frame, or refuses it on size (D7).
    ///
    /// The check is against the frame's CURRENT rectangle, which is the one the run started
    /// with — the frame is locked for the whole run — so a mismatch means the engine answered
    /// about something else and the result must not be applied anywhere.
    ///
    /// A run that composited the marks into its region gets them taken back out first
    /// (`restore_untouched_marked_pixels`): marks are instructions, never content.
    fn accept_result(&mut self, ctx: &egui::Context, mut image: egui::ColorImage) {
        let restore = self.marks_restore.take();
        let Some(rect) = self.frame.rect_px() else {
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                &"a result arrived for a frame that has no rectangle",
            );
            return;
        };
        if image.size != [rect.w, rect.h] {
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_size_mismatch").to_string(),
                &format!(
                    "the engine answered {}x{}, the frame region is {}x{}",
                    image.size[0], image.size[1], rect.w, rect.h
                ),
            );
            return;
        }
        if let Some(restore) = restore {
            let restored = restore_untouched_marked_pixels(&mut image, &restore.original, &restore.sent);
            ms_log::runtime_log::log_info(format!(
                "{} took the marks back out of the result: {restored} untouched marked pixel(s) restored",
                self.spec.log_tag
            ));
        }
        let engine = self.run_engine();
        self.land_variant(ctx, Variant::final_pixels(Arc::new(image), engine));
    }

    /// The end of every successful run. The first variant of a sequence opens a generation with
    /// its planned Y, and the frame jumps to it; a later one joins that generation and the frame
    /// stays where the user is. Then the sequence goes on (`advance_sequence`), the frame still
    /// `Processing`, or the run ends. Generation numbers come from here, so a run that never
    /// gets here consumes none. A generation whose first variant is RAW arms the «Постобработка»
    /// attention, once per generation (`postprocess_section.rs`); final pixels never do.
    ///
    /// Shown first and stored second: a refusal (a size other than the shown result's, which
    /// the locked rectangle and the D7 checks rule out) leaves the store and the frame agreeing.
    /// Repaints: the pass of this frame already ran, and the row and the hitbox change.
    fn land_variant(&mut self, ctx: &egui::Context, variant: Variant) {
        let planned = self.sequence.as_ref().map_or(1, RunSequence::planned);
        if self.sequence.as_ref().is_none_or(RunSequence::is_first) {
            if !self.frame.show_result(Arc::clone(variant.image()), variant.lineage()) {
                // Nothing may stay behind as a landing worker of a variant that will never exist.
                self.pending_raw = None;
                self.end_run();
                self.report_error(
                    t!("cleaning.tools.area_editor.error_size_mismatch").to_string(),
                    &"a finished variant differs in size from the shown result",
                );
                return;
            }
            let raw = variant.raw().is_some();
            self.variants.push_generation(variant, usize::try_from(planned).unwrap_or(usize::MAX));
            if raw {
                self.postprocess_attention.trigger();
            }
        } else {
            self.variants.push_to_last(variant);
        }
        ctx.request_repaint();
        if self.sequence.as_mut().is_some_and(RunSequence::note_landed) {
            let landed = self.sequence.as_ref().map_or(1, RunSequence::landed);
            self.report_info(tf!("cleaning.tools.area_editor.variant_progress_status", n = landed, of = planned));
            return;
        }
        self.end_run();
        self.report_info(t!("cleaning.tools.area_editor.result_ready_status").to_string());
    }

    /// Starts the post-process of a RAW answer (D7 size check first). The frame stays
    /// `Processing` until the first derivation lands in `poll_postprocess`, which only then
    /// creates the variant — so a slow first derivation reads as part of the run and can be
    /// cancelled like one. A worker busy on a stored variant is replaced: the landing goes
    /// first, and `reconcile_postprocess` starts over for whatever is stale after it.
    ///
    /// Refused, with a log, when the run kept no capture (the engine did not answer
    /// `answers_raw()` at hand-off): the engine broke the `DoneRaw` <-> `answers_raw` pairing.
    /// The settings are the host's own (`PostprocessStore`), so there is always a value.
    fn accept_raw_result(&mut self, ctx: &egui::Context, raw: RawRegionResult) {
        let capture = self.run_capture.take();
        self.marks_restore = None;
        let refuse = |host: &mut Self, detail: &dyn std::fmt::Display| {
            host.end_run();
            host.report_error(t!("cleaning.tools.area_editor.error_postprocess").to_string(), detail);
        };
        let Some(rect) = self.frame.rect_px() else {
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                &"a raw result arrived for a frame that has no rectangle",
            );
            return;
        };
        if raw.image.size != [rect.w, rect.h] {
            self.end_run();
            self.report_error(
                t!("cleaning.tools.area_editor.error_size_mismatch").to_string(),
                &format!(
                    "the engine answered {}x{} raw, the frame region is {}x{}",
                    raw.image.size[0], raw.image.size[1], rect.w, rect.h
                ),
            );
            return;
        }
        let Some(capture) = capture else {
            refuse(self, &"contract violation: a raw answer (DoneRaw) for a run that kept no capture");
            return;
        };
        let settings = self.live_postprocess();
        self.raw_lineage = self.raw_lineage.wrapping_add(1);
        match PendingRaw::start(ctx, Arc::new(RawSource::new(capture, raw)), settings, self.spec.log_tag, self.raw_lineage) {
            Ok(pending) => self.pending_raw = Some(pending),
            Err(error) => refuse(self, &error),
        }
    }

    /// The request half of the post-process drive, run BEFORE the frame pass: see
    /// [`Self::reconcile_postprocess`]. Running it before the pass is what keeps an apply clicked
    /// in the same frame as a settings change from merging the previous settings' image: the
    /// pass folds a queued apply, and draws its own button, against `buttons()`, which reads the
    /// settling flag. `processing` is never touched for a re-derivation.
    fn request_postprocess(&mut self, ctx: &egui::Context) {
        self.reconcile_postprocess(ctx);
    }

    /// Whether the worker is on a raw answer no variant exists for yet.
    #[must_use]
    fn landing_worker(&self) -> bool {
        self.pending_raw.as_ref().is_some_and(|pending| self.variants.index_of(pending.lineage()).is_none())
    }

    /// The tool's live post-process settings (normalized), whichever engine is selected: every
    /// raw variant follows them.
    #[must_use]
    fn live_postprocess(&self) -> PostprocessSettings {
        self.postprocess.settings()
    }

    /// Whether the «Постобработка» section is drawn under the engine's parameters: the selected
    /// engine answers raw pixels, or the shown variant is a raw one (it follows the settings
    /// whichever engine is selected now).
    #[must_use]
    pub(super) fn postprocess_section_shown(&self) -> bool {
        self.engine().is_some_and(AiEngine::answers_raw) || self.variants.shown().is_some_and(|variant| variant.raw().is_some())
    }

    /// Whether the shown variant no longer describes the live settings. The frame's settling
    /// flag; a fact of the store, so it turns true in the very call a dial or a pick changes it.
    #[must_use]
    fn shown_stale(&self) -> bool {
        let live = self.live_postprocess().effective();
        self.variants.shown().is_some_and(|variant| variant.stale(live))
    }

    /// Points the one worker at what needs it, and tells the frame whether the shown variant
    /// settles. Cheap; run every frame and right after a pick.
    ///
    /// A landing worker keeps its answer and follows the live settings: at most one landing
    /// exists, and it outranks any re-derivation. Otherwise the worker belongs to the shown
    /// variant: one on another variant is dropped, and a stale shown variant with no worker gets
    /// one. A variant that cannot get one stops following the settings, as a failed
    /// re-derivation does.
    fn reconcile_postprocess(&mut self, ctx: &egui::Context) {
        let live = self.live_postprocess();
        if !self.landing_worker() {
            let shown = self.variants.shown().and_then(Variant::lineage);
            if self.pending_raw.as_ref().is_some_and(|pending| Some(pending.lineage()) != shown) {
                self.pending_raw = None;
            }
        }
        if let Some(pending) = self.pending_raw.as_mut() {
            pending.request(live);
        }
        if self.pending_raw.is_none() && self.shown_stale() {
            self.start_shown_worker(ctx, live);
        }
        self.frame.set_result_settling(self.shown_stale());
    }

    /// Starts the worker on the shown variant. Only for a raw variant, `shown_stale` holds.
    fn start_shown_worker(&mut self, ctx: &egui::Context, settings: PostprocessSettings) {
        let Some(index) = self.variants.shown_index() else {
            return;
        };
        let target = self.variants.shown().and_then(|variant| Some((Arc::clone(variant.raw()?), variant.lineage()?)));
        let Some((source, lineage)) = target else {
            return;
        };
        match PendingRaw::start(ctx, source, settings, self.spec.log_tag, lineage) {
            Ok(pending) => self.pending_raw = Some(pending),
            Err(error) => {
                self.variants.make_final(index);
                self.report_postprocess_error(&error);
            }
        }
    }

    /// The poll half of the post-process drive (pass step 5, after `poll_engine`): takes the
    /// worker's answer and updates the frame's settling flag (a raw answer that landed this
    /// frame starts its derivation here).
    ///
    /// The first derivation of a raw answer creates its variant; a later one replaces the shown
    /// pixels in place. A failure is logged and shown: on a landing it releases the frame with
    /// nothing added, on a stored variant it leaves that variant final with its last good image
    /// (no further re-derivation), so «Применить» is never left closed for good.
    ///
    /// No repaint is scheduled here: the worker wakes the GUI after every answer and when it
    /// exits (`postprocess.rs`), so a landed derivation is polled on the very next frame.
    fn poll_postprocess(&mut self, ctx: &egui::Context) {
        match self.pending_raw.as_mut().and_then(PendingRaw::poll) {
            None => {}
            Some(Ok(derived)) => self.show_derived(ctx, derived),
            Some(Err(error)) => self.fail_postprocess(&error),
        }
        self.frame.set_result_settling(self.shown_stale());
    }

    /// Takes a finished derivation: a landing creates its variant (`land_variant`), a stored
    /// variant gets the image replaced on screen and remembers what it now describes (a patch
    /// upload, see `raw_lineage`). A worker never stays on a variant that is not shown
    /// (`reconcile_postprocess`), so an answer for one is logged and dropped.
    fn show_derived(&mut self, ctx: &egui::Context, derived: Derived) {
        let Some(pending) = self.pending_raw.as_ref() else {
            return;
        };
        let (lineage, effective) = (pending.lineage(), pending.effective());
        let Derived { image, patch } = derived;
        let Some(index) = self.variants.index_of(lineage) else {
            let source = pending.source();
            let engine = self.run_engine();
            self.land_variant(ctx, Variant::derived(Arc::new(image), source, effective, lineage, engine));
            return;
        };
        if self.variants.shown_index() != Some(index) {
            ms_log::runtime_log::log_warn(format!("{} dropped a derivation of variant {index}, which is not shown", self.spec.log_tag));
            return;
        }
        let size = image.size;
        if !self.frame.replace_result_image(image, Some(Lineage { id: lineage, patch })) {
            let shown = self.frame.result().map(ResultLayer::size);
            self.fail_postprocess(&PostprocessFailure::Shape(format!("a {}x{} derivation for the shown {shown:?} result", size[0], size[1])));
            return;
        }
        if let Some(image) = self.frame.result().map(ResultLayer::shared_image) {
            self.variants.record_derivation(index, image, effective);
        }
    }

    /// Reports a failed derivation of the worker and drops it. A stored variant turns final; a
    /// landing has no variant, so its run ends here, with nothing added and every earlier result
    /// kept, and a sequence stops with it. Never leaves the frame in `Processing` for a landing.
    fn fail_postprocess(&mut self, error: &PostprocessFailure) {
        let stored = self.pending_raw.take().and_then(|pending| self.variants.index_of(pending.lineage()));
        match stored {
            Some(index) => self.variants.make_final(index),
            None => self.end_run(),
        }
        self.report_postprocess_error(error);
    }

    /// The sentence of a failed derivation, with its technical reason for the log.
    fn report_postprocess_error(&mut self, error: &PostprocessFailure) {
        self.report_error(t!("cleaning.tools.area_editor.error_postprocess").to_string(), error);
    }

    /// Stops everything in flight and keeps every finished variant: the engine's run and the
    /// rest of its sequence, a mask detection, the region load that precedes either, a queued
    /// generation request and a landing derivation (its answer is unfinished work). A worker on a
    /// stored variant stays. A cancelled run cannot land later: `AiEngine::cancel` ends it for
    /// the host at once, and every engine drops that answer (its `poll` only reads the run slot
    /// the cancel emptied).
    ///
    /// Dropping `mask_generation_rx` is what cancels a detection: it stops a model download the
    /// detection runs, and the backend call itself cannot be stopped mid-call, so its answer is
    /// discarded on arrival instead of reaching a mask the user has meanwhile taken back.
    fn cancel_work(&mut self) {
        self.pending_load = None;
        self.marks_restore = None;
        self.run_capture = None;
        if self.landing_worker() {
            // Dropping it stops the post-process worker after the render in hand.
            self.pending_raw = None;
        }
        self.mask_generation_rx = None;
        self.generate_mask_requested = false;
        if let Some(engine) = self.engine_mut() {
            engine.cancel();
        }
        self.end_run();
    }

    /// Drops every finished variant, the worker with them, the frame's result, and the
    /// «Постобработка» attention that was about them.
    fn discard_results(&mut self) {
        self.postprocess_attention.clear();
        self.pending_raw = None;
        self.variants.clear();
        self.frame.set_result(None);
    }

    /// Abandons everything the frame holds besides its masks: work in flight and every variant.
    fn cancel_run(&mut self) {
        self.cancel_work();
        self.discard_results();
    }

    /// Performs a variant pick: the frame shows the variant at once, and if it is stale the
    /// worker moves to it and «Применить» closes in this same call. Nothing happens when the pick
    /// lands on the shown variant.
    fn apply_pick(&mut self, ctx: &egui::Context, pick: VariantPick) {
        let previous = self.variants.shown_index();
        if !self.variants.pick(pick) {
            return;
        }
        let Some((image, lineage)) = self.variants.shown().map(|variant| (Arc::clone(variant.image()), variant.lineage())) else {
            return;
        };
        if !self.frame.show_result(image, lineage) {
            // The label must never name a variant other than the one on screen: «Применить»
            // merges what is on screen. Every variant has the locked rectangle's size, so this
            // is a guard, not a path.
            if let Some(previous) = previous {
                self.variants.pick(VariantPick::At(previous));
            }
            self.report_error(t!("cleaning.tools.area_editor.error_size_mismatch").to_string(), &"a picked variant differs in size from the shown result");
            return;
        }
        self.reconcile_postprocess(ctx);
        ctx.request_repaint();
    }

    /// Merges the shown result into the clean overlay and releases the frame; every other
    /// variant goes with it.
    ///
    /// The size check runs FIRST and refuses rather than rescales (D7). A refusal leaves the
    /// result pending, so the user can cancel it or resize nothing and try again.
    fn apply_result(&mut self, canvas: &mut CanvasView) {
        let (Some(page_idx), Some(rect)) = (self.frame.page_idx(), self.frame.rect_px()) else {
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_frame").to_string(),
                &"the frame has no page anchor or no rectangle",
            );
            return;
        };
        if self.frame.result_settling() {
            // `FrameButtons::apply` is closed while settling, so a queued apply is already
            // dropped by the frame; restated where it is enforceable. Applying now would merge
            // an image the post-process settings no longer describe.
            ms_log::runtime_log::log_warn(format!("{} apply refused: the result is still being re-derived", self.spec.log_tag));
            self.report_info(t!("cleaning.region_frame.status.result_settling").to_string());
            return;
        }
        if self.frame.lock() == FrameLock::Processing {
            // The same restatement of `FrameButtons::apply`: `frame.reset` below would pull the
            // frame out from under the run in flight.
            ms_log::runtime_log::log_warn(format!("{} apply refused: a run is in flight", self.spec.log_tag));
            self.report_info(t!("cleaning.region_frame.status.processing").to_string());
            return;
        }
        let Some(result) = self.frame.result() else {
            self.report_error(
                t!("cleaning.tools.area_editor.error_no_result").to_string(),
                &"apply was requested with no pending result",
            );
            return;
        };
        if let Err(error) = check_result_fits(result.size(), rect, canvas.overlay_size(page_idx)) {
            self.report_error(
                t!("cleaning.tools.area_editor.error_size_mismatch").to_string(),
                &error,
            );
            return;
        }
        if !canvas.replace_overlay_region_px(page_idx, rect, result.image()) {
            self.report_error(
                tf!("cleaning.tools.area_editor.error_apply_failed", page = page_idx + 1),
                &format!("replace_overlay_region_px refused page {page_idx}, region {rect:?}"),
            );
            return;
        }
        self.release_after_apply();
        self.report_info(t!("cleaning.tools.area_editor.applied_status").to_string());
    }

    /// Everything a merged result releases: the frame's contents, every variant and the worker.
    fn release_after_apply(&mut self) {
        self.frame.reset();
        self.discard_results();
        self.run_capture = None;
    }

    /// Clears the masks a «Стереть маску» of the chrome asked for, re-checking the lock: a
    /// request folded before this frame's lock changed must not empty the mask a result or a run
    /// was made from.
    fn clear_requested_mask(&mut self) {
        if self.mask_editable() {
            self.frame.masks_mut().clear_all();
        }
    }
}

/// Why an engine switch is refused (`switch_refusal`), before it is put into words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwitchRefusal {
    /// A run, a sequence, a landing derivation, a mask generation or a region load is in flight.
    WorkInFlight,
    /// The selected engine calls a switch unsafe (`AiEngine::switch_block_reason`).
    EngineBusy,
    /// The frame holds work and the target declares another number of mask layers.
    LayerCountDiffers,
}

/// The switch rule as a pure table, in its order: work in flight first (it is the one state no
/// engine can resume), then the selected engine's own refusal, then a layer count that differs
/// on a frame that is not `Free` (re-creating a stack that holds nothing loses nothing). Every
/// other state, `ResultPending` included, allows the switch. `current_layers` is the frame's
/// mask-layer count, `target_layers` the one the target engine declares.
#[must_use]
pub(super) fn switch_refusal(lock: FrameLock, engine_busy: bool, current_layers: usize, target_layers: usize) -> Option<SwitchRefusal> {
    if lock == FrameLock::Processing {
        return Some(SwitchRefusal::WorkInFlight);
    }
    if engine_busy {
        return Some(SwitchRefusal::EngineBusy);
    }
    match lock {
        FrameLock::Free => None,
        FrameLock::MaskPainted | FrameLock::ResultPending | FrameLock::Processing => (current_layers != target_layers).then_some(SwitchRefusal::LayerCountDiffers),
    }
}

/// What a frame cancel did, which is what its status line says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelSentence {
    /// Nothing was running: the held results are gone.
    Discarded,
    /// Work in flight stopped (a run, a mask detection or the region load before either) and
    /// there was no result to keep.
    Stopped,
    /// Work in flight stopped and the finished variants stay.
    StoppedKept,
}

/// The sentence for a cancel in a frame with work in flight or not, holding a result or not.
/// The frame offers cancel only while one of the two exists (`FrameButtons::cancel`).
#[must_use]
fn cancel_sentence(work_in_flight: bool, has_result: bool) -> CancelSentence {
    match (work_in_flight, has_result) {
        (true, true) => CancelSentence::StoppedKept,
        (false, true) => CancelSentence::Discarded,
        (true | false, false) => CancelSentence::Stopped,
    }
}

/// The status line of a frame cancel.
fn cancel_status_text(sentence: CancelSentence) -> String {
    match sentence {
        CancelSentence::Discarded => t!("cleaning.tools.area_editor.cancelled_status").to_string(),
        CancelSentence::Stopped => t!("cleaning.mask_editor.processing_cancelled_status").to_string(),
        CancelSentence::StoppedKept => t!("cleaning.tools.area_editor.cancelled_run_kept_status").to_string(),
    }
}

/// The requirement of a tool hosting engines that need `requirements` (one per engine): met
/// whenever ONE engine's is. `None` — no button gate — for an empty catalog or when some engine
/// needs no local runtime. The union is expressible for the region-edit runtimes (`Torch`,
/// `Sdcpp`, `TorchOrSdcpp`: any mix of them is `TorchOrSdcpp` unless all are equal); a catalog
/// mixing in another requirement has no single `AiRequirement` that is met exactly when one
/// engine is, so the button is then not gated (`None`) and the picker and the run gate still
/// refuse per engine. Pure.
#[must_use]
fn catalog_requirement(requirements: impl IntoIterator<Item = Option<AiRequirement>>) -> Option<AiRequirement> {
    let mut union: Option<AiRequirement> = None;
    for requirement in requirements {
        let requirement = requirement?;
        union = Some(match union {
            None => requirement,
            Some(acc) if acc == requirement => acc,
            Some(acc) => match (acc, requirement) {
                (AiRequirement::Torch | AiRequirement::Sdcpp | AiRequirement::TorchOrSdcpp, AiRequirement::Torch | AiRequirement::Sdcpp | AiRequirement::TorchOrSdcpp) => AiRequirement::TorchOrSdcpp,
                (AiRequirement::Backend | AiRequirement::Torch | AiRequirement::Onnx | AiRequirement::TorchOrOnnx | AiRequirement::Sdcpp | AiRequirement::TorchOrSdcpp, _) => return None,
            },
        });
    }
    union
}

impl CleaningTool for RegionEditHost {
    fn title(&self) -> &'static str {
        (self.spec.title)()
    }

    /// The union of the catalog's engine requirements ([`catalog_requirement`]): the tool is
    /// usable as soon as ONE engine is. The tab gates the tool button on this; an engine whose
    /// own requirement is unmet is then closed in the picker, and a selected configuration that
    /// needs a missing runtime is refused at «Обработать» ([`RegionEditHost::run_block_reason`]).
    fn ai_requirement(&self) -> Option<AiRequirement> {
        catalog_requirement(self.engines.iter().map(|engine| engine.ai_requirement()))
    }

    /// Activating the tool is a user event for the selected engine too: FLUX moves itself to
    /// sd.cpp here when PyTorch is unavailable (`AiEngine::on_selected`).
    fn activate(&mut self, _canvas: &mut CanvasView) {
        self.notify_engine_selected();
    }

    /// Every engine of the catalog, not only the selected one: an engine switched away from
    /// within its save debounce still owes its last edit. Then the tool's own «Постобработка»
    /// settings.
    fn flush_settings_blocking(&mut self) {
        for engine in &mut self.engines {
            engine.flush_settings_blocking();
        }
        self.postprocess.flush_blocking();
    }

    fn deactivate(&mut self, _canvas: &mut CanvasView) {
        // The frame keeps its placement (`reset` does), but nothing it held may survive a tool
        // switch: an unapplied result would come back as a preview over a page the user has
        // meanwhile edited, and a run in flight would answer about a rectangle nobody sees.
        self.cancel_run();
        self.frame.reset();
        self.message = None;
        // The compact panel is not drawn for an inactive tool, so a pending sampling ends here.
        self.cancel_marks_eyedropper();
    }

    /// The compact part of the tool's interface, in «Выбранный инструмент» (§13.1).
    fn draw_ui(&mut self, ui: &mut egui::Ui) {
        if self.draw_engine_picker(ui) {
            ui.separator();
        }
        self.draw_brush_controls(ui);
        self.draw_layer_picker(ui);
        self.draw_mask_generation(ui);
        self.draw_mask_actions(ui);
        self.draw_marks_mode(ui);
        self.draw_mask_summary(ui);
        ui.separator();
        ui.small(t!("cleaning.tools.area_editor.main_panel_hint"));
    }

    fn wants_main_panel(&self) -> bool {
        true
    }

    /// The scrolled middle of the «Редактор области» dock panel: the selected engine's own
    /// parameters (§13.1) with the marks facts they may show (`parameters_ctx`), the marks
    /// change they asked for applied right after (`apply_parameters_request`), then — LAST, it
    /// docks at the bottom of the body — the host's «Постобработка» section while it is shown
    /// (`postprocess_section_shown`). The engine's progress is pinned above it
    /// (`draw_main_panel_top`) and the host actions under it (`draw_main_panel_bottom`), both
    /// outside the scroll.
    ///
    /// It runs inside `CanvasView::draw` and therefore mutates only the tool: every action
    /// raises a flag the frame consumes at the top of the next pass, re-checked against the
    /// frame's own enablement table.
    fn draw_main_panel(&mut self, ui: &mut egui::Ui) {
        // A clone of the `Arc`, so the binding label outlives the engine's `&mut` borrow.
        let labels = Arc::clone(&self.labels);
        let ctx = self.parameters_ctx(&labels);
        let request = match self.engine_mut() {
            Some(engine) => engine.draw_parameters(ui, ctx),
            None => {
                ui.colored_label(ui.visuals().error_fg_color, t!("cleaning.tools.area_editor.error_no_engine"));
                ParametersRequest::default()
            }
        };
        self.apply_parameters_request(request);
        if self.postprocess_section_shown() {
            self.draw_postprocess(ui);
        }
    }

    /// The pinned top of the main panel: the selected engine's own progress (D13 — the engine
    /// owns it, the host only decides where it sits). Nothing without an engine.
    fn draw_main_panel_top(&mut self, ui: &mut egui::Ui) {
        if let Some(engine) = self.engine_mut() {
            engine.draw_progress(ui);
        }
    }

    /// The pinned bottom of the main panel: the host's «Обработать» section and, under it,
    /// the engine's per-run options with the facts they depend on (`run_options_ctx`).
    fn draw_main_panel_bottom(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        self.draw_host_actions(ui);
        let ctx = self.run_options_ctx();
        if let Some(engine) = self.engine_mut() {
            engine.draw_run_options(ui, ctx);
        }
    }

    fn set_ai_backend_available(&mut self, available: bool) {
        self.backend_available = available;
    }

    fn set_ai_backend_torch_available(&mut self, available: bool) {
        self.torch_available = available;
    }

    fn set_panel_rects(&mut self, rects: &[egui::Rect]) {
        self.panel_rects.clear();
        self.panel_rects.extend_from_slice(rects);
    }

    /// The frame's whole per-frame pass, the engine's per-frame pushes, and one step of the
    /// run in flight.
    ///
    /// This is the only hook that owns the context, the canvas and the project at once, which
    /// is why the pass lives here rather than in `draw_cursor` (§10.1 of the design).
    ///
    /// The order is load-bearing:
    /// 0. the tool's «Постобработка» store is polled first: a settings load that landed is what
    ///    the post-process request below must see, and its saver runs here (the GUI is woken per
    ///    its deadline, `request_repaint_after`).
    /// 1. `allows_empty_mask` and `constraints` are read back BEFORE the pass, because the
    ///    engine may derive either from a parameter the user changed in this same frame's panel
    ///    body, which ran earlier inside `CanvasView::draw` (an engine whose model picker
    ///    decides its size rules, say). A stale copy would silently block or allow a run
    ///    (§13.5), or validate the rectangle against the previous model's rules.
    /// 2. the frame pass settles the rectangle, so the `set_region` push below carries THIS
    ///    frame's rectangle — pushing it after a run has started would look like a moved frame
    ///    to an engine that treats that as "a different image" and cancels the run.
    /// 3. the outcome is acted on, then the load and the engine are polled, so a run started
    ///    this frame gets its first poll in the next one, never inside its own start.
    /// 4. the post-process settings are requested BEFORE the pass (`request_postprocess`) and
    ///    polled AFTER the engine poll (`poll_postprocess`): the pass must see this frame's
    ///    settling flag, and a raw answer from this frame's engine poll starts its derivation
    ///    at once.
    /// 5. the variant row is pushed BEFORE the pass, so its hitbox, rows and touch holes all
    ///    come from one answer; a pick is performed after the pass, before any apply.
    /// 6. the next variant of a sequence starts last, after everything that can land one.
    fn draw_overlay_ui(&mut self, ctx: &egui::Context, canvas: &mut CanvasView, project: &ProjectData, input: &InputFrame) {
        // First: a settings load that landed this frame is what the reconcile below must see,
        // and the store's saver runs here (woken per its own deadline).
        if let Some(wake) = self.postprocess.poll(Instant::now()) {
            ctx.request_repaint_after(wake);
        }
        self.push_engine_rules();
        self.push_variant_budget(canvas);
        // Before the pass too: a post-process change made in this frame's panel closes
        // «Применить» before the pass folds or draws an apply (see `request_postprocess`).
        self.request_postprocess(ctx);
        let row = self.variants.row(|idx| self.engine_title(idx));
        self.frame.set_variant_row(row);

        let host = FrameHost {
            panel_rects: &self.panel_rects,
            page_count: project.pages.len(),
            input,
        };
        let outcome = self.frame.update(ctx, canvas, host);

        // `drag_active()` is the frame's own answer to "is a gesture in flight?" — a move
        // drag, a resize drag or a mask stroke — and it is read AFTER the pass, so the frame
        // on which the pointer was released already reports settled. A paint stroke cannot
        // change the rectangle at all, but it is deliberately included: an engine must be
        // able to treat "settled" as "the user's hand is off the frame".
        let settled = !self.frame.drag_active();
        let (backend, torch, region) = (self.backend_available, self.torch_available, self.frame.rect_px());
        if let Some(engine) = self.engine_mut() {
            engine.set_backend_available(backend);
            engine.set_torch_available(torch);
            engine.set_region(region, settled);
        }

        if outcome.clear_mask_requested {
            self.clear_requested_mask();
        }
        // «Обработать» stands open beside «Применить» and «Отменить» while a result is held, so
        // two surfaces can ask for both in one frame: exactly the resolved ones run, in this
        // order. A pick goes before apply so its settling is in place.
        let work_in_flight = self.frame.lock() == FrameLock::Processing;
        let actions = resolve_actions(outcome, work_in_flight);
        if actions.cancel {
            // Read BEFORE the cancel changes them: what it did picks the sentence.
            let sentence = cancel_sentence(work_in_flight, self.frame.result().is_some());
            if work_in_flight {
                self.cancel_work();
            } else {
                self.cancel_run();
            }
            self.report_info(cancel_status_text(sentence));
        }
        if let Some(pick) = actions.pick {
            self.apply_pick(ctx, pick);
        }
        if actions.apply {
            self.apply_result(canvas);
        }
        if actions.process {
            self.start_run(canvas, project);
        }
        // Last of the queued actions: `cancel_work` clears the flag, so a cancel and a generate
        // clicked in the same frame resolve as the cancel.
        if self.generate_mask_requested {
            self.generate_mask_requested = false;
            self.start_mask_generation(canvas, project);
        }

        self.poll_region_load();
        self.poll_mask_generation(ctx);
        self.poll_engine(ctx);
        // After the engine poll: a raw answer that landed this frame starts its derivation now.
        self.poll_postprocess(ctx);
        // Last: a landing of this frame, from either poll above, starts the next variant now.
        self.advance_sequence();
    }

    /// The frame's context (its gestures, marks-rectangle mode, stroke undo) and
    /// `BRUSH_ACTIVE` (the shared size actions resize the brush in use).
    fn input_contexts(&self) -> Vec<ContextId> {
        vec![input::REGION_FRAME, ms_tools::mask_brush::BRUSH_ACTIVE]
    }

    /// The brush-size actions on the CURRENT brush (mask or marks), then
    /// `cleaning.frame.undo_stroke` on the frame's one stroke history while the mask may be
    /// edited (the same gate as the «Отменить штрих» button).
    fn apply_input(&mut self, input: &InputFrame) -> bool {
        let mut changed = self.frame.active_brush_mut().apply_input(input);
        if input.fired(input::FRAME_UNDO_STROKE).is_some() && self.mask_editable() && !self.frame.masks().is_blank() {
            changed |= self.frame.masks_mut().undo();
        }
        changed
    }

    fn set_input_labels(&mut self, labels: &Arc<CleaningLabels>) {
        self.labels = Arc::clone(labels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::engine::{EngineSection, MaskLayerSpec, ParametersCtx};
    use super::super::frame::PaintTarget;
    use super::super::geometry::SizeViolation;
    use crate::tools::mask_generation::{MaskGenerationMessage, MaskGenerationParams, WatermarkProgress};
    use egui::Color32;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    fn rect(x: usize, y: usize, w: usize, h: usize) -> OverlayRectPx {
        OverlayRectPx { x, y, w, h }
    }

    /// A cancel says "result discarded" only when it discarded results; a cancel that only
    /// stopped work in flight says the processing was cancelled, and whether results stayed.
    #[test]
    fn the_cancel_line_names_what_was_thrown_away() {
        assert_eq!(cancel_sentence(false, true), CancelSentence::Discarded);
        assert_eq!(cancel_sentence(true, false), CancelSentence::Stopped);
        assert_eq!(cancel_sentence(true, true), CancelSentence::StoppedKept, "a run stopped over results keeps them");
        assert_eq!(cancel_status_text(CancelSentence::Discarded), t!("cleaning.tools.area_editor.cancelled_status"));
        assert_eq!(cancel_status_text(CancelSentence::Stopped), t!("cleaning.mask_editor.processing_cancelled_status"));
        assert_eq!(cancel_status_text(CancelSentence::StoppedKept), t!("cleaning.tools.area_editor.cancelled_run_kept_status"));
    }

    /// The spec every host test builds from. Its catalog is two idle [`RecordingEngine`]s, not
    /// a real consumer's engines: the host is generic, a real engine would start settings
    /// workers the tests do not need, and the switch tests need a second engine to switch to.
    /// Like every real engine today, each declares ONE mask layer.
    static TEST_SPEC: HostSpec = HostSpec {
        tool_id: "region_edit_host_test",
        title: test_title,
        log_tag: "[cleaning/region_edit_host_test]",
        mask_generation_section_salt: "cleaning_region_edit_host_test_mask_generation_section",
        mask_source_picker_salt: "cleaning_region_edit_host_test_mask_source_picker",
        catalog: test_catalog,
        postprocess: PostprocessStoreSpec {
            path: test_postprocess_path,
            legacy_paths: Vec::new,
            section_salt: "cleaning_region_edit_host_test_postprocess",
            log_label: "region edit host test",
        },
    };

    /// A path under the OS temp dir that no test creates: a host's store loads defaults from it,
    /// and a test build never writes (`postprocess_store::write_postprocess_document`).
    fn test_postprocess_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ms_region_edit_host_test_never_created_{}", std::process::id())).join("postprocess.json")
    }

    fn test_title() -> &'static str {
        "region edit host test"
    }

    fn test_catalog() -> Vec<Box<dyn AiEngine>> {
        vec![Box::new(RecordingEngine::idle()), Box::new(RecordingEngine::idle())]
    }

    /// A host over [`TEST_SPEC`], as the product builds one over a consumer's spec.
    fn test_host() -> RegionEditHost {
        RegionEditHost::new(&TEST_SPEC)
    }

    /// The detector a test installs into [`RegionEditHost::spawn_detection`] in place of the real
    /// one: it starts no worker, so no backend round trip and no model download happens — the
    /// default source is `ComicTextDetector`, whose first real call downloads weights into the
    /// runtime data root, which for a test binary is whatever directory it was launched from.
    ///
    /// It answers a full mask of exactly the size of the region it was handed, so a test can
    /// prove that the region reached the spawner rather than only that some receiver was
    /// stored. `params` and `progress` are named by the [`MaskGenerationSpawner`] signature and
    /// have no stub behaviour to drive.
    fn stub_detection_spawner(
        image: egui::ColorImage,
        _params: MaskGenerationParams,
        _progress: Arc<Mutex<WatermarkProgress>>,
    ) -> MaskGenerationJob {
        let (tx, rx) = std::sync::mpsc::channel();
        let alpha = vec![255u8; image.size[0] * image.size[1]];
        // The receiver is alive in this scope, so the send cannot fail.
        tx.send(MaskGenerationMessage::Finished(Ok(GeneratedMask::from_parts_for_test(image.size, alpha)))).expect("the stub answer is queued");
        MaskGenerationJob::new(rx, Arc::new(AtomicBool::new(false)))
    }

    #[test]
    fn a_result_of_exactly_the_region_size_is_accepted() {
        assert_eq!(
            check_result_fits([64, 32], rect(10, 20, 64, 32), Some([200, 300])),
            Ok(())
        );
    }

    /// The check exists because `replace_overlay_region_px` would nearest-rescale instead of
    /// refusing, silently stretching the result over the region (D7).
    #[test]
    fn a_result_of_the_wrong_size_is_refused() {
        assert_eq!(
            check_result_fits([63, 32], rect(0, 0, 64, 32), Some([200, 300])),
            Err(ApplyError::SizeMismatch {
                result_w: 63,
                result_h: 32,
                region_w: 64,
                region_h: 32,
            })
        );
    }

    #[test]
    fn a_region_that_leaves_the_overlay_is_refused() {
        assert_eq!(
            check_result_fits([64, 32], rect(180, 0, 64, 32), Some([200, 300])),
            Err(ApplyError::OutOfBounds {
                x: 180,
                y: 0,
                w: 64,
                h: 32,
                overlay_w: 200,
                overlay_h: 300,
            })
        );
    }

    /// A page with no overlay yet has no bounds to check against; the write allocates one at
    /// the page size, so only the size equality is enforced.
    #[test]
    fn without_an_overlay_only_the_size_is_checked() {
        assert_eq!(check_result_fits([64, 32], rect(9000, 0, 64, 32), None), Ok(()));
        assert!(check_result_fits([64, 33], rect(0, 0, 64, 32), None).is_err());
    }

    /// The frame is built around the engine that is selected at construction, so the very
    /// first painted stroke already goes into the layers that engine asked for.
    #[test]
    fn the_frame_starts_shaped_by_the_selected_engine() {
        let tool = test_host();
        let engine = tool.engine().expect("the catalog is not empty");
        assert_eq!(tool.frame.masks().layer_count(), engine.mask_layers().len());
        assert_eq!(tool.frame.constraints().multiple, engine.constraints().multiple);
        assert_eq!(tool.frame.constraints().min_side, engine.constraints().min_side);
    }

    /// The switch rule as a table: work in flight refuses everything, the engine's own refusal
    /// comes next, and a different layer count refuses only a frame that holds work.
    #[test]
    fn switch_refusal_is_one_table() {
        use FrameLock::{Free, MaskPainted, Processing, ResultPending};
        assert_eq!(switch_refusal(Processing, false, 1, 1), Some(SwitchRefusal::WorkInFlight));
        assert_eq!(switch_refusal(Processing, true, 1, 2), Some(SwitchRefusal::WorkInFlight), "work in flight outranks the rest");
        assert_eq!(switch_refusal(Free, true, 1, 1), Some(SwitchRefusal::EngineBusy));
        assert_eq!(switch_refusal(MaskPainted, true, 1, 2), Some(SwitchRefusal::EngineBusy), "the engine's refusal outranks the count");
        for lock in [MaskPainted, ResultPending] {
            assert_eq!(switch_refusal(lock, false, 1, 1), None, "{lock:?}: an equal count keeps the work");
            assert_eq!(switch_refusal(lock, false, 1, 2), Some(SwitchRefusal::LayerCountDiffers), "{lock:?}");
        }
        assert_eq!(switch_refusal(Free, false, 1, 2), None, "a free frame has nothing to lose");
        assert_eq!(switch_refusal(Free, false, 2, 2), None);
    }

    /// A host over three idle engines: two declare one mask layer, the third two.
    fn host_with_layer_counts() -> RegionEditHost {
        let mut tool = test_host();
        tool.engines = vec![
            Box::new(RecordingEngine { title: "first", ..RecordingEngine::idle() }),
            Box::new(RecordingEngine { title: "second", ..RecordingEngine::idle() }),
            Box::new(RecordingEngine { layers: 2, title: "two layers", ..RecordingEngine::idle() }),
        ];
        tool.selected = 0;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        tool
    }

    /// D15, the one rule: refused while work is in flight (a run, a mask generation) and on a
    /// layer count that differs while the frame holds work; allowed with a mask painted or a
    /// result pending at an equal count — the mask and its undo stay — and on any count while the
    /// frame is free. The picker's tooltip is the same text the action refuses with.
    #[test]
    fn an_engine_switch_follows_the_one_rule() {
        let mut tool = host_with_layer_counts();
        tool.frame.set_processing(true);
        assert_eq!(tool.engine_switch_refusal(1).as_deref(), Some(t!("cleaning.tools.area_editor.engine_switch_busy_hint")));
        tool.select_engine(1);
        assert_eq!(tool.selected, 0, "a run in flight keeps its engine");
        tool.spawn_detection = stub_detection_spawner;
        tool.start_mask_detection(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::MaskGeneration }, egui::ColorImage::filled([8, 8], GREY));
        assert!(tool.mask_generation_rx.is_some());
        tool.select_engine(1);
        assert_eq!(tool.selected, 0, "so does a mask generation");
        tool.cancel_work();
        assert_eq!(tool.engine_switch_refusal(0), None, "the selected engine is no switch");

        tool.frame.masks_mut().push_undo();
        tool.frame.masks_mut().paint_segment((1, 1), (3, 3), 1, false);
        assert_eq!(tool.frame.lock(), FrameLock::MaskPainted);
        let mask = tool.frame.masks().bytes(0).to_vec();
        assert_eq!(tool.engine_switch_refusal(2).as_deref(), Some(t!("cleaning.tools.area_editor.engine_switch_layers_hint")));
        tool.select_engine(2);
        assert_eq!((tool.selected, tool.frame.masks().layer_count()), (0, 1), "another count would erase the mask");
        tool.select_engine(1);
        assert_eq!(tool.selected, 1, "an equal count switches over a painted mask");
        assert_eq!(tool.frame.masks().bytes(0), &mask[..], "and keeps it");
        assert!(tool.frame.masks_mut().undo(), "with its undo");
        assert_eq!(tool.frame.lock(), FrameLock::Free);

        tool.select_engine(2);
        assert_eq!((tool.selected, tool.frame.masks().layer_count()), (2, 2), "a free frame takes any count");
        tool.select_engine(0);
        assert_eq!((tool.selected, tool.frame.masks().layer_count()), (0, 1));

        tool.engines[0] = Box::new(RecordingEngine { switch_block: Some("downloading".to_string()), ..RecordingEngine::idle() });
        assert_eq!(tool.engine_switch_refusal(1).as_deref(), Some("downloading"), "the engine's own refusal is the tooltip");
        tool.select_engine(1);
        assert_eq!(tool.selected, 0);
    }

    /// Paints marks into the frame of `tool` the way a marks stroke does (one undo step), with the
    /// marks brush at `diameter`, and returns the marks bytes.
    fn paint_marks(tool: &mut RegionEditHost, diameter: usize) -> Vec<u8> {
        tool.frame.set_paint_target(PaintTarget::Marks);
        assert!(tool.frame.active_brush_mut().set_radius_px(diameter));
        tool.frame.masks_mut().push_marks_undo();
        tool.frame.masks_mut().paint_marks_segment((5, 5), (6, 6), diameter, Color32::GREEN, false);
        assert!(!tool.frame.masks().marks_is_empty());
        tool.frame.masks().marks_rgba().to_vec()
    }

    /// Marks alone lock the frame like a mask, and an equal-count switch keeps them: the pixels,
    /// their undo step and the marks brush with its size.
    #[test]
    fn a_marks_only_switch_keeps_the_marks() {
        let mut tool = host_with_layer_counts();
        let marks = paint_marks(&mut tool, 3);
        assert_eq!(tool.frame.lock(), FrameLock::MaskPainted, "marks are work too");
        assert!(tool.frame.masks().is_empty());
        assert!(tool.engine_switch_refusal(2).is_some(), "another count would erase the marks");
        tool.select_engine(1);
        assert_eq!(tool.selected, 1);
        assert_eq!(tool.frame.masks().marks_rgba(), &marks[..]);
        assert_eq!((tool.frame.paint_target(), tool.frame.active_brush_mut().radius_px()), (PaintTarget::Marks, 3), "the marks brush stays as the user left it");
        assert!(tool.frame.masks_mut().undo(), "the marks step still undoes");
        assert!(tool.frame.masks().marks_is_empty());
    }

    /// A painted mask and marks survive one equal-count switch together, each with its undo step.
    #[test]
    fn a_mask_and_marks_switch_keeps_both() {
        let mut tool = host_with_layer_counts();
        tool.frame.masks_mut().push_undo();
        tool.frame.masks_mut().paint_segment((1, 1), (2, 2), 1, false);
        let mask = tool.frame.masks().bytes(0).to_vec();
        let marks = paint_marks(&mut tool, 2);
        tool.select_engine(1);
        assert_eq!(tool.selected, 1);
        assert_eq!((tool.frame.masks().bytes(0), tool.frame.masks().marks_rgba()), (&mask[..], &marks[..]));
        assert!(tool.frame.masks_mut().undo());
        assert!(tool.frame.masks().marks_is_empty(), "the latest step was the marks'");
        assert_eq!(tool.frame.masks().bytes(0), &mask[..]);
        assert!(tool.frame.masks_mut().undo());
        assert!(tool.frame.masks().is_empty());
    }

    /// One final-pixel run of the selected engine over a grey region, landed as a variant: the
    /// path «Обработать» takes after its load.
    fn land_final_run(tool: &mut RegionEditHost, ctx: &egui::Context, colour: Color32) {
        tool.open_sequence();
        tool.frame.set_processing(true);
        tool.hand_region_to_engine(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::Run }, egui::ColorImage::filled([8, 8], GREY));
        assert_eq!(tool.engine_switch_refusal(1 - tool.selected).as_deref(), Some(t!("cleaning.tools.area_editor.engine_switch_busy_hint")), "no switch while it runs");
        tool.accept_result(ctx, egui::ColorImage::filled([8, 8], colour));
    }

    /// A switch with a result pending keeps every variant; the next run of the new engine adds a
    /// generation to them, each variant records its engine, and the switcher names the engines
    /// only once two of them are held.
    #[test]
    fn a_switch_with_a_result_pending_adds_a_generation_of_the_new_engine() {
        let ctx = egui::Context::default();
        let mut tool = host_with_layer_counts();
        tool.frame.masks_mut().paint_segment((1, 1), (3, 3), 1, false);
        land_final_run(&mut tool, &ctx, MODEL_RED);
        land_final_run(&mut tool, &ctx, MODEL_RED);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        let row = tool.variants.row(|idx| tool.engine_title(idx)).expect("two variants");
        assert_eq!(row.engine_titles, None, "one engine: the plain label");

        assert_eq!(tool.engine_switch_refusal(1), None);
        tool.select_engine(1);
        assert_eq!(tool.selected, 1, "a pending result does not hold the engine");
        assert_eq!((tool.variants.row(|idx| tool.engine_title(idx)).map(|row| row.order.len()), tool.frame.lock()), (Some(2), FrameLock::ResultPending), "the variants stay");
        assert!(!tool.frame.masks().is_empty(), "so does the mask");

        land_final_run(&mut tool, &ctx, MODEL_BLUE);
        assert_eq!(tool.variants.shown().map(Variant::engine), Some(1), "the new generation is the new engine's");
        assert_eq!(shown_centre(&tool), MODEL_BLUE);
        let row = tool.variants.row(|idx| tool.engine_title(idx)).expect("three variants");
        assert_eq!(row.engine_titles, Some(vec!["first".to_string(), "first".to_string(), "second".to_string()]));
        assert_eq!(label_of(&tool, 2), Some((3, 1, 1)), "a generation of its own");
        tool.frame.set_variant_row(Some(row));
        assert!(tool.frame.variant_row().is_some_and(|row| row.engine_titles.is_some()), "the frame draws the names");
    }

    /// The engine's answer is the only thing that decides whether an empty mask may run, and
    /// it is re-read rather than cached: FLUX.2 klein derives it from a checkbox in its own
    /// panel (§13.5), so a copy taken at the switch would go stale on the next click.
    #[test]
    fn the_empty_mask_rule_follows_the_selected_engine() {
        let mut tool = test_host();
        let allows = tool.engine().is_some_and(AiEngine::allows_empty_mask);
        tool.frame.set_allows_empty_mask(allows);
        // The frame relaxes only on demand; without the push it refuses an empty-mask run.
        tool.frame.set_allows_empty_mask(false);
        assert!(!tool.frame.buttons().process, "an empty mask blocks the run until an engine allows it");
    }

    /// An engine may derive its size rules from its own parameters (a model picker), so the
    /// host re-reads them every frame. The push re-validates and never resizes: the rectangle
    /// the user placed stays, turns red, and the mask stack is left alone.
    #[test]
    fn the_size_rules_follow_the_selected_engine_every_frame() {
        let grid = Arc::new(AtomicUsize::new(1));
        let mut tool = test_host();
        tool.engines = vec![Box::new(RecordingEngine {
            calls: Arc::new(Mutex::new(EngineCalls::default())),
            answer: EnginePoll::Idle,
            switch_block: None,
            grid: Arc::clone(&grid),
            marks: Arc::new(Mutex::new(MarksSupport::OVERLAY_ONLY)),
            raw: false,
            gate: RunGate::default(),
            script: Arc::default(),
            layers: 1,
            title: "recording",
        })];
        tool.selected = 0;
        tool.frame.place_for_test(0, rect(0, 0, 12, 20));
        tool.push_engine_rules();
        assert_eq!(tool.frame.size_violation(), None);

        grid.store(8, Ordering::Relaxed);
        tool.push_engine_rules();
        assert_eq!(tool.frame.size_violation(), Some(SizeViolation::NotMultiple));
        let r = tool.frame.rect_px().expect("the frame stays placed");
        assert_eq!((r.w, r.h), (12, 20), "a new rule never resizes the rectangle");
        assert_eq!(tool.frame.masks().layer_count(), 1, "nor re-creates the mask stack");
    }

    /// An idle recording engine with the given run-gate answers.
    fn gated_engine(gate: RunGate) -> Box<dyn AiEngine> {
        Box::new(RecordingEngine { gate, ..RecordingEngine::idle() })
    }

    /// The tab gates the whole tool button on `ai_requirement`, the UNION of the engines':
    /// the tool is usable as soon as one engine is. An all-Torch catalog needs Torch; one engine
    /// that also runs on Stable-Diffusion.cpp widens it to "Torch or sd.cpp"; a runtime-free
    /// engine (or an empty catalog) leaves the button ungated.
    #[test]
    fn the_tool_requirement_is_the_union_of_the_engines() {
        let torch = || RunGate { requires_torch: true, ..RunGate::default() };
        let mut tool = test_host();

        tool.engines = vec![gated_engine(torch()), gated_engine(torch())];
        tool.selected = 0;
        assert_eq!(tool.ai_requirement(), Some(AiRequirement::Torch), "every engine needs Torch: the tool is gated on it");

        // FLUX: needs Torch as configured but offers Stable-Diffusion.cpp too.
        tool.engines = vec![gated_engine(torch()), gated_engine(RunGate { sdcpp_runtime: true, ..torch() })];
        assert_eq!(tool.ai_requirement(), Some(AiRequirement::TorchOrSdcpp), "a mixed catalog is met by either runtime");

        tool.engines = vec![gated_engine(torch()), gated_engine(RunGate::default())];
        assert_eq!(tool.ai_requirement(), None, "a runtime-free engine in the catalog keeps the tool open");

        tool.engines = Vec::new();
        assert_eq!(tool.ai_requirement(), None, "an empty catalog needs nothing");
    }

    /// The union rule itself, over every pair the region-edit runtimes form and the
    /// inexpressible mixes.
    #[test]
    fn catalog_requirement_unions_the_region_edit_runtimes() {
        use AiRequirement::{Onnx, Sdcpp, Torch, TorchOrOnnx, TorchOrSdcpp};
        assert_eq!(catalog_requirement([]), None);
        assert_eq!(catalog_requirement([Some(Torch)]), Some(Torch));
        assert_eq!(catalog_requirement([Some(Torch), Some(Torch)]), Some(Torch));
        assert_eq!(catalog_requirement([Some(Sdcpp), Some(Sdcpp)]), Some(Sdcpp));
        assert_eq!(catalog_requirement([Some(Torch), Some(Sdcpp)]), Some(TorchOrSdcpp));
        assert_eq!(catalog_requirement([Some(Torch), Some(TorchOrSdcpp), Some(Torch)]), Some(TorchOrSdcpp));
        assert_eq!(catalog_requirement([Some(TorchOrSdcpp), Some(Sdcpp)]), Some(TorchOrSdcpp));
        assert_eq!(catalog_requirement([Some(Torch), None]), None, "a runtime-free engine ungates the tool");
        assert_eq!(catalog_requirement([Some(Onnx), Some(Onnx)]), Some(Onnx), "equal requirements of any kind merge");
        assert_eq!(catalog_requirement([Some(Torch), Some(TorchOrOnnx)]), None, "no single requirement is met exactly when either is");
    }

    /// Picking an engine and activating the tool are the two events the selected engine hears
    /// about (`AiEngine::on_selected`); a refused switch is not one.
    #[test]
    fn the_selected_engine_hears_the_switch_and_the_activation() {
        let first_calls = Arc::new(Mutex::new(EngineCalls::default()));
        let second_calls = Arc::new(Mutex::new(EngineCalls::default()));
        let (first, _) = RecordingEngine::with_marks(MarksSupport::OVERLAY_ONLY, &first_calls);
        let (second, _) = RecordingEngine::with_marks(MarksSupport::OVERLAY_ONLY, &second_calls);
        let mut tool = test_host();
        tool.engines = vec![Box::new(first), Box::new(second)];
        tool.selected = 0;

        tool.select_engine(1);
        assert_eq!(recorded(&second_calls).selected_notices, 1, "the picked engine is told");
        assert_eq!(recorded(&first_calls).selected_notices, 0);
        tool.select_engine(1);
        assert_eq!(recorded(&second_calls).selected_notices, 1, "re-picking the selected engine is no event");

        let mut canvas = CanvasView::default();
        tool.activate(&mut canvas);
        assert_eq!(recorded(&second_calls).selected_notices, 2, "activating the tool tells the selected engine");
        assert_eq!(recorded(&first_calls).selected_notices, 0);
    }

    /// In an ungated tool a Torch-needing engine may still be selected; without Torch its run
    /// is refused at «Обработать» with the host's sentence naming the engine. `start_run` and
    /// the button both read this one rule. The expectation is built through the same key, so
    /// the test holds whatever catalog is installed.
    #[test]
    fn a_torch_engine_without_torch_is_refused_with_the_host_text() {
        let mut tool = test_host();
        tool.engines = vec![gated_engine(RunGate { requires_torch: true, sdcpp_runtime: true, refusal: None })];
        tool.selected = 0;
        tool.torch_available = false;

        let expected = tf!("cleaning.region_edit.torch_required_error", engine = "recording");
        assert_eq!(tool.run_block_reason(), Some(expected));

        tool.torch_available = true;
        assert!(tool.run_block_reason().is_none(), "with Torch present the host has nothing to refuse");
    }

    /// The engine's own reason is the more specific one and wins over the host's Torch rule.
    #[test]
    fn an_engine_reason_wins_over_the_torch_rule() {
        let mut tool = test_host();
        tool.engines = vec![gated_engine(RunGate { requires_torch: true, sdcpp_runtime: false, refusal: Some("no model".to_string()) })];
        tool.selected = 0;
        tool.torch_available = false;
        assert_eq!(tool.run_block_reason().as_deref(), Some("no model"));
    }

    /// D5, pinned. The editor-window context switches off the clean-overlay undo and the canvas
    /// gets no zoom over a window; this tool lives on the canvas for the WHOLE editing session,
    /// so it must never publish it. It publishes the frame's context and the shared brush one.
    #[test]
    fn the_area_editor_never_publishes_the_editor_window_context() {
        let tool = test_host();
        assert_eq!(tool.input_contexts(), vec![input::REGION_FRAME, ms_tools::mask_brush::BRUSH_ACTIVE]);
    }

    /// A capture error must name the page and the region: the loader composites the clean
    /// overlay over the page crop, so a silently skipped chunk would hand the model a region
    /// without the user's existing clean edits.
    #[test]
    fn a_capture_error_names_the_page_and_the_region() {
        let error = CaptureError::NotMapped { page: 4, x: 10, y: 20, w: 64, h: 32 };
        let text = error.to_string();
        assert!(text.contains("page 4") && text.contains("10;20") && text.contains("64x32"), "{text}");
        let error = CaptureError::ChunkSize { page: 4, x: 10, y: 20, w: 64, h: 32, chunk_w: 63, chunk_h: 32 };
        let text = error.to_string();
        assert!(text.contains("page 4") && text.contains("63x32") && text.contains("64x32"), "{text}");
    }

    /// The panel repeats the frame's own actions, so it must queue them rather than perform
    /// them: its body runs inside `CanvasView::draw` and owns no `&mut CanvasView`.
    #[test]
    fn the_panel_can_queue_the_actions_that_resolve_a_pending_result() {
        let mut tool = test_host();
        assert!(!tool.frame.buttons().apply, "nothing to apply on a fresh frame");
        tool.frame.place_for_test(0, rect(0, 0, 2, 2));
        tool.frame.masks_mut().paint_segment((0, 0), (1, 1), 2, false);
        tool.frame
            .set_result(Some(ResultLayer::new(egui::ColorImage::filled([2, 2], Color32::WHITE))));
        let buttons = tool.frame.buttons();
        assert!(buttons.apply && buttons.cancel, "both must be offered while a result waits");
        assert!(buttons.process, "a further run adds a generation");
        tool.frame.request_apply();
        tool.frame.request_cancel();
    }

    /// The mask may not be edited while a result waits or work runs: the mask then describes
    /// work already handed over.
    #[test]
    fn the_mask_is_not_editable_while_work_is_held() {
        let mut tool = test_host();
        assert!(tool.mask_editable());
        tool.frame.set_processing(true);
        assert!(!tool.mask_editable());
        tool.frame.set_processing(false);
        tool.frame
            .set_result(Some(ResultLayer::new(egui::ColorImage::filled([2, 2], Color32::WHITE))));
        assert!(!tool.mask_editable());
    }

    /// Cancelling must release the frame AND abandon the load job, or the region that is still
    /// being decoded would arrive later and start a run the user already stopped.
    #[test]
    fn cancelling_abandons_the_pending_region_load() {
        let mut tool = test_host();
        tool.pending_load = Some(PendingLoad { job_id: 7, page_idx: 0, rect: rect(0, 0, 64, 64), purpose: LoadPurpose::Run });
        tool.frame.set_processing(true);
        tool.cancel_run();
        assert!(tool.pending_load.is_none());
        assert_eq!(tool.frame.lock(), FrameLock::Free);
    }

    /// A stale answer — one from a job that was abandoned — must be dropped on its id rather
    /// than started, and must not disturb the frame.
    #[test]
    fn a_region_from_an_abandoned_job_is_ignored() {
        let mut tool = test_host();
        tool.pending_load = Some(PendingLoad { job_id: 2, page_idx: 0, rect: rect(0, 0, 64, 64), purpose: LoadPurpose::Run });
        // The loader is a real worker here; feed the tool the answer of job 1 directly.
        tool.hand_region_to_engine(
            PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 4, 4), purpose: LoadPurpose::Run },
            egui::ColorImage::filled([8, 8], Color32::WHITE),
        );
        assert!(
            tool.message.as_ref().is_some_and(|message| message.error),
            "a region of the wrong size must be refused, never rescaled"
        );
        assert!(tool.frame.result().is_none());
    }

    /// A generated mask lands in the layer the user SELECTED, not in layer 0, and only there:
    /// which layer the detection fills is the layer picker's answer, and the engines that
    /// declare two layers give the two different meanings.
    #[test]
    fn a_generated_mask_fills_the_selected_layer_only() {
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 5, 3));
        let layers = tool.frame.masks().layer_count();
        assert!(layers >= 1, "every engine declares at least one mask layer");
        let target = layers - 1;
        tool.frame.masks_mut().set_active(target);

        let mut alpha = vec![0u8; 15];
        // Row 2, column 1: a transposed write would land somewhere else.
        alpha[2 * 5 + 1] = 255;
        tool.accept_generated_mask(GeneratedMask::from_parts_for_test([5, 3], alpha));

        assert_eq!(tool.frame.masks().layer_set_px(target), 1);
        assert_eq!(tool.frame.masks().bytes(target)[2 * 5 + 1], 255);
        for idx in 0..layers {
            if idx != target {
                assert_eq!(tool.frame.masks().layer_set_px(idx), 0, "layer {idx} must be untouched");
            }
        }
        assert!(tool.message.as_ref().is_some_and(|message| !message.error), "success is reported");
        assert_eq!(tool.frame.lock(), FrameLock::MaskPainted, "the frame is released into its painted state");
    }

    /// The fill is undoable exactly like a stroke: one `undo` restores what the brush had left.
    #[test]
    fn a_generated_mask_is_undoable_like_a_stroke() {
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        tool.accept_generated_mask(GeneratedMask::from_parts_for_test([4, 4], vec![255u8; 16]));
        let active = tool.frame.masks().active();
        assert_eq!(tool.frame.masks().layer_set_px(active), 16);
        assert!(tool.frame.masks_mut().undo());
        assert!(tool.frame.masks().is_empty(), "undo takes the whole generated mask back");
    }

    /// A detection answer of the wrong size is REFUSED, never rescaled: the stack and the
    /// region share one stride (D7's rule, applied to the mask).
    #[test]
    fn a_generated_mask_of_the_wrong_size_is_refused() {
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 5, 3));
        tool.accept_generated_mask(GeneratedMask::from_parts_for_test([3, 5], vec![255u8; 15]));
        assert!(tool.message.as_ref().is_some_and(|message| message.error));
        assert!(tool.frame.masks().is_empty(), "nothing may be written from a mask of the wrong shape");
    }

    /// A closed 5x5 ring (walls 1 px around a 3x3 hollow) in the top-left corner of an
    /// 8x8 alpha buffer: 16 wall pixels enclosing 9.
    fn ring_alpha() -> Vec<u8> {
        let mut alpha = vec![0u8; 64];
        for i in 0..5 {
            for (x, y) in [(i, 0), (i, 4), (0, i), (4, i)] {
                alpha[y * 8 + x] = 255;
            }
        }
        alpha
    }

    /// «Заполнить обведённое» fills what the SELECTED layer encloses, only there, as one undo
    /// step, and says how much it filled.
    #[test]
    fn filling_the_enclosed_area_fills_the_selected_layer_only() {
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        let layers = tool.frame.masks().layer_count();
        let target = layers - 1;
        tool.frame.masks_mut().set_active(target);
        assert!(tool.frame.masks_mut().set_active_from_alpha(&ring_alpha()));
        assert!(tool.fill_enclosed_block_reason().is_none(), "a painted ring on a free frame may be filled");

        tool.fill_enclosed_in_frame();

        assert_eq!(tool.frame.masks().layer_set_px(target), 25);
        assert_eq!(tool.frame.masks().bytes(target)[2 * 8 + 2], 255, "the ring's centre is set");
        for idx in 0..layers {
            if idx != target {
                assert_eq!(tool.frame.masks().layer_set_px(idx), 0, "layer {idx} must be untouched");
            }
        }
        assert_eq!(
            tool.message.as_ref().map(|message| (message.text.clone(), message.error)),
            Some((tf!("cleaning.tools.area_editor.fill_enclosed_status", count = 9), false))
        );
        assert!(tool.frame.masks_mut().undo());
        assert_eq!(tool.frame.masks().layer_set_px(target), 16, "one undo takes the fill back");
    }

    /// An open stroke encloses nothing: the layer is unchanged and the user is told why.
    #[test]
    fn filling_with_nothing_enclosed_changes_nothing_and_says_so() {
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        let mut open = ring_alpha();
        open[2 * 8 + 4] = 0;
        assert!(tool.frame.masks_mut().set_active_from_alpha(&open));
        let active = tool.frame.masks().active();
        let before = tool.frame.masks().bytes(active).to_vec();

        tool.fill_enclosed_in_frame();

        assert_eq!(tool.frame.masks().bytes(active), before.as_slice());
        assert_eq!(
            tool.message.as_ref().map(|message| (message.text.clone(), message.error)),
            Some((t!("cleaning.tools.area_editor.fill_enclosed_nothing_hint").to_string(), false))
        );
    }

    /// Every state that must refuse the fill does, with its own reason, in the documented
    /// order; and a click in a blocked state (a panel drawn one frame late) changes nothing.
    #[test]
    fn filling_is_refused_in_every_blocked_state() {
        let mut tool = test_host();
        assert_eq!(
            tool.fill_enclosed_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.tools.area_editor.error_no_frame").to_string())
        );

        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        assert_eq!(
            tool.fill_enclosed_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.tools.area_editor.fill_enclosed_empty_hint").to_string()),
            "an empty selected layer has nothing that could enclose anything"
        );

        assert!(tool.frame.masks_mut().set_active_from_alpha(&ring_alpha()));
        assert!(tool.fill_enclosed_block_reason().is_none());

        tool.frame
            .set_result(Some(ResultLayer::new(egui::ColorImage::filled([8, 8], Color32::WHITE))));
        assert_eq!(
            tool.fill_enclosed_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.tools.area_editor.generate_mask_locked_hint").to_string())
        );
        let active = tool.frame.masks().active();
        tool.fill_enclosed_in_frame();
        assert_eq!(tool.frame.masks().layer_set_px(active), 16, "a refused click must not fill under a pending result");
        assert!(tool.message.as_ref().is_some_and(|message| message.error));
        tool.frame.set_result(None);

        tool.frame.set_processing(true);
        assert_eq!(
            tool.fill_enclosed_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.tools.area_editor.generate_mask_locked_hint").to_string())
        );
    }

    /// Every state that must refuse a generation does, with its own reason, in the documented
    /// order. This is the rule «Сгенерировать маску» is drawn from AND the one a click is
    /// checked against, so the button and the action cannot disagree.
    #[test]
    fn generation_is_refused_in_every_blocked_state() {
        let mut tool = test_host();
        // Backend and Torch present, so nothing but the frame's own state can block.
        tool.backend_available = true;
        tool.torch_available = true;

        // 1. No frame yet.
        assert_eq!(
            tool.mask_generation_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.tools.area_editor.error_no_frame").to_string())
        );

        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        assert!(tool.mask_generation_block_reason().is_none(), "a placed, free frame may generate");

        // 2. A job already in flight.
        tool.pending_load = Some(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::MaskGeneration });
        assert_eq!(
            tool.mask_generation_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.mask_editor.background_op_running_status").to_string())
        );
        tool.pending_load = None;

        // 3. A result waiting: the mask then describes work already handed over, and
        //    overwriting it would make the pending result describe a mask that is gone.
        tool.frame
            .set_result(Some(ResultLayer::new(egui::ColorImage::filled([8, 8], Color32::WHITE))));
        assert!(!tool.mask_editable());
        assert_eq!(
            tool.mask_generation_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.tools.area_editor.generate_mask_locked_hint").to_string())
        );
        tool.frame.set_result(None);

        // 4. The source itself unavailable — reported with the source's own reason, never a
        //    silent fallback to another detector.
        tool.backend_available = false;
        assert_eq!(
            tool.mask_generation_block_reason().map(|(text, _)| text),
            Some(t!("cleaning.mask_editor.backend_unavailable_status").to_string())
        );
    }

    /// Cancelling abandons a detection in flight: dropping the job raises its cancel flag (a
    /// model download stops) and keeps its answer from reaching a mask the user took back.
    #[test]
    fn cancelling_abandons_a_running_detection() {
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        let (tx, rx) = std::sync::mpsc::channel::<MaskGenerationMessage>();
        let cancel = Arc::new(AtomicBool::new(false));
        tool.mask_generation_rx = Some(MaskGenerationJob::new(rx, Arc::clone(&cancel)));
        tool.generate_mask_requested = true;
        tool.frame.set_processing(true);

        tool.cancel_run();

        assert!(tool.mask_generation_rx.is_none());
        assert!(cancel.load(Ordering::Relaxed), "the worker's model download is told to stop");
        assert!(!tool.generate_mask_requested, "a queued request must not survive a cancel");
        assert_eq!(tool.frame.lock(), FrameLock::Free);
        // The worker's answer now has nowhere to go, which is the point.
        assert!(tx.send(MaskGenerationMessage::Finished(Ok(GeneratedMask::from_parts_for_test([8, 8], vec![255u8; 64])))).is_err());
    }

    /// A region loaded for a detection must NOT reach the engine, and vice versa: the purpose
    /// travels with the job because the loader has one slot for both consumers.
    #[test]
    fn a_load_carries_what_it_was_started_for() {
        let mut tool = test_host();
        // Opt out of the real detector; everything else is the production path.
        tool.spawn_detection = stub_detection_spawner;
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        tool.backend_available = true;
        tool.torch_available = true;
        let pending = PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 4, 4), purpose: LoadPurpose::MaskGeneration };
        tool.frame.set_processing(true);
        tool.start_mask_detection(pending, egui::ColorImage::filled([4, 4], Color32::WHITE));

        assert!(tool.mask_generation_rx.is_some(), "the detector worker was started");
        assert!(tool.frame.result().is_none(), "a detection never produces a result layer");
        assert_eq!(tool.frame.lock(), FrameLock::Processing, "the frame stays locked for the detection");
        // The stored receiver is the spawner's own, and it carries a mask of exactly the region
        // that was handed over: the loaded region travelled THROUGH the detection path.
        let answer = tool.mask_generation_rx.as_ref().expect("the job is stored").recv_finished().expect("the stub answered");
        assert_eq!(answer.expect("the stub answers a mask").size(), [4, 4]);
    }

    /// What one `RecordingEngine` was asked to do, shared with the test that installed it.
    #[derive(Debug, Default)]
    struct EngineCalls {
        polls: usize,
        cancels: usize,
        backend: Option<bool>,
        torch: Option<bool>,
        region: Option<Option<OverlayRectPx>>,
        /// What the last `set_region` push reported about the frame's gesture state.
        geometry_settled: Option<bool>,
        started: Option<(usize, usize, usize)>,
        /// The `variant_index` of every started run, in order.
        variant_indices: Vec<u32>,
        /// The region and the marks of the last started run.
        run_region: Option<egui::ColorImage>,
        run_marks: Option<RunMarks>,
        /// How often each panel section of the engine was drawn.
        parameter_draws: usize,
        /// The marks facts of the last `draw_parameters` call: drawn, mode, colour, binding.
        parameter_marks: Option<(bool, MarksMode, Color32, String)>,
        progress_draws: usize,
        /// The context of every `draw_run_options` call, in order.
        run_options: Vec<RunOptionsCtx>,
        /// How often `on_selected` was called.
        selected_notices: usize,
    }

    /// Locks a value the test shares with a [`RecordingEngine`]. The engine sits behind `Arc` +
    /// `Mutex` only because `AiEngine: Send`; everything runs on the test thread, and a lock
    /// poisoned by an earlier failed assertion still holds the record the next assertion reads.
    fn recorded<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A minimal `AiEngine` that records what the host does to it and answers whatever the
    /// test queued. It exists because the host's contract with an engine is entirely about
    /// CALL ORDER and per-frame pushes, which no real engine can observe for us.
    struct RecordingEngine {
        calls: Arc<Mutex<EngineCalls>>,
        answer: EnginePoll,
        /// What this engine answers to [`AiEngine::switch_block_reason`]. `None` is the
        /// trait default and the state every other test wants.
        switch_block: Option<String>,
        /// The grid its `constraints()` declare, shared so a test can change the declaration
        /// the way a real engine's own parameter would. `1` everywhere else.
        grid: Arc<AtomicUsize>,
        /// What its `marks_support()` answers, shared for the same reason as `grid`. The
        /// trait default (overlay only) everywhere else.
        marks: Arc<Mutex<MarksSupport>>,
        /// What its `answers_raw()` answers. `false` (the trait default, final pixels) everywhere
        /// but the raw-answer tests, which edit the HOST's live settings (`tool.postprocess`).
        raw: bool,
        /// What it answers to the run-gate questions. Torch-free and never refusing
        /// ([`RunGate::default`]) everywhere but the gate tests.
        gate: RunGate,
        /// What a sequence test scripts; empty everywhere else.
        script: Arc<Mutex<EngineScript>>,
        /// How many mask layers `mask_layers()` declares: `1`, like every catalog engine, except
        /// in the switch-rule tests that need another count.
        layers: usize,
        /// What `title()` answers: `"recording"` except where a test tells engines apart.
        title: &'static str,
    }

    /// The scripted half of a [`RecordingEngine`], shared so a test can change it mid-run.
    #[derive(Debug, Default)]
    struct EngineScript {
        /// Answered one per poll, before `answer`.
        answers: std::collections::VecDeque<EnginePoll>,
        /// What `variant_count()` answers; `0` is the trait's default.
        count: u32,
        /// What `run_block_reason()` adds to `RunGate::refusal`.
        gate_closed: Option<String>,
        /// A refusal `start` answers with.
        start_refused: Option<String>,
        /// What `draw_parameters` asks of the host; nothing everywhere else.
        parameters_request: ParametersRequest,
    }

    /// The run-gate answers of one [`RecordingEngine`]: `requires_torch()`, whether it also
    /// offers the Stable-Diffusion.cpp runtime (`ai_requirement()` is then `TorchOrSdcpp`, like
    /// FLUX) and its own `run_block_reason()`.
    #[derive(Debug, Default)]
    struct RunGate {
        requires_torch: bool,
        sdcpp_runtime: bool,
        refusal: Option<String>,
    }

    impl RecordingEngine {
        /// An engine whose call record nobody reads, answering `Idle` and refusing no switch.
        fn idle() -> Self {
            Self {
                calls: Arc::new(Mutex::new(EngineCalls::default())),
                answer: EnginePoll::Idle,
                switch_block: None,
                grid: Arc::new(AtomicUsize::new(1)),
                marks: Arc::new(Mutex::new(MarksSupport::OVERLAY_ONLY)),
                raw: false,
                gate: RunGate::default(),
                script: Arc::default(),
                layers: 1,
                title: "recording",
            }
        }

        /// An idle engine whose marks support the test controls through the returned cell.
        fn with_marks(support: MarksSupport, calls: &Arc<Mutex<EngineCalls>>) -> (Self, Arc<Mutex<MarksSupport>>) {
            let marks = Arc::new(Mutex::new(support));
            let engine = Self {
                calls: Arc::clone(calls),
                answer: EnginePoll::Idle,
                switch_block: None,
                grid: Arc::new(AtomicUsize::new(1)),
                marks: Arc::clone(&marks),
                raw: false,
                gate: RunGate::default(),
                script: Arc::default(),
                layers: 1,
                title: "recording",
            };
            (engine, marks)
        }
    }

    impl AiEngine for RecordingEngine {
        fn id(&self) -> &'static str {
            "recording"
        }
        fn title(&self) -> String {
            self.title.to_string()
        }
        fn section(&self) -> EngineSection {
            EngineSection::WithoutPrompt
        }
        fn requires_torch(&self) -> bool {
            self.gate.requires_torch
        }
        fn ai_requirement(&self) -> Option<AiRequirement> {
            if self.gate.sdcpp_runtime {
                Some(AiRequirement::TorchOrSdcpp)
            } else {
                self.gate.requires_torch.then_some(AiRequirement::Torch)
            }
        }
        fn on_selected(&mut self, _caps: &AiCaps) {
            recorded(&self.calls).selected_notices += 1;
        }
        fn constraints(&self) -> FrameConstraints {
            FrameConstraints { multiple: self.grid.load(Ordering::Relaxed), min_side: 1, ..FrameConstraints::UNCONSTRAINED }
        }
        fn mask_layers(&self) -> Vec<MaskLayerSpec> {
            vec![MaskLayerSpec { tint: Color32::RED, label_key: "cleaning.region_frame.status.free" }; self.layers]
        }
        fn allows_empty_mask(&self) -> bool {
            false
        }
        fn draw_parameters(&mut self, _ui: &mut egui::Ui, ctx: ParametersCtx<'_>) -> ParametersRequest {
            let mut calls = recorded(&self.calls);
            calls.parameter_draws += 1;
            calls.parameter_marks = Some((ctx.marks_drawn, ctx.marks_mode, ctx.marks_color, ctx.marks_rect_binding.to_owned()));
            recorded(&self.script).parameters_request
        }
        fn draw_progress(&mut self, _ui: &mut egui::Ui) {
            recorded(&self.calls).progress_draws += 1;
        }
        fn draw_run_options(&mut self, _ui: &mut egui::Ui, ctx: RunOptionsCtx) {
            recorded(&self.calls).run_options.push(ctx);
        }
        fn run_block_reason(&self) -> Option<String> {
            self.gate.refusal.clone().or_else(|| recorded(&self.script).gate_closed.clone())
        }
        fn switch_block_reason(&self) -> Option<String> {
            self.switch_block.clone()
        }
        fn marks_support(&self) -> MarksSupport {
            *recorded(&self.marks)
        }
        fn answers_raw(&self) -> bool {
            self.raw
        }
        fn variant_count(&self) -> u32 {
            recorded(&self.script).count.max(1)
        }
        fn start(&mut self, request: EngineRunRequest) -> Result<(), String> {
            if let Some(refusal) = recorded(&self.script).start_refused.clone() {
                return Err(refusal);
            }
            let mut calls = recorded(&self.calls);
            calls.variant_indices.push(request.variant_index);
            calls.started = Some((request.page_idx, request.region.size[0], request.masks.len()));
            calls.run_region = Some(request.region);
            calls.run_marks = Some(request.marks);
            Ok(())
        }
        fn poll(&mut self, _ctx: &egui::Context) -> EnginePoll {
            recorded(&self.calls).polls += 1;
            match recorded(&self.script).answers.pop_front() {
                Some(answer) => answer,
                None => std::mem::replace(&mut self.answer, EnginePoll::Idle),
            }
        }
        fn cancel(&mut self) {
            recorded(&self.calls).cancels += 1;
        }
        fn set_backend_available(&mut self, available: bool) {
            recorded(&self.calls).backend = Some(available);
        }
        fn set_torch_available(&mut self, available: bool) {
            recorded(&self.calls).torch = Some(available);
        }
        fn set_region(&mut self, region: Option<OverlayRectPx>, geometry_settled: bool) {
            let mut calls = recorded(&self.calls);
            calls.region = Some(region);
            calls.geometry_settled = Some(geometry_settled);
        }
    }

    /// Installs a single `RecordingEngine` answering `answer`, and returns the tool plus the
    /// shared call record.
    fn tool_with_recording_engine(answer: EnginePoll) -> (RegionEditHost, Arc<Mutex<EngineCalls>>) {
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let mut tool = test_host();
        tool.engines = vec![Box::new(RecordingEngine {
            calls: Arc::clone(&calls),
            answer,
            switch_block: None,
            grid: Arc::new(AtomicUsize::new(1)),
            marks: Arc::new(Mutex::new(MarksSupport::OVERLAY_ONLY)),
            raw: false,
            gate: RunGate::default(),
            script: Arc::default(),
            layers: 1,
            title: "recording",
        })];
        tool.selected = 0;
        (tool, calls)
    }

    /// Two engines can hold two independent multi-gigabyte downloads, so an engine that owns
    /// one closes the picker while it runs. The gate lives in `select_engine`, not only in
    /// the drawing code, because a switch must not depend on a control having been drawn.
    #[test]
    fn an_engine_that_calls_a_switch_unsafe_refuses_it() {
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let busy = |reason: Option<&str>| RecordingEngine {
            calls: Arc::clone(&calls),
            answer: EnginePoll::Idle,
            switch_block: reason.map(str::to_string),
            grid: Arc::new(AtomicUsize::new(1)),
            marks: Arc::new(Mutex::new(MarksSupport::OVERLAY_ONLY)),
            raw: false,
            gate: RunGate::default(),
            script: Arc::default(),
            layers: 1,
            title: "recording",
        };
        let mut tool = test_host();
        tool.engines = vec![Box::new(busy(Some("downloading"))), Box::new(busy(None))];
        tool.selected = 0;

        // The reason the picker puts on the disabled tooltip — never an empty refusal.
        assert_eq!(tool.switch_block_reason().as_deref(), Some("downloading"));
        tool.select_engine(1);
        assert_eq!(tool.selected, 0, "a switch away from a downloading engine must be refused");

        // And the gate is a state, not a latch: it lifts as soon as the engine says so.
        tool.engines[0] = Box::new(busy(None));
        assert!(tool.switch_block_reason().is_none());
        tool.select_engine(1);
        assert_eq!(tool.selected, 1);
    }

    /// The regression this whole round exists to prevent: an engine that is never polled never
    /// drains its channels — a finished run is stranded, and FLUX.2 klein's settings saver,
    /// which lives inside `poll`, never writes, silently losing model paths and prompts on
    /// exit. The host polls once per frame, panel visible or not.
    #[test]
    fn the_selected_engine_is_polled_on_every_frame() {
        let ctx = egui::Context::default();
        let (mut tool, calls) = tool_with_recording_engine(EnginePoll::Idle);
        for _ in 0..3 {
            tool.poll_engine(&ctx);
        }
        assert_eq!(recorded(&calls).polls, 3, "one poll per frame, unconditionally");
    }

    /// The three sections of the main panel reach the engine's three draw methods, each
    /// exactly once — the progress is drawn ONLY in the pinned top, never again inside the
    /// scrolled parameters — for a final-pixel engine and for a raw-answer one, whose scrolled
    /// body also carries the host's «Постобработка» section (an untouched section edits nothing).
    #[test]
    fn each_main_panel_section_draws_its_own_engine_part() {
        let ctx = egui::Context::default();
        let (mut tool, calls) = tool_with_recording_engine(EnginePoll::Idle);
        let raw = raw_engine(EnginePoll::Idle);
        let raw_calls = Arc::clone(&raw.calls);
        let mut raw_tool = host_with_post(HARD_EDGE);
        raw_tool.engines = vec![Box::new(raw)];
        for tool in [&mut tool, &mut raw_tool] {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                tool.draw_main_panel_top(ui);
                tool.draw_main_panel(ui);
                tool.draw_main_panel_bottom(ui);
            })
            .drop_without_applying_deltas();
        }
        for calls in [&calls, &raw_calls] {
            let calls = recorded(calls);
            assert_eq!((calls.progress_draws, calls.parameter_draws, calls.run_options.len()), (1, 1, 1));
        }
        assert_eq!(raw_tool.postprocess.settings(), HARD_EDGE, "drawing the section edits nothing");
    }

    /// `mask_painted` is the MASK stack's answer: marks alone leave it `false` (they never
    /// permit an edit), and one painted mask pixel turns it `true`.
    #[test]
    fn the_run_options_learn_whether_a_mask_is_painted() {
        let ctx = egui::Context::default();
        let (mut tool, calls) = tool_with_recording_engine(EnginePoll::Idle);
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        let draw = |tool: &mut RegionEditHost| {
            ctx.run_ui(egui::RawInput::default(), |ui| tool.draw_main_panel_bottom(ui))
                .drop_without_applying_deltas();
        };
        draw(&mut tool);
        tool.frame.masks_mut().paint_marks_segment((1, 1), (1, 1), 1, Color32::RED, false);
        draw(&mut tool);
        tool.frame.masks_mut().paint_segment((2, 2), (2, 2), 1, false);
        draw(&mut tool);
        let painted: Vec<bool> = recorded(&calls).run_options.iter().map(|ctx| ctx.mask_painted).collect();
        assert_eq!(painted, vec![false, false, true]);
        let reference: Vec<bool> = recorded(&calls).run_options.iter().map(|ctx| ctx.marks_reference).collect();
        assert_eq!(reference, vec![false, false, false], "an overlay-only engine never receives a marks reference");
    }

    /// `marks_reference` says exactly when the next run would carry `RunMarks::Reference`:
    /// marks drawn under the «Отдельный референс» mode, and not once the engine stops offering it.
    #[test]
    fn the_run_options_learn_whether_a_marks_reference_would_travel() {
        let ctx = egui::Context::default();
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let marks = Arc::new(Mutex::new(MarksSupport::new(MarksMode::SeparateReference).with(MarksMode::OverlayOnRegion)));
        let mut tool = test_host();
        tool.engines = vec![Box::new(RecordingEngine {
            calls: Arc::clone(&calls),
            answer: EnginePoll::Idle,
            switch_block: None,
            grid: Arc::new(AtomicUsize::new(1)),
            marks: Arc::clone(&marks),
            raw: false,
            gate: RunGate::default(),
            script: Arc::default(),
            layers: 1,
            title: "recording",
        })];
        tool.selected = 0;
        tool.marks_mode = MarksMode::SeparateReference;
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        let draw = |tool: &mut RegionEditHost| {
            ctx.run_ui(egui::RawInput::default(), |ui| tool.draw_main_panel_bottom(ui)).drop_without_applying_deltas();
        };
        draw(&mut tool);
        tool.frame.masks_mut().paint_marks_segment((1, 1), (1, 1), 1, Color32::RED, false);
        draw(&mut tool);
        *recorded(&marks) = MarksSupport::OVERLAY_ONLY;
        draw(&mut tool);
        let reference: Vec<bool> = recorded(&calls).run_options.iter().map(|ctx| ctx.marks_reference).collect();
        assert_eq!(reference, vec![false, true, false]);
    }

    /// The parameter body is handed the frame's marks facts (drawn, the mode IN FORCE, the
    /// colour, the marks-rectangle binding label), and what it asks for is applied after the
    /// draw: a supported mode and a colour are; a mode the engine does not offer is refused.
    #[test]
    fn the_parameter_body_sees_the_marks_and_its_request_is_applied() {
        let ctx = egui::Context::default();
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let (engine, support) = RecordingEngine::with_marks(MarksSupport::new(MarksMode::SeparateReference).with(MarksMode::OverlayOnRegion), &calls);
        let script = Arc::clone(&engine.script);
        let mut tool = test_host();
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.marks_mode = MarksMode::SeparateReference;
        tool.labels = Arc::new(CleaningLabels { frame_marks_rect: "Ctrl+LMB drag".to_owned(), ..CleaningLabels::default() });
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        tool.frame.set_marks_color(Color32::BLUE);
        let draw = |tool: &mut RegionEditHost| {
            ctx.run_ui(egui::RawInput::default(), |ui| tool.draw_main_panel(ui)).drop_without_applying_deltas();
        };
        let facts = |drawn: bool, mode: MarksMode, color: Color32| Some((drawn, mode, color, "Ctrl+LMB drag".to_owned()));

        draw(&mut tool);
        assert_eq!(recorded(&calls).parameter_marks, facts(false, MarksMode::SeparateReference, Color32::BLUE));

        tool.frame.masks_mut().paint_marks_segment((1, 1), (1, 1), 1, Color32::BLUE, false);
        recorded(&script).parameters_request = ParametersRequest { marks_mode: Some(MarksMode::OverlayOnRegion), marks_color: Some(Color32::RED) };
        draw(&mut tool);
        assert_eq!(recorded(&calls).parameter_marks, facts(true, MarksMode::SeparateReference, Color32::BLUE), "the facts precede the request");
        assert_eq!((tool.marks_mode, tool.frame.marks_color()), (MarksMode::OverlayOnRegion, Color32::RED), "the request is applied after the draw");

        recorded(&script).parameters_request = ParametersRequest { marks_mode: Some(MarksMode::TransparentLayer), marks_color: None };
        draw(&mut tool);
        assert_eq!((tool.marks_mode, tool.frame.marks_color()), (MarksMode::OverlayOnRegion, Color32::RED), "an unoffered mode is refused, the colour untouched");

        // The mode handed in is the one IN FORCE: a choice the engine stopped offering reads
        // as its preference even before the pass moves it.
        recorded(&script).parameters_request = ParametersRequest::default();
        tool.marks_mode = MarksMode::SeparateReference;
        *recorded(&support) = MarksSupport::OVERLAY_ONLY;
        draw(&mut tool);
        assert_eq!(recorded(&calls).parameter_marks, facts(true, MarksMode::OverlayOnRegion, Color32::RED));
    }

    /// A failed run releases the frame and is reported to the user; it must not leave the
    /// frame locked on work that is over.
    #[test]
    fn a_failed_run_releases_the_frame_and_is_reported() {
        let ctx = egui::Context::default();
        let (mut tool, _calls) = tool_with_recording_engine(EnginePoll::Failed("boom".to_string()));
        tool.frame.set_processing(true);
        tool.poll_engine(&ctx);
        assert_eq!(tool.frame.lock(), FrameLock::Free);
        let message = tool.message.as_ref().expect("a failure must be shown");
        assert!(message.error && message.text == "boom", "{message:?}");
    }

    /// «Отменить» must reach the ENGINE, not only the frame: a run left going would keep a
    /// worker and a backend job alive and would answer about a frame the user released.
    #[test]
    fn cancelling_reaches_the_engine() {
        let (mut tool, calls) = tool_with_recording_engine(EnginePoll::Running);
        tool.frame.set_processing(true);
        tool.cancel_run();
        assert_eq!(recorded(&calls).cancels, 1);
        assert_eq!(tool.frame.lock(), FrameLock::Free);
    }

    /// D7 on the ENGINE's answer: a result that is not exactly the frame rectangle never
    /// becomes a pending result, because applying it would nearest-rescale it over the page.
    #[test]
    fn an_engine_answer_of_the_wrong_size_is_refused() {
        let mut tool = test_host();
        tool.frame.set_processing(true);
        tool.accept_result(&egui::Context::default(), egui::ColorImage::filled([8, 8], Color32::WHITE));
        assert!(tool.frame.result().is_none(), "an unplaced frame has no rectangle to match");
        assert!(tool.message.as_ref().is_some_and(|message| message.error));
    }

    // -----------------------------------------------------------------------------------
    // The marks mode
    // -----------------------------------------------------------------------------------

    /// Every mode with the reference and the layer, preferring `preferred`.
    fn all_modes(preferred: MarksMode) -> MarksSupport {
        MarksSupport::new(preferred)
            .with(MarksMode::OverlayOnRegion)
            .with(MarksMode::SeparateReference)
            .with(MarksMode::TransparentLayer)
    }

    /// The user's choice stands while it is supported; an unsupported one becomes the
    /// engine's preferred mode.
    #[test]
    fn the_marks_mode_stays_inside_the_engines_support() {
        let layer_first = all_modes(MarksMode::TransparentLayer);
        assert_eq!(reconcile_marks_mode(MarksMode::SeparateReference, layer_first), MarksMode::SeparateReference);
        let reference_only = MarksSupport::new(MarksMode::SeparateReference);
        assert_eq!(reconcile_marks_mode(MarksMode::TransparentLayer, reference_only), MarksMode::SeparateReference);
        assert_eq!(reconcile_marks_mode(MarksMode::TransparentLayer, MarksSupport::OVERLAY_ONLY), MarksMode::OverlayOnRegion);
    }

    /// A 2x1 region (white, grey) and a marks layer with an opaque red mark on pixel 0.
    fn region_and_marks() -> (egui::ColorImage, Vec<u8>) {
        let region = egui::ColorImage::new([2, 1], vec![Color32::WHITE, Color32::from_rgb(100, 100, 100)]);
        let marks = vec![255, 0, 0, 255, 0, 0, 0, 0];
        (region, marks)
    }

    /// Each mode packages the marks the way the contract says, and an empty layer sends the
    /// region untouched whatever the mode.
    #[test]
    fn the_marks_are_packaged_per_mode() {
        for mode in MarksMode::ALL {
            let (region, marks) = region_and_marks();
            let (sent, extra) = prepare_run_marks(mode, region.clone(), &marks, true).expect("an empty layer always packages");
            assert_eq!(sent, region, "{mode:?}: nothing drawn, nothing changed");
            assert!(matches!(extra, RunMarks::None), "{mode:?}");
        }

        let (region, marks) = region_and_marks();
        let (sent, extra) = prepare_run_marks(MarksMode::OverlayOnRegion, region.clone(), &marks, false).expect("overlay");
        assert_eq!(sent.pixels, vec![Color32::RED, region.pixels[1]], "composited onto the region");
        assert!(matches!(extra, RunMarks::None));

        let (sent, extra) = prepare_run_marks(MarksMode::SeparateReference, region.clone(), &marks, false).expect("reference");
        assert_eq!(sent, region, "the edited region stays clean");
        let RunMarks::Reference(reference) = extra else { panic!("a reference was expected") };
        assert_eq!(reference.pixels, vec![Color32::RED, region.pixels[1]]);

        let (sent, extra) = prepare_run_marks(MarksMode::TransparentLayer, region.clone(), &marks, false).expect("layer");
        assert_eq!(sent, region, "the edited region stays clean");
        let RunMarks::Layer(layer) = extra else { panic!("a layer was expected") };
        assert_eq!((layer.width(), layer.height()), (2, 1));
        assert_eq!(layer.as_raw(), &marks, "the straight-alpha bytes travel as they are");

        for mode in MarksMode::ALL {
            let (region, marks) = region_and_marks();
            assert!(prepare_run_marks(mode, region, &marks[..4], false).is_err(), "{mode:?}: a layer of the wrong size is refused");
        }
    }

    /// A switch starts from the new engine's preference; afterwards the user's choice stands
    /// until the engine stops supporting it, and is then moved to the preferred mode.
    #[test]
    fn the_marks_mode_follows_engine_switches_and_support_changes() {
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let (overlay_engine, _) = RecordingEngine::with_marks(MarksSupport::OVERLAY_ONLY, &calls);
        let (flexible, support) = RecordingEngine::with_marks(all_modes(MarksMode::TransparentLayer), &calls);
        let mut tool = test_host();
        tool.engines = vec![Box::new(overlay_engine), Box::new(flexible)];
        tool.selected = 0;
        tool.marks_mode = MarksMode::OverlayOnRegion;

        tool.select_engine(1);
        assert_eq!(tool.marks_mode, MarksMode::TransparentLayer, "the new engine's preference");
        tool.marks_mode = MarksMode::SeparateReference;
        tool.push_engine_rules();
        assert_eq!(tool.marks_mode, MarksMode::SeparateReference, "a supported choice stands");

        *recorded(&support) = MarksSupport::new(MarksMode::TransparentLayer).with(MarksMode::OverlayOnRegion);
        tool.push_engine_rules();
        assert_eq!(tool.marks_mode, MarksMode::TransparentLayer, "an unsupported choice falls back to the preference");

        tool.select_engine(0);
        assert_eq!(tool.marks_mode, MarksMode::OverlayOnRegion);
    }

    /// The run hands the engine the marks in the selected mode, and the frame's own layers are
    /// not consumed by it.
    #[test]
    fn a_run_carries_the_marks_in_the_selected_mode() {
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let (engine, _) = RecordingEngine::with_marks(all_modes(MarksMode::TransparentLayer), &calls);
        let mut tool = test_host();
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.marks_mode = MarksMode::TransparentLayer;
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        tool.frame.masks_mut().paint_marks_segment((1, 1), (1, 1), 1, Color32::RED, false);
        tool.frame.set_processing(true);

        let region = egui::ColorImage::filled([4, 4], Color32::WHITE);
        tool.hand_region_to_engine(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 4, 4), purpose: LoadPurpose::Run }, region.clone());

        let calls = recorded(&calls);
        assert_eq!(calls.run_region.as_ref(), Some(&region), "a layer-mode run keeps the region clean");
        let Some(RunMarks::Layer(layer)) = calls.run_marks.as_ref() else { panic!("the marks travel as a layer: {:?}", calls.run_marks) };
        assert_eq!(layer.get_pixel(1, 1).0, [255, 0, 0, 255], "the mark the frame holds");
        assert!(!tool.frame.masks().marks_is_empty(), "the frame keeps its marks");
    }

    /// The default (overlay-only) engine gets the marks composited into its region.
    #[test]
    fn a_default_engine_gets_the_marks_inside_the_region() {
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let (engine, _) = RecordingEngine::with_marks(MarksSupport::OVERLAY_ONLY, &calls);
        let mut tool = test_host();
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.marks_mode = MarksMode::OverlayOnRegion;
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        tool.frame.masks_mut().paint_marks_segment((0, 0), (0, 0), 1, Color32::RED, false);
        tool.frame.set_processing(true);

        tool.hand_region_to_engine(
            PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 4, 4), purpose: LoadPurpose::Run },
            egui::ColorImage::filled([4, 4], Color32::WHITE),
        );
        let calls = recorded(&calls);
        let sent = calls.run_region.as_ref().expect("the run started");
        assert_eq!(sent.pixels[0], Color32::RED, "the mark is part of the picture");
        assert_eq!(sent.pixels[3 * 4 + 3], Color32::WHITE, "an unmarked pixel is untouched");
        assert!(matches!(calls.run_marks, Some(RunMarks::None)));
    }

    /// Marks are instructions, never content: a marked pixel the engine handed back untouched
    /// gets the original pixel back, a pixel the engine changed is kept, and an unmarked pixel
    /// is never touched.
    #[test]
    fn untouched_marked_pixels_are_restored_from_the_original() {
        let gray = Color32::from_rgb(100, 100, 100);
        let green = Color32::from_rgb(0, 200, 0);
        // Pixel 0: marked, untouched. 1: marked, repainted by the engine. 2: unmarked,
        // repainted. 3: unmarked, untouched. 4: marked with the colour already under it.
        let original = egui::ColorImage::new([5, 1], vec![Color32::WHITE, Color32::WHITE, gray, gray, Color32::RED]);
        let sent = egui::ColorImage::new([5, 1], vec![Color32::RED, Color32::RED, gray, gray, Color32::RED]);
        let mut result = egui::ColorImage::new([5, 1], vec![Color32::RED, green, green, gray, Color32::RED]);
        let restored = restore_untouched_marked_pixels(&mut result, &original, &sent);
        assert_eq!(result.pixels, vec![Color32::WHITE, green, green, gray, Color32::RED]);
        assert_eq!(restored, 1);

        let mut wrong = egui::ColorImage::new([4, 1], vec![Color32::RED; 4]);
        assert_eq!(restore_untouched_marked_pixels(&mut wrong, &original, &sent), 0, "a size mismatch changes nothing");
        assert_eq!(wrong.pixels, vec![Color32::RED; 4]);
    }

    /// End to end through the host: an overlay-mode run sends the marks inside the region, and
    /// the accepted result carries none of the marks the engine did not paint over.
    #[test]
    fn an_overlay_run_never_merges_untouched_marks_into_the_result() {
        let calls = Arc::new(Mutex::new(EngineCalls::default()));
        let (engine, _) = RecordingEngine::with_marks(MarksSupport::OVERLAY_ONLY, &calls);
        let mut tool = test_host();
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.marks_mode = MarksMode::OverlayOnRegion;
        tool.frame.place_for_test(0, rect(0, 0, 4, 4));
        tool.frame.masks_mut().paint_marks_boxes(&[(0, 0, 2, 1)], Color32::RED, false);
        tool.frame.set_processing(true);
        tool.hand_region_to_engine(
            PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 4, 4), purpose: LoadPurpose::Run },
            egui::ColorImage::filled([4, 4], Color32::WHITE),
        );
        let mut answer = recorded(&calls).run_region.clone().expect("the run started");
        assert_eq!(answer.pixels[0], Color32::RED, "the engine saw the marks");
        // The engine repaints pixel 1 and leaves pixel 0 as it got it.
        answer.pixels[1] = Color32::BLUE;
        tool.accept_result(&egui::Context::default(), answer);

        let result = tool.frame.result().expect("the result is pending").image();
        assert_eq!(result.pixels[0], Color32::WHITE, "an untouched mark is taken back out");
        assert_eq!(result.pixels[1], Color32::BLUE, "what the engine painted stays");
        assert!(tool.marks_restore.is_none(), "the restore data goes with the run");
    }

    /// A sampling the selector can no longer finish is cancelled, and the colour it started
    /// from comes back.
    #[test]
    fn an_undrawn_selector_cancels_its_eyedropper() {
        let mut tool = test_host();
        tool.frame.set_paint_target(PaintTarget::Marks);
        let start = tool.frame.marks_color();
        // Nothing drew the selector this frame, so nothing is pending and nothing changes.
        tool.push_engine_rules();
        assert_eq!(tool.frame.marks_color(), start);
        assert!(!tool.marks_color_selector.eyedropper_active());
    }

    /// The shared brush actions resize the brush IN USE, and the frame's Ctrl+Z undoes the last
    /// stroke of its one history.
    #[test]
    fn the_brush_actions_and_the_stroke_undo_reach_the_frame() {
        use crate::input::test_support::{InputBench, key_press, wheel_line};
        let mut tool = test_host();
        tool.frame.place_for_test(0, OverlayRectPx { x: 0, y: 0, w: 16, h: 16 });
        let contexts = tool.input_contexts();
        let mut bench = InputBench::new(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0)));
        let shift = egui::Modifiers { shift: true, ..egui::Modifiers::NONE };
        tool.frame.set_paint_target(PaintTarget::Marks);
        let marks_before = tool.frame.active_brush_mut().radius_px();
        bench.frame(shift, vec![wheel_line(1.0, shift)], &contexts, |_, frame| assert!(tool.apply_input(frame)));
        let marks_after = tool.frame.active_brush_mut().radius_px();
        assert!(marks_after > marks_before, "{marks_before} -> {marks_after}");
        tool.frame.set_paint_target(PaintTarget::Mask);
        assert_eq!(tool.frame.active_brush_mut().radius_px(), ms_tools::MaskBrush::default().radius_px(), "the mask brush is untouched");
        bench.frame(egui::Modifiers::NONE, vec![key_press(egui::Key::Equals, egui::Modifiers::NONE)], &contexts, |_, frame| assert!(tool.apply_input(frame)));
        assert!(tool.frame.active_brush_mut().radius_px() > ms_tools::MaskBrush::default().radius_px(), "`=` grows the mask brush");

        tool.frame.masks_mut().push_undo();
        tool.frame.masks_mut().paint_segment((2, 2), (6, 6), 2, false);
        assert!(!tool.frame.masks().is_blank());
        let ctrl = egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE };
        bench.frame(ctrl, vec![key_press(egui::Key::Z, ctrl)], &contexts, |_, frame| {
            assert!(frame.fired(input::FRAME_UNDO_STROKE).is_some(), "the frame's undo shadows the clean-overlay undo");
            assert!(frame.fired(input::CLEAN_UNDO).is_none());
            assert!(tool.apply_input(frame));
        });
        assert!(tool.frame.masks().is_blank(), "the stroke is undone");
    }

    // -----------------------------------------------------------------------------------
    // Raw answers and the live post-process
    // -----------------------------------------------------------------------------------

    /// Settings with a hard edge and no colour match: the derived result is then exactly
    /// "original outside the mask, model pixel inside it", which the tests can state.
    const HARD_EDGE: PostprocessSettings = PostprocessSettings { mask_feather_px: 0, color_match: false, color_match_local_pct: 0, color_match_scale_px: 24 };

    const GREY: Color32 = Color32::from_rgb(90, 90, 90);
    const MODEL_RED: Color32 = Color32::from_rgb(200, 0, 0);

    /// A recording engine whose runs answer raw pixels and that answers `answer` once.
    fn raw_engine(answer: EnginePoll) -> RecordingEngine {
        RecordingEngine {
            calls: Arc::new(Mutex::new(EngineCalls::default())),
            answer,
            switch_block: None,
            grid: Arc::new(AtomicUsize::new(1)),
            marks: Arc::new(Mutex::new(MarksSupport::OVERLAY_ONLY)),
            raw: true,
            gate: RunGate::default(),
            script: Arc::default(),
            layers: 1,
            title: "recording",
        }
    }

    /// A test host whose live post-process settings are `settings`, loaded (no file involved).
    fn host_with_post(settings: PostprocessSettings) -> RegionEditHost {
        let mut tool = test_host();
        tool.postprocess = PostprocessStore::loaded_for_tests(settings);
        tool
    }

    /// An 8x8 frame with a 4x4 mask block in its centre; the run is handed over a grey region,
    /// so the host holds a capture. Returns the tool (live settings `settings`) and the run mask.
    fn raw_run(settings: PostprocessSettings) -> (RegionEditHost, Vec<u8>) {
        let mut tool = host_with_post(settings);
        tool.engines = vec![Box::new(raw_engine(EnginePoll::Idle))];
        tool.selected = 0;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        let mask: Vec<u8> = (0..64).map(|idx| if (2..6).contains(&(idx % 8)) && (2..6).contains(&(idx / 8)) { 255 } else { 0 }).collect();
        assert!(tool.frame.masks_mut().set_active_from_alpha(&mask));
        tool.frame.set_processing(true);
        tool.hand_region_to_engine(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::Run }, egui::ColorImage::filled([8, 8], GREY));
        assert!(tool.run_capture.is_some(), "a raw-answer engine's run keeps the unmarked region");
        assert!(tool.marks_restore.is_none(), "the capture replaces the marks restore");
        (tool, mask)
    }

    /// The model's raw answer for `mask`: red everywhere (a VAE round trip repaints every pixel).
    fn raw_answer(mask: Vec<u8>) -> RawRegionResult {
        RawRegionResult { image: egui::ColorImage::filled([8, 8], MODEL_RED), mask, sample_mask: None, whole_region: false }
    }

    /// One frame's post-process drive, in `draw_overlay_ui`'s order: the request half before
    /// the pass, the poll half after the engine poll.
    fn drive(tool: &mut RegionEditHost, ctx: &egui::Context) {
        tool.request_postprocess(ctx);
        tool.poll_postprocess(ctx);
    }

    /// Drives the post-process until no derivation is in flight and a result is shown.
    fn settle(tool: &mut RegionEditHost, ctx: &egui::Context) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            drive(tool, ctx);
            if tool.pending_raw.as_ref().is_none_or(|pending| !pending.settling()) && tool.frame.result().is_some() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "the post-process never settled: {:?}", tool.message);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// A `DoneRaw` answer goes through the engine poll and the worker: the frame stays
    /// `Processing` until the first derivation lands, then holds the derived result.
    #[test]
    fn a_raw_answer_lands_as_a_result_after_the_worker() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.engines = vec![Box::new(raw_engine(EnginePoll::DoneRaw(raw_answer(mask.clone()))))];
        tool.poll_engine(&ctx);
        assert!(tool.pending_raw.is_some(), "the raw answer started the post-process");
        assert!(tool.run_capture.is_none(), "the capture moved into the worker");
        assert_eq!(tool.frame.lock(), FrameLock::Processing, "no result before the first derivation");
        settle(&mut tool, &ctx);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert!(tool.frame.buttons().apply);
        let shown = tool.frame.result().expect("the derived result is pending").image();
        for (idx, pixel) in shown.pixels.iter().enumerate() {
            let expected = if mask[idx] == 0 { GREY } else { MODEL_RED };
            assert_eq!(*pixel, expected, "pixel {idx}");
        }
    }

    /// A settings change while the result is pending re-derives it in place: «Применить» is
    /// closed while the recompute runs and opens again with the new pixels.
    #[test]
    fn a_settings_change_replaces_the_pending_result() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer(mask.clone()));
        settle(&mut tool, &ctx);
        let before = tool.frame.result().expect("pending").image().clone();

        tool.postprocess.edit(PostprocessSettings { mask_feather_px: 3, ..HARD_EDGE });
        // The request half alone: the poll half could already land a fast worker's answer.
        tool.request_postprocess(&ctx);
        assert!(tool.frame.result_settling(), "the change is being derived");
        let buttons = tool.frame.buttons();
        assert!(!buttons.apply && buttons.compare && buttons.cancel, "{buttons:?}");
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending, "a re-derivation never toggles `processing`");
        assert!(tool.frame.status_text() == t!("cleaning.region_frame.status.result_settling"));

        settle(&mut tool, &ctx);
        drive(&mut tool, &ctx);
        assert!(!tool.frame.result_settling());
        assert!(tool.frame.buttons().apply);
        let after = tool.frame.result().expect("still pending").image();
        assert_ne!(after.pixels, before.pixels, "the feather changed the edge of the mask");
        for (idx, pixel) in after.pixels.iter().enumerate() {
            if mask[idx] == 0 {
                assert_eq!(*pixel, GREY, "outside the mask nothing changes: pixel {idx}");
            }
        }
    }

    /// A settings change and an apply in the SAME frame: the request half (run before the
    /// frame pass) already closes «Применить», so the pass drops the queued apply instead of
    /// merging the image of the previous settings, and nothing about it waits for the poll.
    #[test]
    fn an_apply_in_the_frame_of_a_settings_change_is_dropped() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer(mask));
        settle(&mut tool, &ctx);
        assert!(tool.frame.buttons().apply, "the settled result can be applied");

        // This frame's panel body: a dial changes and «Применить» is queued.
        tool.postprocess.edit(PostprocessSettings { mask_feather_px: 5, ..HARD_EDGE });
        tool.frame.request_apply();
        // `draw_overlay_ui` before the pass.
        tool.request_postprocess(&ctx);
        assert!(tool.frame.result_settling(), "the change is in flight before the pass runs");
        assert!(!tool.frame.buttons().apply, "the pass folds the queued apply against a closed button");
    }

    /// «Отменить» drops the worker and everything the run kept.
    #[test]
    fn cancelling_drops_the_post_process() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer(mask));
        settle(&mut tool, &ctx);
        tool.cancel_run();
        assert!(tool.pending_raw.is_none() && tool.run_capture.is_none());
        assert!(!tool.frame.result_settling());
        assert!(tool.frame.result().is_none());
        drive(&mut tool, &ctx);
        assert!(tool.frame.result().is_none(), "nothing comes back after a cancel");
    }

    /// In overlay-marks mode the model saw the marks, but the composite base is the UNMARKED
    /// region: outside the mask, a mark never reaches the result.
    #[test]
    fn an_overlay_raw_run_keeps_the_unmarked_original_outside_the_mask() {
        let ctx = egui::Context::default();
        let engine = raw_engine(EnginePoll::Idle);
        let calls = Arc::clone(&engine.calls);
        let mut tool = host_with_post(HARD_EDGE);
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.marks_mode = MarksMode::OverlayOnRegion;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        let mask: Vec<u8> = (0..64).map(|idx| if idx >= 32 { 255 } else { 0 }).collect();
        assert!(tool.frame.masks_mut().set_active_from_alpha(&mask));
        // A mark on row 0 (outside the mask) and one on row 6 (inside it).
        tool.frame.masks_mut().paint_marks_boxes(&[(0, 0, 3, 1), (0, 6, 3, 7)], Color32::BLUE, false);
        tool.frame.set_processing(true);
        tool.hand_region_to_engine(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::Run }, egui::ColorImage::filled([8, 8], GREY));
        let sent = recorded(&calls).run_region.clone().expect("the run started");
        assert_eq!(sent.pixels[0], Color32::BLUE, "the model saw the marks");
        assert_eq!(sent.pixels[6 * 8], Color32::BLUE, "inside the mask too");
        // The model hands every pixel back repainted: the marks it got, plus red in the mask.
        let mut image = sent.clone();
        for (idx, pixel) in image.pixels.iter_mut().enumerate() {
            if mask[idx] != 0 {
                *pixel = MODEL_RED;
            }
        }
        tool.accept_raw_result(&ctx, RawRegionResult { image, mask: mask.clone(), sample_mask: None, whole_region: false });
        settle(&mut tool, &ctx);
        let shown = tool.frame.result().expect("pending").image();
        for (idx, pixel) in shown.pixels.iter().enumerate() {
            let expected = if mask[idx] == 0 { GREY } else { MODEL_RED };
            assert_eq!(*pixel, expected, "pixel {idx}");
        }
    }

    /// The two halves of the `DoneRaw` <-> `answers_raw` pairing: a raw answer for a run that
    /// kept nothing (a final-pixel engine answering raw), and final pixels for a run that kept a
    /// capture (a raw engine answering `Done`), are both refused.
    #[test]
    fn a_broken_raw_pairing_is_refused() {
        let ctx = egui::Context::default();
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        tool.frame.set_processing(true);
        tool.accept_raw_result(&ctx, raw_answer(vec![255; 64]));
        assert!(tool.pending_raw.is_none() && tool.frame.result().is_none());
        assert_eq!(tool.frame.lock(), FrameLock::Free, "the refusal releases the frame");
        assert!(tool.message.as_ref().is_some_and(|message| message.error));

        let (mut tool, _mask) = raw_run(HARD_EDGE);
        tool.engines = vec![Box::new(raw_engine(EnginePoll::Done(egui::ColorImage::filled([8, 8], MODEL_RED))))];
        tool.poll_engine(&ctx);
        assert!(tool.frame.result().is_none(), "final pixels from a raw-answer run are refused");
        assert!(tool.run_capture.is_none());
        assert!(tool.message.as_ref().is_some_and(|message| message.error));
        assert_ne!(tool.frame.lock(), FrameLock::Processing, "the refusal releases the frame");
    }

    /// The post settings are the HOST's: a raw variant keeps following them after a switch to an
    /// engine that answers final pixels, and the selected engine is never asked for them.
    #[test]
    fn post_settings_follow_the_host_not_the_engine() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer(mask.clone()));
        settle(&mut tool, &ctx);
        let before = tool.frame.result().expect("pending").image().clone();

        // The selection moves to a final-pixel engine (set directly: the switch rule is not
        // this test's subject).
        tool.engines.push(Box::new(RecordingEngine::idle()));
        tool.selected = 1;
        assert!(!tool.engine().is_some_and(AiEngine::answers_raw));
        assert!(tool.postprocess_section_shown(), "the shown raw variant keeps the section");

        tool.postprocess.edit(PostprocessSettings { mask_feather_px: 3, ..HARD_EDGE });
        tool.request_postprocess(&ctx);
        assert!(tool.frame.result_settling(), "the raw variant follows the host's settings");
        settle_shown(&mut tool, &ctx);
        assert_ne!(tool.frame.result().expect("still pending").image().pixels, before.pixels, "and is re-derived");
        assert!(tool.frame.buttons().apply);
    }

    /// The section is drawn while the selected engine answers raw pixels, or while the shown
    /// variant is a raw one; a final-pixel engine with no raw variant has no section.
    #[test]
    fn the_section_shows_for_a_raw_engine_or_a_raw_variant() {
        let ctx = egui::Context::default();
        let (mut tool, _calls) = tool_with_recording_engine(EnginePoll::Idle);
        assert!(!tool.postprocess_section_shown(), "a final-pixel engine and nothing shown");
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        tool.accept_result(&ctx, egui::ColorImage::filled([8, 8], MODEL_RED));
        assert!(!tool.postprocess_section_shown(), "a final variant does not follow the settings");

        let (mut tool, mask) = raw_run(HARD_EDGE);
        assert!(tool.postprocess_section_shown(), "a raw-answer engine, before any result");
        tool.accept_raw_result(&ctx, raw_answer(mask));
        settle(&mut tool, &ctx);
        tool.engines = vec![Box::new(RecordingEngine::idle())];
        assert!(tool.postprocess_section_shown(), "a raw variant is shown");
        tool.cancel_run();
        assert!(!tool.postprocess_section_shown(), "nothing raw left, a final-pixel engine selected");
    }

    // -----------------------------------------------------------------------------------
    // Generation variants
    // -----------------------------------------------------------------------------------

    const MODEL_BLUE: Color32 = Color32::from_rgb(0, 0, 200);

    /// A raw answer of `colour` everywhere for `mask`.
    fn raw_answer_of(colour: Color32, mask: Vec<u8>) -> RawRegionResult {
        RawRegionResult { image: egui::ColorImage::filled([8, 8], colour), mask, sample_mask: None, whole_region: false }
    }

    /// Hands one more run over a grey region, as «Обработать» does after its load.
    fn run_again(tool: &mut RegionEditHost) {
        tool.frame.set_processing(true);
        tool.hand_region_to_engine(PendingLoad { job_id: 2, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::Run }, egui::ColorImage::filled([8, 8], GREY));
    }

    /// A settled raw frame holding two variants, red (0) and blue (1), blue shown.
    fn two_raw_variants(ctx: &egui::Context) -> (RegionEditHost, Vec<u8>) {
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(ctx, raw_answer_of(MODEL_RED, mask.clone()));
        settle(&mut tool, ctx);
        run_again(&mut tool);
        tool.accept_raw_result(ctx, raw_answer_of(MODEL_BLUE, mask.clone()));
        settle(&mut tool, ctx);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        (tool, mask)
    }

    /// The pixel in the middle of the mask of the shown result.
    fn shown_centre(tool: &RegionEditHost) -> Color32 {
        tool.frame.result().expect("a result is shown").image().pixels[4 * 8 + 4]
    }

    /// A frame of final pixels: two runs make two variants, the row appears and either result
    /// can be brought back.
    #[test]
    fn a_second_run_keeps_the_first_result() {
        let ctx = egui::Context::default();
        let mut tool = test_host();
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        tool.accept_result(&ctx, egui::ColorImage::filled([8, 8], MODEL_RED));
        assert!(tool.variants.row(|_| String::new()).is_none(), "one variant needs no switcher");
        tool.frame.set_processing(true);
        tool.accept_result(&ctx, egui::ColorImage::filled([8, 8], MODEL_BLUE));

        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert_eq!(tool.variants.row(|_| String::new()).map(|row| row.shown), Some(1), "the new generation is jumped to");
        assert_eq!(shown_centre(&tool), MODEL_BLUE);
        tool.apply_pick(&ctx, VariantPick::Prev);
        assert_eq!(shown_centre(&tool), MODEL_RED, "the first result is still there");
        tool.apply_pick(&ctx, VariantPick::Prev);
        assert_eq!(shown_centre(&tool), MODEL_BLUE, "the arrows wrap");
    }

    /// The `result().is_none()` trap: with a result already shown, a further raw answer must
    /// still end `Processing`, and must land beside the first result, not over it.
    #[test]
    fn a_second_raw_answer_lands_and_ends_processing() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_RED, mask.clone()));
        settle(&mut tool, &ctx);

        run_again(&mut tool);
        assert_eq!(tool.frame.lock(), FrameLock::Processing);
        assert!(tool.frame.result().is_some(), "the first result stays on screen under the run");
        assert_eq!(shown_centre(&tool), MODEL_RED);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_BLUE, mask));
        assert_eq!(tool.frame.lock(), FrameLock::Processing, "the landing derivation is part of the run");
        settle(&mut tool, &ctx);

        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert_eq!(shown_centre(&tool), MODEL_BLUE);
        assert_eq!(tool.variants.row(|_| String::new()).map(|row| row.order.len()), Some(2));
        assert!(tool.frame.buttons().apply);
    }

    /// The second half of the trap: a landing that fails must release the frame too, keep what
    /// was there, and consume no generation number.
    #[test]
    fn a_failed_second_derivation_releases_processing() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_RED, mask.clone()));
        settle(&mut tool, &ctx);
        run_again(&mut tool);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_BLUE, mask));

        tool.fail_postprocess(&PostprocessFailure::WorkerGone { generation: 1 });

        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert!(tool.pending_raw.is_none());
        assert_eq!(shown_centre(&tool), MODEL_RED);
        assert!(tool.variants.row(|_| String::new()).is_none(), "the failed run added nothing");
        assert!(tool.message.as_ref().is_some_and(|message| message.error));
    }

    /// An engine failure on a further run leaves every result and releases the frame.
    #[test]
    fn a_failed_run_keeps_every_result() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        run_again(&mut tool);
        tool.engines = vec![Box::new(raw_engine(EnginePoll::Failed("no".to_string())))];
        tool.poll_engine(&ctx);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert_eq!(tool.variants.row(|_| String::new()).map(|row| row.order.len()), Some(2));
        assert!(tool.run_capture.is_none());
    }

    /// «Отменить» under a further run stops the run alone, and a landing derivation with it.
    #[test]
    fn cancelling_a_second_run_keeps_the_first() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_RED, mask.clone()));
        settle(&mut tool, &ctx);
        run_again(&mut tool);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_BLUE, mask));
        assert!(tool.landing_worker());

        tool.cancel_work();

        assert!(tool.pending_raw.is_none(), "the landing is dropped");
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending, "the frame falls back to the held result");
        assert!(!tool.variants.is_empty());
        assert_eq!(shown_centre(&tool), MODEL_RED);
        drive(&mut tool, &ctx);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending, "nothing comes back after a cancel");
    }

    /// A worker on a stored variant is no work of the run: it survives a run's cancel.
    #[test]
    fn cancelling_a_run_leaves_the_worker_of_a_stored_variant() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_RED, mask));
        settle(&mut tool, &ctx);
        run_again(&mut tool);
        tool.cancel_work();
        assert!(tool.pending_raw.is_some());
    }

    /// «Отменить» with nothing running drops every variant, keeps the mask, and frees the row.
    #[test]
    fn cancelling_without_a_run_drops_every_variant() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.cancel_run();
        assert!(tool.variants.is_empty() && tool.pending_raw.is_none());
        assert!(tool.frame.result().is_none());
        assert_eq!(tool.frame.lock(), FrameLock::MaskPainted, "the mask stays for the next run");
        drive(&mut tool, &ctx);
        assert!(tool.frame.result().is_none(), "nothing comes back after a cancel");
    }

    /// A pick onto a variant derived with other settings closes «Применить» in the very call:
    /// no frame sees that image as current.
    #[test]
    fn switching_to_a_stale_variant_settles_synchronously() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.postprocess.edit(PostprocessSettings { mask_feather_px: 2, ..HARD_EDGE });
        settle_shown(&mut tool, &ctx);

        tool.apply_pick(&ctx, VariantPick::At(0));

        assert_eq!(shown_centre(&tool), MODEL_RED, "the pick shows the variant at once");
        assert!(tool.frame.result_settling());
        assert!(!tool.frame.buttons().apply);
        let lineage = tool.variants.shown().and_then(Variant::lineage);
        assert_eq!(tool.pending_raw.as_ref().map(PendingRaw::lineage), lineage, "the worker moved to it");
        settle_shown(&mut tool, &ctx);
        assert!(tool.frame.buttons().apply, "and «Применить» opens when it is derived");
    }

    /// Drives until the shown variant describes the live settings.
    fn settle_shown(tool: &mut RegionEditHost, ctx: &egui::Context) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            drive(tool, ctx);
            if !tool.frame.result_settling() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "the shown variant never settled: {:?}", tool.message);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// A pick onto a variant that already describes the live settings is free: full upload, no
    /// worker, «Применить» open at once.
    #[test]
    fn switching_to_a_current_variant_starts_no_worker() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.pending_raw = None;
        tool.apply_pick(&ctx, VariantPick::At(0));
        assert!(tool.pending_raw.is_none());
        assert!(!tool.frame.result_settling());
        assert!(tool.frame.buttons().apply);
    }

    /// A dial moved while a raw answer lands: the landing follows the dial, and the variant it
    /// makes is current. The variant shown under the run is stale meanwhile; that shuts nothing
    /// more than `Processing` already does, and it is derived when it is next shown.
    #[test]
    fn a_dial_during_a_landing_retargets_after_it() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_RED, mask.clone()));
        settle(&mut tool, &ctx);
        run_again(&mut tool);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_BLUE, mask));
        let landing = tool.pending_raw.as_ref().map(PendingRaw::lineage);
        let dial = PostprocessSettings { mask_feather_px: 4, ..HARD_EDGE };
        tool.postprocess.edit(dial);
        tool.request_postprocess(&ctx);
        assert_eq!(tool.pending_raw.as_ref().map(PendingRaw::lineage), landing, "the landing outranks a re-derivation");
        assert_eq!(tool.pending_raw.as_ref().map(PendingRaw::effective), Some(dial.effective()), "and follows the dial");

        settle(&mut tool, &ctx);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert!(!tool.frame.result_settling(), "the new variant describes the dial");
        tool.apply_pick(&ctx, VariantPick::At(0));
        assert!(tool.frame.result_settling(), "the older one catches up when shown");
        assert!(tool.pending_raw.is_some());
    }

    /// A failed re-derivation makes that one variant final: the frame stops settling, the
    /// others keep following the dials.
    #[test]
    fn a_later_failure_makes_only_that_variant_final() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.postprocess.edit(PostprocessSettings { mask_feather_px: 2, ..HARD_EDGE });
        drive(&mut tool, &ctx);
        assert!(tool.frame.result_settling());

        tool.fail_postprocess(&PostprocessFailure::WorkerGone { generation: 2 });
        tool.reconcile_postprocess(&ctx);

        assert!(!tool.frame.result_settling(), "a final variant has nothing to settle");
        assert!(tool.frame.buttons().apply);
        assert!(tool.pending_raw.is_none());
        tool.apply_pick(&ctx, VariantPick::At(0));
        assert!(tool.frame.result_settling(), "the other variant still follows the settings");
    }

    /// The frame's result, which is what «Применить» merges, is the shown variant, and a merge
    /// releases all of them.
    #[test]
    fn apply_merges_the_shown_variant() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.apply_pick(&ctx, VariantPick::At(0));
        let shown = tool.variants.shown().map(|variant| Arc::clone(variant.image())).expect("a variant is shown");
        assert_eq!(tool.frame.result().expect("shown").image().pixels, shown.pixels);
        assert_eq!(shown_centre(&tool), MODEL_RED);

        tool.release_after_apply();

        assert!(tool.variants.is_empty() && tool.pending_raw.is_none());
        assert_eq!(tool.frame.lock(), FrameLock::Free);
    }

    /// A tool switch throws everything away, as it always did with one result.
    #[test]
    fn deactivate_drops_every_variant() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        let mut canvas = CanvasView::default();
        tool.deactivate(&mut canvas);
        assert!(tool.variants.is_empty() && tool.pending_raw.is_none());
        assert_eq!(tool.frame.lock(), FrameLock::Free);
    }

    /// A store at its budget refuses the next run by name and keeps what it holds; the first
    /// run of a frame is never refused.
    #[test]
    fn the_budget_refuses_a_new_run_and_keeps_the_results() {
        let ctx = egui::Context::default();
        let mut tool = test_host();
        tool.engines = vec![Box::new(RecordingEngine::idle())];
        tool.selected = 0;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        tool.variant_budget_bytes = 16;
        assert_eq!(tool.run_block_reason(), None, "a first single run always fits");

        tool.accept_result(&ctx, egui::ColorImage::filled([8, 8], MODEL_RED));
        let reason = tf!("cleaning.tools.area_editor.variants_budget_error", used = 0, budget = 0);
        assert_eq!(tool.run_block_reason(), Some(reason));
        assert!(!tool.variants.is_empty(), "the budget never drops a variant");
        tool.variant_budget_bytes = usize::MAX;
        assert_eq!(tool.run_block_reason(), None);
    }

    /// `FrameButtons` closes it; the path restates it, as it does for settling: a reset under a
    /// run would strand the run.
    #[test]
    fn an_apply_is_refused_while_a_run_is_in_flight() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        run_again(&mut tool);
        let mut canvas = CanvasView::default();
        tool.apply_result(&mut canvas);
        assert_eq!(tool.frame.lock(), FrameLock::Processing);
        assert!(!tool.variants.is_empty());
        assert_eq!(tool.message.as_ref().map(|message| message.text.clone()), Some(t!("cleaning.region_frame.status.processing").to_string()));
    }

    /// The chrome's «Стереть маску» is closed under a result and its host half re-checks, so a
    /// result or a run in the load phase can never lose the mask it was made from.
    #[test]
    fn the_chrome_clear_is_refused_while_a_result_is_held() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = two_raw_variants(&ctx);
        let painted = mask.iter().filter(|byte| **byte != 0).count();
        assert!(!tool.frame.buttons().clear_mask);
        tool.clear_requested_mask();
        let active = tool.frame.masks().active();
        assert_eq!(tool.frame.masks().layer_set_px(active), painted);
        tool.cancel_run();
        tool.clear_requested_mask();
        assert!(tool.frame.masks().is_empty(), "a released frame clears as ever");
    }

    // -----------------------------------------------------------------------------------
    // Sequences: several variants from one «Обработать»
    // -----------------------------------------------------------------------------------

    /// A frame over a scripted final-pixels engine whose `variant_count()` answers `count`, with a
    /// painted mask. Returns the tool, the call record and the script.
    fn sequence_host(count: u32) -> (RegionEditHost, Arc<Mutex<EngineCalls>>, Arc<Mutex<EngineScript>>) {
        let engine = RecordingEngine::idle();
        let (calls, script) = (Arc::clone(&engine.calls), Arc::clone(&engine.script));
        recorded(&script).count = count;
        let mut tool = test_host();
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        assert!(tool.frame.masks_mut().set_active_from_alpha(&[255u8; 64]));
        (tool, calls, script)
    }

    /// «Обработать» up to the hand-off: the count is frozen, the region arrives.
    fn press_process(tool: &mut RegionEditHost) {
        tool.frame.set_processing(true);
        tool.open_sequence();
        tool.hand_region_to_engine(PendingLoad { job_id: 9, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::Run }, egui::ColorImage::filled([8, 8], GREY));
    }

    /// One frame's polls, in `draw_overlay_ui`'s order.
    fn sequence_frame(tool: &mut RegionEditHost, ctx: &egui::Context) {
        tool.poll_engine(ctx);
        tool.poll_postprocess(ctx);
        tool.advance_sequence();
    }

    /// Scripts one answer, then runs the frame that takes it.
    fn answer_with(tool: &mut RegionEditHost, ctx: &egui::Context, script: &Arc<Mutex<EngineScript>>, answer: EnginePoll) {
        recorded(script).answers.push_back(answer);
        sequence_frame(tool, ctx);
    }

    fn final_answer(colour: Color32) -> EnginePoll {
        EnginePoll::Done(egui::ColorImage::filled([8, 8], colour))
    }

    /// The label position of a flat index, as the row reads it.
    fn label_of(tool: &RegionEditHost, flat: usize) -> Option<(usize, usize, usize)> {
        tool.variants.row(|_| String::new())?.order.pos(flat).map(|pos| (pos.generation, pos.n, pos.of))
    }

    /// Each run starts in the frame the last one landed, with the next index, and the frame
    /// stays `Processing` until the last one.
    #[test]
    fn a_sequence_starts_each_variant_after_the_last_landed() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(3);
        press_process(&mut tool);
        assert_eq!(recorded(&calls).variant_indices, vec![0]);

        answer_with(&mut tool, &ctx, &script, EnginePoll::Running);
        assert_eq!(recorded(&calls).variant_indices, vec![0], "nothing starts before a landing");
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        assert_eq!(recorded(&calls).variant_indices, vec![0, 1]);
        assert_eq!(tool.frame.lock(), FrameLock::Processing, "the gap is held");
        assert!(tool.message.as_ref().is_some_and(|message| message.text == tf!("cleaning.tools.area_editor.variant_progress_status", n = 1, of = 3)));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        assert_eq!(recorded(&calls).variant_indices, vec![0, 1, 2]);
        answer_with(&mut tool, &ctx, &script, final_answer(GREY));
        assert_eq!(recorded(&calls).variant_indices, vec![0, 1, 2], "three planned, three run");
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert!(tool.sequence.is_none());
        assert_eq!(label_of(&tool, 2), Some((1, 3, 3)));
    }

    /// The later runs reuse the first run's input: no second region load, and each gets the same
    /// pixels even when the frame's stack could change.
    #[test]
    fn a_sequence_loads_the_region_once() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(2);
        let first_job = tool.next_job_id;
        press_process(&mut tool);
        let first_region = recorded(&calls).run_region.clone().expect("started");
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        assert_eq!(tool.next_job_id, first_job, "no load job was queued for the second variant");
        assert!(tool.pending_load.is_none());
        assert_eq!(recorded(&calls).run_region.as_ref().map(|region| region.pixels.clone()), Some(first_region.pixels));
    }

    /// A raw variant counts as landed only after its derivation, so at most one landing exists.
    #[test]
    fn a_raw_sequence_waits_for_the_landing() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        let engine = raw_engine(EnginePoll::Idle);
        let (calls, script) = (Arc::clone(&engine.calls), Arc::clone(&engine.script));
        recorded(&script).count = 2;
        tool.engines = vec![Box::new(engine)];
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, EnginePoll::DoneRaw(raw_answer_of(MODEL_RED, mask.clone())));
        assert!(tool.landing_worker());
        assert_eq!(recorded(&calls).variant_indices, vec![0], "the next run waits for the derivation");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while recorded(&calls).variant_indices.len() < 2 {
            sequence_frame(&mut tool, &ctx);
            assert!(std::time::Instant::now() < deadline, "the second variant never started");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(tool.frame.lock(), FrameLock::Processing);
        assert!(tool.run_capture.is_some(), "the second run shares the generation's capture");
        answer_with(&mut tool, &ctx, &script, EnginePoll::DoneRaw(raw_answer_of(MODEL_BLUE, mask)));
        settle(&mut tool, &ctx);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert_eq!(shown_centre(&tool), MODEL_RED, "the first variant stays on screen");
        assert_eq!(label_of(&tool, 1), Some((1, 2, 2)));
    }

    /// The «Постобработка» attention fires once per generation, when its first RAW variant
    /// lands: a later variant of the same generation does not re-arm it, a new generation does,
    /// and final pixels never arm it.
    #[test]
    fn the_first_raw_variant_of_a_generation_calls_attention() {
        let ctx = egui::Context::default();
        let (mut tool, mask) = raw_run(HARD_EDGE);
        let engine = raw_engine(EnginePoll::Idle);
        let (calls, script) = (Arc::clone(&engine.calls), Arc::clone(&engine.script));
        recorded(&script).count = 2;
        tool.engines = vec![Box::new(engine)];
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, EnginePoll::DoneRaw(raw_answer_of(MODEL_RED, mask.clone())));
        assert!(!tool.postprocess_attention.is_pending(), "nothing landed yet: the derivation runs");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while recorded(&calls).variant_indices.len() < 2 {
            sequence_frame(&mut tool, &ctx);
            assert!(std::time::Instant::now() < deadline, "the second variant never started");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(tool.postprocess_attention.is_armed(), "the first raw variant arms it");
        // The section is drawn: the attention runs.
        assert!(tool.postprocess_attention.begin_frame(0.0).force_open);

        answer_with(&mut tool, &ctx, &script, EnginePoll::DoneRaw(raw_answer_of(MODEL_BLUE, mask.clone())));
        settle(&mut tool, &ctx);
        assert_eq!(label_of(&tool, 1), Some((1, 2, 2)));
        assert!(tool.postprocess_attention.is_pending() && !tool.postprocess_attention.is_armed(), "the second variant of the generation does not re-arm it");

        run_again(&mut tool);
        tool.accept_raw_result(&ctx, raw_answer_of(MODEL_RED, mask));
        settle(&mut tool, &ctx);
        assert!(tool.postprocess_attention.is_armed(), "a new generation arms it again");

        let (mut tool, _calls, script) = sequence_host(2);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert!(!tool.postprocess_attention.is_pending(), "final pixels never call for the post-process");
    }

    /// The attention goes with the variants it was about — «Отменить», «Применить», a tool
    /// switch — but survives an engine switch: the section is the host's.
    #[test]
    fn cancel_apply_and_deactivate_clear_the_attention() {
        let ctx = egui::Context::default();
        let (mut tool, _mask) = two_raw_variants(&ctx);
        assert!(tool.postprocess_attention.is_armed());
        tool.cancel_run();
        assert!(!tool.postprocess_attention.is_pending(), "cancel");

        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.release_after_apply();
        assert!(!tool.postprocess_attention.is_pending(), "apply");

        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.deactivate(&mut CanvasView::default());
        assert!(!tool.postprocess_attention.is_pending(), "deactivate");

        let (mut tool, _mask) = two_raw_variants(&ctx);
        tool.engines.push(Box::new(raw_engine(EnginePoll::Idle)));
        assert_eq!(tool.engine_switch_refusal(1), None);
        tool.select_engine(1);
        assert_eq!(tool.selected, 1);
        assert!(tool.postprocess_attention.is_armed(), "an engine switch keeps it");
    }

    #[test]
    fn the_second_variant_of_a_generation_does_not_jump() {
        let ctx = egui::Context::default();
        let (mut tool, _calls, script) = sequence_host(3);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        assert!(tool.variants.row(|_| String::new()).is_none(), "one variant shows no row, whatever is planned");
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        assert_eq!(tool.variants.row(|_| String::new()).map(|row| row.shown), Some(0));
        assert_eq!(shown_centre(&tool), MODEL_RED);
        assert_eq!(label_of(&tool, 0), Some((1, 1, 3)), "Y is the plan while the sequence runs");
    }

    /// The first variant of a new generation is jumped to from wherever the user stands.
    #[test]
    fn a_new_generation_jumps_to_its_first_variant() {
        let ctx = egui::Context::default();
        let (mut tool, _calls, script) = sequence_host(2);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(GREY));
        assert_eq!(tool.variants.row(|_| String::new()).map(|row| row.shown), Some(2));
        assert_eq!(shown_centre(&tool), GREY);
        assert_eq!(label_of(&tool, 2), Some((2, 1, 2)));
    }

    /// Variant 3 of 4 fails: what landed stays, Y shrinks to it, the error shows, nothing goes on.
    #[test]
    fn a_failed_variant_stops_the_sequence_and_keeps_what_landed() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(4);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        answer_with(&mut tool, &ctx, &script, EnginePoll::Failed("no".to_string()));
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert!(tool.sequence.is_none());
        assert_eq!(label_of(&tool, 1), Some((1, 2, 2)));
        assert_eq!(recorded(&calls).variant_indices.len(), 3);
        assert!(tool.message.as_ref().is_some_and(|message| message.error));
    }

    #[test]
    fn a_refused_start_stops_the_sequence() {
        let ctx = egui::Context::default();
        let (mut tool, _calls, script) = sequence_host(3);
        press_process(&mut tool);
        recorded(&script).start_refused = Some("refused".to_string());
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending, "never stuck in Processing");
        assert!(tool.sequence.is_none());
        assert_eq!(tool.message.as_ref().map(|message| (message.text.clone(), message.error)), Some(("refused".to_string(), true)));
        assert!(tool.frame.buttons().apply, "the variant that landed can be applied");
    }

    #[test]
    fn a_gate_closing_between_variants_stops_the_sequence() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(3);
        press_process(&mut tool);
        recorded(&script).gate_closed = Some("closed".to_string());
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        assert_eq!(recorded(&calls).variant_indices, vec![0]);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert_eq!(tool.message.as_ref().map(|message| message.text.clone()), Some("closed".to_string()));
    }

    /// «Отменить» at variant 2 of 4 stops the run and the rest, keeps what landed, and shrinks Y.
    /// The engine's cancel ends its run for the host, so nothing more can land.
    #[test]
    fn cancelling_mid_sequence_seals_the_generation() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(4);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        tool.cancel_work();
        assert_eq!(recorded(&calls).cancels, 1);
        assert!(tool.sequence.is_none());
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        assert_eq!(label_of(&tool, 1), Some((1, 2, 2)));
        sequence_frame(&mut tool, &ctx);
        assert_eq!(recorded(&calls).variant_indices, vec![0, 1, 2], "nothing starts after the cancel");
    }

    /// The count is read once, at the press: a dial moved during the sequence waits for the next.
    #[test]
    fn the_count_is_frozen_for_the_sequence() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(2);
        press_process(&mut tool);
        recorded(&script).count = 8;
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        assert_eq!(recorded(&calls).variant_indices, vec![0, 1]);
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
    }

    /// The budget charges the whole count; with nothing held the sentence names the count, and
    /// a single variant stays exempt.
    #[test]
    fn the_budget_charges_the_whole_count() {
        let ctx = egui::Context::default();
        let (mut tool, _calls, script) = sequence_host(4);
        tool.variant_budget_bytes = 16 * 1024 * 1024;
        tool.frame.place_for_test(0, rect(0, 0, 2048, 2048));
        assert_eq!(tool.run_block_reason(), Some(tf!("cleaning.tools.area_editor.variants_budget_count_error", count = 4, budget = 16)));
        recorded(&script).count = 1;
        assert_eq!(tool.run_block_reason(), None);
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        recorded(&script).count = 4;
        assert_eq!(tool.run_block_reason(), None, "a small frame fits");
        tool.accept_result(&ctx, egui::ColorImage::filled([8, 8], MODEL_RED));
        tool.variant_budget_bytes = 16;
        assert_eq!(tool.run_block_reason(), Some(tf!("cleaning.tools.area_editor.variants_budget_error", used = 0, budget = 0)), "with something held the sentence is the held bytes");
    }

    /// An overlay-marks raw generation keeps a second capture image, and the budget charges it:
    /// the same frame that fits unmarked is refused marked, and a single first run still fits.
    #[test]
    fn the_budget_charges_the_marked_capture_of_a_raw_generation() {
        let engine = raw_engine(EnginePoll::Idle);
        let script = Arc::clone(&engine.script);
        let marks = Arc::clone(&engine.marks);
        recorded(&script).count = 2;
        let mut tool = host_with_post(HARD_EDGE);
        tool.engines = vec![Box::new(engine)];
        tool.selected = 0;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        // Two variants at 640 B each, one capture image of 256 B: 1536 B unmarked, 1792 B marked.
        tool.variant_budget_bytes = 1600;
        tool.marks_mode = MarksMode::OverlayOnRegion;
        assert_eq!(tool.run_keeps(), RunKeeps::Raw, "no marks drawn: one capture image");
        assert_eq!(tool.run_block_reason(), None);

        tool.frame.masks_mut().paint_marks_boxes(&[(0, 0, 2, 1)], Color32::RED, false);
        assert_eq!(tool.run_keeps(), RunKeeps::RawMarked);
        assert_eq!(tool.run_block_reason(), Some(tf!("cleaning.tools.area_editor.variants_budget_count_error", count = 2, budget = 0)));

        *recorded(&marks) = MarksSupport::new(MarksMode::SeparateReference);
        tool.marks_mode = MarksMode::SeparateReference;
        assert_eq!(tool.run_keeps(), RunKeeps::Raw, "a separate reference is not kept by the host");
        *recorded(&marks) = MarksSupport::OVERLAY_ONLY;
        tool.marks_mode = MarksMode::OverlayOnRegion;

        recorded(&script).count = 1;
        tool.variant_budget_bytes = 1;
        assert_eq!(tool.run_block_reason(), None, "a first single run is never refused");
    }

    /// The estimate is exactly what such a run holds once landed, with its sample mask.
    #[test]
    fn the_marked_estimate_counts_the_two_images_the_capture_holds() {
        let ctx = egui::Context::default();
        let mut tool = host_with_post(HARD_EDGE);
        tool.engines = vec![Box::new(raw_engine(EnginePoll::Idle))];
        tool.selected = 0;
        tool.marks_mode = MarksMode::OverlayOnRegion;
        tool.frame.place_for_test(0, rect(0, 0, 8, 8));
        tool.frame.masks_mut().paint_marks_boxes(&[(0, 0, 2, 1)], Color32::RED, false);
        let estimate = next_run_bytes(8, 8, tool.run_keeps(), 1);
        tool.frame.set_processing(true);
        tool.hand_region_to_engine(PendingLoad { job_id: 1, page_idx: 0, rect: rect(0, 0, 8, 8), purpose: LoadPurpose::Run }, egui::ColorImage::filled([8, 8], GREY));
        tool.accept_raw_result(&ctx, RawRegionResult { image: egui::ColorImage::filled([8, 8], MODEL_RED), mask: vec![255; 64], sample_mask: Some(vec![255; 64]), whole_region: false });
        settle(&mut tool, &ctx);
        assert_eq!(tool.variants.bytes(), estimate);
    }

    /// A model a worker holds neither blocks the GUI thread nor moves the budget, and the wait
    /// is no error; the next free frame reads the profile. (Same-thread guard: a blocking `lock`
    /// here would never return.)
    #[test]
    fn a_held_model_neither_blocks_nor_changes_the_budget() {
        let model = Mutex::new(CleanOverlaysModel::new_from_pages(&[]));
        recorded(&model).set_memory_profile(MemoryProfile::Maximum);
        let mut tool = test_host();
        let before = tool.variant_budget_bytes;
        let held = recorded(&model);
        tool.read_variant_budget(&model);
        assert_eq!(tool.variant_budget_bytes, before);
        assert!(!tool.budget_poison_logged, "a busy model is no failure");
        drop(held);
        tool.read_variant_budget(&model);
        assert_eq!(tool.variant_budget_bytes, MemoryBudget::for_profile(MemoryProfile::Maximum).region_variant_bytes_usize());
    }

    /// A poisoned model keeps the last value and says so once.
    #[test]
    fn a_poisoned_model_keeps_the_budget() {
        let model = Arc::new(Mutex::new(CleanOverlaysModel::new_from_pages(&[])));
        recorded(&model).set_memory_profile(MemoryProfile::Maximum);
        let poisoner = Arc::clone(&model);
        let panicked = std::thread::spawn(move || {
            let _held = poisoner.lock();
            std::panic::resume_unwind(Box::new("poison the lock"));
        })
        .join();
        assert!(panicked.is_err(), "the thread died holding the lock");
        let mut tool = test_host();
        let before = tool.variant_budget_bytes;
        tool.read_variant_budget(&model);
        assert_eq!(tool.variant_budget_bytes, before);
        assert!(tool.budget_poison_logged);
    }

    /// Overlay marks go into the region once; every variant's answer has its untouched marks
    /// taken back out.
    #[test]
    fn the_marks_stay_out_of_every_variant() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(2);
        tool.marks_mode = MarksMode::OverlayOnRegion;
        tool.frame.masks_mut().paint_marks_boxes(&[(0, 0, 2, 1)], Color32::RED, false);
        press_process(&mut tool);
        let sent = recorded(&calls).run_region.clone().expect("started");
        assert_eq!(sent.pixels[0], Color32::RED, "the engine saw the marks");
        answer_with(&mut tool, &ctx, &script, EnginePoll::Done(sent.clone()));
        assert!(tool.marks_restore.is_some(), "the second run took the shared restore");
        answer_with(&mut tool, &ctx, &script, EnginePoll::Done(sent));
        assert_eq!(tool.frame.lock(), FrameLock::ResultPending);
        for flat in 0..2 {
            tool.apply_pick(&ctx, VariantPick::At(flat));
            assert_eq!(tool.frame.result().expect("shown").image().pixels[0], GREY, "variant {flat}");
        }
    }

    /// A first variant that fails leaves nothing: no generation, no number.
    #[test]
    fn a_failed_first_variant_consumes_no_number() {
        let ctx = egui::Context::default();
        let (mut tool, _calls, script) = sequence_host(3);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, EnginePoll::Failed("no".to_string()));
        assert!(tool.variants.is_empty() && tool.sequence.is_none());
        assert_eq!(tool.frame.lock(), FrameLock::MaskPainted);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        recorded(&script).answers.clear();
        tool.cancel_work();
        assert_eq!(tool.variants.shown_index(), Some(0), "the next run is generation 1");
    }

    /// A pick during a sequence moves the view and leaves the sequence alone.
    #[test]
    fn a_pick_during_a_sequence_does_not_stop_it() {
        let ctx = egui::Context::default();
        let (mut tool, calls, script) = sequence_host(3);
        press_process(&mut tool);
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_RED));
        answer_with(&mut tool, &ctx, &script, final_answer(MODEL_BLUE));
        tool.apply_pick(&ctx, VariantPick::At(1));
        assert_eq!(shown_centre(&tool), MODEL_BLUE);
        assert_eq!(tool.frame.lock(), FrameLock::Processing);
        answer_with(&mut tool, &ctx, &script, final_answer(GREY));
        assert_eq!(tool.variants.shown_index(), Some(1), "a later variant does not jump");
        assert_eq!(recorded(&calls).variant_indices.len(), 3);
    }
}
