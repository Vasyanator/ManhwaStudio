"""
File: modules/ai_backend/ipc/protocol.py

Purpose:
Shared constants for the framed, multiplexed Rust <-> Python AI-backend IPC
protocol (v2). This is the single Python-side source of truth for the wire
contract: protocol version, frame kinds, event topics, method names, and the
frame size guards. The Rust side mirrors these exact string values.

Transport:
The protocol runs over a single AF_UNIX domain socket (the base backend socket
path). Each frame is `[u32 BE header_len][header_json][u32 BE blob_len][blob]`;
binary image data travels in `blob` (no base64). The authoritative human-readable
specification lives next to this file in `PROTOCOL.md`.

Notes:
This module is constants ONLY: no logic, no socket code, no frame codec. It is
safe to import from any phase (codec, dispatcher, client) without side effects.
"""

from __future__ import annotations

# ============================================================================
# PROTOCOL VERSION
# ----------------------------------------------------------------------------
# MUST be bumped on ANY change to the contract, not only on one judged breaking:
# a new method, a new header or payload field, a new topic, a changed meaning of
# an existing field, a changed blob format. Deciding whether a change "really"
# breaks anything is exactly the judgement that gets made wrong, and bumping
# costs nothing because both halves ship and update together.
# Bump it here AND in crates/ms-backend-ipc/src/protocol.rs together — the Rust test
# python_protocol_version_matches_rust guards the mirror, but nothing can detect
# a bump that was never made. The hello handshake compares this value; a
# mismatch is a clean error (see PROTOCOL.md "Error model").
# The contract also covers the on-disk user_config storage semantics shared with
# Rust (docstore.py / ms-docstore: `.json` or SQLite `.db`).
# 9: General.android_native_windows replaced by General.secondary_windows
# (user_config migration on load).
# 10: new General.touch_gestures boolean (canvas finger gestures; per-platform
# default).
# 11: Hotkeys section format 2 ({"format": 2, "actions": {id: [alternative, ...]}},
# written by Rust ms-input; a version-1 section is migrated and rewritten on studio open).
# 12: EasyOCR / Surya / SDXL load offline from Rust-downloaded directories: new
# required fields `easyocr_model_dir` (ocr.easy), `surya_recognition_dir` +
# `surya_detection_dir` (ocr.surya), `surya_detection_dir`
# (textdetector.surya.forward), `sdxl_config_dir` (inpaint.sdxl), plus
# `sdxl_model_dir` (inpaint.sdxl, required for the curated repo id);
# `easy_langs` is no longer aliased; other SDXL repo ids are refused.
# 13: large-model pool: new methods `large_models.profiles` / `.limits.set` /
# `.status` / `.unload` / `.learned.reset`; the `health` payload's
# `model_manager` object gains `small_models`, `large_models`, `limits`, `budget`;
# new `user_config` keys `General.large_models_{vram_cap_bytes, ram_cap_bytes}`
# (written by the backend) and `General.large_models_oom_score_adj` (read at
# backend start). Residency is chosen on two step axes, `vram_step` x `ram_step`
# (`.profiles` request and answer, `.status` entries); `inpaint.flux2_klein`
# gains the optional step fields additively.
# 14: the FLUX.2 klein placement wire is retired: `inpaint.flux2_klein*` params
# refuse `placement`, `profile`, `low_cpu_mem_usage`, `vae_slicing`,
# `unload_transformer_before_vae`, `unload_text_encoder_after_encode` by name;
# `applied` is `{vae_tiling}`; the run answer loses `placement`, `profile`,
# `profile_effective`; `.status` loses `memory`; `inpaint.flux2_klein.estimate`
# is removed (forecasts are `large_models.profiles`); the text encoder is never
# pinned to the CPU and the `….cpu` encoder registrations are gone; new
# `user_config` default `General.large_models_oom_score_adj: true`.
# 15: FLUX.3 klein region editing: new methods `inpaint.flux3_klein` (streaming,
# blob region ++ mask ++ references, frames with a stable `stage`) / `.status` /
# `.unload` / `.download.check` / `.download.start`; `large_models.profiles`
# serves `model: "flux3_klein"`; the `health` payload gains `inpaint.flux3_klein`;
# «Энкодер на CPU»: optional `encoder_on_cpu` (bool, absent = true) in the
# `inpaint.flux2_klein*` params, the FLUX.3 params and their `large_models.profiles`
# params (the text encoder then runs on the CPU at every VRAM step).
# 16: local color match of the region editors: optional `color_match_local_pct`
# (0..100, default 60) and `color_match_scale_px` (8..96, default 24, Gaussian
# sigma of the finest level) in the
# `inpaint.flux2_klein` and `inpaint.flux3_klein` params (effective only with
# `color_match`, off under `whole_region`); the global `color_match` now samples
# outside the mask grown by 6 px.
# 17: the FLUX.2 klein and FLUX.3 klein region post-processing is the client's:
# both answers are the RAW generated region (RGB PNG; no colour match, no
# composite, so outside the mask the FLUX.2 answer is a VAE round trip); the
# `inpaint.flux2_klein` mask is the latent mask, already dilated by the client,
# and its params refuse `mask_dilate_px`, `mask_feather_px`, `color_match`,
# `color_match_local_pct`, `color_match_scale_px` by name; those four post
# fields are unknown keys of the `inpaint.flux3_klein` params (refused), whose
# mask is validated only; the FLUX.3 decode rounds to uint8 instead of truncating.
# 18: the `health` payload gains `torch` (null, or {flavour, version,
# hip_version, cuda_version, devices: [{index, name, gcn_arch, integrated}],
# rocm_device_archs, rocm_split_kernels}: the backend's PyTorch build and
# visible GPUs; absent from the warming-up form); new user_config keys
# `General.torch_flavour` /
# `General.torch_rocm_gfx` (the installer's recorded torch choice, written by
# the installer, never read by the backend).
# 19: user_config `Canvas.{aside_compact_mode, aside_side_mode,
# aside_second_column, scale_bubbles, aside_min_width_px, aside_max_width_px,
# spellcheck_original, spellcheck_translation}` are no longer written (the
# canvas layout is per title; the six layout keys are read only as the
# migration source of titles without `canvas.layout_per_title`; the two
# spellcheck copies were never read); new keys `Canvas.layout_presets` (the
# app-wide layout preset store, written by the Settings pane) and
# `TranslarionTab.composition_presets` (the composition panel's app-wide
# presets, written by the Translation tab). The backend reads none of them.
# 20: the `model_load` event topic is removed (it was declared but never
# published or subscribed to); the valid topics are `health`, `device`, `log`.
# 21: FLUX.2 klein weight formats: the `inpaint.flux2_klein*` params and their
# `large_models.profiles` params gain optional `transformer_format` /
# `transformer_formats` and `text_encoder_format` / `text_encoder_formats`
# (selected id + candidates [{id, path}], best first, ids ^[a-z0-9_]{1,32}$
# opaque to the backend; a present list must hold the selected id with `path`
# equal to that component's `*_path`; absent, the id is derived from the
# container: `bf16` for safetensors or a folder, `gguf` for a GGUF file);
# `transformer_path` and `text_encoder_path` may name a `.gguf` file
# (`text_encoder_fp8: true` with a GGUF encoder is refused);
# `inpaint.flux2_klein.download.*` refuses `variant: "4b"` (the app's model
# catalog downloads 4B); the FLUX.2 `large_models.profiles` answer gains
# additive `encoder_formats`, and its `encoder: null` now means "not needed AND
# not resident" (a resident encoder is counted even when the prompt is cached;
# `selected` stays the pipeline's plan, the client sums the two; each of the
# two `forecast` objects gains additive `host_baseline`, the baseline RSS its
# `host_peak` includes, so the sum counts the process once); FLUX.2
# `phase:"load"` frames carry the additive byte level `file_step` /
# `file_total` / `file_label` for the text encoder too (on step 7,
# `LOAD_STEP_TEXT_ENCODER`) and for a transformer folder (on step 1;
# `file_label` = the file or folder name; a read inside a later phase rides on
# the step current then, a `generate` frame during the denoise), plus additive
# `file_component` (`"transformer"` / `"text_encoder"`; absent = transformer).
# FLUX.3 klein: every checkpoint read of `inpaint.flux3_klein` adds the same
# byte level to the `phase:"load"` frame of the current stage (`stage:"denoise"`
# for a reload during the denoise): `file_step` / `file_total` (bytes of this
# read), `file_label` (file name; folder name when sharded) and
# `file_component` (`transformer` = DiT, `text_encoder`, `vae` = AE).
# Load byte frames of both klein models: at most one per 0.2 s per read, plus
# one 100% frame.
# 22: `inpaint.flux2_klein.download.check` / `.start` are removed (the app's
# model catalog downloads every FLUX.2 klein weight, 4B and 9B; the old names
# are unknown methods). No other wire change.
# 23: FLUX.2 klein prompt library: one library per model
# (`prompt_cache/<library id>/`, container v2 `manhwastudio.prompt_cache` +
# `index.json`) of NAMED presets, served on an exact prompt match by any
# encoder variant; new optional `inpaint.flux2_klein*` params `prompt_library`,
# `text_encoder_source`, `prompt_cache_precision_order`; `.status` gains
# `prompt_cache_entry` (EntryInfo or null) and its `prompt_cached` covers memory
# and library; `.prompt_cache.build` takes optional `name` and answers
# {prompt, name, encoded, written, renamed, prompt_cached, device};
# `.prompt_cache.list` answers {library, directory, texts, skipped,
# text_encoder_available, legacy}; `.prompt_cache.export` takes `file`;
# `.prompt_cache.import` answers {library, file, prompt, name, library_matches,
# already_present, origin}; `.prompt_cache.save` / `.load` are removed; v1
# entries are migrated once (pre-RoPE-fix and unprovable uncensored ones are
# deleted).
# 24: FLUX.3 klein downloads move to the app's model catalog:
# `inpaint.flux3_klein.download.check` / `.start` are removed (unknown methods).
# FLUX.3 klein GGUF weights: the `inpaint.flux3_klein*` params and their
# `large_models.profiles` params gain optional `dit_formats` ([{id, path?}], the
# DiT formats the client offers, best first; a native id `bf16` / `fp8r` /
# `nvfp4` carries no `path`, any other id is a GGUF file with an absolute `path`;
# absent or null = the three natives), `text_encoder_format` (`bf16` = the
# `text_encoder/` shards under `source_root`, else a listed GGUF id; absent =
# `bf16`) and `text_encoder_formats` ([{id, path}], GGUF candidates only, absolute
# paths, `bf16` reserved); ids match ^[a-z0-9_]{1,32}$ and are opaque except the
# three natives. Refused by field name: a `format` / `text_encoder_format` that
# is not offered, a malformed entry (`dit_formats[i].id` / `.path`, a native id
# with a path, a GGUF id without an absolute one, a duplicate, an unknown key,
# an empty list, `bf16` among the encoder candidates), `encoder_mode: "vl_refs"`
# with a non-`bf16` encoder, and a GGUF header that does not fit the package
# (before the admission). `.status` `formats` is keyed by every offered DiT id
# with rows {available, reason, dit_bytes}, adds `text_encoder_formats: {id:
# {available, reason, bytes}}` (`bf16` plus every candidate; available = weights
# and `text_encoder/`), and `text_encoder_present` now means the SELECTED encoder
# format's row is available (before: the bf16 shards). `health.variant`, the
# answer's `applied.format` and the profiles rows may be a GGUF id; a GGUF DiT has
# `compute_path: "gguf"`. The phase observer's info (backend log, not a frame
# field) gains `text_encoder_format`.
# FLUX.3 klein prompt library (TEXT encoder mode only): the params gain
# `prompt_library` (null / absent = memory only, else exactly "flux3_klein") and
# `prompt_cache_precision_order`; `.status` gains `prompt_cached` and
# `prompt_cache_entry` (EntryInfo or null); new methods
# `inpaint.flux3_klein.prompt_cache.{build,list,export,import}` with FLUX.2's
# shapes (`build` streams `stage` frames prepare / encoder_load / encode /
# encoder_release and is refused for `encoder_mode: "vl_refs"`; `import` takes
# v2 files of the FLUX.3 library only). A served caption runs without the
# encoder: its `large_models.profiles` answer has `encoder: null` unless the
# encoder handle is resident.
# `large_models.profiles` forecasts: `host_peak` (and `host_baseline`) now
# exclude EVERY large-pool holding from the baseline RSS (before: only the
# planned handle's own), so a resident encoder is no longer counted twice in
# the two-handle sum; a plan with nothing on the device (a CPU-pinned encoder)
# has `device_peak` 0.
# New on-disk `user_config` keys `General.sdcpp_build` (string slug, absent =
# catalog default), `General.sdcpp_device` ("auto" or {name, description}) and
# `General.sdcpp_threads` (integer, 0 = auto) for the app's Stable-Diffusion.cpp
# worker; the backend never reads them.
# 25: user_config `TranslarionTab.composition_presets`: a preset entry no longer
# carries `method` (a stored one is ignored and dropped when the entry is
# rewritten): the bubble order is a canvas parameter, stored per title as
# `composition.method` by the canvas settings writer. The backend reads none of
# them.
# 26: the backend never downloads a model. `inpaint.flux_fill` requires `gguf_path`
# + `components_dir` (`quant` removed from `params` and the response, no
# `phase:"download"` frames, `downloaded_quants` / `components_ready` removed from
# its health entry); `watermark.detect` / `.remove` require `model_dir` (no
# `phase:"download"` frames); `reline.process` requires `params.upscale.model_path`
# when upscaling (`model_name` / `model_url` removed, `model_dir` removed from the
# health entry); `ocr.manga` requires `manga_torch_dir` for `base_torch`.
# `inpaint.flux_fill.status`, `watermark.status` and `reline.models` removed.
# 27: Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo region editing: new methods
# `inpaint.fibo2_edit` and `inpaint.qwen_image21` (streaming, blob region + mask +
# references, at most 0 / 9), each with `.status` and `.unload`. Their `params`
# are `source_root, dit_formats, format, text_encoder_format,
# text_encoder_formats, prompt, seed, vram_step, ram_step, encoder_on_cpu,
# whole_region`: every `dit_formats` id carries an absolute `path`, `bf16`
# included; `text_encoder_formats` are GGUF ids with `path` + `vision_path`, and
# `bf16` is implicit. The answer, `.status` and the progress frames have FLUX.3's
# key sets, with `applied.encoder_mode: "vl"`, `applied.fp8_compute: null`,
# `prompt_cached: false` and `prompt_cache_entry: null`. The `health` payload gains
# `inpaint.fibo2_edit` and `inpaint.qwen_image21`; `large_models.profiles` serves
# both `model` names.
# 28: which images go to the encoder's vision tower is two switches,
# `region_to_encoder` and `references_to_encoder` (bools; absent or `null` = the
# model's default). FLUX.3 klein: `encoder_mode` is removed (an unknown key now)
# and replaced by both switches, default `false`; any of them on with a GGUF
# `text_encoder_format` is refused naming both fields and `text_encoder_format`;
# `.prompt_cache.build` is refused while one is on, and `.status`
# `prompt_cached` is `false` while one is on as sent; `applied.encoder_mode`
# stays `text` / `vl_refs` (the build that ran). Fibo 2.0 Edit Turbo gains
# `region_to_encoder` and Qwen Image 2.1 Turbo both switches, default `true`;
# with every image off the prompt is encoded by a text build without the vision
# tower and `applied.encoder_mode` is `text` (else `vl`); a GGUF candidate's
# `vision_path` is required only while a switch is on as sent. For every model a
# references switch with no reference after the region counts as off. New
# `large_models.profiles` encoder registrations
# `fibo2_edit_text_encoder.{text,text_gguf}` and
# `qwen_image21_text_encoder.{text,text_gguf}`.
# 29: FLUX.2 klein transformer LoRA: `inpaint.flux2_klein*` `params` gain
# `lora_path` (an absolute path of a safetensors LoRA file; absent, `null` or
# `""` = none) and `lora_scale` (a number, `0 < scale <= 4`, required with a
# path). The LoRA rides on the pipeline handle (its residency key gains
# `|lora=<file>`), the encoder and the prompt library never see it; a LoRA whose
# keys or shapes do not match the transformer is refused before admission.
# 30: ZITS and ZITS++ mask inpainting: new methods `inpaint.zits`,
# `inpaint.zits.unload`, `inpaint.zits_pp`, `inpaint.zits_pp.unload` (the AOT
# shape: blob `image_png ++ mask_png`, `params.inpaint_size`, answer `engine`,
# `source_size`, `device`, `inpaint_size` + the final image as the blob). The
# weights travel per request in the new header field `model_files` (role ->
# absolute path; ZITS `ftr`, `tsr`, `structure_upsample`, `lsm_hawp`; ZITS++
# `model`, `lsm_hawp`); a missing, extra or relative role or a missing file is
# refused naming it. The `health` payload gains `inpaint.zits` and
# `inpaint.zits_pp`.
# 31: one owner of a large-model run's forecast and a per-run memory record:
# `large_models.profiles` answers gain `run` (the backend's forecast of the run
# the current settings would admit; the client shows it verbatim and never
# combines handles); every admitted FLUX.2 klein / FLUX.3 klein / Fibo / Qwen
# Image generation sends ONE `progress` frame carrying `memory_report` (forecast
# vs measured RAM/VRAM, context, per-axis verdict) just before its terminal
# frame, on success, failure and cancel (PROTOCOL.md §3.2, §5.10). Backend-log
# forwarding: the client `hello` may carry `log_forward` (`launch_id`,
# `min_level`); the reply always carries `log_forward` (`on`/`own`/`off`); with
# `on`, `log` event frames reach that connection only (PROTOCOL.md §2, §3.1, §7).
# 32: new `user_config` section `Telemetry` (`enabled` boolean, default true;
# `install_sent` boolean, `last_daily` "YYYY-MM-DD", `last_monthly` "YYYY-MM",
# written only by the Rust launch counter, `ms_config::telemetry`). Rust-only;
# the backend keeps the section as it is.
# 33: two-handle `large_models.profiles` answers (FLUX.2 / FLUX.3 klein, Fibo,
# Qwen Image): `selected`, `recommended` and `formats` are the pipeline planned
# alone (what a run admits first; before: re-planned with the encoder's claim),
# and every `vram.steps` / `ram.steps` row is the run of its cell: `fits` both
# handles', `device_peak` / `host_peak` / `total_s` that run's figure (the
# selected row equals `run`). «Не больше половины» (`half`), when chosen
# explicitly, bounds both handles together (before: each handle on its own
# half); an unknown `paddle_lang` is refused instead of defaulting to
# `korean_v5`.
# ============================================================================
PROTOCOL_VERSION = 33

