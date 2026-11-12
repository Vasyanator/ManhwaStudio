"""
File: modules/ai_backend/inpaint/edit_engine/vl_service.py

Purpose:
`VlEditService` - one generation of a two-handle region-edit model over a stock
Qwen3-VL encoder: every refusal before the admissions, the encode cache, the
processor, the admissions and the run scope with one manager step per observer
phase, then `.status` and the `large_models.profiles` adapter. A model subclasses
it and fills the seams below; what differs between models is what happens INSIDE
a phase, never their order.

Main responsibilities:
- `generate`: `_plan`, then, under the service lock, the encode cache, the
  processor, the admissions and the run scope (with the memory record when the
  caller passes a sink);
- `_effective`: the one place a run or a forecast applies `EncoderImages.effective`;
- `_generate_locked`: the run scope;
- `plan_profiles` / `large_model_profiles`: `paired.plan_pair` over `VL_PAIR`;
- `status`;
- `health` / `unload`: `EditServiceCore`'s.

Key declarations:
- `VlEditService`, `VlPlan`, `VlHeldRun`, `EditResult`, `EditApplied`, `initial_noise`

Seams of a model (each named on the class):
- wire: `_normalize`, `_normalize_status`;
- the request: `_require_request`, `_images`, `_request_shape`, `_token_info`,
  `_require_shape`, `_require_dit`, `_image_digest`;
- the encoder: `_load_processor`, `_prepare_batch`, `_run_encoder`, `_text_tokens`;
- the phases: `_ref_encode`, `_denoise`, `_decode`;
- the patch points: `_clear_cache`, `_selected_device`.

Notes:
- Which images the encoder's tower sees: `EditOptions.encoder_images`, applied by
  `_effective` (a references switch with no reference after the region is off)
  before anything reads the options, so the registration, the residency key, the
  forecast and the run agree. Every image still reaches the AE (`VlPlan.images`);
  the encoder gets `VlPlan.encoder_images`. With none the encoder is the text
  build (`vl_model` notes) and `applied.encoder_mode` is `text`.
- The encode cache (`encode_cache.py`) serves the N variants of one frame: the
  encoder's input is the same and only the seed differs. A hit opens no encoder
  session, reports `cached` through `served_steps_locked` and is not forecast (the
  forecast cannot see the pixels). The key names the encoder, the build's files,
  which images went to the tower (`EncoderImages.tag`) and the pixels of exactly
  those images: an image the tower did not see may change and still hit. The
  cache survives `unload` (megabytes, not weights).
- The selected encoder must be usable on EVERY run, a cache hit included: the
  refusal of a GGUF encoder without its mmproj (while an image goes to the tower)
  never depends on what was cached, and the cache only speeds up the variants of
  one frame.
- `.status` has no request to count references in: it reads the switches as sent,
  so it may show a missing mmproj that a run without references would not need.
- The processor call runs under the lock BEFORE the admissions: a request the
  processor refuses costs no load, and the batch is restartable input of the
  `encode` phase.
- `_run_encoder` answers host tensors: the phase moves them off the device before
  it ends, so the allocator cache can be released at the phase boundary, and the
  cache holds host tensors.
- Phase functions are restartable: the manager may retry one on a gentler plan,
  so each fetches its module and builds its tensors inside.
- Lock order: `service_core.py` notes.
- Torch-free at import.
"""

from __future__ import annotations

import logging
import time
from abc import abstractmethod
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.large_models import paired
from ...runtime.large_models.loader import LoadProgressSink
from ...runtime.large_models.manager import LargeModelManager, PhaseContext
from ...runtime.large_models.paired import EncoderNeed, HandleRequest
from ...runtime.large_models.run_report import RecordScope
from ...runtime.large_models.spec import FormatInfo, LargeModelSpec, RequestShape
from ...runtime.large_models.tiers import Steps, Tier
from ...runtime.residency.footprint import normalize_device
from .encode_cache import EncodeCache, encode_key
from .flow_match import StepCallback
from .formats import DitFile
from .phases import Phase, PhaseObserver
from .run_options import EditOptions
from .service_core import PIPELINE_COMPONENTS, EditPlan, EditServiceCore, HeldRun, Sessions, holds, steps_info, target_of
from .spec_parts import COMPONENT_AE, COMPONENT_DIT, COMPONENT_ENCODER, PHASE_DECODE, PHASE_DENOISE, PHASE_REF_ENCODE
from .vl_model import VL_PAIR, EditModelOptions, VlEditModel, compute_path, encoder_mode_of
from .wire_fields import EditStatusParams, EditWireParams, RegionRule

