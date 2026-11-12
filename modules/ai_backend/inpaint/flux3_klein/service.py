"""
File: modules/ai_backend/inpaint/flux3_klein/service.py

Purpose:
`Flux3KleinService` - one FLUX.3 Image Klein generation (caption + up to ten
reference images -> image) driven through the large-model manager
(`runtime.large_models.manager.LargeModelManager`) over TWO handles — the
pipeline (DiT + AE) and the text encoder — with every phase reported to an
optional `PhaseObserver`.

Main responsibilities:
- `generate` - validation, reference preparation and the fp8 path BEFORE the
  admissions, then, under the service lock, the caption's prompt plan (TEXT
  mode: memory or the library may serve it; with images for the encoder the
  encode cache may serve it, `_prompt_locked`; a served caption never opens
  the encoder handle), and only when the run encodes the
  encoder's combined VRAM-axis ceiling
  (`runtime.large_models.paired.live_ceilings` over `large_model.FLUX3_PAIR`),
  the pipeline admission, the encoder admission beside it (the two resource steps «Видеопамять» x «Оперативная память» pick
  where every byte lives; the weight formats are the user's and never change),
  the load scope (DiT, AE) and the run scope (encode on the encoder handle;
  reference AE encode, flow-map denoise, decode on the pipeline) as manager
  steps (`Session.load` / `transition` / `run_phase` / `finish`), each
  bracketed by its observer `Phase`; an optional disk-read sink
  (`load_progress`) becomes both sessions' `set_load_progress` for the run;
  an optional `memory_report` scope gets the run's memory record
  (`EditServiceCore.memory_recorder`, `run_report.RecordScope`);
- `health` / `unload` - inherited from `edit_engine.service_core.EditServiceCore`,
  with this model's published key (`fp8_compute`) and the text-processor cache;
- `large_model_profiles` - the `large_models.profiles` adapter: the two-handle
  composition `paired.plan_pair` (`plan_profiles` / `plan_pair` return its
  `PairedReport`, the calibration tool's run forecast), the encoder counted
  per `_encoder_need`;
- `status`, all over the one wire mapping `wire.normalize_flux3_params`
  (`.status` through `normalize_flux3_status_params`: same rules, a missing
  `source_root` is the unavailable answer, never a skipped validation), with
  the prompt-cache keys `prompt_cached` / `prompt_cache_entry`;
- the prompt cache (TEXT mode only, D11): the in-memory embeddings
  (`runtime.prompt_cache_service.EmbeddingMemory`, count- and byte-capped) and
  the library `prompt_cache/flux3_klein/` through the shared
  `PromptCacheOrchestrator` over `prompt_cache.Flux3PromptCacheAdapter`;
  `prompt_cache_build` («Кэшировать», the encoder handle ALONE) and the
  browse-only `prompt_cache_list` / `_export` / `_import`;
- the encode cache (`edit_engine.encode_cache`, images for the encoder): the
  `EncodedText` of the last image encodes, keyed by the pixels of exactly the
  references the encoder saw, the caption, which switches were on (with
  `vl_ref_max_pixels`) and the encoder files' identity, so the N variants of
  one frame and an unchanged re-run encode once;
- cancellation: an observer or a step callback raises `Flux3Canceled`; it is
  never a memory failure (no degrade retry), the run ends with the weights
  wherever the manager's `finish` leaves them, and nothing is unloaded for it.

Key declarations:
- `Flux3KleinService`, `Flux3Result`, `Flux3Applied`, `Flux3Canceled`
- `_resolve_selected_backend_device`, `_clear_torch_cache` (patch points)

Notes:
- Callers: `region.py` (the cleaning tab's region editor, IPC
  `inpaint.flux3_klein`, `ipc/handlers/flux3_klein.py`), the
  `large_models.profiles` adapter (`server.py` `large_model_adapters`) and the
  calibration tool (`tools/large_model_calibration/`, its `flux3` driver).
- Lock order: `edit_engine.service_core` module notes; FLUX.3 holds no small-pool
  lease either. Pinned by `test_service.LockOrderTests`.
- `_model_key` / `_encoder_handle_key` - the two residency keys, from the
  options alone (`LargeModelSpec.key`).
- The user's rule for a served caption (TEXT mode, memory or library) while
  the encoder handle holds no byte: the encoder handle is never acquired — its
  files are not read (they may be absent on disk), it is not placed, and the
  forecast does not count it (`_encoder_need`, `large_model_profiles`
  `encoder: null`). A resident encoder over a served caption is counted by the
  forecast but not touched by the run. With images for the encoder (`vl_refs`)
  the library and the prompt memory are never read or written (D11); only the
  encode cache serves, and only a run: the forecast cannot see the pixels, so
  it always counts the encoder. A cache hit still requires the encoder's files
  (`_require_encoder` runs first): the cache speeds up the variants of one
  frame and is no way to run without the encoder.
- Which images the encoder sees (`Flux3Options.encoder_images`) is applied
  with the presence rule `EncoderImages.effective` before anything reads the
  options: a run over the request's references (`_plan`), a forecast over the
  shape's (`plan_pair`). The references switch without a reference after the
  region is off, so such a run is a TEXT run, served by the prompt library.
  `.status` has no request and reads the switches as sent.
- The caption is served BEFORE the admissions (a library read is a few MB; a
  file that vanished since the plan re-plans once, then encodes or is
  refused), so whether the run opens the encoder handle is decided once.
- `_clear_cache` calls the module name `_clear_torch_cache` and `_device_of` the
  module name `_resolve_selected_backend_device`, so a patch on this module
  reaches the moved code.
- Defaults: no image to the encoder (`EncoderMode.TEXT`), `Fp8Compute.AUTO`,
  AE float32, `reference_max_pixels=None`, `VramStep.AUTO` / `RamStep.AUTO`.
  Where each component lives is the step pair's (`tiers.template_for`; e.g.
  «Минимум» VRAM keeps no DiT block on the card and runs the encoder on the
  CPU unless RAM is also «Минимум», which streams both from the file; «Только
  текущий этап» parks idle components in RAM, or drops them under RAM
  «Минимум»; under ample budgets «Не больше половины» plans like «Только
  текущий этап»).
- The service never moves a weight: every placement change is a manager step;
  a phase function fetches its module from the `PhaseContext` on every call
  and is restartable (a memory failure retries on a gentler plan: a device
  failure lowers only the VRAM step, a host failure only the RAM step;
  `applied.degraded` / `steps_effective` report it, `steps_requested` and the
  options are never rewritten). `Flux3Applied.steps_effective` is the
  pipeline's pair; `degraded` is true when either handle degraded
  (`degrade_reason` the pipeline's, else the encoder's).
- Failures: a refusal before or at the admissions touches nothing (no phase,
  nothing read; `last_error` set for an admission refusal; a refused encoder
  finishes the admitted pipeline session, which only shrinks). A failed load
  scope registers nothing: both sessions finish and the run's pipeline handle
  (its key alone) is unloaded. A failed run otherwise keeps the between-runs
  state (a memory failure makes the manager drop everything); every failure
  is logged with its traceback, then `_release_failed_run_memory` clears the
  frames' locals and releases the allocator cache. A CANCEL is not a failure:
  no degrade retry, nothing unloaded, logged at INFO, `last_error` untouched.
- `generate(..., step_callback=)`: `(step, total)` after every flow-map step
  (repeats steps after a degrade retry; exceptions propagate).
  `load_progress=` is registered as both sessions' disk-read sink right after
  the admissions, so every checkpoint read of the run (load scope,
  transitions, degrade reloads, DISK / DROPPED re-reads) reaches it on the
  run's thread; no throttle is added (the manager's `ByteProgress`) and a
  raising sink cannot cancel a read.
- `status(params)`: file checks through `large_model.formats` with a
  placeholder fp8 path (never a probe); `formats` per offered DiT id,
  `text_encoder_formats` `{id: {available, reason, bytes}}` for `bf16` and
  every offered GGUF encoder, `text_encoder_present` = the selected encoder
  format. `large_model_profiles` has FLUX.2's answer shape (`selected` the
  pipeline's plan, `encoder` the encoder's or `null` exactly when
  `EncoderNeed.counted` is false, `encoder_formats` its rows); the fp8 path is
  probed once per device, cached.
- `health()` never takes the lock. Published at the end of a run / unload:
  `device`, `model_key` (the pipeline's), `variant`, `fp8_compute` (applied),
  `compute_path`, `vram_step` / `ram_step` (the pipeline's effective pair),
  `degraded`, `last_error`. Live, from the manager's ledger of BOTH handle keys
  (`LargeModelManager.placements`, never waits for a session): `loaded`
  (either handle), `ready` (DiT + AE held), `dit_device` / `encoder_resident`
  (the run device while any block is on the card, `cpu` when parked in RAM or
  run on the CPU, `None` when not held). The observer actions read the
  "before" side from the ledger (`Session.placements`) too; the service keeps
  no placement bookkeeping of its own.
- The text processor (tokenizer + image processor) is a small host object
  cached per encoder directory outside the manager, dropped by `unload()`.
- Device: `options.device`, else `_resolve_selected_backend_device("cuda")`
  (never an integrated GPU), normalized (`cuda` -> `cuda:0`) before the key is
  built.
- Encode cache key: `encode_key("bf16", <text_encoder dir>, pixel digests of
  the subset as the encoder receives it (RGB), caption, inputs = (name, size,
  mtime_ns) of the shards and the directory's other files, images =
  "<tag>;vl_ref_max_pixels=<n>")`; a hit opens no encoder session
  (ENCODER_LOAD `cached`); kept by `unload`; the forecast never predicts a hit.
- `prompt_cache_build`: the encoder handle ALONE (no pipeline, no ceiling, the
  request's steps, a minimal shape), phases `ENCODER_LOAD` / `ENCODE` /
  `ENCODER_RELEASE`; a handle that held nothing before is unloaded afterwards.
  It requires the selected encoder even when memory already holds the
  embedding (the entry records its provenance), and is refused naming
  `region_to_encoder` / `references_to_encoder` while an image switch is on.
  A served caption's `real_length` is its stored (padded) length: no
  tokenizer is read.

Observer phases and `info` keys: every `Phase` is reported exactly once per
call as a `begin` / `end` pair (`end` repeats `begin`'s info and adds
`failed`), no-op steps included, so a measurement table is uniform; a failure
ends its phase with `failed=True` and no later phase follows.
- every phase: `variant` (DiT format id), `text_encoder_format`,
  `encoder_mode` (after the presence rule), `fp8_compute` (requested),
  `ae_dtype`, `device`, `reference_max_pixels`, `n_refs`, `width`, `height`
  (the generated canvas), `steps`, `seed`, `image_tokens`, `ref_tokens`,
  `vram_step` / `ram_step` (requested, may be `auto`), `compute_path`,
  `vram_step_effective` / `ram_step_effective` (the plan in force of the
  step's handle at its begin), `forecast_device_peak` / `forecast_host_peak`
  of the step on ITS handle's forecast (the load scope and `DIT_OFFLOAD` are
  parts of the pipeline's `idle->ref_encode`, `ENCODER_LOAD` the encoder's
  `idle->encode`, `ENCODE` its `encode`; `None` for `ENCODER_RELEASE`),
  `forecast_run_device_peak` / `forecast_run_host_peak` of the whole run
  (`paired.run_forecast` over `FLUX3_PAIR`; host = the pipeline's host peak
  plus the encoder's growth above the baseline RSS, an upper bound), and
  `forecast_calibrated` (both handles);
- `DIT_LOAD`, `AE_LOAD`: `action` = `loaded` | `resident`;
- `DIT_OFFLOAD`, `DIT_OFFLOAD_DECODE`: `action` = `offloaded` | `on_host` |
  `skipped`; `DIT_RESTORE`: `restored` | `resident`;
- `ENCODER_LOAD`: `action` = `loaded` (also after an exec-device change) |
  `restored` (from RAM to the device) | `resident` | `cached` (a served
  caption: no encoder handle; the three encoder phases then carry `None`
  forecast keys);
- `ENCODER_RELEASE`, `REF_ENCODE`, `DIT_RESTORE`, `DENOISE`,
  `DIT_OFFLOAD_DECODE`, `DECODE`: `text_tokens` (padded DiT text length),
  `text_real_tokens`.
- torch and the torch-side modules (`packing`, `sampling`, `text_encoder`,
  `quant`, `edit_engine.flux2_autoencoder`, `edit_engine.image_tensors`) are
  imported inside the methods, so importing this module (and the
  package) does not import torch. Tests patch those siblings on their own
  module objects; the service reaches them as `<module>.<name>` at call time.
"""

