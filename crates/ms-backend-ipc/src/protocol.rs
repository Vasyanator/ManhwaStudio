/*
File: crates/ms-backend-ipc/src/protocol.rs

Purpose:
Rust mirror of the framed-protocol constants in `modules/ai_backend/ipc/protocol.py`.
This is the single Rust-side source of truth for the wire contract: protocol
version, frame kinds, response statuses, event topics, method names, and header
field names. Every string/number value here MUST match `protocol.py`
byte-for-byte, since both sides are implemented purely from `PROTOCOL.md`.

Notes:
Constants only — no logic, no socket code, no frame codec (that lives in the
`frame` module). The header builder helpers at the bottom are convenience wrappers
around `serde_json` and carry no protocol state.
*/

// The protocol constant table mirrors the full Python contract. Not every
// constant is exercised by every call site, so the as-yet-unused constants are
// intentional.
#![allow(dead_code)]

use serde_json::{Map, Value, json};

// ============================================================================
// PROTOCOL VERSION
// ============================================================================

/// Protocol version compared during the `hello` handshake. Mirrors
/// `PROTOCOL_VERSION` in `modules/ai_backend/ipc/protocol.py`.
///
/// This constant is the ONLY compatibility gate between the Rust application and the
/// Python backend: `client::verify_hello` rejects a connection whose `hello` reply
/// carries a different value. The program version (`MS_APP_VERSION` /
/// `config.VERSION`) is never compared — it is diagnostic information only.
///
/// It MUST be bumped in BOTH files together on ANY change to that contract, not only on
/// one judged breaking: a new method, a new header or payload field, a new topic, a
/// changed meaning of an existing field, a changed blob format. Deciding whether a change
/// "really" breaks anything is exactly the judgement that gets made wrong, and bumping
/// costs nothing because both halves ship and update together.
/// `python_protocol_version_matches_rust` below guards the mirror — but nothing can detect
/// a bump that was never made: a client and a backend from different builds then agree on
/// a contract that does not exist and fail at runtime instead of being refused in `hello`.
///
/// The contract also covers state the two processes SHARE on disk: the `user_config`
/// document's storage semantics (`ms-docstore` / `docstore.py`, `.json` or SQLite `.db`).
/// A backend payload that reads/writes it differently must be refused here.
///
/// 9: `General.android_native_windows` replaced by `General.secondary_windows` (migrated on load).
/// 10: new `General.touch_gestures` boolean (canvas finger gestures; per-platform default).
/// 11: `Hotkeys` section format 2 (`{"format": 2, "actions": {id: [alternative, ...]}}`, written
/// by `ms-input`; a version-1 section is migrated and rewritten on studio open).
/// 12: EasyOCR / Surya / SDXL load offline from Rust-downloaded directories: new required
/// fields [`HEADER_EASYOCR_MODEL_DIR`] (`ocr.easy`), [`HEADER_SURYA_RECOGNITION_DIR`] +
/// [`HEADER_SURYA_DETECTION_DIR`] (`ocr.surya`), [`HEADER_SURYA_DETECTION_DIR`]
/// (`textdetector.surya.forward`), [`HEADER_SDXL_CONFIG_DIR`] (`inpaint.sdxl`), plus
/// [`HEADER_SDXL_MODEL_DIR`] (`inpaint.sdxl`, required for the curated repo id);
/// [`HEADER_EASY_LANGS`] is no longer aliased by the backend; other SDXL repo ids are refused.
/// 13: large-model pool: new methods [`METHOD_LARGE_MODELS_PROFILES`],
/// [`METHOD_LARGE_MODELS_LIMITS_SET`], [`METHOD_LARGE_MODELS_STATUS`],
/// [`METHOD_LARGE_MODELS_UNLOAD`], [`METHOD_LARGE_MODELS_LEARNED_RESET`]; the `health` payload's
/// `model_manager` object gains `small_models`, `large_models`, `limits`, `budget`; new
/// `user_config` keys `General.large_models_{vram_cap_bytes, ram_cap_bytes}` (written by the
/// backend) and `General.large_models_oom_score_adj` (read at backend start). Residency is chosen
/// on two step axes, `vram_step` x `ram_step`; `inpaint.flux2_klein` gains the optional step
/// fields additively.
/// 14: the FLUX.2 klein placement wire is retired: `inpaint.flux2_klein*` params refuse
/// `placement`, `profile`, `low_cpu_mem_usage`, `vae_slicing`, `unload_transformer_before_vae`,
/// `unload_text_encoder_after_encode` by name; `applied` is `{vae_tiling}`; the run answer loses
/// `placement`, `profile`, `profile_effective`; `.status` loses `memory`; the method
/// `inpaint.flux2_klein.estimate` is removed (forecasts are [`METHOD_LARGE_MODELS_PROFILES`]);
/// the text encoder is never pinned to the CPU and the `….cpu` encoder registrations are gone;
/// new `user_config` default `General.large_models_oom_score_adj: true`.
/// 15: FLUX.3 klein region editing: new methods [`METHOD_INPAINT_FLUX3_KLEIN`] (streaming, blob
/// region ++ mask ++ references, frames with a stable `stage`),
/// [`METHOD_INPAINT_FLUX3_KLEIN_STATUS`], [`METHOD_INPAINT_FLUX3_KLEIN_UNLOAD`],
/// `inpaint.flux3_klein.download.check`, `inpaint.flux3_klein.download.start` (removed in 24);
/// [`METHOD_LARGE_MODELS_PROFILES`] serves `model: "flux3_klein"`; the `health` payload gains
/// `inpaint.flux3_klein`; «Энкодер на CPU»: optional `encoder_on_cpu` (bool, absent = true) in
/// the `inpaint.flux2_klein*` params, the FLUX.3 params and their `large_models.profiles` params
/// (the text encoder then runs on the CPU at every VRAM step).
/// 16: local colour match in the FLUX.2 klein and FLUX.3 klein region editors: optional
/// `color_match_local_pct` (integer 0..=100, absent = 60; 0 = global match only) and
/// `color_match_scale_px` (integer 8..=96, absent = 24) in the `inpaint.flux2_klein*` and
/// `inpaint.flux3_klein*` params (the low-frequency Lab mean/contrast match inside the mask,
/// applied after the global `color_match` and only under it).
/// 17: the FLUX.2 klein and FLUX.3 klein region post-processing is the client's: both
/// answers are the RAW generated region (RGB PNG; no colour match, no composite, so outside
/// the mask the FLUX.2 answer is a VAE round trip); the `inpaint.flux2_klein` mask is the
/// latent mask, already dilated by the client, and its params refuse `mask_dilate_px`,
/// `mask_feather_px`, `color_match`, `color_match_local_pct`, `color_match_scale_px` by name;
/// those four post fields are unknown keys of the `inpaint.flux3_klein` params (refused), whose
/// mask is validated only; the FLUX.3 decode rounds to `u8` instead of truncating.
/// 18: the `health` payload gains `torch` (`null`, or `{flavour, version, hip_version,
/// cuda_version, devices: [{index, name, gcn_arch, integrated}], rocm_device_archs,
/// rocm_split_kernels}`: the backend's PyTorch build and visible GPUs; absent from the
/// warming-up form); new
/// `user_config` keys `General.torch_flavour` / `General.torch_rocm_gfx` (the installer's
/// recorded torch choice, written by the installer, never read by the backend).
/// 19: `user_config` `Canvas.{aside_compact_mode, aside_side_mode, aside_second_column,
/// scale_bubbles, aside_min_width_px, aside_max_width_px, spellcheck_original,
/// spellcheck_translation}` are no longer written (the canvas layout is per title; the six layout
/// keys are read only as the migration source of titles without `canvas.layout_per_title`; the
/// two spellcheck copies were never read); new keys `Canvas.layout_presets` (the app-wide layout
/// preset store, written by the Settings pane) and `TranslarionTab.composition_presets` (the
/// composition panel's app-wide presets, written by the Translation tab). The backend reads none
/// of them.
/// 20: the `model_load` event topic is removed (it was declared but never published or
/// subscribed to); the valid topics are `health`, `device`, `log`.
/// 21: FLUX.2 klein weight formats: the `inpaint.flux2_klein*` params and their
/// `large_models.profiles` params gain optional `transformer_format` / `transformer_formats` and
/// `text_encoder_format` / `text_encoder_formats` (selected id + candidates `[{id, path}]`, best
/// first, ids `^[a-z0-9_]{1,32}$` opaque to the backend; a present list must hold the selected id
/// with `path` equal to that component's `*_path`; absent, the id is derived from the container:
/// `bf16` for safetensors or a folder, `gguf` for a GGUF file); `transformer_path` and
/// `text_encoder_path` may name a `.gguf` file (`text_encoder_fp8: true` with a GGUF encoder is
/// refused); `inpaint.flux2_klein.download.*` refuses `variant: "4b"` (the app's model catalog
/// downloads 4B); the FLUX.2 `large_models.profiles` answer gains additive `encoder_formats`, and
/// its `encoder: null` now means "not needed AND not resident" (a resident encoder is counted
/// even when the prompt is cached; `selected` stays the pipeline's plan, the client sums the
/// two; each of the two `forecast` objects gains additive `host_baseline`, the baseline RSS its
/// `host_peak` includes, so the sum counts the process once); FLUX.2 `phase:"load"` frames carry
/// the additive byte level `file_step` / `file_total` / `file_label` for the text encoder too (on
/// step 7, `LOAD_STEP_TEXT_ENCODER`) and for a transformer folder (on step 1; `file_label` = the
/// file or folder name; a read inside a later phase rides on the step current then, a `generate`
/// frame during the denoise), plus additive `file_component` (`"transformer"` /
/// `"text_encoder"`; absent = transformer).
/// FLUX.3 klein: every checkpoint read of `inpaint.flux3_klein` adds the same
/// byte level to the `phase:"load"` frame of the current stage (`stage:"denoise"`
/// for a reload during the denoise): `file_step` / `file_total` (bytes of this
/// read), `file_label` (file name; folder name when sharded) and
/// `file_component` (`transformer` = DiT, `text_encoder`, `vae` = AE).
/// Load byte frames of both klein models: at most one per 0.2 s per read, plus
/// one 100% frame.
/// 22: `inpaint.flux2_klein.download.check` / `.start` are removed (the app's model catalog
/// downloads every FLUX.2 klein weight, 4B and 9B; the backend answers the old names as unknown
/// methods). No other wire change.
/// 23: FLUX.2 klein prompt library: one library per model
/// (`prompt_cache/<library id>/`, container v2 `manhwastudio.prompt_cache` +
/// `index.json`) of NAMED presets, served on an exact prompt match by any
/// encoder variant; new optional `inpaint.flux2_klein*` params `prompt_library`,
/// `text_encoder_source`, `prompt_cache_precision_order`; `.status` gains
/// `prompt_cache_entry` (EntryInfo or null) and its `prompt_cached` covers memory
/// and library; `.prompt_cache.build` takes optional `name` and answers
/// {prompt, name, encoded, written, renamed, prompt_cached, device};
/// `.prompt_cache.list` answers {library, directory, texts, skipped,
/// text_encoder_available, legacy}; `.prompt_cache.export` takes `file`;
/// `.prompt_cache.import` answers {library, file, prompt, name, library_matches,
/// already_present, origin}; `.prompt_cache.save` / `.load` are removed; v1
/// entries are migrated once (pre-RoPE-fix and unprovable uncensored ones are
/// deleted).
/// 24: FLUX.3 klein downloads move to the app's model catalog:
/// `inpaint.flux3_klein.download.check` / `.start` are removed (the backend answers them as
/// unknown methods). FLUX.3 klein GGUF weights: the `inpaint.flux3_klein*` params and their
/// `large_models.profiles` params gain optional `dit_formats` (`[{id, path?}]`, the DiT formats
/// the client offers, best first; a native id `bf16` / `fp8r` / `nvfp4` carries no `path`, any
/// other id is a GGUF file with an absolute `path`; absent or null = the three natives),
/// `text_encoder_format` (`bf16` = the `text_encoder/` shards under `source_root`, else a listed
/// GGUF id; absent = `bf16`) and `text_encoder_formats` (`[{id, path}]`, GGUF candidates only,
/// absolute paths, `bf16` reserved); ids match `^[a-z0-9_]{1,32}$` and are opaque to the backend
/// except the three natives. Refused by field name: a `format` / `text_encoder_format` that is
/// not offered, a malformed entry (`dit_formats[i].id` / `.path`, a native id with a path, a
/// GGUF id without an absolute one, a duplicate, an unknown key, an empty list, `bf16` among
/// the encoder candidates), `encoder_mode: "vl_refs"` with a non-`bf16` encoder, and a GGUF
/// header that does not fit the package (before the admission). `.status` `formats` is keyed
/// by every offered DiT id with rows `{available, reason, dit_bytes}`, adds
/// `text_encoder_formats: {id: {available, reason, bytes}}` (`bf16` plus every candidate;
/// available = weights and `text_encoder/`), and `text_encoder_present` now means the SELECTED
/// encoder format's row is available (before: the bf16 shards). `health.variant`, the answer's
/// `applied.format` and the profiles rows may be a GGUF id; a GGUF DiT has
/// `compute_path: "gguf"`. The phase observer's info (backend log, not a frame field) gains
/// `text_encoder_format`. FLUX.3 klein prompt library (TEXT encoder mode only, the FLUX.2 klein
/// protocol-23 shapes): new methods `inpaint.flux3_klein.prompt_cache.{build, list, export,
/// import}`; the `inpaint.flux3_klein*` params gain optional `prompt_library` (only
/// `flux3_klein`) and `prompt_cache_precision_order`; `.status` gains `prompt_cached` and
/// `prompt_cache_entry`. `large_models.profiles` forecasts: `host_peak` (and `host_baseline`)
/// exclude EVERY large-pool holding from the baseline RSS (before: only the planned handle's
/// own), so a resident encoder is no longer counted twice in the two-handle sum; a plan with
/// nothing on the device (a CPU-pinned encoder) has `device_peak` 0. New on-disk `user_config`
/// keys `General.sdcpp_build` (string slug, absent = catalog default), `General.sdcpp_device`
/// (`"auto"` or `{name, description}`) and `General.sdcpp_threads` (integer, 0 = auto) for the
/// app's Stable-Diffusion.cpp worker; the backend never reads them.
/// 25: `user_config` `TranslarionTab.composition_presets`: a preset entry no longer carries
/// `method` (a stored one is ignored and dropped when the entry is rewritten): the bubble order is
/// a canvas parameter, stored per title as `composition.method` by the canvas settings writer.
/// The backend reads none of them.
/// 26: Rust downloads every model, the backend downloads nothing and takes absolute paths:
/// `inpaint.flux_fill` requires [`HEADER_FLUX_GGUF_PATH`] + [`HEADER_FLUX_COMPONENTS_DIR`] and no
/// longer takes `quant`, `watermark.detect` / `watermark.remove` require [`HEADER_WATERMARK_MODEL_DIR`],
/// `reline.process` requires `params.upscale.model_path` when upscaling (`model_name` / `model_url`
/// removed), `ocr.manga` requires [`HEADER_MANGA_TORCH_DIR`] for `manga_model == "base_torch"`. None of
/// them streams `phase:"download"` frames. Removed methods: `inpaint.flux_fill.status`,
/// `watermark.status`, `reline.models`.
/// 27: Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo region editing: new methods
/// [`METHOD_INPAINT_FIBO2_EDIT`] and [`METHOD_INPAINT_QWEN_IMAGE21`] (streaming, blob region + mask +
/// references, at most 0 / 9), each with `.status` and `.unload`. Their `params` are `source_root`,
/// `dit_formats`, `format`, `text_encoder_format`, `text_encoder_formats`, `prompt`, `seed`,
/// `vram_step`, `ram_step`, `encoder_on_cpu`, `whole_region`: every `dit_formats` id carries an
/// absolute `path`, `bf16` included; `text_encoder_formats` are GGUF ids with `path` + `vision_path`,
/// and `bf16` is implicit. The answer, `.status` and the progress frames have FLUX.3's key sets, with
/// `applied.encoder_mode: "vl"`, `applied.fp8_compute: null`, `prompt_cached: false` and
/// `prompt_cache_entry: null`. The `health` payload gains `inpaint.fibo2_edit` and
/// `inpaint.qwen_image21`; [`METHOD_LARGE_MODELS_PROFILES`] serves both `model` names.
/// 28: which images go to the encoder's vision tower is two switches, `region_to_encoder` and
/// `references_to_encoder` (bools; absent or `null` = the model's default). FLUX.3 klein: the
/// `encoder_mode` param is removed (an unknown key now) and replaced by both switches, default
/// `false`; any of them on with a GGUF `text_encoder_format` is refused naming both fields and
/// `text_encoder_format`; `.prompt_cache.build` is refused while one is on, and `.status`
/// `prompt_cached` is `false` while one is on as sent; `applied.encoder_mode` stays `text` /
/// `vl_refs` (the build that ran). Fibo 2.0 Edit Turbo gains `region_to_encoder` and Qwen Image
/// 2.1 Turbo both switches, default `true`; with every image off the prompt is encoded by a text
/// build without the vision tower and `applied.encoder_mode` is `text` (else `vl`); a GGUF
/// candidate's `vision_path` is required only while a switch is on as sent. For every model a
/// references switch with no reference after the region counts as off. New
/// [`METHOD_LARGE_MODELS_PROFILES`] encoder registrations `fibo2_edit_text_encoder.{text,
/// text_gguf}` and `qwen_image21_text_encoder.{text, text_gguf}`.
/// 29: FLUX.2 klein transformer LoRA: the `inpaint.flux2_klein*` `params` gain `lora_path` (an
/// absolute path of a safetensors LoRA file; absent, `null` or `""` = none) and `lora_scale` (a
/// number, `0 < scale <= 4`, required with a path). The LoRA rides on the pipeline handle (its
/// residency key gains `|lora=<file>`); the encoder and the prompt library never see it; a LoRA
/// whose keys or shapes do not match the transformer is refused before admission.
/// 30: ZITS and ZITS++ mask inpainting: new methods [`METHOD_INPAINT_ZITS`],
/// [`METHOD_INPAINT_ZITS_UNLOAD`], [`METHOD_INPAINT_ZITS_PP`], [`METHOD_INPAINT_ZITS_PP_UNLOAD`]
/// (the AOT shape: blob `image_png ++ mask_png`, `params.inpaint_size`, answer `engine`,
/// `source_size`, `device`, `inpaint_size` + the final image as the blob). The weights travel per
/// request in the new header field [`HEADER_MODEL_FILES`] (role -> absolute path; ZITS `ftr`,
/// `tsr`, `structure_upsample`, `lsm_hawp`; ZITS++ `model`, `lsm_hawp`); a missing, extra or
/// relative role or a missing file is refused naming it. The `health` payload gains `inpaint.zits`
/// and `inpaint.zits_pp`.
/// 31: one owner of a large-model run's forecast and a per-run memory record:
/// [`METHOD_LARGE_MODELS_PROFILES`] answers gain `run` (the backend's forecast of the run the
/// current settings would admit; the client shows it verbatim and never combines handles); every
/// admitted FLUX.2 klein / FLUX.3 klein / Fibo / Qwen Image generation sends ONE `progress` frame
/// carrying `memory_report` (forecast vs measured RAM/VRAM, context, per-axis verdict) just before
/// its terminal frame, on success, failure and cancel (`PROTOCOL.md` §3.2, §5.10). Backend-log
/// forwarding: the client `hello` may carry [`HEADER_LOG_FORWARD`] (`launch_id`, `min_level`); the
/// reply always carries `log_forward` (`on` / `own` / `off`); with `on`, `log` event frames reach
/// that connection only (`PROTOCOL.md` §2, §3.1, §7).
/// 32: new `user_config` section `Telemetry` (`enabled` boolean, default true; `install_sent`
/// boolean, `last_daily` "YYYY-MM-DD", `last_monthly` "YYYY-MM", written only by the Rust launch
/// counter, `ms_config::telemetry`). Rust-only; the backend keeps the section as it is.
/// 33: two-handle [`METHOD_LARGE_MODELS_PROFILES`] answers (FLUX.2 / FLUX.3 klein, Fibo, Qwen
/// Image): `selected`, `recommended` and `formats` are the pipeline planned alone (what a run
/// admits first; before: re-planned with the encoder's claim), and every `vram.steps` /
/// `ram.steps` row is the run of its cell: `fits` both handles', `device_peak` / `host_peak` /
/// `total_s` that run's figure (the selected row equals `run`). «Не больше половины» (`half`), when
/// chosen explicitly, bounds both handles together (before: each handle on its own half); an
/// unknown `paddle_lang` is refused instead of defaulting to `korean_v5`.
pub const PROTOCOL_VERSION: u32 = 33;