if TYPE_CHECKING:
    from PIL.Image import Image

log = logging.getLogger(__name__)

#: Fallback handed to the device resolution.
DEVICE_FALLBACK = "cuda"


@dataclass(frozen=True)
class EditApplied:
    """What a generation actually ran with.

    `variant` is the DiT format that ran, `compute_path` how its matmuls ran;
    `encoder_mode` the encoder build that ran (`vl_model.encoder_mode_of`: `vl`
    when the tower saw an image, else `text`; a cache hit names the build that
    produced the served encode); `steps_requested` the user's pair (may hold «Авто»), `steps_effective` the
    concrete pair the pipeline ended on; `degraded` whether the run was lowered
    after a memory failure on either handle or at the admission, `degrade_reason`
    the failure kind (the pipeline's, else the encoder's, else the admission's).
    """

    variant: DitFile
    compute_path: str
    encoder_mode: str
    steps_requested: Steps
    steps_effective: Steps
    degraded: bool
    degrade_reason: str | None = None


@dataclass(frozen=True)
class EditResult:
    """One generated image: `text_tokens` is the encoder's sequence length, image tokens included."""

    image: Image
    seed: int
    width: int
    height: int
    steps: int
    text_tokens: int
    applied: EditApplied


@dataclass(frozen=True)
class VlPlan(EditPlan):
    """Everything decided before the admissions.

    `instruction`; `images`: what the AE sees, the region first; `encoder_images`:
    what the encoder's tower sees, a subset of `images` in their order (empty for a
    text-only encode), at `encoder_indices` of `images`; `seed`, the size, `key`
    (the encode cache's) and `model_options` (the switches already `_effective`).
    """

    instruction: str
    images: tuple[Image, ...]
    encoder_images: tuple[Image, ...]
    encoder_indices: tuple[int, ...]
    seed: int
    width: int
    height: int
    key: tuple[str, ...]
    model_options: EditModelOptions


@dataclass
class VlHeldRun(HeldRun):
    """`HeldRun` plus the run's `Sessions.admission_degrade`, which `health()` counts as `degraded`."""

    admission_degrade: str | None = None


def initial_noise(tokens: int, channels: int, seed: int) -> Any:
    """The starting noise `[tokens, channels]` float32 from a CPU generator, so it is identical on every device."""
    import torch

    generator = torch.Generator(device="cpu").manual_seed(seed)
    return torch.randn((tokens, channels), generator=generator, dtype=torch.float32)