from __future__ import annotations

import dataclasses
import functools
import logging
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime import prompt_library as pl
from ...runtime.large_models import paired
from ...runtime.large_models.loader import LoadProgressSink
from ...runtime.large_models.manager import LargeModelError, LargeModelManager, PhaseContext
from ...runtime.large_models.paired import EncoderNeed, HandleRequest
from ...runtime.large_models.run_report import RecordScope
from ...runtime.large_models.spec import RequestShape
from ...runtime.large_models.tiers import Steps, Tier
from ...runtime.prompt_cache_service import EmbeddingMemory, PromptCacheOrchestrator, entry_info, require_prompt_to_cache
from ...runtime.residency.footprint import normalize_device
from ...runtime.torch_device import clear_torch_cache, resolve_discrete_backend_device
from ..edit_engine.encode_cache import EncodeCache, encode_key, encoder_file_inputs, pixel_digest
from ..edit_engine.phases import Phase, PhaseObserver, observed
from ..edit_engine.service_core import ENCODER_COMPONENTS, PIPELINE_COMPONENTS, EditPlan, EditServiceCore, HeldRun, Sessions, holds, steps_info, target_of
from ..edit_engine.wire_fields import REFERENCES_TO_ENCODER, REGION_TO_ENCODER
from . import large_model
from .config import ENCODER_BF16_SOURCE, DitSource, GgufDit, ModelFiles, PackageConfig, WeightFormat, package_text_encoder_dir, read_package_config, resolve_model_files, text_encoder_availability, text_encoder_files
from .large_model import (
    COMPONENT_AE,
    COMPONENT_DIT,
    COMPONENT_ENCODER,
    ENCODER_KEEP_LAYERS,
    FLUX3_PAIR,
    PHASE_DECODE,
    PHASE_DENOISE,
    PHASE_ENCODE,
    PHASE_REF_ENCODE,
    Flux3ModelOptions,
)
from .params import MIN_SIDE, AeDtype, EncoderMode, Flux3Options, Flux3Request, Fp8Compute, normalize_request
from .prompt_cache import (
    MAX_SEQUENCE_LENGTH,
    PROMPT_EMBED_CACHE_BYTES,
    PROMPT_EMBED_CACHE_ENTRIES,
    Flux3CacheQuery,
    Flux3PromptCacheAdapter,
    Flux3PromptCacheRequest,
    encoder_available,
    encoder_provenance,
    text_width,
)
from .wire import normalize_flux3_library_params, normalize_flux3_params, normalize_flux3_status_params

if TYPE_CHECKING:
    from PIL.Image import Image

    from .packing import PreparedReferences

log = logging.getLogger(__name__)

#: Display name in log lines and the two-handle rule's log records.
_OWNER = "FLUX.3 klein"

#: `General.ai_device` resolution with this service's policy (owner:
#: `runtime.torch_device`; the FLUX.2 klein policy: the user's choice is
#: honoured, never an integrated GPU). Patched by name in the tests.
_resolve_selected_backend_device = resolve_discrete_backend_device

#: Allocator-cache release with this service's policy (owner:
#: `runtime.torch_device`; CUDA cache only). Patched by name in the tests.
_clear_torch_cache = functools.partial(clear_torch_cache, owner=_OWNER, include_mps=False)

#: Fallback handed to the device resolution (the FLUX.2 klein binding's value).
_DEVICE_FALLBACK = "cuda"


@dataclass(frozen=True)
class Flux3Applied:
    """What a generation actually ran with.

    `variant` is the DiT format that ran (a native `WeightFormat` or a
    `GgufDit`; `.value` its id). `fp8_compute` is the concrete fp8 path of an
    fp8r DiT (`SCALED_MM` or `DEQUANT`; `None` for every other format, which
    has no fp8 layer); `compute_path` how the format's matmuls ran (`native`,
    `scaled_mm`, `dequant`, `gguf`); `steps_requested` the user's pair (may hold «Авто» on either
    axis), `steps_effective` the concrete pair the PIPELINE handle ended on
    (Auto resolved, a learned floor applied, a degrade included; the encoder
    handle is planned with the same request beside it); `degraded` whether
    the manager had to lower a step (or take another rung) after a memory
    failure on either handle, `degrade_reason` the failure kind it degraded
    for (the pipeline's, else the encoder's; `None` when neither did). The
    weight formats are never changed by the manager.
    """

    variant: DitSource
    fp8_compute: Fp8Compute | None
    encoder_mode: EncoderMode
    ae_dtype: AeDtype
    compute_path: str
    steps_requested: Steps
    steps_effective: Steps
    degraded: bool
    degrade_reason: str | None = None


@dataclass(frozen=True)
class Flux3Result:
    """One generated image and the facts behind it.

    `width` / `height` are the returned image's size (after the crop of a single
    padded reference); `text_tokens` is the DiT's text sequence length (padded
    to a multiple of 80), `text_real_tokens` the unpadded count.
    """

    image: Image
    seed: int
    width: int
    height: int
    steps: int
    text_tokens: int
    text_real_tokens: int
    applied: Flux3Applied


