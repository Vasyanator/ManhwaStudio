"""
File: modules/ai_backend/inpaint/qwen_image21/text_encoder.py

Purpose:
From an instruction and the reference images the encoder sees to the DiT's `text`
tokens: the raw prompt template, the processor batch at exact sizes, the forward
over Qwen3-VL (all 36 decoder layers; the vision tower in the `vl` builds, none in
the text builds), and the size an extra reference runs at.

Main responsibilities:
- `prompt_text`, `vision_image`, `prepare_batch`: what the encoder receives;
- `encode`: raw last layer, system turn dropped, the vision-slot mask;
- `extra_reference_size`: the G3 rule, shared by the run and the forecast;
- `image_digest`: one image's half of an `edit_engine.encode_cache.encode_key`
  (`encode_cache.pixel_digest` of `vision_image`);
- `load_processor`: the export's `AutoProcessor`, offline.

Key declarations:
- `ENCODER_KEEP_LAYERS`, `SYSTEM_TOKENS_DROPPED`, `OWNER`, `FRAME_MULTIPLE`,
  `VISION_PATCH`, `EXTRA_REFERENCE_MAX_PIXELS`
- `EncoderBatch`, `EncodedPrompt`

Notes:
- The template, the alpha rule and the slot extraction are ported from
  huggingface/diffusers 0.42.1 `pipeline_qwenimage21.py` (Apache-2.0, Copyright
  2026 Qwen-Image Team, The HuggingFace Team; licence text:
  `../edit_engine/LICENSE`). Modified: one prompt, no padding, exact sizes from the
  caller instead of a resize here, the raw layer read by `RawLastLayer` instead of
  a hook that neutralizes the norm.
- Why the raw template: `apply_chat_template` tokenizes differently and the
  checkpoint was trained on this string.
- Why `do_resize=False`: the processor's default upsizes a frame under 65 536 px
  (128 x 128 would get 64 slots for 16 latent groups). `prepare_batch` compares the
  grids, so a processor that resized anyway is refused, not trusted.
- Why the slots stay in `EncodedPrompt.text`: `TokenLayout.from_slots` and the
  DiT work on the sequence as the encoder produced it, and replace them there.
- The encoder sees the images the switches choose (`EncoderImages`), in their run
  order; `prompt_text` numbers them `<image1>`.. in that order. With none the
  prompt has no image block and the batch no pixels (the text build).
- Torch-free at import: `large_model` (the forecast) needs `extra_reference_size`.
  Torch and transformers are imported inside the functions that need them; PIL is
  only a type here.
"""

from __future__ import annotations

import logging
import math
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.qwen3vl_encoder import forward_raw_last_layer
from ..edit_engine.encode_cache import pixel_digest

if TYPE_CHECKING:
    from PIL.Image import Image
    from torch import Tensor

log = logging.getLogger(__name__)

#: Decoder layers the encoder keeps: all of them, the DiT reads the last.
ENCODER_KEEP_LAYERS = 36

#: Tokens of the system turn; the checkpoint never sees them.
SYSTEM_TOKENS_DROPPED = 14

#: The prefix of every refusal, and the owner string the encoder builds take.
OWNER = "Qwen Image 2.1 (энкодер)"

#: Both sides of an image the encoder and the VAE receive are multiples of this.
FRAME_MULTIPLE = 32

#: Pixels of one vision patch; also of one latent token, so the two grids agree.
VISION_PATCH = 16

#: The most pixels an extra reference runs at, whatever the region.
EXTRA_REFERENCE_MAX_PIXELS = 1_048_576

_SYSTEM_TURN = "<|im_start|>system\nComprehend and analyze the provided prompt.<|im_end|>\n"
#: What stands between the system turn and the user's content (references, then the instruction).
_USER_HEAD = "<|im_start|>user\n"
#: What follows the user's content.
_TURN_TAIL = "<|im_end|>\n<|im_start|>assistant\n"
_VISION_BLOCK = "<|vision_start|><|image_pad|><|vision_end|>"

#: The tokens an instruction must not spell: they would add or move vision slots.
_VISION_MARKERS = ("<|vision_start|>", "<|vision_end|>", "<|image_pad|>", "<|video_pad|>")


@dataclass(frozen=True)
class EncoderBatch:
    """One prompt with its images, as the encoder takes them; host tensors.

    `input_ids`, `attention_mask`: `(1, tokens)`, slots included. `pixel_values`:
    the flattened patches of every image, in order. `image_grid_thw`: `(images, 3)`.
    Both `None` for a prompt without images (text-only). `user_span` is
    `(start, end)` of the user's content (references, then the instruction) in
    `input_ids`: after `<|im_start|>user\n`, before `<|im_end|>`.
    """

    input_ids: Tensor
    attention_mask: Tensor
    pixel_values: Tensor | None
    image_grid_thw: Tensor | None
    user_span: tuple[int, int]