# ============================================================================
# FRAME SIZE GUARDS
# ----------------------------------------------------------------------------
# Hard upper bounds enforced by the codec before allocating/reading a frame.
# A frame declaring a larger header or blob is rejected as a protocol error.
# ============================================================================
MAX_HEADER_BYTES = 1 * 1024 * 1024   # 1 MiB cap on the header_json segment.
MAX_BLOB_BYTES = 32 * 1024 * 1024    # 32 MiB cap on the binary blob segment.

# ============================================================================
# FRAME KINDS
# ----------------------------------------------------------------------------
# The `kind` header field. See PROTOCOL.md for the lifecycle of each kind.
# ============================================================================
KIND_HELLO = "hello"        # Handshake (both directions), id=0.
KIND_REQUEST = "request"    # Client -> server call; carries `method`.
KIND_RESPONSE = "response"  # Server -> client terminal reply; carries `status`.
KIND_PROGRESS = "progress"  # Server -> client interim update for a request id.
KIND_EVENT = "event"        # Server -> client unsolicited push, id=0; `topic`.
KIND_CANCEL = "cancel"      # Client -> server cancellation of a request id.
KIND_ERROR = "error"        # Protocol-level error (framing/version/parse).

VALID_KINDS = frozenset(
    {
        KIND_HELLO,
        KIND_REQUEST,
        KIND_RESPONSE,
        KIND_PROGRESS,
        KIND_EVENT,
        KIND_CANCEL,
        KIND_ERROR,
    }
)