@dataclass(frozen=True)
class _Plan(EditPlan):
    """Everything decided before the admissions: files, config, request, references, size, both handles' manager inputs.

    `pipeline` / `encoder` carry `model_options` and the DiT / encoder format id.
    """

    files: ModelFiles
    package: PackageConfig
    caption: str
    seed: int
    steps: int
    references: PreparedReferences
    width: int
    height: int
    model_options: Flux3ModelOptions


@dataclass
class _Held(HeldRun):
    """The last run (`HeldRun`) and its applied fp8 path, published as `fp8_compute`."""

    fp8_applied: Fp8Compute | None


@dataclass(frozen=True)
class _Prompt:
    """How one run gets its caption's DiT text tokens (decided under the lock, before the admissions).

    `served`: the host tensor `[L, width]` bf16 memory or the library gave
    (TEXT; `None` = not served); `provenance`: the encoder identity a TEXT
    encode is remembered under (computed before any load; `None` for a served
    caption, in `vl_refs` mode and for an unidentifiable encoder: never
    remembered); `library`: the
    request's library id (`""` = none). `vl_served`: the host `EncodedText` the
    encode cache gave (`vl_refs`; `None` = not served); `vl_key`: the encode-cache
    key a `vl_refs` encode is stored under (`None` in TEXT mode).
    """

    served: Any | None
    provenance: pl.EncoderProvenance | None
    library: str
    vl_served: Any | None = None
    vl_key: tuple[str, ...] | None = None

    @property
    def encodes(self) -> bool:
        """Whether the run opens the encoder handle and encodes the caption."""
        return self.served is None and self.vl_served is None


@functools.lru_cache(maxsize=None)
def _pipeline_spec_of(ae_dtype: AeDtype) -> Any:
    """The pipeline `LargeModelSpec` of `ae_dtype`, built once (its residency key)."""
    return large_model.pipeline_spec(ae_dtype)


@functools.lru_cache(maxsize=None)
def _encoder_spec_of(encoder_mode: EncoderMode) -> Any:
    """The text-encoder `LargeModelSpec` of `encoder_mode`, built once (its residency key)."""
    return large_model.encoder_spec(encoder_mode)


def _placeholder_options(options: Flux3Options, device: str) -> Flux3ModelOptions:
    """Model options for a key computation: the keys read `options` alone (the requested fp8 path), so the concrete path never changes them."""
    return Flux3ModelOptions(options=options, device=device, fp8_compute=Fp8Compute.DEQUANT)


def _effective(options: Flux3Options, extra_references: int) -> Flux3Options:
    """`options` with the presence rule applied (`EncoderImages.effective`): the references switch is off without a reference after the region.

    `extra_references` = the references after the region. Returns `options`
    itself when nothing changes.
    """
    images = options.encoder_images.effective(extra_references)
    return options if images == options.encoder_images else dataclasses.replace(options, encoder_images=images)


def _model_key(options: Flux3Options, device: str) -> str:
    """The pipeline handle's residency key of `options` on `device` (`LargeModelSpec.key`: `large_model.pipeline_key`)."""
    return _pipeline_spec_of(options.ae_dtype).key(_placeholder_options(options, device), options.variant.value, device)


def _encoder_handle_key(options: Flux3Options, device: str) -> str:
    """The text-encoder handle's residency key of `options` on `device` (`large_model.encoder_key` + the host pin)."""
    return _encoder_spec_of(options.encoder_mode).key(_placeholder_options(options, device), options.encoder.id, device)


#: A denoise progress sink: `(step, total)` after every flow-map step (1-based).
StepCallback = Callable[[int, int], None]


class Flux3Canceled(Exception):
    """The caller canceled a generation (raised by its observer or step callback).

    Not a memory failure: the manager re-raises it unchanged (no degrade
    rung), `generate` finishes the sessions with it and keeps whatever the
    manager's `finish` left (no unload), and it is not recorded as the
    service's last error.
    """


def _text_info(encoded: Any) -> dict[str, int]:
    """The observer keys of an `EncodedText`: `text_tokens` (padded), `text_real_tokens`."""
    return {"text_tokens": int(encoded.tokens.shape[0]), "text_real_tokens": int(encoded.real_length)}


def _encoder_references(options: Flux3Options, references: Any) -> tuple[Any, ...]:
    """The prepared references the encoder sees, in order (`EncoderImages.indices`; region = #0); none in TEXT mode."""
    if options.encoder_mode is not EncoderMode.VL_REFS:
        return ()
    images = tuple(references)
    return tuple(images[index] for index in options.encoder_images.indices(len(images)))


def _host_copy(encoded: Any) -> Any:
    """`encoded` (`text_encoder.EncodedText`) as host tensors that own their memory: the encode cache's payload."""
    return dataclasses.replace(encoded, tokens=encoded.tokens.detach().to("cpu", copy=True), ids=encoded.ids.detach().to("cpu", copy=True))