@dataclass(frozen=True)
class EncodedPrompt:
    """The encoder's answer: `text` is `(1, length, 4096)` bf16, on the run device, owning its memory.

    `slot_mask[i]` is true when token `i` of `text` is a vision slot; it covers
    the same `length` tokens, so it goes to `TokenLayout.from_slots` as it is.
    `user_span` is `EncoderBatch.user_span` in `text`'s positions: where an image
    the encoder did not see joins the DiT's prefix (`service._layout`).
    """

    text: Tensor
    slot_mask: tuple[bool, ...]
    user_span: tuple[int, int]


def load_processor(directory: Path) -> Any:
    """`AutoProcessor` of the export in `directory`, without any network access.

    # Raises
    Whatever `AutoProcessor.from_pretrained` raises for a broken directory
    (`OSError` / `ValueError`).
    """
    from transformers import AutoProcessor

    return AutoProcessor.from_pretrained(directory, local_files_only=True)


def prompt_text(instruction: str, image_count: int) -> str:
    """The raw template with `image_count` references before `instruction`; 0 = no image block (a text-only encode).

    An empty instruction becomes one space: the tokenizer has no BOS, so nothing
    else would stand between the references and the end of the turn.

    # Raises
    `ValueError` for a negative count or an instruction spelling a vision token.
    """
    if image_count < 0:
        raise ValueError(f"{OWNER}: число изображений не может быть отрицательным, получено {image_count}")
    spelled = [marker for marker in _VISION_MARKERS if marker in instruction]
    if spelled:
        raise ValueError(f"{OWNER}: в инструкции нельзя писать служебные токены: {', '.join(spelled)}")
    references = " ".join(f"<image{index}>{_VISION_BLOCK}" for index in range(1, image_count + 1))
    return f"{_SYSTEM_TURN}<|im_start|>user\n{references}{instruction or ' '}<|im_end|>\n<|im_start|>assistant\n"


def vision_image(image: Image) -> Image:
    """`image` as the vision tower sees it: RGB, alpha composited over white.

    Every mode goes through RGBA, as the pipeline does; the VAE's copy keeps alpha
    and is not this one.
    """
    from PIL import Image as PilImage

    rgba = image.convert("RGBA")
    white = PilImage.new("RGB", rgba.size, (255, 255, 255))
    white.paste(rgba, mask=rgba.getchannel("A"))
    return white


def image_digest(image: Image) -> str:
    """Lowercase sha256 hex over the size, mode and bytes of `vision_image(image)` (`encode_cache.pixel_digest`).

    Hashing what the encoder receives is `encode_key`'s rule: images that flatten
    alike share an encode, and a palette or alpha layer cannot hide a difference.
    """
    return pixel_digest(vision_image(image))