# ============================================================================
# RESPONSE STATUS VALUES
# ----------------------------------------------------------------------------
# The `status` header field on a `response` frame.
# ============================================================================
STATUS_OK = "ok"                    # Request completed; result fields inline.
STATUS_ERROR = "error"              # Request failed; `error` string set.
STATUS_INTERRUPTED = "interrupted"  # Request canceled (client `cancel`).

VALID_STATUSES = frozenset({STATUS_OK, STATUS_ERROR, STATUS_INTERRUPTED})

# ============================================================================
# EVENT TOPICS
# ----------------------------------------------------------------------------
# The `topic` header field on an `event` frame (id=0). See PROTOCOL.md
# "Event topics" for each payload shape.
# ============================================================================
TOPIC_HEALTH = "health"          # Periodic health snapshot push.
TOPIC_DEVICE = "device"          # Device/provider selection state changed.
TOPIC_LOG = "log"                # Backend log records; per connection, opt-in at hello.

VALID_TOPICS = frozenset(
    {
        TOPIC_HEALTH,
        TOPIC_DEVICE,
        TOPIC_LOG,
    }
)

# ============================================================================
# METHOD NAMES
# ----------------------------------------------------------------------------
# One constant per current backend endpoint. Dotted `namespace.action` form.
# The mapping from legacy HTTP path -> method is documented exhaustively in
# PROTOCOL.md "Method table".
# ============================================================================