// ============================================================================
// FRAME SIZE GUARDS
// ============================================================================

/// Hard upper bound on the `header_json` segment (1 MiB). Mirrors
/// `protocol.MAX_HEADER_BYTES`.
pub const MAX_HEADER_BYTES: usize = 1024 * 1024;

/// Hard upper bound on the binary blob segment (32 MiB). Mirrors
/// `protocol.MAX_BLOB_BYTES`.
pub const MAX_BLOB_BYTES: usize = 32 * 1024 * 1024;

// ============================================================================
// FRAME KINDS (`kind` header field)
// ============================================================================

pub const KIND_HELLO: &str = "hello";
pub const KIND_REQUEST: &str = "request";
pub const KIND_RESPONSE: &str = "response";
pub const KIND_PROGRESS: &str = "progress";
pub const KIND_EVENT: &str = "event";
pub const KIND_CANCEL: &str = "cancel";
pub const KIND_ERROR: &str = "error";

// ============================================================================
// RESPONSE STATUS VALUES (`status` header field on `response`)
// ============================================================================

pub const STATUS_OK: &str = "ok";
pub const STATUS_ERROR: &str = "error";
pub const STATUS_INTERRUPTED: &str = "interrupted";

// ============================================================================
// EVENT TOPICS (`topic` header field on `event`, id=0)
// ============================================================================