def prepare_batch(processor: Any, instruction: str, images: Sequence[Image]) -> EncoderBatch:
    """The encoder input of `instruction` and `images` (those the encoder sees, in run order), at the images' exact sizes.

    No images: the prompt alone, no pixels (the processor gets no `images`).

    # Raises
    `ValueError` from `prompt_text`, for a side that is not a multiple of
    `FRAME_MULTIPLE`, when the processor's grids are not the images' sizes
    (it resized, so the slots would not match the latents), or when the template's
    head or tail does not tokenize on its own as inside the prompt (`user_span`).
    """
    wrong = [image.size for image in images if image.width % FRAME_MULTIPLE or image.height % FRAME_MULTIPLE]
    if wrong:
        raise ValueError(f"{OWNER}: стороны изображений должны делиться на {FRAME_MULTIPLE}, получено {wrong}")
    text = prompt_text(instruction, len(images))
    if not images:
        inputs = processor(text=[text], return_tensors="pt")
        log.info("%s: без изображений в энкодере, %d токенов", OWNER, inputs["input_ids"].shape[1])
        return EncoderBatch(input_ids=inputs["input_ids"], attention_mask=inputs["attention_mask"], pixel_values=None, image_grid_thw=None, user_span=_user_span(processor, inputs["input_ids"]))
    inputs = processor(text=[text], images=[vision_image(image) for image in images], do_resize=False, return_tensors="pt")
    grids = [tuple(row) for row in inputs["image_grid_thw"].tolist()]
    expected = [(1, image.height // VISION_PATCH, image.width // VISION_PATCH) for image in images]
    if grids != expected:
        raise ValueError(f"{OWNER}: процессор изменил размер изображений: сетки {grids}, ожидались {expected}")
    log.info("%s: %d изображений, сетки %s, %d токенов", OWNER, len(images), grids, inputs["input_ids"].shape[1])
    return EncoderBatch(
        input_ids=inputs["input_ids"],
        attention_mask=inputs["attention_mask"],
        pixel_values=inputs["pixel_values"],
        image_grid_thw=inputs["image_grid_thw"],
        user_span=_user_span(processor, inputs["input_ids"]),
    )


def _user_span(processor: Any, input_ids: Tensor) -> tuple[int, int]:
    """`EncoderBatch.user_span` of `input_ids` (`(1, tokens)`): the template's head and tail tokenized alone, checked against the sequence.

    # Raises
    `ValueError` when the sequence does not start with the system turn and the
    user head, or does not end with the turn's tail, as the tokenizer spells them alone.
    """
    ids = input_ids[0].tolist()
    head = list(processor.tokenizer(_SYSTEM_TURN + _USER_HEAD)["input_ids"])
    tail = list(processor.tokenizer(_TURN_TAIL)["input_ids"])
    if ids[: len(head)] != head or ids[len(ids) - len(tail) :] != tail or len(head) + len(tail) > len(ids):
        raise ValueError(f"{OWNER}: шаблон запроса разбит на токены не так, как его начало и конец по отдельности ({len(ids)} токенов)")
    return len(head), len(ids) - len(tail)


def encode(model: Any, batch: EncoderBatch, device: Any) -> EncodedPrompt:
    """One forward of `model` (the encoder of any build, already placed for it) on `device`.

    `text` is the raw output of the last decoder layer, without the system turn
    and without padding to a multiple. The slot mask comes from the same ids the
    model scatters image features into; a batch without pixels has no slot (a
    text build's config has no `image_token_id` to read).

    # Raises
    `ValueError` from `forward_raw_last_layer` (a model that is not
    `ENCODER_KEEP_LAYERS` deep), when the sequence does not start with a
    slot-free system turn, or when `batch.user_span` starts inside it.
    """
    import torch

    raw = forward_raw_last_layer(
        model,
        input_ids=batch.input_ids.to(device),
        attention_mask=batch.attention_mask.to(device),
        pixel_values=None if batch.pixel_values is None else batch.pixel_values.to(device),
        image_grid_thw=None if batch.image_grid_thw is None else batch.image_grid_thw.to(device),
        expected_layers=ENCODER_KEEP_LAYERS,
        owner=OWNER,
    )
    length = int(batch.input_ids.shape[1])
    slots = [False] * length if batch.pixel_values is None else (batch.input_ids[0] == int(model.config.image_token_id)).tolist()
    if len(slots) <= SYSTEM_TOKENS_DROPPED or any(slots[:SYSTEM_TOKENS_DROPPED]):
        raise ValueError(f"{OWNER}: последовательность из {len(slots)} токенов не начинается с системного блока из {SYSTEM_TOKENS_DROPPED} токенов")
    start, end = batch.user_span
    if not SYSTEM_TOKENS_DROPPED <= start <= end <= length:
        raise ValueError(f"{OWNER}: содержимое запроса {batch.user_span} вне последовательности {SYSTEM_TOKENS_DROPPED}..{length}")
    # `copy=True`: a slice would keep the dropped tokens alive, and a cached payload
    # must own its memory.
    text = raw[:, SYSTEM_TOKENS_DROPPED:].to(torch.bfloat16, copy=True)
    return EncodedPrompt(text=text, slot_mask=tuple(slots[SYSTEM_TOKENS_DROPPED:]), user_span=(start - SYSTEM_TOKENS_DROPPED, end - SYSTEM_TOKENS_DROPPED))


def _down_to_frame(side: int) -> int:
    """`side` rounded down to `FRAME_MULTIPLE`."""
    return side - side % FRAME_MULTIPLE


def extra_reference_size(width: int, height: int, region_pixels: int) -> tuple[int, int]:
    """`(width, height)` an extra reference of that size runs at (G3).

    At most `min(region_pixels, EXTRA_REFERENCE_MAX_PIXELS)` pixels, the aspect
    kept, both sides rounded down to `FRAME_MULTIPLE`, never upscaled. Integer
    arithmetic, so the run and the forecast cannot disagree by a rounding.

    # Raises
    `ValueError` for a non-positive argument, or a reference with a side that
    rounds down to nothing (upscaling it is what this rule forbids).
    """
    if min(width, height, region_pixels) < 1:
        raise ValueError(f"{OWNER}: неположительный размер референса {width}x{height} при области {region_pixels} пикселей")
    budget = min(region_pixels, EXTRA_REFERENCE_MAX_PIXELS)
    fitted_width, fitted_height = width, height
    if width * height > budget:
        # side' = side * sqrt(budget / (width * height)), both floored, so the
        # product stays within the budget.
        fitted_width = math.isqrt(width * budget // height)
        fitted_height = math.isqrt(height * budget // width)
    size = (_down_to_frame(fitted_width), _down_to_frame(fitted_height))
    if min(size) < FRAME_MULTIPLE:
        raise ValueError(f"{OWNER}: референс {width}x{height} слишком мал или вытянут: сторона меньше {FRAME_MULTIPLE} пикселей при бюджете {budget}")
    return size