# --- OCR ---
METHOD_OCR_MANGA = "ocr.manga"              # POST /ocr/manga
METHOD_OCR_EASY = "ocr.easy"                # POST /ocr/easy
METHOD_OCR_PADDLE = "ocr.paddle"            # POST /ocr/paddle
METHOD_OCR_PADDLE_VL = "ocr.paddle_vl"      # POST /ocr/paddle_vl
METHOD_OCR_SURYA = "ocr.surya"              # POST /ocr/surya
METHOD_OCR_PADDLE_ONNX = "ocr.paddle_onnx"  # POST /ocr/paddle_onnx
# Baberu OCR on ONNX Runtime (v7; vision on the selected ONNX provider, decoders on
# CPU): the backend fallback of the native Rust engine; model files arrive as
# absolute paths in `baberu_model_files`.
METHOD_OCR_BABERU = "ocr.baberu"

# --- Machine translation ---
METHOD_TRANSLATE_DEEP = "translate.deep"    # POST /translate/deep

# --- Inpaint ---
METHOD_INPAINT_LAMA_V2 = "inpaint.lama_v2"                  # POST /inpaint/lama_v2
METHOD_INPAINT_LAMA_V2_UNLOAD = "inpaint.lama_v2.unload"    # POST /inpaint/lama_v2/unload
METHOD_INPAINT_LAMA_MPE = "inpaint.lama_mpe"               # POST /inpaint/lama_mpe
METHOD_INPAINT_LAMA_MPE_UNLOAD = "inpaint.lama_mpe.unload"  # POST /inpaint/lama_mpe/unload
METHOD_INPAINT_AOT = "inpaint.aot"                          # POST /inpaint/aot
METHOD_INPAINT_AOT_UNLOAD = "inpaint.aot.unload"            # POST /inpaint/aot/unload
# ZITS / ZITS++ (v30): the AOT request shape plus `model_files` (HEADER_MODEL_FILES).
METHOD_INPAINT_ZITS = "inpaint.zits"
METHOD_INPAINT_ZITS_UNLOAD = "inpaint.zits.unload"
METHOD_INPAINT_ZITS_PP = "inpaint.zits_pp"
METHOD_INPAINT_ZITS_PP_UNLOAD = "inpaint.zits_pp.unload"
METHOD_INPAINT_SDXL = "inpaint.sdxl"                        # POST /inpaint/sdxl (streams progress)
METHOD_INPAINT_SDXL_UNLOAD = "inpaint.sdxl.unload"          # POST /inpaint/sdxl/unload
METHOD_INPAINT_FLUX_FILL = "inpaint.flux_fill"             # FLUX.1-Fill (streams generation)
METHOD_INPAINT_FLUX_FILL_UNLOAD = "inpaint.flux_fill.unload"
# FLUX.2 klein 9B region editing: the mask is a PERMISSION TO CHANGE and every
# pixel outside it comes back byte-identical. All weights are user-supplied
# paths, so there is no download phase — the streamed phases are `load`/`generate`.
METHOD_INPAINT_FLUX2_KLEIN = "inpaint.flux2_klein"                    # streams load+gen progress
METHOD_INPAINT_FLUX2_KLEIN_STATUS = "inpaint.flux2_klein.status"      # components + residency
METHOD_INPAINT_FLUX2_KLEIN_UNLOAD = "inpaint.flux2_klein.unload"
# Per-component residency actions. `.status` reports, for the text encoder, the
# transformer and the VAE, where the weights are and which actions are possible;
# this method performs ONE of those actions. Streaming, because loading the
# encoder takes tens of seconds, and it claims the same single progress bar a generation
# does, so the two can never run at once.
METHOD_INPAINT_FLUX2_KLEIN_COMPONENT_ACTION = "inpaint.flux2_klein.component_action"
# Prompt library (v23): a prompt embedding costs an encoder read of up to 16 GB
# to produce and ~12 MB to keep, so it is saved as a named preset in the
# model's library `<program root>/prompt_cache/<library id>/` (`build`), which
# a run reads by exact prompt text; `list` / `export` / `import` browse and move
# entries. The v22 `.save` / `.load` are gone.
METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_BUILD = "inpaint.flux2_klein.prompt_cache.build"
METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_LIST = "inpaint.flux2_klein.prompt_cache.list"
METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_EXPORT = "inpaint.flux2_klein.prompt_cache.export"
METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_IMPORT = "inpaint.flux2_klein.prompt_cache.import"
# FLUX.3 Image Klein region editing (`ipc/handlers/flux3_klein.py`, PROTOCOL.md
# "FLUX.3 klein"): the region is reference #0, the composite stays inside the
# mask. The run streams `load` / `generate` frames with a stable `stage` and
# cancels mid-run. The package is downloaded by the app's model catalog (v24:
# the `.download.check` / `.start` pair is gone).
METHOD_INPAINT_FLUX3_KLEIN = "inpaint.flux3_klein"                    # streams load+gen progress
METHOD_INPAINT_FLUX3_KLEIN_STATUS = "inpaint.flux3_klein.status"      # package files + health
METHOD_INPAINT_FLUX3_KLEIN_UNLOAD = "inpaint.flux3_klein.unload"
# FLUX.3 klein prompt library (v24, text-only encodes only: v28 refuses a build
# while `region_to_encoder` / `references_to_encoder` is on): the FLUX.2 shape
# of the four methods over the one library `prompt_cache/flux3_klein/`; a
# cached caption runs without reading (or having) the text encoder.
METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD = "inpaint.flux3_klein.prompt_cache.build"
METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST = "inpaint.flux3_klein.prompt_cache.list"
METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT = "inpaint.flux3_klein.prompt_cache.export"
METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT = "inpaint.flux3_klein.prompt_cache.import"
# Fibo 2.0 Edit Turbo region editing (v27, `ipc/handlers/fibo2_edit.py`, PROTOCOL.md
# "Fibo 2.0 Edit Turbo"): the mask is a model input, no references, fixed 4 steps.
# The app's model catalog owns the files; the frames and the cancel are FLUX.3's.
METHOD_INPAINT_FIBO2_EDIT = "inpaint.fibo2_edit"                      # streams load+gen progress
METHOD_INPAINT_FIBO2_EDIT_STATUS = "inpaint.fibo2_edit.status"        # package files + health
METHOD_INPAINT_FIBO2_EDIT_UNLOAD = "inpaint.fibo2_edit.unload"
# Qwen Image 2.1 Turbo region editing (v27, `ipc/handlers/qwen_image21.py`, PROTOCOL.md
# "Qwen Image 2.1 Turbo"): the region is the first reference, up to 9 more follow,
# the mask only limits the client's composite, fixed 8 steps.
METHOD_INPAINT_QWEN_IMAGE21 = "inpaint.qwen_image21"                  # streams load+gen progress
METHOD_INPAINT_QWEN_IMAGE21_STATUS = "inpaint.qwen_image21.status"    # package files + health
METHOD_INPAINT_QWEN_IMAGE21_UNLOAD = "inpaint.qwen_image21.unload"

