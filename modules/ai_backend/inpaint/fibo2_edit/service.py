"""
File: modules/ai_backend/inpaint/fibo2_edit/service.py

Purpose:
`Fibo2EditService` - one Fibo 2.0 Edit Turbo generation (an instruction over one
image -> one image of its size), `edit_engine.vl_service.VlEditService` with this
model's seams: the wire, the one-image request, the prompt and bundle encoder, the
AE tokens and the Fibo DiT's flow match.

Key declarations:
- `Fibo2EditService`, `Fibo2Canceled`
- `_resolve_selected_backend_device`, `_clear_torch_cache` (patch points)

Notes:
- `_clear_cache` calls the module name `_clear_torch_cache` and `_selected_device`
  the module name `_resolve_selected_backend_device`, so a patch on this module
  reaches them.
- `_run_encoder` moves the bundles to the host inside the `encode` phase.
- torch and the torch-side modules are imported inside the methods, so importing
  this module does not import torch. Tests patch those siblings on their own module
  objects; the service reaches them as `<module>.<name>` at call time.
"""

from __future__ import annotations

import functools
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.large_models.manager import LargeModelManager, PhaseContext
from ...runtime.large_models.spec import RequestShape
from ...runtime.torch_device import clear_torch_cache, resolve_discrete_backend_device
from ..edit_engine.flow_match import StepCallback
from ..edit_engine.formats import DitFile
from ..edit_engine.spec_parts import COMPONENT_AE, COMPONENT_DIT
from ..edit_engine.vl_service import DEVICE_FALLBACK, VlEditService, VlPlan, initial_noise
from ..edit_engine.wire_fields import EditStatusParams, EditWireParams
from . import large_model, text_encoder
from .config import MODEL_NAME, SCHEDULE_MU, TURBO_STEPS
from .large_model import AE_DTYPE
from .params import Fibo2Request, require_request
from .text_encoder import EncodedBundles, EncoderBatch
from .wire import REGION_RULE, normalize_fibo2_params, normalize_fibo2_status_params

if TYPE_CHECKING:
    from PIL.Image import Image

#: Display name in log lines and refusals.
_OWNER = MODEL_NAME

#: `General.ai_device` resolution with this service's policy (owner:
#: `runtime.torch_device`; the user's choice is honoured, never an integrated GPU).
#: Patched by name in the tests.
_resolve_selected_backend_device = resolve_discrete_backend_device

#: Allocator-cache release with this service's policy (owner:
#: `runtime.torch_device`; CUDA cache only). Patched by name in the tests.
_clear_torch_cache = functools.partial(clear_torch_cache, owner=_OWNER, include_mps=False)


class Fibo2Canceled(Exception):
    """The caller canceled a generation (raised by its observer or step callback).

    Not a memory failure: the manager re-raises it unchanged (no degrade rung),
    nothing is unloaded for it and it is not recorded as the last error.
    """