class VlEditService(EditServiceCore):
    """A VL-encoder region-edit generator (module notes).

    `model` is the model's registrations and package, `specs` what its `model_specs`
    answers, `canceled` its cancel exception, `steps` its fixed sampler steps,
    `region_rule` its frame rule and `ae_dtype` the dtype its AE runs in.
    """

    def __init__(self, large_models: LargeModelManager, *, model: VlEditModel, specs: Mapping[str, LargeModelSpec], canceled: type[Exception], steps: int, region_rule: RegionRule, ae_dtype: str) -> None:
        super().__init__(large_models, owner=model.owner, specs=specs, pair=VL_PAIR, canceled=canceled)
        self._model = model
        self._handle_specs = specs
        self._steps = steps
        self._region_rule = region_rule
        self._ae_dtype = ae_dtype
        # Processors per encoder directory: small host objects, not weights, so outside the manager.
        self._processors: dict[str, Any] = {}
        # The last encoder outputs (host tensors); mutated only under `_lock`.
        self._encodes = EncodeCache()

    # ---- seams: the wire ----
    @abstractmethod
    def _normalize(self, params: Mapping[str, Any] | None, *, require_prompt: bool) -> EditWireParams:
        """The model's `normalize_*_params`."""

    @abstractmethod
    def _normalize_status(self, params: Mapping[str, Any] | None) -> EditStatusParams:
        """The model's `normalize_*_status_params`."""

    # ---- seams: the request ----
    @abstractmethod
    def _require_request(self, request: Any) -> None:
        """Refuse a request no run can take, before anything else is read."""

    @abstractmethod
    def _images(self, request: Any, *, width: int, height: int) -> tuple[Image, ...]:
        """Every image of the run as the AE sees it, the region first; `width` x `height` is the region, already inside the frame rule.

        The encoder's tower sees the subset the switches choose (`VlPlan.encoder_images`), the same pixels.
        """

    @abstractmethod
    def _request_shape(self, request: Any, *, width: int, height: int) -> RequestShape:
        """The `RequestShape` of `request`."""

    @abstractmethod
    def _token_info(self, images: Sequence[Image]) -> Mapping[str, int]:
        """The observer keys `image_tokens` (the generated frame) and `ref_tokens` (all the references)."""

    @abstractmethod
    def _require_shape(self, shape: RequestShape) -> None:
        """Refuse a forecast of more images than a run takes."""

    @abstractmethod
    def _require_dit(self, source: DitFile) -> None:
        """Refuse a DiT file the run cannot build, before an admission (headers only)."""

    @abstractmethod
    def _image_digest(self, image: Image) -> str:
        """The encode key's digest of one image."""

    # ---- seams: the encoder ----
    @abstractmethod
    def _load_processor(self, directory: Path) -> Any:
        """The processor of the encoder directory `directory`."""

    @abstractmethod
    def _prepare_batch(self, processor: Any, plan: VlPlan) -> Any:
        """The encoder input of `plan`: its instruction over `plan.encoder_images` (none: a text-only prompt)."""

    @abstractmethod
    def _run_encoder(self, model: Any, batch: Any, device: Any) -> Any:
        """One encoder forward; answers a cacheable payload of HOST tensors (module notes)."""

    @abstractmethod
    def _text_tokens(self, encoded: Any) -> int:
        """The encoder's sequence length of `encoded`, image tokens included."""

    # ---- seams: the phases ----
    @abstractmethod
    def _ref_encode(self, ctx: PhaseContext, plan: VlPlan) -> Any:
        """The AE encode of the references; restartable."""

    @abstractmethod
    def _denoise(self, ctx: PhaseContext, plan: VlPlan, encoded: Any, references: Any, step_callback: StepCallback | None) -> Any:
        """The sampling loop over the references and the encoder output; restartable."""

    @abstractmethod
    def _decode(self, ctx: PhaseContext, plan: VlPlan, latents: Any) -> Image:
        """The AE decode of `latents`; restartable."""

    # ---- seams: the patch points ----
    @abstractmethod
    def _selected_device(self) -> str:
        """`General.ai_device` with this model's policy."""

    # ---- core seams ----
    def _health_fields(self, held: HeldRun | None) -> Mapping[str, Any]:
        """`fp8_compute`: always `None`, these models have no fp8 path; the key keeps FLUX.3's `.status` shape."""
        return {"fp8_compute": None}

    def _on_unload_locked(self) -> None:
        """Drop the cached processors; the encode cache is KEPT (module notes)."""
        self._processors.clear()

    def _published_fields(self) -> dict[str, Any]:
        """The core's fields, with a run lowered at the admission counted as `degraded`."""
        fields = super()._published_fields()
        held = self._held
        if isinstance(held, VlHeldRun) and held.admission_degrade is not None:
            fields["degraded"] = True
        return fields

    # ---- generation ----
    def generate(
        self,
        request: Any,
        options: EditOptions,
        *,
        observer: PhaseObserver | None = None,
        step_callback: StepCallback | None = None,
        load_progress: LoadProgressSink | None = None,
        memory_report: RecordScope | None = None,
    ) -> EditResult:
        """Generate one image for `request` with `options`.

        `step_callback(step, total)` follows every denoise step and may repeat steps
        when the manager retries the denoise on a gentler plan. Exceptions of
        `observer` and `step_callback` propagate (raise the model's cancel exception
        to cancel). `load_progress` becomes the disk-read sink of both sessions for
        the run. `memory_report` (`None` = no record) is the caller's
        `run_report.RecordScope`: the run's recorder is attached to it once the
        run is planned and measures from the admissions to the sessions' end;
        the scope (the code building the complete answer) finishes the record.
        An admission refusal has none.

        Before the admissions (refusals here cost no load): the request, the frame,
        the DiT and AE files, the DiT header, the selected encoder. Then, under the
        service lock: the encode cache; on a miss the processor call, the pipeline
        admission and the encoder admission beside it; on a hit the pipeline alone.
        Then the load scope (DIT_LOAD, AE_LOAD) and the run scope (DIT_OFFLOAD,
        ENCODER_LOAD, ENCODE, ENCODER_RELEASE, REF_ENCODE, DIT_RESTORE, DENOISE,
        DIT_OFFLOAD_DECODE, DECODE), every phase reported once.

        # Raises
        `FileNotFoundError` for missing package files; `ValueError` for an invalid
        request, frame or header; `LargeModelRefused` when no plan fits either handle;
        `LargeModelRunFailed` when a memory failure could not be recovered; whatever
        torch raises otherwise; whatever `observer` and `step_callback` raise.
        """
        owner = self._model.owner
        plan = self._plan(request, options)
        started = time.monotonic()
        log.info(
            "%s: генерация %dx%d, %s + %s, в энкодер: %s, шаги %s, на %s",
            owner,
            plan.width,
            plan.height,
            options.variant.id,
            options.encoder.id,
            plan.model_options.options.encoder_images.tag,
            options.steps.label,
            plan.device,
        )
        with self._lock:
            served = self._encodes.get(plan.key)
            batch = self._batch_locked(plan) if served is None else None
            recording = memory_report is not None and memory_report.sink is not None
            recorder = self.memory_recorder(plan, memory_report, encoder_on_cpu=plan.model_options.options.encoder_on_cpu, need=self._encoder_need(plan.model_options), opens_session=served is None, encoder_key=self._encoder_handle_key(plan.model_options)) if recording else None
            sessions = self._admit_locked(plan, encodes=served is None)
            held = VlHeldRun(
                session=sessions.pipeline,
                pipeline_key=sessions.pipeline.key,
                encoder_key=sessions.encoder.key if sessions.encoder is not None else self._encoder_handle_key(plan.model_options),
                device=plan.device,
                variant=options.variant,
                compute_path=compute_path(options.variant),
                admission_degrade=sessions.admission_degrade,
            )
            if sessions.admission_degrade is not None:
                # A lowered run shows as one for its whole length, not from its end.
                self._held = held
                self._publish_health_locked()
            result = self.run_admitted_locked(sessions, held, plan, observer, load_progress, lambda: self._generate_locked(sessions, plan, held, observer, step_callback, served, batch), recorder=recorder)
        log.info(
            "%s: готово %dx%d за %.1f с (текст %d токенов, %s, шаги %s%s)",
            owner,
            result.width,
            result.height,
            time.monotonic() - started,
            result.text_tokens,
            "из кэша кодирования" if served is not None else "кодирование",
            result.applied.steps_effective.label,
            ", облегчён" if result.applied.degraded else "",
        )
        return result

    def _batch_locked(self, plan: VlPlan) -> Any:
        """The encoder input of `plan`; caller holds `self._lock`.

        # Raises
        `ValueError` from `_prepare_batch`; whatever the processor read raises.
        """
        directory = self._model.package_text_encoder_dir(plan.model_options.options.model_root)
        return self._prepare_batch(self._processor_locked(directory), plan)

    def _processor_locked(self, directory: Path) -> Any:
        """The processor of the encoder directory `directory` (loaded once, kept until `unload`); caller holds `self._lock`."""
        key = str(directory)
        processor = self._processors.get(key)
        if processor is None:
            processor = self._load_processor(directory)
            self._processors[key] = processor
        return processor

    def _device_of(self, options: EditOptions) -> str:
        """The normalized run device of `options` (`options.device`, else the backend's selected device)."""
        raw_device = options.device or self._selected_device()
        return normalize_device(raw_device) or str(raw_device)

    @staticmethod
    def _effective(options: EditOptions, extra_references: int) -> EditOptions:
        """`options` with the switches as a run of `extra_references` images after the region applies them (`EncoderImages.effective`).

        THE place a run (`_plan`) and a forecast (`plan_profiles`) apply the
        presence rule; everything after reads `options.encoder_images` as effective
        and `options.encoder_images.any` as the build (`vision`).
        """
        return replace(options, encoder_images=options.encoder_images.effective(extra_references))

    def _encoder_handle_key(self, model_options: EditModelOptions) -> str:
        """The encoder handle's residency key of `model_options` (`VlEditModel.encoder_key` of the build + the host pin)."""
        options = model_options.options
        return self._handle_specs[self._model.encoder_model_name(options.encoder, vision=options.encoder_images.any)].key(model_options, options.encoder.id, model_options.device)

    def _handles(self, model_options: EditModelOptions, *, dit_format: str | None = None) -> tuple[HandleRequest, HandleRequest]:
        """The pipeline and text-encoder `HandleRequest`s of `model_options` (the DiT format `dit_format`, default the selected one; the encoder registration of the build)."""
        options = model_options.options
        pipeline = HandleRequest(self._model.pipeline_model, model_options, dit_format or options.variant.id)
        encoder = HandleRequest(self._model.encoder_model_name(options.encoder, vision=options.encoder_images.any), model_options, options.encoder.id)
        return pipeline, encoder

    def _plan(self, request: Any, options: EditOptions) -> VlPlan:
        """Validate and shape the request; no lock, no admission, no weights.

        # Raises
        See `generate` (everything raised before the admission).
        """
        model = self._model
        owner = model.owner
        self._require_request(request)
        width, height = request.image.size
        self._region_rule.validate(width, height, owner=owner)
        model.dit_file(options.variant)
        missing_ae = model.missing_ae_file(options.model_root)
        if missing_ae is not None:
            raise FileNotFoundError(f"{owner}: не найден автоэнкодер {missing_ae}. Скачайте его в разделе «Установка модели».")
        self._require_dit(options.variant)
        shape = self._request_shape(request, width=width, height=height)
        images = self._images(request, width=width, height=height)
        options = self._effective(options, len(images) - 1)
        vision = options.encoder_images.any
        model.require_encoder(options.model_root, options.encoder, vision=vision)
        encoder_indices = options.encoder_images.indices(len(images))
        encoder_images = tuple(images[index] for index in encoder_indices)
        model_options = EditModelOptions(options=options, device=self._device_of(options))
        info = {
            "variant": options.variant.id,
            "encoder_mode": encoder_mode_of(vision),
            "ae_dtype": self._ae_dtype,
            "device": model_options.device,
            "width": width,
            "height": height,
            "steps": self._steps,
            "seed": request.seed,
            "text_encoder_format": options.encoder.id,
            **self._token_info(images),
            **steps_info(options.steps),
            "compute_path": compute_path(options.variant),
        }
        pipeline, encoder = self._handles(model_options)
        encoder_path = str(options.encoder.path or model.package_text_encoder_dir(options.model_root))
        if vision and options.encoder.vision_path is not None:
            # `encoder_inputs` names files by basename: two mmproj files with one name and stats must not share a key.
            encoder_path = f"{encoder_path}|mmproj={options.encoder.vision_path}"
        # Only the images the tower sees are in the key: one it did not see may change and still hit.
        digests = tuple(self._image_digest(image) for image in encoder_images)
        return VlPlan(
            instruction=request.instruction,
            images=images,
            encoder_images=encoder_images,
            encoder_indices=encoder_indices,
            seed=request.seed,
            width=width,
            height=height,
            key=encode_key(options.encoder.id, encoder_path, digests, request.instruction, inputs=model.encoder_inputs(options.model_root, options.encoder, vision=vision), images=options.encoder_images.tag),
            model_options=model_options,
            device=model_options.device,
            pipeline=pipeline,
            encoder=encoder,
            shape=shape,
            resource_steps=options.steps,
            info=info,
        )

    # ---- the wire: profiles adapter and status ----
    def _encoder_need(self, model_options: EditModelOptions) -> EncoderNeed:
        """THE forecast's decision about the encoder: counted while the selected encoder (of the build `options.encoder_images` chooses) is installed or resident.

        A cache hit is not predicted: it depends on pixels a forecast does not see.
        Lock-free (file checks and the manager's ledger).
        """
        options = model_options.options
        reason, _size = self._model.encoder_availability(options.model_root, options.encoder, vision=options.encoder_images.any)
        return EncoderNeed(encodes=reason is None, resident=self._holds_key(self._encoder_handle_key(model_options)))

    def plan_profiles(self, params: dict[str, Any], shape: RequestShape, *, format: str | None, steps: Steps) -> paired.PairedReport:
        """The two-handle planning of a run for wire `params` (`paired.plan_pair`; read-only, never waits for the service lock).

        `format` is the DiT format to plan (`None` = the request's selected one). The
        switches apply to `shape` as a run applies them to its images
        (`shape.references` lists the region first).

        # Raises
        `ValueError` for invalid params, a shape the model cannot run, or a format
        the model lacks.
        """
        wire = self._normalize(params, require_prompt=False)
        self._require_shape(shape)
        options = self._effective(wire.options, max(len(shape.references) - 1, 0))
        return self._plan_pair(EditModelOptions(options=options, device=self._device_of(options)), shape, format=format, steps=steps)

    def _plan_pair(self, model_options: EditModelOptions, shape: RequestShape, *, format: str | None, steps: Steps) -> paired.PairedReport:
        """`paired.plan_pair` of `model_options`; a model that lowers a request at its admission lowers it here too, so the forecast answers what a run does."""
        pipeline, encoder = self._handles(model_options, dit_format=format)
        need = self._encoder_need(model_options)
        return paired.plan_pair(self._large, pipeline, encoder if need.counted else None, shape, model_options.device, steps, VL_PAIR, encodes=need.encodes)

    def large_model_profiles(self, params: dict[str, Any], shape: RequestShape, *, format: str | None, steps: Steps) -> dict[str, Any]:
        """`large_models.profiles` for a run: the pipeline's pickers, each row the run of its cell with the encoder beside the pipeline (`paired.PairedReport.to_wire`).

        `encoder` is `null` only when the selected encoder is neither installed nor
        resident. Read-only.

        # Raises
        See `plan_profiles`.
        """
        return self.plan_profiles(params, shape, format=format, steps=steps).to_wire()

    def status(self, params: dict[str, Any] | None) -> dict[str, Any]:
        """The `.status` answer for wire `params` (file checks only; never loads; never takes the service lock).

        `formats` has every supplied DiT id, `text_encoder_formats` `bf16` and every
        supplied candidate; `available` / `reason` read the selected DiT format;
        without `source_root` nothing is available, every row saying so. The encoder
        rows are of the build the switches choose AS SENT (module notes). Every
        supplied field is validated first. `prompt_cached` and `prompt_cache_entry`
        are constant: these models have no prompt library.

        # Raises
        `ValueError` for invalid params, a missing `source_root` excepted.
        """
        model = self._model
        wire = self._normalize_status(params)
        if wire.root is None:
            no_root = f"Не указан каталог модели {model.owner}"
            rows = {source.id: FormatInfo(available=False, reason=no_root, dit_bytes=0, compute_path="", quality_rank=0) for source in wire.dit_formats}
            encoders: dict[str, tuple[str | None, int]] = {source.id: (no_root, 0) for source in wire.encoder_formats}
            ae_present, reason = False, no_root
        else:
            root = wire.root
            rows = self._status_rows(root, wire.dit_formats)
            encoders = {source.id: model.encoder_availability(root, source, vision=wire.encoder_images.any) for source in wire.encoder_formats}
            ae_present = model.missing_ae_file(root) is None
            reason = rows[wire.variant.id].reason if wire.variant is not None else f"{model.owner}: не выбран формат DiT («format»)"
        return {
            "available": wire.root is not None and wire.variant is not None and rows[wire.variant.id].available,
            "reason": reason,
            "formats": {name: {"available": info.available, "reason": info.reason, "dit_bytes": info.dit_bytes} for name, info in rows.items()},
            "text_encoder_formats": {name: {"available": found is None, "reason": found, "bytes": size} for name, (found, size) in encoders.items()},
            "ae_present": ae_present,
            "text_encoder_present": encoders[wire.encoder.id][0] is None,
            "prompt_cached": False,
            "prompt_cache_entry": None,
            **self.health(),
        }

    def _status_rows(self, root: Path, dit_formats: tuple[DitFile, ...]) -> dict[str, FormatInfo]:
        """The DiT rows of `.status`: `VlEditModel.formats` over the supplied files, none when none was supplied."""
        if not dit_formats:
            return {}
        options = EditOptions(model_root=root, variant=dit_formats[0], dit_formats=dit_formats)
        return self._model.formats(EditModelOptions(options=options, device="cpu"))

    # ---- steps ----
    def _encode_locked(self, sessions: Sessions, plan: VlPlan, observer: PhaseObserver | None, served: Any | None, batch: Any | None) -> Any:
        """ENCODER_LOAD, ENCODE and ENCODER_RELEASE; returns the host payload (caller holds `self._lock`).

        `served`: the cached payload of this key, touching no encoder. Else `batch`
        goes through the encoder handle and the result is remembered.
        """

        def text_info(encoded: Any) -> dict[str, int]:
            return {"text_tokens": self._text_tokens(encoded)}

        if served is not None:
            return self.served_steps_locked(sessions, plan.info, observer, build=lambda: served, text_info=text_info)
        if batch is None:
            # `generate` builds the batch on every miss.
            raise RuntimeError(f"{self._model.owner}: кодирование без подготовленного запроса")
        prepared = batch

        def encode_phase() -> Any:
            import torch

            def encode(ctx: PhaseContext) -> Any:
                return self._run_encoder(ctx.module(COMPONENT_ENCODER), prepared, torch.device(ctx.exec_device(COMPONENT_ENCODER)))

            return encode

        return self.encode_steps_locked(sessions, plan.info, observer, prepare=lambda: None, encode_phase=encode_phase, text_info=text_info, on_encoded=lambda encoded: self._encodes.store(plan.key, encoded))

    def _generate_locked(self, sessions: Sessions, plan: VlPlan, held: HeldRun, observer: PhaseObserver | None, step_callback: StepCallback | None, served: Any | None, batch: Any | None) -> EditResult:
        """The run scope, one manager step per observer phase (see `generate`); caller holds `self._lock`."""
        pipeline = sessions.pipeline

        # DIT_OFFLOAD: DiT and AE from the between-runs layout to the first phase's
        # placement, where they sit while the encoder runs.
        first_state = pipeline.plan.phase(PHASE_REF_ENCODE)
        dit_before = self._placements(pipeline, PIPELINE_COMPONENTS)[COMPONENT_DIT]
        dit_after = target_of(first_state.components[COMPONENT_DIT]) if holds(dit_before) else dit_before
        self._step(observer, Phase.DIT_OFFLOAD, sessions, plan.info, lambda: pipeline.load(COMPONENT_DIT, COMPONENT_AE), action=self._dit_out_action(dit_before, dit_after))

        encoded = self._encode_locked(sessions, plan, observer, served, batch)
        text_tokens = self._text_tokens(encoded)
        info = {**plan.info, "text_tokens": text_tokens}

        references = self._step(observer, Phase.REF_ENCODE, sessions, info, lambda: pipeline.run_phase(PHASE_REF_ENCODE, lambda ctx: self._ref_encode(ctx, plan)))

        dit_before = self._placements(pipeline, PIPELINE_COMPONENTS)[COMPONENT_DIT]
        restore = "resident" if dit_before[0] is Tier.DEVICE else "restored"
        self._step(observer, Phase.DIT_RESTORE, sessions, info, lambda: pipeline.transition(PHASE_REF_ENCODE, PHASE_DENOISE), action=restore)

        latents = self._step(observer, Phase.DENOISE, sessions, info, lambda: pipeline.run_phase(PHASE_DENOISE, lambda ctx: self._denoise(ctx, plan, encoded, references, step_callback)))

        dit_before = self._placements(pipeline, PIPELINE_COMPONENTS)[COMPONENT_DIT]
        dit_after = target_of(pipeline.plan.phase(PHASE_DECODE).components[COMPONENT_DIT])
        self._step(observer, Phase.DIT_OFFLOAD_DECODE, sessions, info, lambda: pipeline.transition(PHASE_DENOISE, PHASE_DECODE), action=self._dit_out_action(dit_before, dit_after))

        image = self._step(observer, Phase.DECODE, sessions, info, lambda: pipeline.run_phase(PHASE_DECODE, lambda ctx: self._decode(ctx, plan, latents)))

        encoder = sessions.encoder
        reason = pipeline.degrade_reason if pipeline.degrade_reason is not None else (encoder.degrade_reason if encoder is not None else None)
        return EditResult(
            image=image,
            seed=plan.seed,
            width=image.width,
            height=image.height,
            steps=self._steps,
            text_tokens=text_tokens,
            applied=EditApplied(
                variant=plan.model_options.options.variant,
                compute_path=held.compute_path,
                encoder_mode=encoder_mode_of(plan.model_options.options.encoder_images.any),
                steps_requested=pipeline.steps_requested,
                steps_effective=pipeline.steps_effective,
                degraded=pipeline.degraded or (encoder is not None and encoder.degraded) or sessions.admission_degrade is not None,
                degrade_reason=reason if reason is not None else sessions.admission_degrade,
            ),
        )
