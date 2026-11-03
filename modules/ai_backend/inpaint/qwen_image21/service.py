"""
File: modules/ai_backend/inpaint/qwen_image21/service.py

Purpose:
`Qwen21EditService` - one Qwen Image 2.1 Turbo generation (an instruction over the
region and up to nine references -> one image of the region's size),
`edit_engine.vl_service.VlEditService` with this model's seams: the wire, the sizes
of the references, the encoder's raw layer, the VAE tokens and the 8-pass DiT with
its KV cache.

Key declarations:
- `Qwen21EditService`, `Qwen21Canceled`
- `_resolve_selected_backend_device`, `_clear_torch_cache` (patch points)

Notes:
- `_admit_locked` retries once with the KV cache off when an admission is refused on
  host memory: the store is the one host term the run can give up without changing
  what it computes. `Sessions.admission_degrade` carries it to the answer.
- `_plan_pair` repeats that retry, so `large_models.profiles` answers what a run does.
- `_denoise` reads the options from `ctx`, so a fallback rung reaches it, and builds
  its `KvStore` itself, so a retry of the phase rebuilds it.
- The switches (`region_to_encoder`, `references_to_encoder`) choose which images the
  encoder sees; every image still goes through the AE and into the DiT's prefix.
  `_layout` lays out the images the encoder saw at their slots and the others
  without slots INSIDE the user's turn (`TokenLayout.with_slotless`), and the
  reference latents go to the DiT in that order. The ring of `region.py` is drawn
  either way: the AE sees it.
- `_clear_cache` calls the module name `_clear_torch_cache` and `_selected_device`
  the module name `_resolve_selected_backend_device`, so a patch on this module
  reaches them.
- torch and the torch-side modules are imported inside the methods, so importing
  this module does not import torch. Tests patch those siblings on their own module
  objects; the service reaches them as `<module>.<name>` at call time.
"""

from __future__ import annotations

import functools
import logging
from collections.abc import Mapping, Sequence
from dataclasses import replace
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.large_models import paired
from ...runtime.large_models.degrade import FailureKind
from ...runtime.large_models.manager import LargeModelManager, LargeModelRefused, PhaseContext
from ...runtime.large_models.planner import PlanRefusal
from ...runtime.large_models.spec import RequestShape
from ...runtime.large_models.tiers import Steps
from ...runtime.torch_device import clear_torch_cache, resolve_discrete_backend_device
from ..edit_engine.flow_match import StepCallback
from ..edit_engine.formats import DitFile
from ..edit_engine.service_core import Sessions
from ..edit_engine.spec_parts import COMPONENT_AE, COMPONENT_DIT
from ..edit_engine.vl_model import EditModelOptions
from ..edit_engine.vl_service import DEVICE_FALLBACK, VlEditService, VlPlan, initial_noise
from ..edit_engine.wire_fields import EditStatusParams, EditWireParams
from . import large_model, text_encoder
from .config import PASSES, SAMPLE_SIGMAS, TokenLayout
from .large_model import AE_DTYPE, latent_grid, without_kv_cache
from .params import MODEL_NAME, Qwen21Request, require_request
from .text_encoder import EncodedPrompt, EncoderBatch
from .wire import REGION_RULE, normalize_qwen21_params, normalize_qwen21_status_params

if TYPE_CHECKING:
    from PIL.Image import Image

log = logging.getLogger(__name__)

#: Display name in log lines and refusals.
_OWNER = MODEL_NAME

#: `General.ai_device` resolution with this service's policy (owner:
#: `runtime.torch_device`; the user's choice is honoured, never an integrated GPU).
#: Patched by name in the tests.
_resolve_selected_backend_device = resolve_discrete_backend_device

#: Allocator-cache release with this service's policy (owner:
#: `runtime.torch_device`; CUDA cache only). Patched by name in the tests.
_clear_torch_cache = functools.partial(clear_torch_cache, owner=_OWNER, include_mps=False)


class Qwen21Canceled(Exception):
    """The caller canceled a generation (raised by its observer or step callback).

    Not a memory failure: the manager re-raises it unchanged (no degrade rung),
    nothing is unloaded for it and it is not recorded as the last error.
    """


def _packed(latents: Any) -> Any:
    """Normalized VAE latents `[z, h, w]` -> DiT tokens `(1, h * w, z)`, row by row (`QwenImage21Pipeline._pack_latents`)."""
    return latents.flatten(1).transpose(0, 1).unsqueeze(0)


def _unpacked(tokens: Any, rows: int, columns: int) -> Any:
    """DiT tokens `(1, rows * columns, z)` -> `[z, rows, columns]`, the inverse of `_packed`."""
    return tokens[0].transpose(0, 1).reshape(tokens.shape[2], rows, columns)


