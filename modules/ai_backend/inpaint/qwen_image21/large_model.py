"""
File: modules/ai_backend/inpaint/qwen_image21/large_model.py

Purpose:
Qwen Image 2.1 Turbo as the large-model manager sees it: the `LargeModelSpec`s of
one run, the PIPELINE handle (DiT + AE) and the TEXT-ENCODER handle, and the
request-shape arithmetic the forecast needs. The registrations, keys, encoder files
and format rows are `MODEL` (`edit_engine.vl_model.VlEditModel`); what stays here is
this model's: the DiT and AE components, the KV fallback and the work of each phase.

Main responsibilities:
- `MODEL`, `PIPELINE_MODEL`, `model_specs`: one pipeline, four encoder
  registrations (`.vl`, `.vl_gguf` with an image in the tower, `.text`, `.text_gguf`
  without), all of family `FAMILY`;
- `require_dit`: the DiT header check before an admission;
- `request_shape`, `require_references`, `image_sizes`, `latent_grid`: the
  `RequestShape` of a request, and what it comes to per image;
- `without_kv_cache`: the one way the KV cache goes off.

Components (names in `edit_engine.spec_parts`):
- pipeline `dit` (role DIT, run device only): 32 blocks, natural order; floats become
  bf16, a GGUF's `uint8` rows stay as stored (`runtime.gguf_layers`);
- pipeline `ae` (role AE, run device only): monolithic, float32;
- encoder `encoder`: `VlEditModel`'s, all 36 layers; the build follows the switches
  (`options.encoder_images`, already effective), and so do the encode work's tokens
  and pixels.

Phases, in run order: encoder `encode`; pipeline `ref_encode` (AE encode of the region
and every reference), `denoise` (dit), `decode` (ae).

Notes:
- The region is the first reference and `RequestShape.references` lists it: index 0
  is the region whatever it says, the others hold the sizes BEFORE
  `text_encoder.extra_reference_size`, which both the forecast and the run apply.
- Forecast inputs are UPPER bounds where the exact figure needs the tokenizer
  (`text_token_bound`): a forecast may be high, never low because of them.
- Denoise tokens are the full sequence of the first pass: the peak is right, the
  time high (7 of the 8 passes run the target alone). Calibration reads it as display.
- The KV cache lives in RAM during the denoise only, so that phase alone declares it
  (`PhaseWork.extra_host_bytes`). `kv_cache_off` is its fallback rung.
- Torch-free at import: the loader callables import `dit` / `vae` on call.
"""

from __future__ import annotations

from collections.abc import Iterator
from dataclasses import replace
from typing import Any

from ...runtime.large_models.spec import ComponentSpec, Fallback, LargeModelSpec, PhaseWork, RequestShape, Role
from ..edit_engine.formats import DitFile
from ..edit_engine.gguf_dit import dit_layout
from ..edit_engine.spec_parts import COMPONENT_DIT, PHASE_DENOISE, ae_component
from ..edit_engine.vl_model import EditModelOptions, VlEditModel, encoder_variant
from .config import DIT_CONFIG, PASSES, SLOT_TOKENS, dit_block_of, dit_device_itemsize, dit_state_keys_of
from .kv_cache import kv_host_bytes
from .params import DIT_OWNER, MAX_EXTRA_REFERENCES, MODEL_NAME
from .text_encoder import ENCODER_KEEP_LAYERS, VISION_PATCH, extra_reference_size, prompt_text
from .text_encoder import OWNER as ENCODER_OWNER

#: Calibration family of both handles, and the pipeline's key prefix.
FAMILY = "qwen_image21"

#: The package's VAE weights, and the config that holds their dimensions and statistics.
_AE_WEIGHTS = "vae/diffusion_pytorch_model.safetensors"
_AE_CONFIG = "vae/config.json"