pub const TOPIC_HEALTH: &str = "health";
pub const TOPIC_DEVICE: &str = "device";
/// Backend log records forwarded to ONE subscribing connection (see the remote-log block
/// below). Never routed to general topic subscribers: `client::route_frame` sends it to the
/// process-wide sink installed with `remote_log::set_remote_log_sink`.
pub const TOPIC_LOG: &str = "log";

// ============================================================================
// REMOTE LOG FORWARDING (hello `log_forward` opt-in + the `log` event fields)
// ============================================================================
//
// When this app did NOT spawn the backend it is connected to, that backend's `logging`
// records reach the app over IPC instead of through a stderr pipe it cannot see. The opt-in
// rides on the `hello` handshake (re-sent automatically on every reconnect), is keyed by a
// per-launch id, and the records arrive as `log` events on that one connection only.
// Wire contract: `modules/ai_backend/ipc/PROTOCOL.md` §2 (hello), §7 (`log` payload).

/// Client `hello` field: the log-forwarding opt-in object
/// (`{launch_id: string|null, min_level: "info"|"warning"|"error"}`), present only when the
/// application installed a remote-log sink.
pub const HEADER_LOG_FORWARD: &str = "log_forward";
/// `log_forward.launch_id`: the per-launch id of the backend THIS app spawned (`null` when it
/// spawned none). A backend whose own `--launch-id` equals it answers [`LOG_FORWARD_OWN`].
pub const HEADER_LAUNCH_ID: &str = "launch_id";
/// `log_forward.min_level`: the lowest Python record level to forward.
pub const HEADER_MIN_LEVEL: &str = "min_level";
/// `hello` reply value of [`HEADER_LOG_FORWARD`]: records are being forwarded on this
/// connection.
pub const LOG_FORWARD_ON: &str = "on";
/// `hello` reply value of [`HEADER_LOG_FORWARD`]: the launch id matched the backend's own, so
/// nothing is forwarded (its stderr already reaches the app).
pub const LOG_FORWARD_OWN: &str = "own";
/// `hello` reply value of [`HEADER_LOG_FORWARD`]: forwarding was not requested.
pub const LOG_FORWARD_OFF: &str = "off";
/// Lowest record level requested by this client.
pub const LOG_MIN_LEVEL_INFO: &str = "info";
/// Middle record level: warnings and errors only.
pub const LOG_MIN_LEVEL_WARNING: &str = "warning";
/// Highest record level: errors only.
pub const LOG_MIN_LEVEL_ERROR: &str = "error";