def _layout(encoded: EncodedPrompt, plan: VlPlan, target_grid: tuple[int, int]) -> tuple[TokenLayout, tuple[int, ...]]:
    """The DiT's token layout of `plan` and the order of `plan.images` it lays out (always run order).

    The images the encoder saw (`plan.encoder_indices`) stand at their slots. An
    image it did not see joins without slots inside the user's turn, where the
    trained layout keeps every image: before the first seen image at the start of
    the turn (`user_span[0]`), after it at the end of the instruction (`user_span[1]`).
    The switches keep the seen images one contiguous run, so this is run order.
    Not after the whole turn: there the checkpoint answers a blurry blob (measured,
    `config.py` notes). With every image seen this is the plain `from_slots` layout.

    # Raises
    `ValueError` from `TokenLayout` when the slots do not match the encoder's images.
    """
    grids = tuple(latent_grid(*image.size) for image in plan.images)
    seen = plan.encoder_indices
    first_seen = seen[0] if seen else len(grids)
    lead = tuple(index for index in range(len(grids)) if index not in seen and index < first_seen)
    trail = tuple(index for index in range(len(grids)) if index not in seen and index > first_seen)
    start, end = encoded.user_span
    layout = TokenLayout.from_slots(encoded.slot_mask, ref_grids=tuple(grids[index] for index in seen), target_grid=target_grid)
    # The tail first: inserting the lead moves every position after the start.
    layout = layout.with_slotless(tuple(grids[index] for index in trail), at=end)
    layout = layout.with_slotless(tuple(grids[index] for index in lead), at=start)
    return layout, (*lead, *seen, *trail)


def _refused_on_host(report: paired.PairedReport) -> bool:
    """Whether a step of the two-handle planning was refused on host memory, as `_admit_locked` would be."""
    parts = (report.alone, report.encoder, report.combined)
    return any(part is not None and isinstance(part.selected, PlanRefusal) and part.selected.shortest_resource == "host" for part in parts)