class Flux3KleinService(EditServiceCore):
    """FLUX.3 klein generator over the large-model manager (`EditServiceCore`).

    Registers the FLUX.3 models (`large_model.model_specs`: a pipeline per AE
    dtype, a text encoder per encoder mode) with `large_models` once. Between
    runs the weights stay wherever the run's step pair leaves them (the card
    only under «Максимум скорости», RAM only under «Держать модели в памяти»).
    """

    def __init__(self, large_models: LargeModelManager) -> None:
        super().__init__(large_models, owner=_OWNER, specs=large_model.model_specs(), pair=FLUX3_PAIR, canceled=Flux3Canceled)
        # Text processors (tokenizer + image processor) per encoder directory:
        # small host objects, not weights, so outside the manager.
        self._processors: dict[str, Any] = {}
        # TEXT-mode caption embeddings in memory (host tensors), count- and
        # byte-capped LRU, mutated only under `_lock`; its provenance index is
        # copy-on-write, so the lock-free plan (`.status`, the forecast) reads
        # it during a run. Kept by `unload` (megabytes, not weights).
        self._embeddings = EmbeddingMemory(PROMPT_EMBED_CACHE_ENTRIES, PROMPT_EMBED_CACHE_BYTES)
        self._prompts = PromptCacheOrchestrator(Flux3PromptCacheAdapter(), self._embeddings)
        # `vl_refs` encodes (host `EncodedText`s) by pixels + caption + encoder
        # identity, mutated only under `_lock`. Kept by `unload` (megabytes).
        self._encodes = EncodeCache()

    # ---- core seams ----
    def _clear_cache(self) -> None:
        """`_clear_torch_cache`, by its module name (the tests' patch point)."""
        _clear_torch_cache()

    def _health_fields(self, held: HeldRun | None) -> Mapping[str, Any]:
        """`fp8_compute`: the applied fp8 path of the last run, or `None`."""
        fp8 = held.fp8_applied if isinstance(held, _Held) else None
        return {"fp8_compute": fp8.value if fp8 is not None else None}

    def _on_unload_locked(self) -> None:
        """Drop the cached text processors; the in-memory prompt embeddings and the encode cache are KEPT (megabytes)."""
        self._processors.clear()

    # ---- generation ----
    def generate(
        self,
        request: Flux3Request,
        options: Flux3Options,
        *,
        observer: PhaseObserver | None = None,
        step_callback: StepCallback | None = None,
        load_progress: LoadProgressSink | None = None,
        prompt_cache: Flux3PromptCacheRequest | None = None,
        memory_report: RecordScope | None = None,
    ) -> Flux3Result:
        """Generate one image for `request` with the package and run options `options`.

        `prompt_cache` names the request's prompt library and precision order
        (`None` = no library: the memory cache alone). In TEXT mode a caption
        served by memory or the library is not encoded and, while the encoder
        handle holds no byte, the encoder handle is never acquired (its weights
        may be absent); the encoder phases are still reported once each,
        ENCODER_LOAD with `action` `cached` and no forecast. A fresh TEXT
        encode is remembered in memory. With images for the encoder (`vl_refs`)
        the library and the memory are never touched; the encode cache serves
        an encode of the same images, caption, switches and encoder files
        (the encoder handle is then not acquired either), else the run
        encodes and stores the result there.

        `step_callback(step, total)` is called after every denoise step; it may
        repeat steps when the manager retries the denoise on a gentler plan.
        Exceptions of `observer` and `step_callback` propagate (raise
        `Flux3Canceled` to cancel: see the class).

        `load_progress` becomes the disk-read sink of both sessions
        (`Session.set_load_progress`) for the whole run: every checkpoint read
        — a fresh load of the DiT / AE / encoder, a reload after a degrade
        retry, a DISK / DROPPED re-read (`reread=True`) — arrives as
        `loader.LoadProgress` frames on this thread, inside the observer phase
        whose step performs the read. Rate limiting is the manager's; a sink
        that raises is logged and ignored, so it cannot cancel a read.

        `memory_report` (`None` = no record) is the caller's
        `run_report.RecordScope`: the run's recorder is attached to it before
        the admissions and measures until the sessions' end; the scope (the
        code building the complete answer) finishes the record. An admission
        refusal has none.

        Before the admissions (refusals here cost no load): the package files and
        `config.json`, a GGUF DiT's header (`_require_gguf_dit`), `normalize_request`, the presence rule
        (`EncoderImages.effective` over the request's references), the VL_REFS-needs-references rule,
        the reference preparation (capped by `options.reference_max_pixels`
        when set), the output size, the device and the fp8 path. Then, under
        the service lock: the prompt plan (`_prompt_locked`: a served caption,
        else the encoder's weights and a GGUF encoder's header are required;
        `vl_refs` requires them before the encode-cache lookup),
        and when the run encodes the encoder's combined VRAM-axis ceiling
        (planned before the pipeline holds a reservation); the pipeline
        admission, and when the run encodes the encoder admission beside it
        (each refused with the shortest resource and the formats that would
        fit; an encoder refusal finishes the pipeline session with nothing
        read), the load scope (phases DIT_LOAD,
        AE_LOAD) and the run scope (DIT_OFFLOAD, ENCODER_LOAD, ENCODE,
        ENCODER_RELEASE, REF_ENCODE, DIT_RESTORE, DENOISE, DIT_OFFLOAD_DECODE,
        DECODE), every phase reported to `observer` exactly once (the mapping
        onto manager steps: this package's `MODULE_README.md` "Run order";
        the info keys: this module's header).

        # Raises
        `FileNotFoundError` for missing package files, or missing encoder
        weights when the run must encode; `ValueError` for an
        invalid `config.json`, request or reference, VL_REFS without
        references, a chosen cache file that vanished while no encoder can
        replace it, or a checkpoint that does not match the options;
        `RuntimeError` when an explicit `SCALED_MM` cannot run;
        `LargeModelRefused` when no plan fits either handle;
        `LargeModelRunFailed` when a memory failure could not be recovered;
        whatever torch raises otherwise; whatever `observer` raises.
        """
        plan = self._plan(request, options)
        # The options as the run applies them (`_plan`: the presence rule).
        options = plan.model_options.options
        started = time.monotonic()
        log.info(
            "%s: генерация %dx%d, %d шагов, %d референсов, %s/%s (изображения в энкодер: %s), шаги %s, на %s",
            _OWNER,
            plan.width,
            plan.height,
            plan.steps,
            len(plan.references.images),
            options.variant.value,
            options.encoder_mode.value,
            options.encoder_images.tag,
            options.steps.label,
            plan.device,
        )
        with self._lock:
            prompt = self._prompt_locked(plan, prompt_cache or Flux3PromptCacheRequest())
            recording = memory_report is not None and memory_report.sink is not None
            recorder = self.memory_recorder(plan, memory_report, encoder_on_cpu=options.encoder_on_cpu, need=self._encoder_need(plan.model_options, caption=plan.caption, prompt_cache=prompt_cache or Flux3PromptCacheRequest()), opens_session=prompt.encodes, encoder_key=_encoder_handle_key(options, plan.device)) if recording else None
            sessions = self._admit_locked(plan, encodes=prompt.encodes)
            held = _Held(
                session=sessions.pipeline,
                pipeline_key=sessions.pipeline.key,
                encoder_key=sessions.encoder.key if sessions.encoder is not None else _encoder_handle_key(options, plan.device),
                device=plan.device,
                variant=options.variant,
                compute_path=large_model.compute_path(options.variant, plan.model_options.fp8_compute),
                fp8_applied=plan.model_options.fp8_compute if options.variant is WeightFormat.FP8R else None,
            )
            result = self.run_admitted_locked(sessions, held, plan, observer, load_progress, lambda: self._generate_locked(sessions, plan, held, observer, step_callback, prompt), recorder=recorder)
        log.info(
            "%s: готово %dx%d за %.1f с (текст %d токенов, шаги %s%s)",
            _OWNER,
            result.width,
            result.height,
            time.monotonic() - started,
            result.text_tokens,
            result.applied.steps_effective.label,
            ", облегчён" if result.applied.degraded else "",
        )
        return result

    def _encoder_need(self, model_options: Flux3ModelOptions, *, caption: str | None, prompt_cache: Flux3PromptCacheRequest) -> EncoderNeed:
        """THE forecast's decision of what a request with `model_options` and `caption` asks of the text-encoder handle (`paired.EncoderNeed`).

        `encodes`: in `vl_refs` mode always (the encoder sees the references;
        an encode-cache hit depends on pixels a forecast does not see); in TEXT mode when the selected encoder is installed
        AND the caption is not served by memory or the library (the lock-free
        prompt plan; `caption` `None` or empty = unknown, so not served).
        `resident`: the encoder handle these options would use holds bytes in
        RAM or VRAM now. Both read without the service lock (the copy-on-write
        memory index, the library snapshot, the manager's ledger), so a
        forecast is answered during a running generation. Used by
        `plan_profiles` (whether the encoder is counted); the run decides the
        same question with its own served tensor (`_prompt_locked`).
        """
        options = model_options.options
        resident = self._holds_key(_encoder_handle_key(options, model_options.device))
        if options.encoder_mode is EncoderMode.VL_REFS:
            return EncoderNeed(encodes=True, resident=resident)
        available = encoder_available(options.model_root, options.encoder)
        served = False
        if available and caption:
            query = Flux3CacheQuery(caption, prompt_cache, options.model_root, options.encoder, text_width(options.model_root))
            served = not self._prompts.plan(query, blocking_load=True).to_encode
        return EncoderNeed(encodes=available and not served, resident=resident)

    def _resolve_package(self, options: Flux3Options) -> tuple[ModelFiles, PackageConfig]:
        """The variant's files and its validated `config.json` (stat calls + one small JSON read).

        # Raises
        `FileNotFoundError` / `ValueError` from `resolve_model_files` /
        `read_package_config` (a missing variant names its missing files).
        """
        files = resolve_model_files(options.model_root, options.variant)
        return files, read_package_config(files.dit_config)

    @staticmethod
    def _require_gguf_dit(options: Flux3Options, files: ModelFiles, package: PackageConfig) -> None:
        """Refuse a GGUF DiT the run cannot build, before the admission (header + config reads only).

        A native DiT reads nothing here (its header is checked by the meta
        build, as always); a GGUF DiT goes through `loading.require_gguf_dit`,
        whose refusal names the wire field `format`.

        # Raises
        `ValueError` / `FileNotFoundError` from that check.
        """
        if isinstance(options.variant, GgufDit):
            from . import loading

            layout = loading.gguf_dit_layout(files.dit_file, format_id=options.variant.id)
            loading.require_gguf_dit(layout.spans, package, source=files.dit_file, format_id=options.variant.id)

    @staticmethod
    def _require_encoder(options: Flux3Options) -> None:
        """Refuse an encode the selected encoder cannot do, before its admission: its weights must be present, a GGUF encoder's header must match.

        Called only when a run (or a build) really encodes: a served caption
        needs neither the weights nor the header. The bf16 shards' headers are
        checked by the meta build, as always; a GGUF encoder (its shards are
        not needed, but `text_encoder/` still is) goes through
        `text_encoder.require_gguf_text_encoder`, whose refusal names the wire
        field `text_encoder_format`.

        # Raises
        `FileNotFoundError` naming what is missing and the wire field `text_encoder_format`; `ValueError` /
        `FileNotFoundError` from the GGUF header check.
        """
        reason, _size = text_encoder_availability(options.model_root, options.encoder)
        if reason is not None:
            raise FileNotFoundError(f"{_OWNER}: промпт нужно закодировать, а текстовый энкодер «{options.encoder.id}» (поле «text_encoder_format») недоступен: {reason}")
        if options.encoder.path is not None:
            from . import text_encoder

            text_encoder.require_gguf_text_encoder(options.encoder.path, package_text_encoder_dir(options.model_root), format_id=options.encoder.id)

    @staticmethod
    def _fp8_path(options: Flux3Options, device: str) -> Fp8Compute:
        """The concrete fp8r path on `device` (`quant`'s probe, cached per device).

        For an fp8r run this is `resolve_fp8_compute` (an explicit
        `SCALED_MM` that cannot run raises here, before any weight is read);
        for the other formats it only sizes the fp8r row of the forecast, so
        it never raises.
        """
        from . import quant

        if options.variant is WeightFormat.FP8R:
            return quant.resolve_fp8_compute(options.fp8_compute, device)
        if options.fp8_compute is Fp8Compute.DEQUANT:
            return Fp8Compute.DEQUANT
        return Fp8Compute.SCALED_MM if quant.probe_scaled_mm(device).supported else Fp8Compute.DEQUANT

    @staticmethod
    def _device_of(options: Flux3Options) -> str:
        """The normalized run device of `options` (`options.device`, else the backend's selected device)."""
        raw_device = options.device or _resolve_selected_backend_device(_DEVICE_FALLBACK)
        return normalize_device(raw_device) or str(raw_device)

    def _model_options(self, options: Flux3Options) -> Flux3ModelOptions:
        """The manager's options of `options`: the normalized run device and the concrete fp8 path (`_fp8_path`).

        # Raises
        `RuntimeError` when an explicit `SCALED_MM` cannot run on the device.
        """
        device = self._device_of(options)
        return Flux3ModelOptions(options=options, device=device, fp8_compute=self._fp8_path(options, device))

    @staticmethod
    def _handles(model_options: Flux3ModelOptions, *, dit_format: str | None = None) -> tuple[HandleRequest, HandleRequest]:
        """The pipeline and text-encoder `HandleRequest`s of `model_options` (the DiT format `dit_format`, default the selected one)."""
        options = model_options.options
        pipeline = HandleRequest(large_model.pipeline_model_name(options.ae_dtype), model_options, dit_format or options.variant.value)
        encoder = HandleRequest(large_model.encoder_model_name(options.encoder_mode), model_options, options.encoder.id)
        return pipeline, encoder

    # ---- the wire: profiles adapter and status ----
    def plan_profiles(self, params: dict[str, Any], shape: RequestShape, *, format: str | None, steps: Steps) -> paired.PairedReport:
        """The two-handle planning of a FLUX.3 run for wire `params` (`paired.plan_pair` over `FLUX3_PAIR`; read-only, never waits for the service lock).

        (1) the pipeline (`flux3_klein.ae_<dtype>`) alone; (2) when the encoder
        is counted (`_encoder_need(...).counted` for the params' `prompt` and
        prompt-library fields: not counted when the caption is served and the
        encoder handle holds no byte), the encoder
        (`flux3_klein_text_encoder.<mode>`, in the selected encoder format)
        beside (1)'s reservation under the combined VRAM-axis ceiling a run
        would give it; (3) the pipeline again with the encoder's reservation
        claimed. `format` is the DiT format to plan (`None` = the request's
        selected one, not the manager's best, so the answer describes the run
        the same params start). The run figures are the report's `run()`
        (`paired.run_forecast`, encoding as `_encoder_need(...).encodes` says);
        the calibration tool reads them through `measure.paired_answer`.

        # Raises
        `ValueError` for invalid params (`wire.normalize_flux3_params`) or a
        format the model lacks; `RuntimeError` for an explicit `scaled_mm`
        the device cannot run.
        """
        wire = normalize_flux3_params(params, require_prompt=False)
        model_options = self._model_options(wire.options)
        return self.plan_pair(model_options, shape, format=format, steps=steps, caption=wire.prompt, prompt_cache=wire.prompt_cache)

    def plan_pair(
        self,
        model_options: Flux3ModelOptions,
        shape: RequestShape,
        *,
        format: str | None,
        steps: Steps,
        caption: str | None = None,
        prompt_cache: Flux3PromptCacheRequest | None = None,
    ) -> paired.PairedReport:
        """`plan_profiles` over already-resolved manager options (the calibration tool: `_plan(...).model_options` / `.shape`).

        `caption` / `prompt_cache` decide whether the caption is served
        (`_encoder_need`); `caption` `None` = unknown, planned as encoded (the
        calibration tool makes every caption unique). The presence rule is
        applied over `shape.references` (the region first), as a run applies
        it over its references, so a references switch without a reference
        after the region forecasts the TEXT build.

        # Raises
        `ValueError` from the manager (a format the model lacks).
        """
        options = _effective(model_options.options, max(len(shape.references) - 1, 0))
        if options is not model_options.options:
            model_options = dataclasses.replace(model_options, options=options)
        pipeline, encoder = self._handles(model_options, dit_format=format)
        need = self._encoder_need(model_options, caption=caption, prompt_cache=prompt_cache or Flux3PromptCacheRequest())
        return paired.plan_pair(self._large, pipeline, encoder if need.counted else None, shape, model_options.device, steps, FLUX3_PAIR, encodes=need.encodes)

    def large_model_profiles(self, params: dict[str, Any], shape: RequestShape, *, format: str | None, steps: Steps) -> dict[str, Any]:
        """`large_models.profiles` for a FLUX.3 run: the PIPELINE's pickers, each row the run of its cell with the text encoder beside the pipeline (`plan_profiles(...).to_wire()`).

        The answer is FLUX.2's shape (`paired.PairedReport.to_wire`): `selected`
        is the pipeline's plan (each forecast carries `host_baseline`); the
        run's total is the additive `run` (`paired.run_forecast`, encoding as
        `_encoder_need(...).encodes` says); `model` the pipeline's registration; the
        additive `encoder` is the encoder's `selected` (`null` exactly when the
        encoder is not counted, `EncoderNeed.counted`) and `encoder_formats`
        its `formats` rows (one per offered encoder format; `[]` when
        `encoder` is `null`). An encoder that does not fit makes
        `selected.fits` `false` with the encoder's `reason` /
        `shortest_resource`. Read-only.

        # Raises
        See `plan_profiles`.
        """
        return self.plan_profiles(params, shape, format=format, steps=steps).to_wire()

    def status(self, params: dict[str, Any] | None) -> dict[str, Any]:
        """The `inpaint.flux3_klein.status` answer for wire `params` (file checks only; never loads, never probes).

        `available` / `reason`: the selected DiT format's files; `formats`:
        every OFFERED DiT format's `{available, reason, dit_bytes}`, by id
        (`dit_formats`); `text_encoder_formats`: `bf16` and every offered GGUF
        encoder's `{available, reason, bytes}` (`config.text_encoder_availability`:
        the weights plus the `text_encoder/` directory every format needs);
        `ae_present`; `text_encoder_present` = the SELECTED encoder format is
        available; `prompt_cached` = the caption (`params.prompt`) is served by
        memory or the library (TEXT mode; always `false` while any image switch
        is on as sent — `.status` has no request for the presence rule —, for an
        empty prompt and without a root) and `prompt_cache_entry` the
        `EntryInfo` that would serve it (`null` when none); plus `health()`.
        Without a `source_root` nothing is
        available and `reason` says so (rows for the three native DiT formats
        and `bf16`); every OTHER supplied field is validated before that
        answer (`wire.normalize_flux3_status_params`). Never takes the service
        lock.

        # Raises
        `ValueError` for invalid params other than a missing `source_root`.
        """
        from .config import ENCODER_BF16, package_ae_file

        wire = normalize_flux3_status_params(params)
        if wire is None:
            reason = "Не указан каталог модели FLUX.3 klein"
            return {
                "available": False,
                "reason": reason,
                "formats": {variant.value: {"available": False, "reason": reason, "dit_bytes": 0} for variant in WeightFormat},
                "text_encoder_formats": {ENCODER_BF16: {"available": False, "reason": reason, "bytes": 0}},
                "ae_present": False,
                "text_encoder_present": False,
                "prompt_cached": False,
                "prompt_cache_entry": None,
                **self.health(),
            }
        options = wire.options
        # `formats` needs a concrete fp8 path only for `compute_path`, which
        # status does not report: DEQUANT avoids the device probe.
        found = large_model.formats(_placeholder_options(options, "cpu"))
        selected = found[options.variant.value]
        encoders: dict[str, dict[str, Any]] = {}
        for source in wire.text_encoder_formats:
            encoder_reason, encoder_bytes = text_encoder_availability(options.model_root, source)
            encoders[source.id] = {"available": encoder_reason is None, "reason": encoder_reason, "bytes": encoder_bytes}
        prompt_cached, prompt_entry = False, None
        if options.encoder_mode is EncoderMode.TEXT and wire.prompt:
            query = Flux3CacheQuery(wire.prompt, wire.prompt_cache, options.model_root, options.encoder, text_width(options.model_root))
            prompt_cached, prompt_entry = self._prompts.status(query)
        return {
            "available": selected.available,
            "reason": selected.reason,
            "formats": {name: {"available": info.available, "reason": info.reason, "dit_bytes": info.dit_bytes} for name, info in found.items()},
            "text_encoder_formats": encoders,
            "ae_present": package_ae_file(options.model_root).is_file(),
            "text_encoder_present": encoders[options.encoder.id]["available"],
            "prompt_cached": prompt_cached,
            "prompt_cache_entry": prompt_entry,
            **self.health(),
        }

    def _plan(self, request: Flux3Request, options: Flux3Options) -> _Plan:
        """Validate and shape the request; no lock, no admission, no weights.

        # Raises
        See `generate` (everything raised before the admission).
        """
        from ..edit_engine import flux2_autoencoder as autoencoder
        from . import packing

        files, package = self._resolve_package(options)
        self._require_gguf_dit(options, files, package)
        normalized = normalize_request(request, package.sampler)
        # The presence rule, before anything below reads the options: the region is reference #0.
        options = _effective(options, max(len(normalized.references) - 1, 0))
        if options.encoder_mode is EncoderMode.VL_REFS and not normalized.references:
            raise ValueError(
                "Режим энкодера с референсами (vl_refs) требует хотя бы одно изображение-референс; "
                "для генерации без референсов выберите текстовый режим."
            )
        references = packing.prepare_references(
            normalized.references, normalized.width, normalized.height, max_pixels=options.reference_max_pixels
        )
        default_width, default_height = packing.default_size(references.images, package.sampler.default_size)
        # Reference rule (`generate.py`): each missing side takes the default's.
        width = normalized.width or default_width
        height = normalized.height or default_height
        model_options = self._model_options(options)
        device, fp8 = model_options.device, model_options.fp8_compute
        shape = large_model.request_shape(width, height, [image.size for image in references.images], caption=normalized.caption, steps=normalized.steps)
        ratio = autoencoder.DOWNSAMPLING_RATIO
        info = {
            "variant": options.variant.value,
            "encoder_mode": options.encoder_mode.value,
            "fp8_compute": options.fp8_compute.value,
            "ae_dtype": options.ae_dtype.value,
            "device": device,
            "reference_max_pixels": options.reference_max_pixels,
            "n_refs": len(references.images),
            "width": width,
            "height": height,
            "steps": normalized.steps,
            "seed": normalized.seed,
            "text_encoder_format": options.encoder.id,
            "image_tokens": (width // ratio) * (height // ratio),
            "ref_tokens": sum((image.width // ratio) * (image.height // ratio) for image in references.images),
            **steps_info(options.steps),
            "compute_path": large_model.compute_path(options.variant, fp8),
        }
        pipeline, encoder = self._handles(model_options)
        return _Plan(
            files=files,
            package=package,
            caption=normalized.caption,
            seed=normalized.seed,
            steps=normalized.steps,
            references=references,
            width=width,
            height=height,
            device=device,
            model_options=model_options,
            pipeline=pipeline,
            encoder=encoder,
            shape=shape,
            resource_steps=options.steps,
            info=info,
        )

    # ---- steps ----
    def _encode_locked(self, sessions: Sessions, plan: _Plan, observer: PhaseObserver | None, prompt: _Prompt) -> Any:
        """ENCODER_LOAD, ENCODE and ENCODER_RELEASE; returns the `EncodedText` (caller holds `self._lock`).

        A served caption (`prompt.served`) touches no encoder: `served_steps_locked`
        with the `EncodedText` of the served tensor (`_served_text`; nothing under
        `text_encoder/` is read). Otherwise `encode_steps_locked`: the text
        processor is read first, a TEXT result remembered in memory under
        `prompt.provenance`.
        """
        if prompt.served is not None:
            served = prompt.served
            return self.served_steps_locked(sessions, plan.info, observer, build=lambda: self._served_text(served), text_info=_text_info)
        if prompt.vl_served is not None:
            vl_served = prompt.vl_served
            return self.served_steps_locked(sessions, plan.info, observer, build=lambda: vl_served, text_info=_text_info)
        options = plan.model_options.options
        directory = plan.files.text_encoder_dir

        def remember(encoded: Any) -> None:
            if prompt.provenance is not None:
                self._prompts.remember_locked(prompt.library, plan.caption, MAX_SEQUENCE_LENGTH, prompt.provenance, encoded.tokens.detach().to("cpu"), pl.utc_now())
            if prompt.vl_key is not None:
                self._encodes.store(prompt.vl_key, _host_copy(encoded))

        return self.encode_steps_locked(
            sessions,
            plan.info,
            observer,
            prepare=lambda: self._processor_locked(directory),
            encode_phase=lambda: self._encode_phase(self._processor_locked(directory), options, plan.caption, _encoder_references(options, plan.references.images)),
            text_info=_text_info,
            on_encoded=remember,
        )

    @staticmethod
    def _encode_phase(processor: Any, options: Flux3Options, caption: str, references: Any) -> Callable[[PhaseContext], Any]:
        """The restartable `encode` phase function of the encoder handle: `caption` (and, in `vl_refs` mode, `references`: exactly the images the encoder sees) -> `EncodedText` on the encoder's exec device."""
        import torch

        from . import text_encoder

        def encode(ctx: PhaseContext) -> Any:
            handle = text_encoder.TextEncoderHandle(
                model=ctx.module(COMPONENT_ENCODER),
                processor=processor,
                mode=options.encoder_mode,
                device=torch.device(ctx.exec_device(COMPONENT_ENCODER)),
                keep_layers=ENCODER_KEEP_LAYERS,
            )
            if options.encoder_mode is EncoderMode.VL_REFS:
                return text_encoder.encode_with_references(handle, caption, references, vl_ref_max_pixels=options.vl_ref_max_pixels)
            return text_encoder.encode_text(handle, caption)

        return encode

    def _generate_locked(self, sessions: Sessions, plan: _Plan, held: _Held, observer: PhaseObserver | None, step_callback: StepCallback | None, prompt: _Prompt) -> Flux3Result:
        """The run scope, one manager step per observer phase (see `generate`); caller holds `self._lock`."""
        import torch

        from ..edit_engine import flux2_autoencoder as autoencoder
        from ..edit_engine import image_tensors
        from . import packing, sampling

        dit_config = plan.package.dit
        rope_scale = dit_config.image_rope_scale
        options = plan.model_options.options
        pipeline = sessions.pipeline

        # DIT_OFFLOAD: DiT and AE from the between-runs layout to the pipeline's
        # first-phase (ref_encode) placement, where they sit while the encoder
        # runs. (`Session.load` reconciles only the named components; nothing
        # is read for a component that placement keeps nowhere.)
        first_state = pipeline.plan.phase(PHASE_REF_ENCODE)
        dit_before = self._placements(pipeline, PIPELINE_COMPONENTS)[COMPONENT_DIT]
        dit_after = target_of(first_state.components[COMPONENT_DIT]) if holds(dit_before) else dit_before
        self._step(observer, Phase.DIT_OFFLOAD, sessions, plan.info, lambda: pipeline.load(COMPONENT_DIT, COMPONENT_AE), action=self._dit_out_action(dit_before, dit_after))

        encoded = self._encode_locked(sessions, plan, observer, prompt)
        info = {**plan.info, **_text_info(encoded)}

        def ref_encode(ctx: PhaseContext) -> Any:
            ae = ctx.module(COMPONENT_AE)
            device = ctx.exec_device(COMPONENT_AE)
            # Reference ids get the l axis -(1 + i) (`packing.reference_tokens`).
            return packing.reference_tokens([ae.encode(image_tensors.to_tensor(image).to(device)) for image in plan.references.images], rope_scale)

        cond = self._step(observer, Phase.REF_ENCODE, sessions, info, lambda: pipeline.run_phase(PHASE_REF_ENCODE, ref_encode))

        dit_before = self._placements(pipeline, PIPELINE_COMPONENTS)[COMPONENT_DIT]
        restore = "resident" if dit_before[0] is Tier.DEVICE else "restored"
        self._step(observer, Phase.DIT_RESTORE, sessions, info, lambda: pipeline.transition(PHASE_REF_ENCODE, PHASE_DENOISE), action=restore)

        def denoise(ctx: PhaseContext) -> Any:
            device = ctx.exec_device(COMPONENT_DIT)
            latent_h, latent_w = autoencoder.latent_shape(plan.height, plan.width, autoencoder.DOWNSAMPLING_RATIO)
            noise = packing.initial_noise(latent_h, latent_w, plan.seed, dit_config.in_channels["image"]).to(device)
            image_ids = autoencoder.latent_ids(latent_h, latent_w, device)
            text = (encoded.tokens.to(device), encoded.ids.to(device))
            packed = packing.pack([(text, cond, (noise, packing.scaled_ids(image_ids, rope_scale)))], dit_config.in_channels)
            schedule = sampling.flow_map_schedule(plan.steps, plan.package.sampler.alpha)
            tokens = sampling.denoise_flow_map(ctx.module(COMPONENT_DIT), packed, schedule, device_type=torch.device(device).type, step_callback=step_callback)
            return tokens, image_ids

        tokens, image_ids = self._step(observer, Phase.DENOISE, sessions, info, lambda: pipeline.run_phase(PHASE_DENOISE, denoise))

        dit_before = self._placements(pipeline, PIPELINE_COMPONENTS)[COMPONENT_DIT]
        dit_after = target_of(pipeline.plan.phase(PHASE_DECODE).components[COMPONENT_DIT])
        self._step(observer, Phase.DIT_OFFLOAD_DECODE, sessions, info, lambda: pipeline.transition(PHASE_DENOISE, PHASE_DECODE), action=self._dit_out_action(dit_before, dit_after))

        def decode(ctx: PhaseContext) -> Any:
            ae = ctx.module(COMPONENT_AE)
            image = image_tensors.to_pil(ae.decode(tokens.to(ctx.exec_device(COMPONENT_AE)), image_ids.to(ctx.exec_device(COMPONENT_AE))))
            if plan.references.crop_box is not None:
                image = image.crop(plan.references.crop_box)
            return image

        image = self._step(observer, Phase.DECODE, sessions, info, lambda: pipeline.run_phase(PHASE_DECODE, decode))

        encoder = sessions.encoder
        degraded = pipeline.degraded or (encoder is not None and encoder.degraded)
        reason = pipeline.degrade_reason if pipeline.degrade_reason is not None else (encoder.degrade_reason if encoder is not None else None)
        return Flux3Result(
            image=image,
            seed=plan.seed,
            width=image.width,
            height=image.height,
            steps=plan.steps,
            text_tokens=info["text_tokens"],
            text_real_tokens=info["text_real_tokens"],
            applied=Flux3Applied(
                variant=options.variant,
                fp8_compute=held.fp8_applied,
                encoder_mode=options.encoder_mode,
                ae_dtype=options.ae_dtype,
                compute_path=held.compute_path,
                steps_requested=pipeline.steps_requested,
                steps_effective=pipeline.steps_effective,
                degraded=degraded,
                degrade_reason=reason,
            ),
        )

    def _processor_locked(self, directory: Path) -> Any:
        """The text processor of the encoder directory `directory` (loaded once, kept until `unload`); caller holds `self._lock`."""
        from . import text_encoder

        key = str(directory)
        processor = self._processors.get(key)
        if processor is None:
            processor = text_encoder.load_text_processor(directory)
            self._processors[key] = processor
        return processor

    # ---- the prompt (memory, library, encoder) ----
    def _prompt_locked(self, plan: _Plan, prompt_cache: Flux3PromptCacheRequest) -> _Prompt:
        """THE run's decision of how the caption becomes DiT text tokens; caller holds `self._lock`, before the admissions.

        `vl_refs`: the selected encoder is required first (a hit too), then
        the encode cache (`_vl_prompt_locked`); memory and the library are never
        consulted. TEXT: the
        caption served by memory or the request's library
        (`_serve_text_locked`), else encoded. An encode requires the selected
        encoder (`_require_encoder`) and records its provenance now, before
        anything is loaded; an encoder that cannot be identified
        (`encoder_provenance` raises `ValueError`) still runs, its embedding is
        just not remembered (logged): the cache never fails a run.

        # Raises
        `FileNotFoundError` / `ValueError` from `_require_encoder`, or a chosen
        cache file that vanished while no encoder can replace it.
        """
        options = plan.model_options.options
        library = prompt_cache.library or ""
        if options.encoder_mode is EncoderMode.VL_REFS:
            self._require_encoder(options)
            return self._vl_prompt_locked(plan, library)
        query = Flux3CacheQuery(plan.caption, prompt_cache, options.model_root, options.encoder, plan.package.dit.in_channels["text"])
        served = self._serve_text_locked(query)
        if served is not None:
            log.info("%s: промпт взят из кэша, текстовый энкодер не загружается", _OWNER)
            return _Prompt(served=served, provenance=None, library=library)
        self._require_encoder(options)
        try:
            provenance = encoder_provenance(options.model_root, options.encoder)
        except ValueError as exc:
            log.warning("%s: текстовый энкодер «%s» не опознан, закодированный промпт не будет закэширован: %s", _OWNER, options.encoder.id, exc)
            return _Prompt(served=None, provenance=None, library=library)
        if provenance is None:
            # `_require_encoder` just found the weights: only a race with a deletion gets here.
            raise FileNotFoundError(f"{_OWNER}: текстовый энкодер «{options.encoder.id}» пропал во время подготовки запуска")
        return _Prompt(served=None, provenance=provenance, library=library)

    def _vl_prompt_locked(self, plan: _Plan, library: str) -> _Prompt:
        """The `vl_refs` prompt plan: the encode cache's `EncodedText` for this encode, else an encode stored under its key; caller holds `self._lock`, after `_require_encoder`.

        The key (`edit_engine.encode_cache.encode_key`) names the bf16 encoder
        directory, the pixel digests of exactly the prepared references the
        encoder sees (as it receives them: RGB), in its order, the caption,
        the switches (`EncoderImages.tag`) with `vl_ref_max_pixels`, and the
        `(name, size, mtime_ns)` of the shards and the directory's other files.

        # Raises
        `FileNotFoundError` / `ValueError` / `OSError` when the encoder's files
        vanish between `_require_encoder` and the key.
        """
        options = plan.model_options.options
        directory = package_text_encoder_dir(options.model_root)
        shards = text_encoder_files(options.model_root, options.encoder)
        images = _encoder_references(options, plan.references.images)
        key = encode_key(
            options.encoder.id,
            str(directory),
            [pixel_digest(image if image.mode == "RGB" else image.convert("RGB")) for image in images],
            plan.caption,
            inputs=encoder_file_inputs(shards, directory),
            images=f"{options.encoder_images.tag};vl_ref_max_pixels={options.vl_ref_max_pixels}",
        )
        served = self._encodes.get(key)
        if served is not None:
            log.info("%s: промпт с изображениями (%s) взят из кэша кодирования, текстовый энкодер не загружается", _OWNER, options.encoder_images.tag)
            return _Prompt(served=None, provenance=None, library=library, vl_served=served)
        log.info("%s: кодирование промпта с изображениями (%s), изображений для энкодера: %d", _OWNER, options.encoder_images.tag, len(images))
        return _Prompt(served=None, provenance=None, library=library, vl_key=key)

    def _serve_text_locked(self, query: Flux3CacheQuery) -> Any | None:
        """The host tensor that serves `query.prompt` (memory or library, `PromptCacheOrchestrator.plan` + `serve_locked`), `None` when it must be encoded; caller holds `self._lock`.

        A library file that vanished or changed since the plan
        (`LibraryEntryGone`, logged by the orchestrator) re-plans once; a
        caption still unserved then is encoded when the encoder is installed.

        # Raises
        `ValueError` when the chosen file vanished and the encoder is not
        installed (nothing can replace it).
        """
        choice = self._prompts.plan(query, blocking_load=True).served.get(query.prompt)
        if choice is None:
            return None
        tensor = self._prompts.serve_locked(choice)
        if tensor is not None:
            return tensor
        lost = choice.entry.file if isinstance(choice.entry, pl.LibraryEntry) else ""
        replan = self._prompts.plan(query, blocking_load=True).served.get(query.prompt)
        tensor = self._prompts.serve_locked(replan) if replan is not None else None
        if tensor is None and not encoder_available(query.model_root, query.encoder):
            raise ValueError(
                f"Файл кэша промпта пропал или изменился во время запуска ({lost or '—'}), а текстовый энкодер "
                "недоступен — закодировать промпт заново нечем. Скачайте текстовый энкодер или выберите "
                "другой сохранённый промпт."
            )
        return tensor

    @staticmethod
    def _served_text(tokens: Any) -> Any:
        """The `EncodedText` of a served caption: `tokens` as stored, the DiT ids `(0, 0, 0, i)`, `real_length` = the stored length.

        Reads nothing under `text_encoder/` (the user's rule: a served
        caption runs with the encoder directory absent), so the unpadded
        token count is not known: `real_length` (observer `text_real_tokens`,
        `Flux3Result.text_real_tokens`) is the padded length, an upper bound.
        It is informational: the denoise reads the tokens and the ids only.
        """
        import torch

        from . import text_encoder

        length = int(tokens.shape[0])
        # The reference's ids rule lives in `text_encoder` (its `_dit_ids`); the served tensor is on the host.
        return text_encoder.EncodedText(tokens=tokens, ids=text_encoder._dit_ids(length, torch.device("cpu")), real_length=length)

    # ---- prompt cache: build and the library ----
    def prompt_cache_build(
        self,
        params: dict[str, Any] | None,
        *,
        name: str | None = None,
        observer: PhaseObserver | None = None,
        load_progress: LoadProgressSink | None = None,
    ) -> dict[str, Any]:
        """«Кэшировать»: save an entry of the CURRENT encoder for the caption (`params.prompt`) into the library, under the preset name `name`.

        TEXT mode only (no image switch on, as sent). A caption that already has an entry of the current
        encoder (`prompt_library.same_encoder`) is not written again; else an
        embedding this process holds in memory for that encoder is reused, else
        the caption is encoded through the encoder handle ALONE (no pipeline is
        admitted; the request's steps, a minimal shape) and the encoder is
        released afterwards unless its handle already held bytes when the call
        arrived. The encode reports the observer phases ENCODER_LOAD, ENCODE and
        ENCODER_RELEASE (no forecast keys); `load_progress` receives the
        encoder read. The name rules are `PromptCacheOrchestrator.build_locked`'s.

        Returns `{"prompt", "name", "encoded", "written": [EntryInfo],
        "renamed", "prompt_cached": true, "device"}`.

        # Raises
        `ValueError` for invalid params, an empty prompt, any image switch on
        (`region_to_encoder` / `references_to_encoder`, as sent), a request without `prompt_library`, an unidentifiable
        encoder or a failed write; `FileNotFoundError` when the encoder is not
        installed; `LargeModelRefused` when the encode does not fit; whatever
        the encoder load raises or `observer` raises.
        """
        wire = normalize_flux3_params(params, require_prompt=False)
        require_prompt_to_cache(wire.prompt)
        options = wire.options
        if options.encoder_images.any:
            raise ValueError(
                f"{_OWNER}: поля «{REGION_TO_ENCODER}» / «{REFERENCES_TO_ENCODER}» включены (изображения в энкодер: {options.encoder_images.tag}): "
                "промпт кодируется вместе с изображениями и в библиотеку не сохраняется. Выключите передачу изображений в энкодер, чтобы сохранить промпт."
            )
        query = Flux3CacheQuery(wire.prompt, wire.prompt_cache, options.model_root, options.encoder, text_width(options.model_root))
        library = self._prompts.require_library(query)
        device = self._device_of(options)

        def encode_missing(need: list[str]) -> dict[str, Any]:
            return {text: self._build_encode_locked(options, device, text, query.cache.library or "", observer, load_progress) for text in need}

        def nothing_to_encode(any_to_write: bool) -> None:
            log.info("%s: промпт уже %s — кодирование не нужно", _OWNER, "в памяти" if any_to_write else "в библиотеке")

        with self._lock:
            try:
                current = encoder_provenance(options.model_root, options.encoder)
                if current is None:
                    reason, _size = text_encoder_availability(options.model_root, options.encoder)
                    raise FileNotFoundError(f"{_OWNER}: кэшировать промпт нечем — текстовый энкодер «{options.encoder.id}» недоступен: {reason}")
                extra = {"text_encoder_path": str(options.encoder.path or package_text_encoder_dir(options.model_root))}
                built = self._prompts.build_locked(query, name, encode_missing, current=current, extra=extra, on_nothing_to_encode=nothing_to_encode)
                self._last_error = None
                self._publish_health_locked()
            except Flux3Canceled:
                # A cancel is the user's choice, not a failure of the service (as for a run).
                log.info("%s: кэширование промпта отменено", _OWNER)
                raise
            except Exception as exc:
                self._last_error = str(exc)
                self._publish_health_locked()
                raise
        log.info(
            "%s: промпт «%s» в библиотеке %s: записано %d, %s, %s.",
            _OWNER,
            built.name,
            library.spec.library_id,
            len(built.written),
            "закодирован" if built.encoded else "без кодирования",
            "переименован" if built.renamed else "имя прежнее",
        )
        return {
            "prompt": built.prompt,
            "name": built.name,
            "encoded": built.encoded,
            "written": [entry_info(entry, built.current) for entry in built.written],
            "renamed": built.renamed,
            "prompt_cached": True,
            "device": device,
        }

    def _build_encode_locked(self, options: Flux3Options, device: str, caption: str, library: str, observer: PhaseObserver | None, load_progress: LoadProgressSink | None) -> Any:
        """Encode `caption` (TEXT) through the encoder handle alone for a build; returns the host tokens, remembered in memory under `library` (`""` = none). Caller holds `self._lock`.

        The handle is admitted with the request's steps and a minimal shape
        (no pipeline, no ceiling); a handle that held nothing before is
        unloaded afterwards, also after a failure or a cancel (the build's own
        release). Phases: ENCODER_LOAD
        (`action` as a run reports it), ENCODE, ENCODER_RELEASE.

        # Raises
        `FileNotFoundError` / `ValueError` from `_require_encoder`;
        `LargeModelRefused` when the encode does not fit; whatever the load,
        the encode or `observer` raises.
        """
        self._require_encoder(options)
        provenance = encoder_provenance(options.model_root, options.encoder)
        if provenance is None:
            raise FileNotFoundError(f"{_OWNER}: текстовый энкодер «{options.encoder.id}» пропал во время подготовки кэширования")
        model_options = _placeholder_options(options, device)
        _pipeline, handle = self._handles(model_options)
        key = _encoder_handle_key(options, device)
        resident = self._holds_key(key)
        shape = large_model.request_shape(MIN_SIDE, MIN_SIDE, [], caption=caption, steps=None)
        directory = package_text_encoder_dir(options.model_root)
        info = {"encoder_mode": options.encoder_mode.value, "text_encoder_format": options.encoder.id, "device": device, **steps_info(options.steps)}
        try:
            session = self._large.acquire(handle.model, handle.options, shape, device=device, format=handle.format, steps=options.steps)
        except LargeModelError as exc:
            log.warning("%s: кэширование промпта не допущено (%s): %s", _OWNER, handle.model, exc)
            raise
        session.set_load_progress(load_progress)
        try:
            before = self._placements(session, ENCODER_COMPONENTS)[COMPONENT_ENCODER]
            action = "resident" if holds(before) else "loaded"

            def enter_encode() -> None:
                self._processor_locked(directory)
                session.transition(None, PHASE_ENCODE)

            effective = steps_info(session.steps_effective, "_effective")
            with observed(observer, Phase.ENCODER_LOAD, **info, **effective, action=action):
                enter_encode()
            encode = self._encode_phase(self._processor_locked(directory), options, caption, ())
            with observed(observer, Phase.ENCODE, **info, **effective):
                encoded = session.run_phase(PHASE_ENCODE, encode)
            tokens = encoded.tokens.detach().to("cpu")
            with observed(observer, Phase.ENCODER_RELEASE, **info, **effective, text_tokens=int(tokens.shape[0]), text_real_tokens=int(encoded.real_length)):
                session.finish()
        except BaseException as exc:
            session.finish(exc)
            raise
        finally:
            # The build's own release, after a failure or a cancel too: a
            # handle that held nothing before the build holds nothing after it.
            if not resident and self._large.unload_key(key):
                log.info("%s: текстовый энкодер выгружен после кэширования промпта", _OWNER)
        self._prompts.remember_locked(library, caption, MAX_SEQUENCE_LENGTH, provenance, tokens, pl.utc_now())
        return tokens

    def _library_query(self, params: dict[str, Any] | None) -> Flux3CacheQuery:
        """The browse-only library methods' query of `params`: lenient about a missing `source_root` (no width, no current encoder), strict about every supplied field.

        # Raises
        `ValueError` for malformed params (`wire.normalize_flux3_library_params`).
        """
        cache, wire = normalize_flux3_library_params(params if isinstance(params, dict) else {})
        if wire is None:
            return Flux3CacheQuery("", cache, None, ENCODER_BF16_SOURCE, None)
        return Flux3CacheQuery(wire.prompt, cache, wire.options.model_root, wire.options.encoder, text_width(wire.options.model_root))

    def prompt_cache_list(self, params: dict[str, Any] | None) -> dict[str, Any]:
        """`.prompt_cache.list`: the presets of the library `params.prompt_library` (`PromptCacheOrchestrator.listing`; `legacy` is always `null`).

        Needs no DiT; without a `source_root` no width filter applies and no
        entry is marked `current_encoder`. `text_encoder_available` is the
        selected encoder's presence.

        # Raises
        `ValueError` for malformed params or a request without `prompt_library`.
        """
        return self._prompts.listing(self._library_query(params))

    def prompt_cache_export(self, params: dict[str, Any] | None, file: str, path: str) -> dict[str, Any]:
        """`.prompt_cache.export`: copy the library entry `file` to the `.msprompt` path `path` (`PromptCacheOrchestrator.export`).

        # Raises
        `ValueError` for malformed params, a request without `prompt_library`,
        an entry that is not in the library, or a rejected destination.
        """
        return self._prompts.export(self._library_query(params), file, path)

    def prompt_cache_import(self, params: dict[str, Any] | None, path: str) -> dict[str, Any]:
        """`.prompt_cache.import`: copy a v2 `.msprompt` file of the FLUX.3 library into it (`PromptCacheOrchestrator.import_file`).

        A file of another model's library, a v1 file or any other container is
        refused.

        # Raises
        `ValueError` for malformed params, a rejected path, a file that is not
        a FLUX.3 prompt cache, or a failed write.
        """
        return self._prompts.import_file(self._library_query(params), path)