/// `log` event field: the record's creation time, Unix seconds (JSON number, fractional).
pub const HEADER_TS_UNIX_S: &str = "ts_unix_s";
/// `log` event field: the Python logging level name (`INFO`, `WARNING`, `ERROR`, …).
pub const HEADER_LEVEL: &str = "level";
/// `log` event field: the Python logger name.
pub const HEADER_LOGGER: &str = "logger";
/// `log` event field: the formatted message (truncated by the backend at 64 KiB, with a
/// marker).
pub const HEADER_MESSAGE: &str = "message";
/// `log` event field, optional: the formatted exception traceback (same truncation rule).
pub const HEADER_EXC_TEXT: &str = "exc_text";
/// `log` event field, optional: the Python thread name the record was emitted on.
pub const HEADER_THREAD: &str = "thread";
/// `log` event field, optional bool: the record comes from the backend's startup ring, replayed
/// when this connection subscribed.
pub const HEADER_REPLAY: &str = "replay";
/// `log` event field, optional int: records the backend lost to its bounded queue since the
/// previous frame of this connection. A frame may carry only this count.
pub const HEADER_DROPPED: &str = "dropped";

// ============================================================================
// METHOD NAMES (dotted namespace.action form)
// ============================================================================

// --- OCR ---
pub const METHOD_OCR_MANGA: &str = "ocr.manga";
pub const METHOD_OCR_EASY: &str = "ocr.easy";
pub const METHOD_OCR_PADDLE: &str = "ocr.paddle";
/// PaddleOCR-VL through the backend's vendored model code. Since protocol v7 the request
/// header MUST carry `paddle_vl_model` (the variant label, `^[a-z0-9_]{1,64}$`, used for the
/// lease key, logs and the health `ocr.paddleocrvl.model` echo) and `paddle_vl_model_dir`
/// (absolute directory of the downloaded variant); the backend never downloads it.
pub const METHOD_OCR_PADDLE_VL: &str = "ocr.paddle_vl";
pub const METHOD_OCR_SURYA: &str = "ocr.surya";
pub const METHOD_OCR_PADDLE_ONNX: &str = "ocr.paddle_onnx";
/// Baberu OCR on the backend's ONNX Runtime (protocol v7; vision on the selected ONNX
/// provider, decoders on the CPU provider): the fallback of the native engine. Request
/// header: `baberu_model_files` = `{vision, prefill, step, vocab}`, each an absolute path
/// of the downloaded model; plus `join_newlines` and `reflect_strings`. Answers `engine: "baberuocr"`, `lines`, `text`.
pub const METHOD_OCR_BABERU: &str = "ocr.baberu";

// --- Machine translation ---
pub const METHOD_TRANSLATE_DEEP: &str = "translate.deep";

