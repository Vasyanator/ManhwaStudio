"""
File: modules/ai_backend/inpaint/fibo2_edit/text_encoder.py

Purpose:
What Fibo 2.0 Edit does around the stock Qwen3-VL-4B encoder: the exact edit
prompt, the copy of the region the vision tower sees, the processor input, and
the six 7680-wide text bundles the DiT reads. The model itself is built and
filled elsewhere (`runtime/qwen3vl_encoder.py` for `vl` and the text builds,
`runtime/qwen3vl_mmproj.py` for `vl_gguf`, the fill by the large-model manager);
every build answers through the same `encode`.

Main responsibilities:
- `edit_prompt`, `chat_text`: the prompt bytes the model was trained on;
- `vision_size`, `vision_image`: the region as the tower sees it;
- `load_processor`, `prepare_batch`: one processor call into an `EncoderBatch`;
- `bundle_states`, `encode`: hidden states -> `EncodedBundles`;
- `image_digest`: the pixels' identity for `edit_engine.encode_cache.encode_key`
  (`encode_cache.pixel_digest`);

Key declarations:
- `EncoderBatch`, `EncodedBundles`, `OWNER`, `VISION_MARKER`, `PROMPT_TEMPLATE`,
  `MAX_TOKENS`, `VISION_MAX_SIDE`, `VISION_GRID`, `VISION_MIN_PIXELS`, `VISION_MAX_PIXELS`

Notes:
- Ported from diffusers 0.42.1 `pipelines/bria_fibo2/pipeline_bria_fibo2.py`
  (`_get_edit_prompt`, `_get_qwen_prompt_embeds`) and `image_processor.py`
  (Apache-2.0, `../edit_engine/LICENSE`), checked against ComfyUI 0.43.0
  `comfy/text_encoders/fibo2.py` (GPL-3.0).
  Modified: one image, no batch, no CFG; a plain instruction only (no JSON
  caption, no text images); `vision_image` resizes to the grid itself instead of
  leaving it to the processor; more than `MAX_TOKENS` tokens is refused, not
  truncated; a tensor is unbatched, `[L, C]`.
- The model was trained with the tower seeing the region (`region_to_encoder`
  on, the default): its tokens stay in the sequence, in the Perceiver and in every
  cross-attention, and they raise the gist count (`config.gist_count`). With the
  switch off the prompt has no `image` field and the batch no pixels: the region
  reaches the model through the AE alone, outside how it was trained. The
  zero-image prompt shape follows the reference's one-key-per-image rule
  (`image` / `image_N`) with no image; it is not verified against the upstream
  pipeline.
- Why `vision_image` reaches the grid itself: Bria's processor is the slow
  `Qwen2VLImageProcessor` (PIL bicubic), the official repository's is the fast
  one (another resampler). Resizing here in PIL gives both the reference's pixels,
  and leaves the processor a size it keeps as it is
  (`test_text_encoder.RealProcessorTests`).
- The processor comes from the official `Qwen/Qwen3-VL-4B-Instruct` files in
  `<root>/text_encoder`; its stock size bounds are not Fibo's, so every call passes
  Bria's. They are given as a fresh dict: the processor pops the kwargs it is given.
- Torch-free at import (the large-model spec sizes the vision input from
  `vision_size` without torch): torch, transformers and PIL are imported inside the
  functions that need them.
"""

from __future__ import annotations

import json
import logging
import math
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.qwen3vl_encoder import forward_hidden_states
from ..edit_engine.encode_cache import pixel_digest
from .config import ENCODER_KEEP_LAYERS, MODEL_NAME, TEXT_ENCODER_OUT_LAYERS

if TYPE_CHECKING:
    import torch
    from PIL.Image import Image

log = logging.getLogger(__name__)

#: Owner string of every encoder refusal.
OWNER = f"{MODEL_NAME} (текстовый энкодер)"

#: Where an image stands in a Qwen3-VL prompt.
VISION_MARKER = "<|vision_start|><|image_pad|><|vision_end|>"

#: The raw chat turn around a prompt; the reference calls no chat template.
PROMPT_TEMPLATE = "<|im_start|>user\n{}<|im_end|>\n<|im_start|>assistant\n"

#: The reference's limit on the sequence, image tokens included.
MAX_TOKENS = 4096

#: Longest side of the copy the tower sees: "as Fibo 2.0 was trained" (`pipeline_bria_fibo2.py`).
VISION_MAX_SIDE = 768

#: One image token is a square of this many pixels (patch 16, spatial merge 2).
VISION_GRID = 32

#: Bria's processor bounds in pixels (`processor_config.json` `size`), not the stock ones.
VISION_MIN_PIXELS = 3136
VISION_MAX_PIXELS = 1605632

#: Added to the mean square of a token before the inverse root (`pipeline_bria_fibo2.py`).
_RMS_EPS = 1e-6