# --- Visible watermark removal ---
# Primary flow is `watermark.detect` (mask only, fed to the existing inpainters);
# `watermark.remove` is the experimental direct network pass. Both stream
# `generate` progress (tiles).
METHOD_WATERMARK_DETECT = "watermark.detect"  # predicted watermark mask PNG
METHOD_WATERMARK_REMOVE = "watermark.remove"  # cleaned image ++ mask (experimental)
METHOD_WATERMARK_UNLOAD = "watermark.unload"  # drop the resident network

# --- Text detection (forward-only since v4) ---
# Rust sends N equal-size RGB u8 tiles it already resized/padded and receives
# u8 probability maps; planning and post-processing live in Rust. The v3
# page-level methods `textdetector.ctd` / `.paddle` / `.surya` were removed.
METHOD_TEXTDETECTOR_CTD_FORWARD = "textdetector.ctd.forward"        # maps [seg, shrink]
METHOD_TEXTDETECTOR_PADDLE_FORWARD = "textdetector.paddle.forward"  # maps [prob]
METHOD_TEXTDETECTOR_SURYA_FORWARD = "textdetector.surya.forward"    # maps [text] at 1/4

# --- Device ---
METHOD_DEVICE_GET = "device.get"                          # GET /device
METHOD_DEVICE_SET = "device.set"                          # POST /device/set
METHOD_DEVICE_CUDA_DIAGNOSTICS = "device.cuda_diagnostics"  # GET /device/cuda_diagnostics