// --- Inpaint ---
pub const METHOD_INPAINT_LAMA_V2: &str = "inpaint.lama_v2";
pub const METHOD_INPAINT_LAMA_V2_UNLOAD: &str = "inpaint.lama_v2.unload";
pub const METHOD_INPAINT_LAMA_MPE: &str = "inpaint.lama_mpe";
pub const METHOD_INPAINT_LAMA_MPE_UNLOAD: &str = "inpaint.lama_mpe.unload";
pub const METHOD_INPAINT_AOT: &str = "inpaint.aot";
pub const METHOD_INPAINT_AOT_UNLOAD: &str = "inpaint.aot.unload";
/// ZITS mask inpainting (v30): the AOT request shape plus [`HEADER_MODEL_FILES`] with the roles
/// `ftr`, `tsr`, `structure_upsample`, `lsm_hawp`; `params.inpaint_size` 256..2048 (clamped).
/// Answers `engine: "zits"`, `source_size`, `device`, `inpaint_size` and the final image blob.
pub const METHOD_INPAINT_ZITS: &str = "inpaint.zits";
pub const METHOD_INPAINT_ZITS_UNLOAD: &str = "inpaint.zits.unload";
/// ZITS++ mask inpainting (v30): as [`METHOD_INPAINT_ZITS`] with the roles `model`, `lsm_hawp`;
/// `params.inpaint_size` 512..2048 (out of range is refused). Answers `engine: "zits_pp"`.
pub const METHOD_INPAINT_ZITS_PP: &str = "inpaint.zits_pp";
pub const METHOD_INPAINT_ZITS_PP_UNLOAD: &str = "inpaint.zits_pp.unload";
pub const METHOD_INPAINT_SDXL: &str = "inpaint.sdxl";
pub const METHOD_INPAINT_SDXL_UNLOAD: &str = "inpaint.sdxl.unload";
pub const METHOD_INPAINT_FLUX_FILL: &str = "inpaint.flux_fill";
pub const METHOD_INPAINT_FLUX_FILL_UNLOAD: &str = "inpaint.flux_fill.unload";
/// FLUX.2 klein region edit (streaming). Request header carries `image_len`,
/// `mask_len`, `params` and, only when a marks reference travels, `reference_len`; the
/// blob is `region.png ++ mask.png [++ reference.png]` (mask L8, reference RGB(A), both
/// exactly the region size; the lengths must sum to the blob exactly, and an absent or
/// zero `reference_len` means no reference). The response header carries `image_len` and the blob is the
/// edited region as an RGB PNG of exactly the region size.
pub const METHOD_INPAINT_FLUX2_KLEIN: &str = "inpaint.flux2_klein";
/// Reports whether the FLUX.2 klein components resolve on disk and where each one is
/// resident (free memory and forecasts are [`METHOD_LARGE_MODELS_PROFILES`]).
pub const METHOD_INPAINT_FLUX2_KLEIN_STATUS: &str = "inpaint.flux2_klein.status";
/// Releases the resident FLUX.2 klein pipeline.
pub const METHOD_INPAINT_FLUX2_KLEIN_UNLOAD: &str = "inpaint.flux2_klein.unload";
/// Loads, unloads or moves ONE FLUX.2 klein component (text encoder, transformer,
/// VAE). Streaming, like `.prompt_cache.build`, because reading the ~16 GB text
/// encoder takes tens of seconds; it therefore claims the same single progress bar and can
/// never run beside a generation.
///
/// Request header: `component` (`text_encoder` / `transformer` / `vae`), `action`
/// (`load` / `unload` / `to_ram` / `to_gpu` / `warmup`) and the normalized `params`
/// every other FLUX.2 call carries. The response repeats the `.status` `components`
/// block as it stands AFTER the action, plus `components_busy`.
///
/// An action the component's own `actions` list does not offer, a service already
/// busy, and a memory guard refusal are all ERRORS with an actionable message —
/// never a silent no-op. The wire contract is `dev-docs/flux2_component_residency.md`.
pub const METHOD_INPAINT_FLUX2_KLEIN_COMPONENT_ACTION: &str =
    "inpaint.flux2_klein.component_action";
/// Makes a prompt-cache LIBRARY entry from the CURRENT text encoder for every text the run
/// needs (`params.prompt`, plus the empty negative prompt under an effective guidance), under the
/// preset name `name` (top-level, optional: absent keeps the preset's name or derives one).
/// Streaming: reading the encoder takes tens of seconds, and the progress frames carry
/// `phase`/`step`/`total`/`label` just like a generation. A text already served by an entry of
/// the current encoder is not re-encoded; a different `name` renames the preset. Answers
/// `{prompt, name, encoded, written: [EntryInfo], renamed, prompt_cached, device}`; refused
/// without an encoder.
pub const METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_BUILD: &str =
    "inpaint.flux2_klein.prompt_cache.build";
/// Lists the library `params.prompt_library`: one row per cached text (`prompt`, preset `name`,
/// the `selected` entry a run would use and every entry), plus `skipped`,
/// `text_encoder_available` and the one-time v1 migration report `legacy`. One-shot.
pub const METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_LIST: &str =
    "inpaint.flux2_klein.prompt_cache.list";
/// Writes library entry `file` (top-level) to the file `path`, for handing it to someone
/// else. One-shot.
pub const METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_EXPORT: &str =
    "inpaint.flux2_klein.prompt_cache.export";
/// Takes the `.msprompt` file `path` (v2, or v1 converted by the migration rules) into the
/// library it belongs to; the answer says whether that is the request's library
/// (`library_matches`) and whether the entry was already present. One-shot.
pub const METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_IMPORT: &str =
    "inpaint.flux2_klein.prompt_cache.import";
/// FLUX.3 klein region edit (streaming, mid-run cancel). Request header: `image_len`,
/// `mask_len`, `reference_lens` (0..9 integers) and `params`; the blob is
/// `region.png ++ mask.png ++ reference_0.png ++ …` (mask L8 of the region size; the lengths
/// must sum to the blob exactly). The region is reference #0 and the result is composited
/// inside the mask. The response header carries `image_len`, `seed`, `steps`, `width`,
/// `height`, `text_tokens`, `applied` and the step keys; the blob is the edited region as an
/// RGB PNG of exactly the region size. Progress frames carry `phase` (`load` / `generate`),
/// `step`, `total`, `label` and a stable `stage` id. Wire: `PROTOCOL.md` "FLUX.3 klein".
pub const METHOD_INPAINT_FLUX3_KLEIN: &str = "inpaint.flux3_klein";
/// Reports the FLUX.3 klein package files under `params.source_root` per DiT format (every
/// `dit_formats` id) and per encoder format (`text_encoder_formats`), and the service health
/// (free memory and forecasts are [`METHOD_LARGE_MODELS_PROFILES`]).
pub const METHOD_INPAINT_FLUX3_KLEIN_STATUS: &str = "inpaint.flux3_klein.status";
/// Releases every idle FLUX.3 klein handle.
pub const METHOD_INPAINT_FLUX3_KLEIN_UNLOAD: &str = "inpaint.flux3_klein.unload";
/// FLUX.3 klein prompt library, text-only encodes only (the FLUX.2 klein shape of
/// [`METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_BUILD`]): makes the entry of the CURRENT encoder for
/// `params.prompt` under the optional top-level `name`, streaming with `stage` frames; refused by
/// field name while `region_to_encoder` / `references_to_encoder` is on and without the encoder.
pub const METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD: &str =
    "inpaint.flux3_klein.prompt_cache.build";
/// Lists the FLUX.3 klein library (`params.prompt_library` = `flux3_klein`), same answer as
/// [`METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_LIST`] without a `legacy` report. One-shot.
pub const METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST: &str =
    "inpaint.flux3_klein.prompt_cache.list";
/// Writes FLUX.3 klein library entry `file` (top-level) to the file `path`. One-shot.
pub const METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT: &str =
    "inpaint.flux3_klein.prompt_cache.export";
/// Takes the v2 `.msprompt` file `path` into the library it belongs to (`library_matches`,
/// `already_present` as FLUX.2's; a v1 file is refused). One-shot.
pub const METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT: &str =
    "inpaint.flux3_klein.prompt_cache.import";