#: The registrations and the package.
MODEL = VlEditModel(family=FAMILY, owner=MODEL_NAME, encoder_owner=ENCODER_OWNER, keep_layers=ENCODER_KEEP_LAYERS, ae_files=(_AE_WEIGHTS, _AE_CONFIG))

#: The registered pipeline model, DiT + AE.
PIPELINE_MODEL = MODEL.pipeline_model

#: The AE runs float32, the reference's precision. No param selects it:
#: `applied.ae_dtype` reports this fact (`PROTOCOL.md`).
AE_DTYPE = "float32"

#: Pixels of one latent token per side: the VAE's spatial ratio and the vision
#: patch are one number, `test_large_model` guards it against the VAE's config.
LATENT_PIXELS = VISION_PATCH

#: Prompt length the forecast assumes when the caller does not know the prompt.
DEFAULT_PROMPT_TOKENS = 128

#: The name of the KV fallback rung, in the manager's logs.
FALLBACK_KV_OFF = "kv_cache_off"


def without_kv_cache(model_options: EditModelOptions) -> EditModelOptions:
    """`model_options` with the KV cache off; the argument is left as it is (`Fallback.apply`)."""
    return replace(model_options, options=replace(model_options.options, kv_cache=False))


def require_dit(source: DitFile) -> None:
    """Refuse a DiT file the run cannot build, before an admission (header reads only).

    # Raises
    `ValueError` naming the format and the wire field `format`.
    """
    from . import dit

    dit.require_dit_spans(dit_layout(source, owner=DIT_OWNER).spans, DIT_CONFIG, source=source.path, format_id=source.id)


# =====================================================================
#  Request shape -> work
# =====================================================================
def text_token_bound(instruction: str, image_count: int) -> int:
    """An upper bound of the prompt's tokens without the vision slots: BPE never makes more tokens than UTF-8 bytes.

    # Raises
    `ValueError` from `text_encoder.prompt_text`.
    """
    return len(prompt_text(instruction, image_count).encode("utf-8"))


def request_shape(width: int, height: int, *, references: tuple[tuple[int, int], ...], instruction: str | None) -> RequestShape:
    """The `RequestShape` of one run: the output size, the region then the `references` as sent, the prompt bound.

    # Raises
    `ValueError` from `text_token_bound`.
    """
    prompt_tokens = None if instruction is None else text_token_bound(instruction, 1 + len(references))
    return RequestShape(width=width, height=height, references=((width, height), *references), prompt_tokens=prompt_tokens, steps=PASSES)


def require_references(shape: RequestShape) -> None:
    """Refuse a forecast of more images than a run takes, or of a reference no run can size.

    # Raises
    `ValueError` naming `shape.references`.
    """
    extras = shape.references[1:]
    if len(extras) > MAX_EXTRA_REFERENCES:
        raise ValueError(f"{MODEL_NAME}: в «shape.references» {len(extras)} референсов после области, максимум {MAX_EXTRA_REFERENCES}")
    for index, (width, height) in enumerate(extras, start=1):
        try:
            extra_reference_size(width, height, shape.width * shape.height)
        except ValueError as exc:
            raise ValueError(f"{MODEL_NAME}: «shape.references[{index}]»: {exc}") from exc


def image_sizes(shape: RequestShape) -> tuple[tuple[int, int], ...]:
    """`(width, height)` of every image the encoders see, the region first.

    # Raises
    `ValueError` from `text_encoder.extra_reference_size` (`require_references` runs first).
    """
    region = shape.width * shape.height
    return ((shape.width, shape.height), *(extra_reference_size(width, height, region) for width, height in shape.references[1:]))


def latent_grid(width: int, height: int) -> tuple[int, int]:
    """`(rows, columns)` of a `width` x `height` image in latent tokens."""
    return height // LATENT_PIXELS, width // LATENT_PIXELS


def _latent_tokens(size: tuple[int, int]) -> int:
    rows, columns = latent_grid(*size)
    return rows * columns