# --- Reline ---
METHOD_RELINE_PROCESS = "reline.process"  # POST /reline/process

# --- Browser scraping (Selenium / CloakBrowser) ---
# Single multiplexed method that carries the legacy advanced-download command
# object (`{"command": "open_url"|"fetch"|..., ...}`) inside the request header
# `payload` field. The unified backend hosts the browser session in-process (see
# `modules/ai_backend/browser/service.py`); progress streams as `progress` frames
# and the daemon's terminal event dict is returned as the response header.
METHOD_BROWSER_COMMAND = "browser.command"  # was: adv_fetch_cli.py / adv_fetch_cloak_cli.py stdio

# --- Large-model pool (v13) ---
# Model-agnostic planning and residency of the large models (FLUX.2 / FLUX.3
# klein) through `AppState.large_models` (`runtime/large_models/manager.py`).
# `.profiles` is read-only (probes and plans, never loads); the others change the
# pool or the user's limits. Request/response shapes: PROTOCOL.md §5.10.
METHOD_LARGE_MODELS_PROFILES = "large_models.profiles"  # VRAM / RAM step pickers (fit + forecast) for one request
METHOD_LARGE_MODELS_LIMITS_SET = "large_models.limits.set"  # hard VRAM / RAM caps (persisted)
METHOD_LARGE_MODELS_STATUS = "large_models.status"  # loaded handles and the limits in force (floors: .profiles)
METHOD_LARGE_MODELS_UNLOAD = "large_models.unload"  # drop idle handles (all, or one model's)
METHOD_LARGE_MODELS_LEARNED_RESET = "large_models.learned.reset"  # forget learned step floors