/// Fibo 2.0 Edit Turbo region edit (streaming, mid-run cancel). Request header and blob as
/// [`METHOD_INPAINT_FLUX3_KLEIN`] with `reference_lens` empty: the blob is `region.png ++ mask.png`,
/// and the mask is a model input. The answer, its `applied` keys and the progress frames are
/// FLUX.3's, with `encoder_mode` `vl` (or `text` with `region_to_encoder` off) and `fp8_compute`
/// `null`. Wire: `PROTOCOL.md` "Fibo 2.0 Edit Turbo".
pub const METHOD_INPAINT_FIBO2_EDIT: &str = "inpaint.fibo2_edit";
/// Reports the Fibo package files per DiT and encoder format, and the service health, in the key
/// set of [`METHOD_INPAINT_FLUX3_KLEIN_STATUS`] (`prompt_cached` always `false`).
pub const METHOD_INPAINT_FIBO2_EDIT_STATUS: &str = "inpaint.fibo2_edit.status";
/// Releases every idle Fibo handle.
pub const METHOD_INPAINT_FIBO2_EDIT_UNLOAD: &str = "inpaint.fibo2_edit.unload";
/// Qwen Image 2.1 Turbo region edit (streaming, mid-run cancel). Request header and blob as
/// [`METHOD_INPAINT_FLUX3_KLEIN`], with 0..9 `reference_lens`; the region is the first reference
/// and the mask is validated only. The answer, its `applied` keys and the progress frames are
/// FLUX.3's, with `encoder_mode` `vl` (or `text` when no image goes to the encoder) and
/// `fp8_compute` `null`. Wire: `PROTOCOL.md` "Qwen Image 2.1
/// Turbo".
pub const METHOD_INPAINT_QWEN_IMAGE21: &str = "inpaint.qwen_image21";
/// Reports the Qwen package files per DiT and encoder format, and the service health, in the key
/// set of [`METHOD_INPAINT_FLUX3_KLEIN_STATUS`] (`prompt_cached` always `false`).
pub const METHOD_INPAINT_QWEN_IMAGE21_STATUS: &str = "inpaint.qwen_image21.status";
/// Releases every idle Qwen handle.
pub const METHOD_INPAINT_QWEN_IMAGE21_UNLOAD: &str = "inpaint.qwen_image21.unload";

// --- Visible watermark removal ---
/// Predicts a watermark mask for the request blob; responds with an L8 mask PNG
/// at the input resolution.
pub const METHOD_WATERMARK_DETECT: &str = "watermark.detect";
/// Direct network pass (experimental): responds with the cleaned image PNG
/// followed by the predicted mask PNG in one blob, delimited by `*_len` headers.
pub const METHOD_WATERMARK_REMOVE: &str = "watermark.remove";
/// Releases the resident watermark model; responds with whether one was loaded.
pub const METHOD_WATERMARK_UNLOAD: &str = "watermark.unload";

// --- Text detection (forward-only since protocol v4) ---
/// CTD forward pass: equal-size RGB tiles in, `[seg, shrink]` u8 maps out. The wire
/// contract (header fields, blob layout, validation) is `crate::textdetector`.
pub const METHOD_TEXTDETECTOR_CTD_FORWARD: &str = "textdetector.ctd.forward";
/// PP-OCR detection forward pass: one `prob` u8 map per tile at the tile resolution.
pub const METHOD_TEXTDETECTOR_PADDLE_FORWARD: &str = "textdetector.paddle.forward";
/// Surya forward pass: one `text` u8 map per tile at a quarter of the tile resolution.
pub const METHOD_TEXTDETECTOR_SURYA_FORWARD: &str = "textdetector.surya.forward";

// --- Device ---
pub const METHOD_DEVICE_GET: &str = "device.get";
pub const METHOD_DEVICE_SET: &str = "device.set";
pub const METHOD_DEVICE_CUDA_DIAGNOSTICS: &str = "device.cuda_diagnostics";

// --- Reline ---
pub const METHOD_RELINE_PROCESS: &str = "reline.process";

// --- Browser scraping (Selenium / CloakBrowser) ---
// Carries a legacy advanced-download command object in the request header
// `payload` field; progress streams as `progress` frames and the daemon's
// terminal event dict is the response header. Mirrors Python METHOD_BROWSER_COMMAND.
pub const METHOD_BROWSER_COMMAND: &str = "browser.command";

// --- Large-model pool (protocol v13) ---
/// Plans the VRAM / RAM step pickers of one large model for one request shape (read-only: the
/// backend probes and plans, never loads). Request: `model`, `params`, `shape`, optional
/// `format` / `vram_step` / `ram_step`; answer: `selected`, `vram`, `ram`, `learned_floor`,
/// `limits`, `formats`, `suggestions`.
/// Shapes: `modules/ai_backend/ipc/PROTOCOL.md` §5.10.
pub const METHOD_LARGE_MODELS_PROFILES: &str = "large_models.profiles";
/// Sets the large-model pool's hard VRAM / RAM caps (persisted by the backend in
/// `user_config` `General`); answers the limits in force.
pub const METHOD_LARGE_MODELS_LIMITS_SET: &str = "large_models.limits.set";
/// Loaded large-model handles (effective steps, per-component placement) and the limits in force.
pub const METHOD_LARGE_MODELS_STATUS: &str = "large_models.status";
/// Drops the idle large-model handles (all, or one model's); answers the dropped keys.
pub const METHOD_LARGE_MODELS_UNLOAD: &str = "large_models.unload";
/// Forgets the learned step floors (all, or one model's); answers how many were cleared.
pub const METHOD_LARGE_MODELS_LEARNED_RESET: &str = "large_models.learned.reset";

// --- Health ---
pub const METHOD_HEALTH: &str = "health";

// ============================================================================
// HEADER FIELD NAMES (canonical keys inside `header_json`)
// ============================================================================

pub const HEADER_VERSION: &str = "v";
pub const HEADER_ID: &str = "id";
pub const HEADER_KIND: &str = "kind";
pub const HEADER_METHOD: &str = "method";
pub const HEADER_TOPIC: &str = "topic";
pub const HEADER_STATUS: &str = "status";
pub const HEADER_ERROR: &str = "error";
pub const HEADER_BACKEND_VERSION: &str = "backend_version";