class Qwen21EditService(VlEditService):
    """Qwen Image 2.1 generator over the large-model manager (`VlEditService`).

    Registers the three Qwen models with `large_models` once. Between runs the
    weights stay wherever the run's step pair leaves them.
    """

    def __init__(self, large_models: LargeModelManager) -> None:
        super().__init__(large_models, model=large_model.MODEL, specs=large_model.model_specs(), canceled=Qwen21Canceled, steps=PASSES, region_rule=REGION_RULE, ae_dtype=AE_DTYPE)

    # ---- patch points ----
    def _clear_cache(self) -> None:
        """`_clear_torch_cache`, by its module name (the tests' patch point)."""
        _clear_torch_cache()

    def _selected_device(self) -> str:
        """`_resolve_selected_backend_device`, by its module name (the tests' patch point)."""
        return _resolve_selected_backend_device(DEVICE_FALLBACK)

    # ---- admission ----
    def _admit_locked(self, plan: VlPlan, *, encodes: bool) -> Sessions:
        """The core's admissions, then one more with the KV cache off after a refusal on host memory; caller holds `self._lock`.

        # Raises
        As `EditServiceCore._admit_locked`; the second admission's refusal when that
        one is refused too.
        """
        previous_error = self._last_error
        try:
            return super()._admit_locked(plan, encodes=encodes)
        except LargeModelRefused as exc:
            if exc.shortest_resource != "host" or not plan.pipeline.options.options.kv_cache:
                raise
            log.warning("%s: не хватает оперативной памяти, повтор допуска без кэша KV: %s", _OWNER, exc)
        lowered = replace(plan, pipeline=replace(plan.pipeline, options=without_kv_cache(plan.pipeline.options)))
        sessions = super()._admit_locked(lowered, encodes=encodes)
        # The refusal was provisional: `generate` publishes the lowered run.
        self._last_error = previous_error
        sessions.admission_degrade = FailureKind.HOST_SHORT.value
        return sessions

    def _plan_pair(self, model_options: EditModelOptions, shape: RequestShape, *, format: str | None, steps: Steps) -> paired.PairedReport:
        """The planning of a run, with the admission's retry: a host refusal plans again with the KV cache off, and that report is the answer."""
        report = super()._plan_pair(model_options, shape, format=format, steps=steps)
        if model_options.options.kv_cache and _refused_on_host(report):
            return super()._plan_pair(without_kv_cache(model_options), shape, format=format, steps=steps)
        return report

    # ---- the wire ----
    def _normalize(self, params: Mapping[str, Any] | None, *, require_prompt: bool) -> EditWireParams:
        return normalize_qwen21_params(params, require_prompt=require_prompt)

    def _normalize_status(self, params: Mapping[str, Any] | None) -> EditStatusParams:
        return normalize_qwen21_status_params(params)

    # ---- the request ----
    def _require_request(self, request: Qwen21Request) -> None:
        require_request(request)

    def _images(self, request: Qwen21Request, *, width: int, height: int) -> tuple[Image, ...]:
        """The region, then each reference at its `extra_reference_size`.

        # Raises
        `ValueError` naming the reference for one the rule cannot size.
        """
        from PIL import Image

        fitted = []
        for index, reference in enumerate(request.references, start=1):
            try:
                size = text_encoder.extra_reference_size(reference.width, reference.height, width * height)
            except ValueError as exc:
                raise ValueError(f"{_OWNER}: референс №{index} (поле «reference_lens»): {exc}") from exc
            # Lanczos is `VaeImageProcessor`'s default, for the tower and the VAE alike.
            fitted.append(reference if reference.size == size else reference.resize(size, Image.Resampling.LANCZOS))
        return (request.image, *fitted)

    def _request_shape(self, request: Qwen21Request, *, width: int, height: int) -> RequestShape:
        return large_model.request_shape(width, height, references=tuple(reference.size for reference in request.references), instruction=request.instruction)

    def _token_info(self, images: Sequence[Image]) -> Mapping[str, int]:
        grids = [latent_grid(*image.size) for image in images]
        return {"image_tokens": grids[0][0] * grids[0][1], "ref_tokens": sum(rows * columns for rows, columns in grids)}

    def _require_shape(self, shape: RequestShape) -> None:
        large_model.require_references(shape)

    def _require_dit(self, source: DitFile) -> None:
        large_model.require_dit(source)

    def _image_digest(self, image: Image) -> str:
        return text_encoder.image_digest(image)

    # ---- the encoder ----
    def _load_processor(self, directory: Path) -> Any:
        return text_encoder.load_processor(directory)

    def _prepare_batch(self, processor: Any, plan: VlPlan) -> EncoderBatch:
        return text_encoder.prepare_batch(processor, plan.instruction, plan.encoder_images)

    def _run_encoder(self, model: Any, batch: EncoderBatch, device: Any) -> EncodedPrompt:
        encoded = text_encoder.encode(model, batch, device)
        return EncodedPrompt(encoded.text.to("cpu"), encoded.slot_mask, encoded.user_span)

    def _text_tokens(self, encoded: EncodedPrompt) -> int:
        return int(encoded.text.shape[1])

    # ---- the phases ----
    def _ref_encode(self, ctx: PhaseContext, plan: VlPlan) -> tuple[Any, ...]:
        """Tokens of every image, host side: they wait for the DiT outside the device."""
        from ..edit_engine import image_tensors

        ae = ctx.module(COMPONENT_AE)
        device = ctx.exec_device(COMPONENT_AE)
        return tuple(_packed(ae.encode(image_tensors.to_tensor(image).to(device))).to("cpu") for image in plan.images)

    def _denoise(self, ctx: PhaseContext, plan: VlPlan, encoded: EncodedPrompt, references: tuple[Any, ...], step_callback: StepCallback | None) -> Any:
        import torch

        from ..edit_engine import flow_match
        from . import dit
        from .kv_cache import KvStore

        model = ctx.module(COMPONENT_DIT)
        device = ctx.exec_device(COMPONENT_DIT)
        config = model.config
        dtype = torch.bfloat16
        target_grid = latent_grid(plan.width, plan.height)
        layout, order = _layout(encoded, plan, target_grid)
        text = encoded.text.to(device)
        refs = [references[index].to(device, dtype=dtype) for index in order]
        # Inside the phase, so a retry on a gentler plan writes its own store (the
        # options come from `ctx`: a fallback rung turns it off).
        kv = KvStore(config.num_layers) if ctx.options.options.kv_cache else None

        def velocity(x: Any, sigma: float, index: int) -> Any:
            return model(x.to(dtype), text=text, refs=refs, layout=layout, sigma=dit.model_timestep(sigma, dtype=dtype, device=device), kv=kv, writing=kv is not None and index == 0)

        noise = initial_noise(layout.target_tokens, config.in_channels, plan.seed).unsqueeze(0).to(device)
        return flow_match.euler_flow_match(velocity, noise, SAMPLE_SIGMAS, step_callback=step_callback)

    def _decode(self, ctx: PhaseContext, plan: VlPlan, latents: Any) -> Image:
        from ..edit_engine import image_tensors

        rows, columns = latent_grid(plan.width, plan.height)
        device = ctx.exec_device(COMPONENT_AE)
        return image_tensors.to_pil(ctx.module(COMPONENT_AE).decode(_unpacked(latents, rows, columns).to(device)))