#: Text that would change the image token layout: the processor expands every
#: `<|image_pad|>` over the images it was given, and `get_rope_index` counts markers.
_RESERVED_TOKENS = ("<|vision_start|>", "<|vision_end|>", "<|image_pad|>", "<|video_pad|>")


@dataclass(frozen=True)
class EncoderBatch:
    """One processor output. `input_ids` / `attention_mask` are `[1, L]`, `pixel_values`
    and `image_grid_thw` the image processor's own layout, for one image; both `None`
    for a text-only prompt (no image for the tower)."""

    input_ids: torch.Tensor
    attention_mask: torch.Tensor
    pixel_values: torch.Tensor | None
    image_grid_thw: torch.Tensor | None

    @property
    def length(self) -> int:
        """Tokens of the sequence, image tokens included."""
        return int(self.input_ids.shape[1])


@dataclass(frozen=True)
class EncodedBundles:
    """The DiT's text input: `bundles` = six `[L, 7680]` bf16 tensors (the Perceiver's,
    then one per injection block), `length` = L, image tokens included."""

    bundles: tuple[torch.Tensor, ...]
    length: int


def edit_prompt(instruction: str, *, with_image: bool) -> str:
    """The instruction as the compact JSON object the model was trained on: `{"image":<marker>,"edit_instruction":...}`, or `{"edit_instruction":...}` without an image.

    `with_image`: the region goes to the tower (one image marker); otherwise the
    object has no `image` field (module notes). `instruction` is plain text: it is
    escaped as a JSON string, whatever it looks like, and non-ASCII stays as it is.
    (The reference would also parse a JSON caption here; that form is out of scope.)

    # Raises
    `ValueError` for an instruction holding a vision or video token.
    """
    reserved = [token for token in _RESERVED_TOKENS if token in instruction]
    if reserved:
        raise ValueError(f"{OWNER}: в инструкции есть служебные токены {', '.join(reserved)}: уберите их из текста")
    fields = {"image": VISION_MARKER, "edit_instruction": instruction} if with_image else {"edit_instruction": instruction}
    return json.dumps(fields, separators=(",", ":"), ensure_ascii=False)


def chat_text(prompt: str) -> str:
    """`prompt` in the raw chat turn (`PROMPT_TEMPLATE`)."""
    return PROMPT_TEMPLATE.format(prompt)


def _thumbnail_size(width: int, height: int) -> tuple[int, int]:
    """`Image.thumbnail((VISION_MAX_SIDE, VISION_MAX_SIDE))`'s result size, rounding included, without an image."""

    def nearest(value: float, key: Callable[[int], float]) -> int:
        return max(min(math.floor(value), math.ceil(value), key=key), 1)

    if width <= VISION_MAX_SIDE and height <= VISION_MAX_SIDE:
        return width, height
    aspect = width / height
    if aspect <= 1:
        return nearest(VISION_MAX_SIDE * aspect, lambda n: abs(aspect - n / VISION_MAX_SIDE)), VISION_MAX_SIDE
    return VISION_MAX_SIDE, nearest(VISION_MAX_SIDE / aspect, lambda n: 0 if n == 0 else abs(aspect - VISION_MAX_SIDE / n))


def vision_size(width: int, height: int) -> tuple[int, int]:
    """`(width, height)` of what the tower sees of a `width` x `height` region.

    The thumbnail, whose longest side is at most `VISION_MAX_SIDE`, on the
    `VISION_GRID` grid by the processor's `smart_resize`. A multiple of the grid
    holds `width * height // VISION_GRID ** 2` image tokens. Only the lower bound
    can apply: `VISION_MAX_SIDE` squared is under `VISION_MAX_PIXELS`.

    # Raises
    `ValueError` for a side that is not positive.
    """
    if width <= 0 or height <= 0:
        raise ValueError(f"{OWNER}: размер изображения {width}x{height} должен быть положительным")
    thumb_width, thumb_height = _thumbnail_size(width, height)
    grid_width = round(thumb_width / VISION_GRID) * VISION_GRID
    grid_height = round(thumb_height / VISION_GRID) * VISION_GRID
    if grid_width * grid_height < VISION_MIN_PIXELS:
        beta = math.sqrt(VISION_MIN_PIXELS / (thumb_width * thumb_height))
        grid_width = math.ceil(thumb_width * beta / VISION_GRID) * VISION_GRID
        grid_height = math.ceil(thumb_height * beta / VISION_GRID) * VISION_GRID
    return grid_width, grid_height


def vision_image(region: Image) -> Image:
    """The RGB copy of `region` the tower sees, of `vision_size`; `region` is left untouched.

    The reference's two steps in its own order and resampling: `Image.thumbnail`
    (bicubic with PIL's reducing gap), then a plain bicubic resize to the grid. A
    region already on the grid within `VISION_MAX_SIDE` comes back with the same
    pixels, so the function is idempotent.
    """
    from PIL import Image as PilImage

    target = vision_size(region.width, region.height)
    shown = region.convert("RGB")
    shown.thumbnail((VISION_MAX_SIDE, VISION_MAX_SIDE))
    return shown if shown.size == target else shown.resize(target, PilImage.Resampling.BICUBIC)


