/*
File: cleaning/tools/ai_editor/engines/reference_edit/mod.rs

Purpose:
The reference-edit ENGINE of the «ИИ-редактор области» tool: one implementation that serves every
model editing a region given as an image reference, one picker entry per
`EngineDescriptor` (`models/`: FLUX.3 klein, Fibo 2.0 Edit Turbo, Qwen Image 2.1 Turbo). The HOST owns the on-canvas frame — the
rectangle, the painted mask stack, the pending result and Применить/Отменить. This MODULE owns
everything model-specific behind the descriptor: the persisted parameters (model source, the DiT
and text-encoder weight formats, prompt, steps, seed, memory steps, expert switches), the
session's extra reference images, the backend wire contracts, the catalog bundle a selection
needs (downloaded by the app's model catalog, not by the backend), the worker threads and the
engine's progress bar. It implements `region_edit_v2::engine::AiEngine`
and never touches `CanvasView`, `ProjectData` or the frame.

This file is the MODULE ROOT and holds no logic: this header, the module declarations and the
constants shared below. Every child is declared as `mod x; use x::*;` and starts with
`use super::*;`, so a file here names any item of the module without a `super::sibling::`
path (the FLUX.2 klein layout). `ReferenceEditEngine` is the one `pub` item.

How a region is edited (the backend's `inpaint/<model>/region.py`; FLUX.3 here, the other models
differ where their descriptor says so: Fibo also greys the masked pixels out before its encoders
and takes no extra reference):
- The model has no mask input. The REGION is reference #0 and the output is the region's size;
  the user's extra references (up to `max_extra_references`) follow as #1 and up, and a marks
  reference (`RunMarks::Reference`) is appended last as one more of them.
- The painted mask is "permission to change". The backend validates it and answers the RAW
  generated region (`EnginePoll::DoneRaw`); the HOST composites it inside the mask (feather +
  colour match, `ms_region_postprocess`, live settings from `postprocess_settings()`), so
  everything outside stays byte-identical. An EMPTY mask is the whole-region mode, derived by
  the shared `mask_for_run`, exactly as for FLUX.2.
- The size rule is the descriptor's `frame`, declared through `constraints()` and decided by
  `region_edit_v2::geometry::check_size`, the one owner of validity; the run path re-checks the
  actual region through the shared `region_size_refusal`.

Submodules:
- `descriptor.rs`: `EngineDescriptor` and its capability types; `FormatChoice`, the weight format
  as the engine compares it.
- `models/`: the descriptors (`FLUX3`, `FIBO2_EDIT`, `QWEN_IMAGE21`).
- `settings.rs`: `RefEditSettings` (persisted), `normalized()`, the wire `params` (with every
  offered format candidate), `effective_root()` and the settings-file load/save.
- `references.rs`: the session's extra reference images, their capacity and the worker that
  reads a picked file into a wire PNG.
- `status.rs`: the `.status` answer (`RefEditStatus`) and the model verdict derived from it.
- `sdcpp_files.rs`: the files Stable-Diffusion.cpp loads for the selection and their
  worker-side validation.
- `wire.rs`: the run call and its request/response contract, `.status`, `.unload`, and the
  `.prompt_cache.*` header (`ref_edit_prompt_cache_header`).
- `decisions.rs`: the PURE decisions the panel renders (readiness line, run gate, seed field,
  stage names, run outcome line, the catalog bundle, the format-row captions, the prompt
  library's gate context `ref_edit_cache_context` and encoder caption `ref_edit_encoder_caption`).
- `engine/`: `ReferenceEditEngine`, its `AiEngine` impl and its long operations (the
  Stable-Diffusion.cpp run in `engine/sdcpp.rs`).
- `ui/`: the parameter panel.
- `test_support.rs`: `cfg(test)` fixtures.

IPC (`backend_ipc::protocol`, `modules/ai_backend/ipc/PROTOCOL.md` §5.4 for FLUX.3): the
descriptor's run method (streaming, cancelled mid-run through `CallHandle::cancel`), `.status`,
`.unload`, `.prompt_cache.{build (streaming), list, export, import}` of a model with a library,
and the forecast `large_models.profiles` with `model` = the descriptor's `large_model`.

Prompt library (the FLUX.2 klein UX over the shared `../shared/prompt_cache*.rs`, a capability):
one library per model for every encoder format, named presets keyed by their exact text, TEXT
encoder mode only (while a «через энкодер» switch sends an image to the encoder the encoding
depends on the pixels, so «Кэшировать» is closed with that reason). `.status` answers `prompt_cached` about the prompt
that travelled with it; `Some(true)` in TEXT mode waives the text encoder in the run gate (its
weights may be absent), and the backend's forecast leaves it out unless it is resident. Without
the capability nothing is asked, drawn or waived.

Two runtimes (a capability; the switch at the top of the panel, persisted as `runtime`): PyTorch
(the backend calls above) and Stable-Diffusion.cpp (a separate worker process, `ms_sdcpp`, through
the shared `../shared/sdcpp_run.rs`). On sd.cpp the region is the init image AND reference #0, the
painted mask (`mask_for_run`) is sd.cpp's latent-blend mask, strength 1.0, cfg 1.0, every
reference is downscaled in Rust to «Ограничить референсы» before sending, and the answer is the
same `EnginePoll::DoneRaw` the host post-processes. PyTorch-only controls (the «через энкодер»
switches, the AE dtype, the fp8 path, the memory widget, the prompt library, `.unload`) are hidden
there, and no backend call is made.

Download: the package is pinned in the app's catalog (the descriptor's `bundle`) and fetched by
the engine's `OcrModelDownloadController` (resumable, access preflight of a gated repository,
adoption of an existing tree by hash, verify), drawn by the shared `draw_ocr_model_download`. The
backend downloads nothing.
*/
use crate::tools::region_edit_v2::engine::{AiEngine, EnginePoll, EngineRunRequest, EngineSection, MarksMode, MarksSupport, MaskLayerSpec, RawRegionResult, RunMarks, RunOptionsCtx, draw_variant_count, region_size_refusal};
use crate::tools::region_edit_v2::variants::{DEFAULT_VARIANT_COUNT, normalize_variant_count, pinned_variant_seed};
// The post-process settings the host applies to a raw run answer (one owner of defaults, ranges, UI).
use ms_region_postprocess::PostprocessSettings;
use ms_backend_ipc as backend_ipc;
use ms_canvas::OverlayRectPx;
use ms_config as config;
// The runtime switch's vocabulary (PyTorch / Stable-Diffusion.cpp; one owner: `ms_config::sdcpp_choice`).
use ms_config::ImageEditRuntime;
// A catalog spec, and the explicit-download controller and panel block shared with the Translation
// tab.
use ms_sysprobe::ai_models::external::ExternalModelSpec;
use ms_tab_translation::ocr_model_download::{JobKind, OcrModelDownloadController, OcrModelDownloadState, OcrModelPanelSnapshot, bundle_key};
use ms_tab_translation::panels::ocr_model_download::{ModelDownloadAction, draw_ocr_model_download};
use crate::tools::base::RegionEditToolBase;
use crate::tools::region_edit_v2::geometry::{AspectLimit, FrameConstraints};
use ms_local_ai::backend_health::ai_backend_offline_error;
// The one client of `large_models.*`: the step vocabulary and the forecast question.
use ms_local_ai::large_models::{LIMITS_EDIT_DEBOUNCE, LargeModelStep, ProfilesRequest, RamStep, StepChoice, VramStep, format_gib};
// The axes widget and its engine-side state, shared with FLUX.2 klein.
use crate::tools::ai_editor::large_model_resources::{ResourcesAction, ResourcesController, ResourcesView, draw_large_model_resources, forecast_line};
// The model-agnostic parts of the large-model engines: streamed progress, the Hugging Face token
// row, the catalog-download decisions, the settings-file rules, the mask -> working-mode rule and
// the prompt library (controller, gates, cache line and its drawing).
use super::shared::*;
use ms_widgets::{AiCaps, AiRequirement, HfAccessHint, WheelComboBox, WheelSlider};
use eframe::egui;
use egui::Color32;
// The one wire PNG codec of the cleaning tab.
use crate::tools::region_png::{encode_color_image_png_rgba, encode_mask_png_l8};
use ms_thread as thread;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use web_time::{Duration, Instant};

