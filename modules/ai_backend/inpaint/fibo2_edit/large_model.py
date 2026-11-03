"""
File: modules/ai_backend/inpaint/fibo2_edit/large_model.py

Purpose:
Fibo 2.0 Edit as the large-model manager sees it: the `LargeModelSpec`s of one
run, the PIPELINE handle (DiT + AE) and the TEXT-ENCODER handle, and the
request-shape arithmetic the forecast needs. The registrations, keys, encoder
files and format rows are `MODEL` (`edit_engine.vl_model.VlEditModel`); what stays
here is this model's: the DiT component, the AE component and the work of each
phase.

Main responsibilities:
- `MODEL`, `PIPELINE_MODEL`, `model_specs`: one pipeline, four encoder
  registrations (`.vl`, `.vl_gguf` with the region in the tower, `.text`,
  `.text_gguf` without it: the calibration variants), all of family `FAMILY`;
- `require_dit`: the DiT header check before an admission;
- `request_shape`, `text_token_bound`: the `RequestShape` of a request and the
  per-phase `PhaseWork` derived from it.

Components (names in `edit_engine.spec_parts`):
- pipeline `dit` (role DIT, run device only): blocks in execution order
  (`config.dit_block_order`); floats become bf16, a GGUF's `uint8` rows stay as
  stored (`runtime.gguf_layers`);
- pipeline `ae` (role AE, run device only): monolithic, float32, the FLUX.2 family's;
- encoder `encoder`: `VlEditModel`'s, all 36 layers; the build follows
  `region_to_encoder` (`options.encoder_images.any`, already effective).

Phases, in run order: encoder `encode`; pipeline `ref_encode` (AE encode of the
source), `denoise` (dit), `decode` (ae).

Notes:
- Forecast inputs are UPPER bounds where the exact figure needs the tokenizer
  (`text_token_bound`): a forecast may be high, never low because of them.
- `fallbacks=()`: nothing here can degrade the model's output.
- Torch-free at import: the loader callables import `dit` /
  `edit_engine.flux2_autoencoder` on call.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

from ...runtime.large_models.spec import ComponentSpec, LargeModelSpec, PhaseWork, RequestShape, Role
from ...runtime.tensor_container import ContainerLayout
from ..edit_engine.formats import DitFile
from ..edit_engine.gguf_dit import dit_layout
from ..edit_engine.spec_parts import COMPONENT_DIT, FLOAT_TOKENS, ae_component
from ..edit_engine.vl_model import EditModelOptions, VlEditModel, encoder_variant
from .config import DIT_OWNER, ENCODER_KEEP_LAYERS, MODEL_NAME, TURBO_STEPS, dit_block_of, dit_block_order, gist_count
from .text_encoder import MAX_TOKENS, OWNER as ENCODER_OWNER
from .text_encoder import VISION_GRID, chat_text, edit_prompt, vision_size

#: Calibration family of both handles, and the pipeline's key prefix.
FAMILY = "fibo2_edit"

#: The registrations and the package.
MODEL = VlEditModel(family=FAMILY, owner=MODEL_NAME, encoder_owner=ENCODER_OWNER, keep_layers=ENCODER_KEEP_LAYERS, ae_files=("vae/flux2-vae.safetensors",))

#: The registered pipeline model, DiT + AE.
PIPELINE_MODEL = MODEL.pipeline_model

#: The AE runs float32: the reference does, and `applied.ae_dtype` says so.
AE_DTYPE = "float32"

#: Pixels of one latent token per side (`flux2_autoencoder.DOWNSAMPLING_RATIO`,
#: which needs torch; `test_large_model` guards the mirror).
LATENT_PIXELS = 16

#: Prompt length the forecast assumes when the caller does not know the prompt.
DEFAULT_PROMPT_TOKENS = 128

#: State keys of the AE's BatchNorm statistics: never cast (`flux2_autoencoder._BN_PREFIX`).
_AE_BN_PREFIX = "bn."


def _dit_layout(source: DitFile) -> ContainerLayout:
    """The header layout of `source`, in the container its id promises (`gguf_dit.dit_layout`).

    # Raises
    `ValueError` naming the format for an unreadable header or the wrong container.
    """
    return dit_layout(source, owner=DIT_OWNER)


def _build_dit_of(source: DitFile) -> Any:
    from . import dit

    return dit.build_dit_meta(_dit_layout(source).spans, source=source.path, format_id=source.id)


def require_dit(source: DitFile) -> None:
    """Refuse a DiT file the run cannot build, before an admission (header reads only, the model on `meta`).

    # Raises
    `ValueError` naming the format and the wire field `format`.
    """
    _build_dit_of(source)


# =====================================================================
#  Request shape -> work
# =====================================================================
def text_token_bound(instruction: str) -> int:
    """An upper bound of the prompt's tokens without the image's: BPE never makes more tokens than UTF-8 bytes.

    Measured on the prompt WITH its image marker, so it bounds the text-only
    prompt too (the same object minus one field).

    # Raises
    `ValueError` from `text_encoder.edit_prompt` for a reserved token.
    """
    return len(chat_text(edit_prompt(instruction, with_image=True)).encode("utf-8"))


def request_shape(width: int, height: int, *, instruction: str | None) -> RequestShape:
    """The `RequestShape` of one run: the output size, the region as the one reference, the prompt bound.

    # Raises
    `ValueError` from `text_token_bound`.
    """
    return RequestShape(width=width, height=height, references=((width, height),), prompt_tokens=None if instruction is None else text_token_bound(instruction), steps=TURBO_STEPS)


def require_one_image(shape: RequestShape) -> None:
    """Refuse a forecast of more images than a run takes.

    # Raises
    `ValueError` naming `shape.references`.
    """
    if len(shape.references) > 1:
        raise ValueError(f"{MODEL_NAME}: в «shape.references» {len(shape.references)} изображений, а модель принимает только саму область")


def _vision_pixels(shape: RequestShape, *, vision: bool) -> int:
    """Pixels the tower sees: the region's `vision_size`, 0 when the region does not go to the tower."""
    if not vision:
        return 0
    width, height = vision_size(shape.width, shape.height)
    return width * height