// --- Model locations sent by Rust (the backend never downloads these models) ---
/// `ocr.easy` (v12, required): absolute directory holding the EasyOCR detector
/// `craft_mlt_25k.pth` and every downloaded recognizer (one shared directory).
pub const HEADER_EASYOCR_MODEL_DIR: &str = "easyocr_model_dir";
/// `ocr.easy`: canonical EasyOCR language codes, comma-separated; since v12 the backend uses
/// them verbatim (Rust owns normalization and the script choice).
pub const HEADER_EASY_LANGS: &str = "easy_langs";
/// `ocr.surya` (v12, required): absolute `text_recognition` checkpoint directory (foundation +
/// recognition, Surya's `manifest.json` layout).
pub const HEADER_SURYA_RECOGNITION_DIR: &str = "surya_recognition_dir";
/// `ocr.surya` and `textdetector.surya.forward` (v12, required): absolute `text_detection`
/// checkpoint directory.
pub const HEADER_SURYA_DETECTION_DIR: &str = "surya_detection_dir";
/// `inpaint.sdxl` (v12, required): absolute directory of the pinned diffusers config repo for
/// the channel mode (9-ch -> inpaint config, 4-ch -> base config).
pub const HEADER_SDXL_CONFIG_DIR: &str = "sdxl_config_dir";
/// `inpaint.sdxl` (v12): absolute directory of the curated fp16 inpaint model; required iff
/// `params.model_path` is the curated repo id, otherwise `null`.
pub const HEADER_SDXL_MODEL_DIR: &str = "sdxl_model_dir";
/// `inpaint.flux_fill` (v26): absolute path of the selected GGUF transformer; required.
pub const HEADER_FLUX_GGUF_PATH: &str = "gguf_path";
/// `inpaint.flux_fill` (v26): absolute directory of the diffusers components; required.
pub const HEADER_FLUX_COMPONENTS_DIR: &str = "components_dir";
/// `watermark.detect` / `watermark.remove` (v26): absolute directory holding the model's
/// checkpoint and its `src/` network code; required.
pub const HEADER_WATERMARK_MODEL_DIR: &str = "model_dir";
/// `ocr.manga` (v26): absolute directory of the MangaOCR PyTorch model; required for
/// `manga_model == "base_torch"`, otherwise `null`.
pub const HEADER_MANGA_TORCH_DIR: &str = "manga_torch_dir";
/// `inpaint.zits` / `inpaint.zits_pp` (v30, required): object role -> absolute path of each
/// weight file the model reads (roles: see [`METHOD_INPAINT_ZITS`] / [`METHOD_INPAINT_ZITS_PP`]).
pub const HEADER_MODEL_FILES: &str = "model_files";

/// Builds a `hello` frame header (`{ v, id: 0, kind: "hello" }`).
#[must_use]
pub fn hello_header() -> Value {
    hello_header_with_log_forward(None)
}

/// Builds a `hello` frame header, adding the optional [`HEADER_LOG_FORWARD`] opt-in object.
///
/// `log_forward` is `Some` only when this process installed a remote-log sink; the client
/// builds it with [`log_forward_value`]. A `None` hello is byte-identical to the pre-forwarding
/// one, so an application without a sink asks for nothing.
#[must_use]
pub fn hello_header_with_log_forward(log_forward: Option<Value>) -> Value {
    let mut map = Map::new();
    map.insert(HEADER_VERSION.to_string(), json!(PROTOCOL_VERSION));
    map.insert(HEADER_ID.to_string(), json!(0));
    map.insert(HEADER_KIND.to_string(), json!(KIND_HELLO));
    if let Some(log_forward) = log_forward {
        map.insert(HEADER_LOG_FORWARD.to_string(), log_forward);
    }
    Value::Object(map)
}

/// Builds the `log_forward` value of a client `hello`: our own backend's per-launch id (`None`
/// when this app spawned none, sent as JSON `null`) and the lowest record level to forward.
///
/// A backend whose own `--launch-id` equals `launch_id` answers [`LOG_FORWARD_OWN`] and sends
/// nothing; any other backend forwards its records ([`LOG_FORWARD_ON`]).
#[must_use]
pub fn log_forward_value(launch_id: Option<&str>, min_level: &str) -> Value {
    json!({
        HEADER_LAUNCH_ID: launch_id,
        HEADER_MIN_LEVEL: min_level,
    })
}

/// Builds a `request` frame header for `method` and correlation `id`, merging in
/// the caller-supplied inline `fields` (method params). `fields` must be a JSON
/// object (or `null`); any non-object value is ignored. The reserved keys
/// (`v`/`id`/`kind`/`method`) always win over `fields`.
#[must_use]
pub fn request_header(id: u64, method: &str, fields: &Value) -> Value {
    let mut map: Map<String, Value> = match fields {
        Value::Object(obj) => obj.clone(),
        _ => Map::new(),
    };
    map.insert(HEADER_VERSION.to_string(), json!(PROTOCOL_VERSION));
    map.insert(HEADER_ID.to_string(), json!(id));
    map.insert(HEADER_KIND.to_string(), json!(KIND_REQUEST));
    map.insert(HEADER_METHOD.to_string(), json!(method));
    Value::Object(map)
}