// What one model is: the descriptor type and its capability types.
mod descriptor;
use descriptor::*;
// The descriptors.
mod models;
pub(super) use models::{FIBO2_EDIT, FLUX3, QWEN_IMAGE21};
// Persisted parameters, their vocabularies, the wire `params` and the settings file IO.
mod settings;
use settings::*;
// The session's extra reference images and the worker that reads them.
mod references;
use references::*;
// The `.status` answer and the model verdict derived from it.
mod status;
use status::*;
// The files Stable-Diffusion.cpp loads and their worker-side validation.
mod sdcpp_files;
use sdcpp_files::*;
// The run, `.status` and `.unload` calls and the run's request/response contract.
mod wire;
use wire::*;
// The pure decisions the panel renders.
mod decisions;
use decisions::*;
// The engine itself: its state, its `AiEngine` contract and its long operations.
mod engine;
pub use engine::ReferenceEditEngine;
use engine::RefEditPickerPurpose;
// The parameter panel.
mod ui;
use ui::*;
#[cfg(test)]
mod test_support;
#[cfg(test)]
use test_support::*;
// The FLUX.3 vocabulary and catalog the test modules assert the first descriptor against; product
// code reaches them only through `models/flux3.rs`.
#[cfg(test)]
use ms_config::{Flux3DitFormat, Flux3EncoderFormat};
#[cfg(test)]
use ms_sysprobe::ai_models::external_catalog::{flux3_klein_dit_relative_path, flux3_klein_dit_spec, flux3_klein_encoder_relative_path, flux3_klein_encoder_spec};

/// Generation may first load ~20 GB of weights; the PER-FRAME timeout of the streaming run
/// (restarted on each progress frame).
const REF_EDIT_RUN_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);
/// `.status` and `.unload` are bookkeeping calls.
const REF_EDIT_QUERY_TIMEOUT: Duration = Duration::from_secs(60);