def _text_tokens(shape: RequestShape) -> int:
    return DEFAULT_PROMPT_TOKENS if shape.prompt_tokens is None else shape.prompt_tokens


def _prefix_tokens(shape: RequestShape) -> int:
    """Text + reference latents: what the KV cache holds, upper bound."""
    return _text_tokens(shape) + sum(_latent_tokens(size) for size in image_sizes(shape))


def _encode_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    """Text tokens + one slot per 2x2 latent group of each image the tower sees, and their pixels.

    The images are those the switches choose (`options.encoder_images`, already
    effective); with none the encode is the text build's, text tokens alone.
    """
    sizes = image_sizes(shape)
    images = model_options.options.encoder_images
    seen = [sizes[index] for index in images.indices(len(sizes))]
    slots = sum(_latent_tokens(size) for size in seen) // SLOT_TOKENS
    return PhaseWork(tokens=_text_tokens(shape) + slots, pixels=sum(width * height for width, height in seen), variant=encoder_variant(model_options.options.encoder, vision=images.any))


def _ref_encode_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    """One AE forward per image; the region is the largest, as a reference never exceeds it."""
    return PhaseWork(pixels=shape.width * shape.height, passes=len(image_sizes(shape)), variant=AE_DTYPE)


def _denoise_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    """The full sequence over 8 passes; the KV store is this phase's host term while it is on."""
    prefix = _prefix_tokens(shape)
    extra = kv_host_bytes(prefix, blocks=DIT_CONFIG.num_layers, dim=DIT_CONFIG.hidden_size) if model_options.options.kv_cache else 0
    return PhaseWork(tokens=prefix + _latent_tokens((shape.width, shape.height)), passes=PASSES, extra_host_bytes=extra)


def _decode_work(shape: RequestShape, model_options: EditModelOptions) -> PhaseWork:
    return PhaseWork(pixels=shape.width * shape.height, variant=AE_DTYPE)


# =====================================================================
#  Components
# =====================================================================
def _build_dit(model_options: EditModelOptions, weight_format: str) -> Any:
    from . import dit

    source = MODEL.dit_source(model_options.options, weight_format)
    return dit.build_dit_meta(source.path, format_id=source.id)


def _convert_dit(file_key: str, tensor: Any) -> Iterator[tuple[str, Any]]:
    from . import dit

    return dit.convert_dit_tensor(file_key, tensor)


def _dit_component() -> ComponentSpec:
    return ComponentSpec(
        COMPONENT_DIT,
        Role.DIT,
        MODEL.dit_files,
        dit_block_of,
        state_keys_of=dit_state_keys_of,
        device_itemsize=dit_device_itemsize,
        build_meta=_build_dit,
        convert=_convert_dit,
    )


def _ae_component() -> ComponentSpec:
    def build_meta(model_options: EditModelOptions, weight_format: str) -> Any:
        from . import vae

        return vae.build_vae_meta(vae.read_vae_config(model_options.options.model_root / _AE_CONFIG))

    def cast() -> Any:
        import torch

        from . import vae

        return vae.vae_tensor_cast(torch.float32)

    return ae_component(files=MODEL.ae_weight_files, build_meta=build_meta, cast=cast)


def pipeline_spec() -> LargeModelSpec:
    """The pipeline `LargeModelSpec` (DiT + float32 AE; phases `ref_encode`, `denoise`, `decode`; the KV fallback rung)."""
    return MODEL.pipeline_spec(
        dit=_dit_component(),
        ae=_ae_component(),
        ref_encode=_ref_encode_work,
        denoise=_denoise_work,
        decode=_decode_work,
        fallbacks=(Fallback(FALLBACK_KV_OFF, frozenset({PHASE_DENOISE}), without_kv_cache, on_host_failure=True),),
    )


def model_specs() -> dict[str, LargeModelSpec]:
    """Every Qwen model to register with the manager, by name: the pipeline and one encoder per work variant."""
    return MODEL.specs(pipeline_spec(), encode=_encode_work)