# --- Health ---
# Health is primarily pushed via TOPIC_HEALTH events, but a request/response
# form is kept so a freshly connected client can pull the current snapshot.
METHOD_HEALTH = "health"  # GET /health

ALL_METHODS = frozenset(
    {
        METHOD_OCR_MANGA,
        METHOD_OCR_EASY,
        METHOD_OCR_PADDLE,
        METHOD_OCR_PADDLE_VL,
        METHOD_OCR_SURYA,
        METHOD_OCR_PADDLE_ONNX,
        METHOD_OCR_BABERU,
        METHOD_TRANSLATE_DEEP,
        METHOD_INPAINT_LAMA_V2,
        METHOD_INPAINT_LAMA_V2_UNLOAD,
        METHOD_INPAINT_LAMA_MPE,
        METHOD_INPAINT_LAMA_MPE_UNLOAD,
        METHOD_INPAINT_AOT,
        METHOD_INPAINT_AOT_UNLOAD,
        METHOD_INPAINT_ZITS,
        METHOD_INPAINT_ZITS_UNLOAD,
        METHOD_INPAINT_ZITS_PP,
        METHOD_INPAINT_ZITS_PP_UNLOAD,
        METHOD_INPAINT_SDXL,
        METHOD_INPAINT_SDXL_UNLOAD,
        METHOD_INPAINT_FLUX_FILL,
        METHOD_INPAINT_FLUX_FILL_UNLOAD,
        METHOD_INPAINT_FLUX2_KLEIN,
        METHOD_INPAINT_FLUX2_KLEIN_STATUS,
        METHOD_INPAINT_FLUX2_KLEIN_UNLOAD,
        METHOD_INPAINT_FLUX2_KLEIN_COMPONENT_ACTION,
        METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_BUILD,
        METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_LIST,
        METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_EXPORT,
        METHOD_INPAINT_FLUX2_KLEIN_PROMPT_CACHE_IMPORT,
        METHOD_INPAINT_FLUX3_KLEIN,
        METHOD_INPAINT_FLUX3_KLEIN_STATUS,
        METHOD_INPAINT_FLUX3_KLEIN_UNLOAD,
        METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD,
        METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST,
        METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT,
        METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT,
        METHOD_INPAINT_FIBO2_EDIT,
        METHOD_INPAINT_FIBO2_EDIT_STATUS,
        METHOD_INPAINT_FIBO2_EDIT_UNLOAD,
        METHOD_INPAINT_QWEN_IMAGE21,
        METHOD_INPAINT_QWEN_IMAGE21_STATUS,
        METHOD_INPAINT_QWEN_IMAGE21_UNLOAD,
        METHOD_WATERMARK_DETECT,
        METHOD_WATERMARK_REMOVE,
        METHOD_WATERMARK_UNLOAD,
        METHOD_TEXTDETECTOR_CTD_FORWARD,
        METHOD_TEXTDETECTOR_PADDLE_FORWARD,
        METHOD_TEXTDETECTOR_SURYA_FORWARD,
        METHOD_DEVICE_GET,
        METHOD_DEVICE_SET,
        METHOD_DEVICE_CUDA_DIAGNOSTICS,
        METHOD_RELINE_PROCESS,
        METHOD_BROWSER_COMMAND,
        METHOD_LARGE_MODELS_PROFILES,
        METHOD_LARGE_MODELS_LIMITS_SET,
        METHOD_LARGE_MODELS_STATUS,
        METHOD_LARGE_MODELS_UNLOAD,
        METHOD_LARGE_MODELS_LEARNED_RESET,
        METHOD_HEALTH,
    }
)