/// Builds a `cancel` frame header (`{ v, id, kind: "cancel" }`).
#[must_use]
pub fn cancel_header(id: u64) -> Value {
    json!({
        HEADER_VERSION: PROTOCOL_VERSION,
        HEADER_ID: id,
        HEADER_KIND: KIND_CANCEL,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Path of the Python mirror of this file, relative to the crate manifest directory.
    /// The mirror lives in the repository root, two levels above `crates/ms-backend-ipc/`.
    const PYTHON_PROTOCOL_REL_PATH: &str = "../../modules/ai_backend/ipc/protocol.py";

    /// Extracts the `PROTOCOL_VERSION = <int>` assignment from Python source.
    ///
    /// Matches only a top-level assignment (no leading indentation), so the surrounding
    /// banner comments that also mention the name cannot be picked up. Returns `None`
    /// when no such assignment exists or its value is not a plain decimal integer.
    fn parse_python_protocol_version(source: &str) -> Option<u32> {
        source
            .lines()
            .filter_map(|line| line.strip_prefix("PROTOCOL_VERSION"))
            .filter_map(|rest| rest.trim_start().strip_prefix('='))
            .map(|rest| {
                // Trim the value and drop a trailing `# …` comment before parsing.
                let value = rest.trim();
                value.split('#').next().unwrap_or(value).trim()
            })
            .find_map(|value| value.parse::<u32>().ok())
    }

    /// `PROTOCOL_VERSION` is the SINGLE point of coupling between the Rust application and
    /// the Python backend: it is the only value the `hello` handshake compares, and a silent
    /// divergence between the two mirrored constants would make every backend call fail at
    /// connect. Nothing else in the build checks that the mirror holds, so this test does.
    #[test]
    fn python_protocol_version_matches_rust() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PYTHON_PROTOCOL_REL_PATH);
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(err) => panic!(
                "cannot read the Python protocol mirror at {}: {err}. \
                 This file defines the Python side of PROTOCOL_VERSION; if it moved, update \
                 PYTHON_PROTOCOL_REL_PATH in crates/ms-backend-ipc/src/protocol.rs together with it.",
                path.display()
            ),
        };
        let Some(python_version) = parse_python_protocol_version(&source) else {
            panic!(
                "no top-level `PROTOCOL_VERSION = <int>` assignment found in {}. \
                 The Rust side declares {PROTOCOL_VERSION}; the mirror cannot be verified.",
                path.display()
            );
        };
        assert_eq!(
            python_version,
            PROTOCOL_VERSION,
            "PROTOCOL_VERSION diverged: crates/ms-backend-ipc/src/protocol.rs declares {PROTOCOL_VERSION}, \
             {} declares {python_version}. These two constants are the only compatibility gate \
             between the application and the Python backend and must be bumped together.",
            path.display()
        );
    }

    /// Extracts the value of a top-level `NAME = "value"` string assignment from Python source
    /// (a trailing `# …` comment allowed); `None` when absent or not a plain double-quoted string.
    fn parse_python_string_constant<'a>(source: &'a str, name: &str) -> Option<&'a str> {
        source
            .lines()
            .filter_map(|line| line.strip_prefix(name))
            .filter_map(|rest| rest.trim_start().strip_prefix('='))
            .find_map(|rest| rest.trim_start().strip_prefix('"').and_then(|quoted| quoted.split_once('"')).map(|(value, _)| value))
    }

    /// The v30 ZITS / ZITS++ wire names must be spelled identically on both sides: a typo on
    /// either would surface only as an "unknown method" or a refused request at run time.
    #[test]
    fn python_zits_wire_names_match_rust() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PYTHON_PROTOCOL_REL_PATH);
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(err) => panic!("cannot read the Python protocol mirror at {}: {err}", path.display()),
        };
        let pairs = [
            ("METHOD_INPAINT_ZITS", METHOD_INPAINT_ZITS),
            ("METHOD_INPAINT_ZITS_UNLOAD", METHOD_INPAINT_ZITS_UNLOAD),
            ("METHOD_INPAINT_ZITS_PP", METHOD_INPAINT_ZITS_PP),
            ("METHOD_INPAINT_ZITS_PP_UNLOAD", METHOD_INPAINT_ZITS_PP_UNLOAD),
            ("HEADER_MODEL_FILES", HEADER_MODEL_FILES),
        ];
        for (name, rust_value) in pairs {
            // `NAME =` with a space keeps `METHOD_INPAINT_ZITS` from matching the longer names.
            let python_value = parse_python_string_constant(&source, &format!("{name} "));
            assert_eq!(python_value, Some(rust_value), "{name} diverged between protocol.rs and {}", path.display());
        }
    }

    #[test]
    fn python_string_constant_parser_takes_the_quoted_value_only() {
        let source = "# METHOD_X = \"comment\"\nMETHOD_X = \"a.b\"  # note\nMETHOD_X_LONG = \"c\"\n";
        assert_eq!(parse_python_string_constant(source, "METHOD_X "), Some("a.b"));
        assert_eq!(parse_python_string_constant(source, "METHOD_X_LONG "), Some("c"));
        assert_eq!(parse_python_string_constant("METHOD_Y = 3\n", "METHOD_Y "), None);
    }

    #[test]
    fn python_protocol_version_parser_ignores_comments_and_indentation() {
        // The real file surrounds the assignment with banner comments naming the constant,
        // and an indented occurrence would belong to some unrelated scope.
        let source = "# PROTOCOL_VERSION is bumped on breaking changes\n\
                      PROTOCOL_VERSION = 7  # bumped for the blob rework\n\
                      \x20   PROTOCOL_VERSION = 99\n";
        assert_eq!(parse_python_protocol_version(source), Some(7));
        assert_eq!(parse_python_protocol_version("PROTOCOL_VERSION = later\n"), None);
        assert_eq!(parse_python_protocol_version("nothing here\n"), None);
    }

    /// The remote-log wire names must be spelled identically on both sides (`PROTOCOL.md` §2
    /// hello, §7 `log` payload): a typo on either would only show up as a silently ignored
    /// opt-in or a log frame the client drops. The two sides name the constants differently
    /// (Python `LOG_FORWARD_*` / `LOG_FIELD_*`), so the pairs map Python name -> Rust value.
    #[test]
    fn python_remote_log_wire_names_match_rust() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PYTHON_PROTOCOL_REL_PATH);
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(err) => panic!("cannot read the Python protocol mirror at {}: {err}", path.display()),
        };
        let pairs = [
            ("HEADER_LOG_FORWARD", HEADER_LOG_FORWARD),
            ("LOG_FORWARD_LAUNCH_ID", HEADER_LAUNCH_ID),
            ("LOG_FORWARD_MIN_LEVEL", HEADER_MIN_LEVEL),
            ("LOG_FORWARD_ON", LOG_FORWARD_ON),
            ("LOG_FORWARD_OWN", LOG_FORWARD_OWN),
            ("LOG_FORWARD_OFF", LOG_FORWARD_OFF),
            ("LOG_MIN_LEVEL_INFO", LOG_MIN_LEVEL_INFO),
            ("LOG_MIN_LEVEL_WARNING", LOG_MIN_LEVEL_WARNING),
            ("LOG_MIN_LEVEL_ERROR", LOG_MIN_LEVEL_ERROR),
            ("LOG_FIELD_TS_UNIX_S", HEADER_TS_UNIX_S),
            ("LOG_FIELD_LEVEL", HEADER_LEVEL),
            ("LOG_FIELD_LOGGER", HEADER_LOGGER),
            ("LOG_FIELD_MESSAGE", HEADER_MESSAGE),
            ("LOG_FIELD_EXC_TEXT", HEADER_EXC_TEXT),
            ("LOG_FIELD_THREAD", HEADER_THREAD),
            ("LOG_FIELD_REPLAY", HEADER_REPLAY),
            ("LOG_FIELD_DROPPED", HEADER_DROPPED),
        ];
        for (name, rust_value) in pairs {
            let python_value = parse_python_string_constant(&source, &format!("{name} "));
            assert_eq!(python_value, Some(rust_value), "{name} diverged between protocol.rs and {}", path.display());
        }
    }

    /// A hello without the opt-in is byte-identical to the pre-forwarding shape; with it, the
    /// object is nested under `log_forward` and the reserved fields still win.
    #[test]
    fn hello_header_carries_log_forward_only_when_requested() {
        let plain = hello_header();
        assert_eq!(plain, hello_header_with_log_forward(None));
        assert!(plain.get(HEADER_LOG_FORWARD).is_none());
        assert_eq!(plain[HEADER_VERSION], json!(PROTOCOL_VERSION));
        assert_eq!(plain[HEADER_ID], json!(0));
        assert_eq!(plain[HEADER_KIND], json!(KIND_HELLO));

        let with_sink = hello_header_with_log_forward(Some(log_forward_value(
            Some("launch-1"),
            LOG_MIN_LEVEL_INFO,
        )));
        assert_eq!(with_sink[HEADER_KIND], json!(KIND_HELLO));
        assert_eq!(with_sink[HEADER_LOG_FORWARD][HEADER_LAUNCH_ID], json!("launch-1"));
        assert_eq!(with_sink[HEADER_LOG_FORWARD][HEADER_MIN_LEVEL], json!("info"));

        // No own backend: the launch id is present and null (a JSON `null`, not an omission).
        let no_own = hello_header_with_log_forward(Some(log_forward_value(None, LOG_MIN_LEVEL_INFO)));
        assert_eq!(no_own[HEADER_LOG_FORWARD][HEADER_LAUNCH_ID], Value::Null);
        assert!(no_own[HEADER_LOG_FORWARD].get(HEADER_LAUNCH_ID).is_some());
    }

    #[test]
    fn request_header_sets_reserved_fields() {
        let header = request_header(7, METHOD_OCR_MANGA, &json!({ "join_newlines": true }));
        assert_eq!(header[HEADER_VERSION], json!(PROTOCOL_VERSION));
        assert_eq!(header[HEADER_ID], json!(7));
        assert_eq!(header[HEADER_KIND], json!(KIND_REQUEST));
        assert_eq!(header[HEADER_METHOD], json!(METHOD_OCR_MANGA));
        assert_eq!(header["join_newlines"], json!(true));
    }
}