def load_processor(directory: Path) -> Any:
    """The processor of the official files in `directory` (`<root>/text_encoder`).

    # Raises
    Whatever `AutoProcessor.from_pretrained` raises for a broken directory
    (`OSError` / `ValueError`).
    """
    from transformers import AutoProcessor

    return AutoProcessor.from_pretrained(directory)


def prepare_batch(processor: Any, instruction: str, image: Image | None) -> EncoderBatch:
    """The encoder input of `instruction` over `image`: `edit_prompt` in `chat_text`, with `vision_image(image)`.

    `image` is the region with the mask already greyed out, what the AE receives too;
    `None` when the region does not go to the tower: a text-only prompt, no pixels.

    # Raises
    `ValueError` from `edit_prompt`, or for a sequence over `MAX_TOKENS` (the
    reference truncates, which here would cut the end of the instruction silently).
    """
    text = chat_text(edit_prompt(instruction, with_image=image is not None))
    if image is None:
        inputs = processor(text=[text], return_tensors="pt")
        batch = EncoderBatch(input_ids=inputs["input_ids"], attention_mask=inputs["attention_mask"], pixel_values=None, image_grid_thw=None)
    else:
        shown = vision_image(image)
        # A fresh dict per call: the processor pops the kwargs it is given.
        size = {"shortest_edge": VISION_MIN_PIXELS, "longest_edge": VISION_MAX_PIXELS}
        inputs = processor(text=[text], images=[shown], return_tensors="pt", size=size)
        batch = EncoderBatch(
            input_ids=inputs["input_ids"],
            attention_mask=inputs["attention_mask"],
            pixel_values=inputs["pixel_values"],
            image_grid_thw=inputs["image_grid_thw"],
        )
    if batch.length > MAX_TOKENS:
        raise ValueError(f"{OWNER}: запрос занял {batch.length} токенов при пределе {MAX_TOKENS}: сократите инструкцию")
    if image is None or batch.image_grid_thw is None:
        log.info("%s: без изображения в энкодере, %d токенов", OWNER, batch.length)
    else:
        log.info("%s: изображение %dx%d -> %dx%d, сетка %s, %d токенов", OWNER, image.width, image.height, shown.width, shown.height, batch.image_grid_thw.tolist(), batch.length)
    return batch


def bundle_states(hidden_states: Sequence[torch.Tensor], layers: Sequence[Sequence[int]], *, dtype: torch.dtype) -> tuple[torch.Tensor, ...]:
    """One `[L, len(bundle) * C]` tensor of `dtype` per bundle of `layers`.

    `hidden_states` are `[1, L, C]`, entry k the input of layer k. Each tapped
    layer is scaled to unit RMS per token in float32, whatever its dtype, then a
    bundle concatenates its layers in the given order.
    """
    import torch

    normalized: dict[int, torch.Tensor] = {}
    for layer in sorted({layer for bundle in layers for layer in bundle}):
        states = hidden_states[layer].float()
        normalized[layer] = (states * torch.rsqrt(states.pow(2).mean(dim=-1, keepdim=True) + _RMS_EPS)).to(dtype)
    return tuple(torch.cat([normalized[layer] for layer in bundle], dim=-1).squeeze(0) for bundle in layers)


def encode(model: Any, batch: EncoderBatch, device: Any) -> EncodedBundles:
    """Run `model`, the encoder of any build holding all `ENCODER_KEEP_LAYERS` layers, on `device`.

    `position_ids` stay unset, so the model computes its mRoPE ids over the image
    tokens (plain positions without any). A batch without pixels passes none (the
    text build takes none). The bundles stay on `device`, bf16; a caller that keeps
    them past the encoder session moves them.

    # Raises
    `ValueError` when the model does not return one state per layer plus the
    embeddings (`forward_hidden_states`).
    """
    import torch

    hidden_states = forward_hidden_states(
        model,
        input_ids=batch.input_ids.to(device),
        attention_mask=batch.attention_mask.to(device),
        pixel_values=None if batch.pixel_values is None else batch.pixel_values.to(device),
        image_grid_thw=None if batch.image_grid_thw is None else batch.image_grid_thw.to(device),
        expected_layers=ENCODER_KEEP_LAYERS,
        owner=OWNER,
    )
    return EncodedBundles(bundle_states(hidden_states, TEXT_ENCODER_OUT_LAYERS, dtype=torch.bfloat16), batch.length)


def image_digest(image: Image) -> str:
    """SHA-256 hex of the pixels of `image`, its size and mode included, for `encode_key` (`encode_cache.pixel_digest`)."""
    return pixel_digest(image)