# ============================================================================
# HEADER FIELD NAMES
# ----------------------------------------------------------------------------
# Canonical key names inside `header_json`, so both sides avoid typos.
# ============================================================================
HEADER_VERSION = "v"        # int: protocol version.
HEADER_ID = "id"            # u64: correlation id (0 == server-initiated event).
HEADER_KIND = "kind"        # str: one of VALID_KINDS.
HEADER_METHOD = "method"    # str: request method (ALL_METHODS).
HEADER_TOPIC = "topic"      # str: event topic (VALID_TOPICS).
HEADER_STATUS = "status"    # str: response status (VALID_STATUSES).
HEADER_ERROR = "error"      # str: error message.
HEADER_BACKEND_VERSION = "backend_version"  # str: hello reply backend version.

# --- Backend log forwarding (PROTOCOL.md §3.1, §7 `log`) ---
# Client `hello` (optional): `log_forward: {launch_id: str|null, min_level?: str}`;
# server `hello` reply (always): `log_forward: "on"|"own"|"off"`.
HEADER_LOG_FORWARD = "log_forward"
LOG_FORWARD_LAUNCH_ID = "launch_id"   # str|null: id of the backend the client spawned.
LOG_FORWARD_MIN_LEVEL = "min_level"   # str: one of the LOG_MIN_LEVEL_* values.
LOG_MIN_LEVEL_INFO = "info"
LOG_MIN_LEVEL_WARNING = "warning"
LOG_MIN_LEVEL_ERROR = "error"
LOG_FORWARD_ON = "on"     # Records are forwarded on this connection.
LOG_FORWARD_OWN = "own"   # launch_id is this backend's own: nothing forwarded.
LOG_FORWARD_OFF = "off"   # Not requested: nothing forwarded.
# `event{topic:"log"}` header fields.
LOG_FIELD_TS_UNIX_S = "ts_unix_s"   # float: record creation time, unix seconds.
LOG_FIELD_LEVEL = "level"           # str: Python level name (`INFO`, `WARNING`, ...).
LOG_FIELD_LOGGER = "logger"         # str: logger name.
LOG_FIELD_MESSAGE = "message"       # str: formatted message (truncated).
LOG_FIELD_EXC_TEXT = "exc_text"     # str, optional: traceback / stack (truncated).
LOG_FIELD_THREAD = "thread"         # str: name of the emitting thread.
LOG_FIELD_REPLAY = "replay"         # bool: from the startup ring replayed on subscribe.
LOG_FIELD_DROPPED = "dropped"       # int: records lost to overflow before this one.
# Bound on `message` and on `exc_text`, each, in UTF-8 bytes (marker included).
LOG_TEXT_MAX_BYTES = 64 * 1024

# --- Model locations sent by Rust (the backend never downloads these models) ---
# `inpaint.zits` / `inpaint.zits_pp` (v30, required): object role -> absolute path
# of each weight file the model reads (roles per method: see the v30 history line).
HEADER_MODEL_FILES = "model_files"