class Fibo2EditService(VlEditService):
    """Fibo 2.0 Edit generator over the large-model manager (`VlEditService`).

    Registers the three Fibo models with `large_models` once. Between runs the
    weights stay wherever the run's step pair leaves them.
    """

    def __init__(self, large_models: LargeModelManager) -> None:
        super().__init__(large_models, model=large_model.MODEL, specs=large_model.model_specs(), canceled=Fibo2Canceled, steps=TURBO_STEPS, region_rule=REGION_RULE, ae_dtype=AE_DTYPE)

    # ---- patch points ----
    def _clear_cache(self) -> None:
        """`_clear_torch_cache`, by its module name (the tests' patch point)."""
        _clear_torch_cache()

    def _selected_device(self) -> str:
        """`_resolve_selected_backend_device`, by its module name (the tests' patch point)."""
        return _resolve_selected_backend_device(DEVICE_FALLBACK)

    # ---- the wire ----
    def _normalize(self, params: Mapping[str, Any] | None, *, require_prompt: bool) -> EditWireParams:
        return normalize_fibo2_params(params, require_prompt=require_prompt)

    def _normalize_status(self, params: Mapping[str, Any] | None) -> EditStatusParams:
        return normalize_fibo2_status_params(params)

    # ---- the request ----
    def _require_request(self, request: Fibo2Request) -> None:
        require_request(request)

    def _images(self, request: Fibo2Request, *, width: int, height: int) -> tuple[Image, ...]:
        return (request.image,)

    def _request_shape(self, request: Fibo2Request, *, width: int, height: int) -> RequestShape:
        return large_model.request_shape(width, height, instruction=request.instruction)

    def _token_info(self, images: Sequence[Image]) -> Mapping[str, int]:
        tokens = large_model.latent_tokens(*images[0].size)
        return {"image_tokens": tokens, "ref_tokens": tokens}

    def _require_shape(self, shape: RequestShape) -> None:
        large_model.require_one_image(shape)

    def _require_dit(self, source: DitFile) -> None:
        large_model.require_dit(source)

    def _image_digest(self, image: Image) -> str:
        return text_encoder.image_digest(image)

    # ---- the encoder ----
    def _load_processor(self, directory: Path) -> Any:
        return text_encoder.load_processor(directory)

    def _prepare_batch(self, processor: Any, plan: VlPlan) -> EncoderBatch:
        # The region is the one image; `region_to_encoder` off leaves the tower none.
        return text_encoder.prepare_batch(processor, plan.instruction, plan.encoder_images[0] if plan.encoder_images else None)

    def _run_encoder(self, model: Any, batch: EncoderBatch, device: Any) -> EncodedBundles:
        encoded = text_encoder.encode(model, batch, device)
        return EncodedBundles(tuple(bundle.to("cpu") for bundle in encoded.bundles), encoded.length)

    def _text_tokens(self, encoded: EncodedBundles) -> int:
        return int(encoded.length)

    # ---- the phases ----
    def _ref_encode(self, ctx: PhaseContext, plan: VlPlan) -> Any:
        from ..edit_engine import image_tensors

        ae = ctx.module(COMPONENT_AE)
        tokens, _ids = ae.encode(image_tensors.to_tensor(plan.images[0]).to(ctx.exec_device(COMPONENT_AE)))
        return tokens

    def _denoise(self, ctx: PhaseContext, plan: VlPlan, encoded: EncodedBundles, references: Any, step_callback: StepCallback | None) -> Any:
        import torch

        from ..edit_engine import flow_match
        from ..edit_engine import flux2_autoencoder as autoencoder
        from . import dit

        rows, columns = autoencoder.latent_shape(plan.height, plan.width, autoencoder.DOWNSAMPLING_RATIO)
        model = ctx.module(COMPONENT_DIT)
        device = ctx.exec_device(COMPONENT_DIT)
        config = model.config
        image_ids = dit.plane_ids(rows, columns, config.image_plane, device=device)
        ref_ids = dit.plane_ids(rows, columns, config.reference_plane(0), device=device)
        refs = references.to(device)
        bundles = [bundle.to(device) for bundle in encoded.bundles]

        def velocity(x: Any, sigma: float, index: int) -> Any:
            return model(x, refs=refs, bundles=bundles, image_ids=image_ids, ref_ids=ref_ids, sigma=torch.tensor([sigma], dtype=torch.float32, device=device))

        noise = initial_noise(rows * columns, config.in_channels, plan.seed).to(device)
        return flow_match.euler_flow_match(velocity, noise, flow_match.time_shift_sigmas(TURBO_STEPS, SCHEDULE_MU), step_callback=step_callback)

    def _decode(self, ctx: PhaseContext, plan: VlPlan, latents: Any) -> Image:
        from ..edit_engine import flux2_autoencoder as autoencoder
        from ..edit_engine import image_tensors

        rows, columns = autoencoder.latent_shape(plan.height, plan.width, autoencoder.DOWNSAMPLING_RATIO)
        device = ctx.exec_device(COMPONENT_AE)
        return image_tensors.to_pil(ctx.module(COMPONENT_AE).decode(latents.to(device), autoencoder.latent_ids(rows, columns, device)))