def _encoder_tokens(shape: RequestShape, *, vision: bool) -> int:
    """The encoder's sequence length, image tokens included (none without `vision`), upper bound."""
    prompt = DEFAULT_PROMPT_TOKENS if shape.prompt_tokens is None else shape.prompt_tokens
    return min(MAX_TOKENS, prompt + _vision_pixels(shape, vision=vision) // (VISION_GRID * VISION_GRID))


def _vision(model_options: EditModelOptions) -> bool:
    """Whether the region goes to the tower (the options are already effective: `vl_service.VlEditService._effective`)."""
    return bool(model_options.options.encoder_images.any)


def latent_tokens(width: int, height: int) -> int:
    """Tokens of the latent grid of a `width` x `height` frame."""
    return (width // LATENT_PIXELS) * (height // LATENT_PIXELS)


def _latent_tokens(shape: RequestShape) -> int:
    return latent_tokens(shape.width, shape.height)


def _encode_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    vision = _vision(model_options)
    return PhaseWork(tokens=_encoder_tokens(shape, vision=vision), pixels=_vision_pixels(shape, vision=vision), variant=encoder_variant(model_options.options.encoder, vision=vision))


def _ref_encode_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    return PhaseWork(pixels=shape.width * shape.height, variant=AE_DTYPE)


def _denoise_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    """Image + source + gist tokens: the gist runs in the stream, the text only in the cross attention."""
    return PhaseWork(tokens=2 * _latent_tokens(shape) + gist_count(_encoder_tokens(shape, vision=_vision(model_options))), passes=TURBO_STEPS)


def _decode_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    return PhaseWork(pixels=shape.width * shape.height, variant=AE_DTYPE)


# =====================================================================
#  Components
# =====================================================================
def _dit_device_itemsize(file_key: str, dtype_token: str) -> int | None:
    """Device bytes per element of a DiT tensor: floats bf16, a quantized row as stored."""
    return 2 if dtype_token in FLOAT_TOKENS else None


def _build_dit(model_options: EditModelOptions, weight_format: str) -> Any:
    return _build_dit_of(MODEL.dit_source(model_options.options, weight_format))


def _convert_dit(file_key: str, tensor: Any) -> Iterator[tuple[str, Any]]:
    import torch

    yield file_key, tensor.to(torch.bfloat16) if tensor.is_floating_point() else tensor


def _dit_component() -> ComponentSpec:
    return ComponentSpec(
        COMPONENT_DIT,
        Role.DIT,
        MODEL.dit_files,
        dit_block_of,
        device_itemsize=_dit_device_itemsize,
        block_order=dit_block_order,
        build_meta=_build_dit,
        convert=_convert_dit,
    )


def _ae_component() -> ComponentSpec:
    def build_meta(model_options: EditModelOptions, weight_format: str) -> Any:
        from ..edit_engine import flux2_autoencoder as autoencoder

        return autoencoder.build_autoencoder_meta()

    def cast() -> Any:
        import torch

        from ..edit_engine import flux2_autoencoder as autoencoder

        return autoencoder.ae_tensor_cast(torch.float32)

    return ae_component(files=MODEL.ae_weight_files, build_meta=build_meta, cast=cast, uncast_prefix=_AE_BN_PREFIX)


def pipeline_spec() -> LargeModelSpec:
    """The pipeline `LargeModelSpec` (DiT + float32 AE; phases `ref_encode`, `denoise`, `decode`)."""
    return MODEL.pipeline_spec(dit=_dit_component(), ae=_ae_component(), ref_encode=_ref_encode_work, denoise=_denoise_work, decode=_decode_work)


def model_specs() -> dict[str, LargeModelSpec]:
    """Every Fibo model to register with the manager, by name: the pipeline and one encoder per build and container."""
    return MODEL.specs(pipeline_spec(), encode=_encode_work)
