/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/mod.rs

Purpose:
The descriptor-driven NO-PROMPT inpaint engine of the «ИИ-редактор области» tool: one
implementation (`MaskInpaintEngine`) and one `&'static MaskInpaintDescriptor` per model
(`models/`). Every model here takes the region and ONE mask that means "remove what is under it",
answers final pixels (the backend composites inside the mask) and sits in «Без промпта».

This file is the MODULE ROOT and holds no logic: this header, the module declarations and the
imports the submodules share through `use super::*;`.

Submodules (each re-exported into this root with `use <name>::*;`):
- `descriptor.rs`: `MaskInpaintDescriptor`, `IntParam`, `ModelSource`, `CatalogFile` —
  everything that makes one model differ from another.
- `settings.rs`: `MaskInpaintSettings` (a flat JSON object of the descriptor's integer
  parameters), its file IO through the shared settings-file rules.
- `wire.rs`: the request header, the run (model ensure or catalog file resolution, PNG encode,
  plain call, strict decode) and the unload, over the shared `tools::backend_call`.
- `engine.rs`: `MaskInpaintEngine`, its `AiEngine` contract, its parameter panel and, for a
  catalog descriptor, the download block of its files.
- `models/`: one descriptor per model (`AOT`, `ZITS`, `ZITS_PP`).

Notes:
A new model is a descriptor in `models/` plus one `push` in `engines/mod.rs`, never a branch in
the engine. Nothing here blocks the GUI thread: the settings load and save, the unload and the
run (which may download the model first) all live on workers.
*/
use crate::tools::region_edit_v2::engine::{AiEngine, EnginePoll, EngineRunRequest, EngineSection, MaskLayerSpec, ParametersCtx, ParametersRequest, region_size_refusal};
use crate::tools::region_edit_v2::engine_settings_file::{SaveGate, SettingsLoadAnswer, SettingsProblem, SettingsSaver, SettingsWriteError, read_settings_file, user_data_suppressed_by_tests, take_settings_load, teardown_load_wait, unix_now_secs, write_settings_json};
use crate::tools::region_edit_v2::geometry::FrameConstraints;
use crate::tools::region_png::{encode_color_image_png_rgba, encode_mask_png_l8};
use eframe::egui;
use eframe::egui::Color32;
use ms_backend_ipc as backend_ipc;
use ms_canvas::OverlayRectPx;
use ms_config as config;
use ms_model_store::controller::{OcrModelDownloadController, download_label_for_statuses};
use ms_model_store::download_block::{ModelDownloadAction, draw_ocr_model_download};
use ms_sysprobe::ai_models::external::{ExternalModelSpec, ExternalModelStatus, external_model_status};
use ms_sysprobe::ai_models::{EnsureCtx, ModelEnsureError};
use ms_tab_translation::model_download_status::draw_model_download_status;
use ms_thread as thread;
use ms_widgets::WheelSlider;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use web_time::{Duration, Instant};
// The run in flight (worker + channel + cancel flag set on drop), shared with `lama` and `sdxl`.
use super::run_job::EngineRunJob;
// Why a model job on a catalog descriptor's own bundle keeps the picker closed.
use super::shared::catalog_switch_block_reason;

// The per-model table the engine reads for everything model-specific.
mod descriptor;
use descriptor::*;
// The persisted integer parameters and their file IO.
mod settings;
use settings::*;
// The run / unload calls and the request header.
mod wire;
use wire::*;
// The engine itself.
mod engine;
pub(super) use engine::MaskInpaintEngine;
// One descriptor per model.
mod models;
pub(super) use models::{AOT, ZITS, ZITS_PP};

/// The label key of the single mask layer every model of this engine declares: the area to
/// REMOVE (the meaning is the engine's, not a model's).
const MASK_LABEL_KEY: &str = "cleaning.tools.mask_inpaint.mask_heading";
