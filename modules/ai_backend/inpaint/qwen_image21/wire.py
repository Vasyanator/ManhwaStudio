"""
File: modules/ai_backend/inpaint/qwen_image21/wire.py

Purpose:
The ONE mapping of the `inpaint.qwen_image21` wire `params` (also read by `.status`
and by `large_models.profiles` with `model: "qwen_image21"`) onto the service's
typed options, and the region-size rule of the cleaning tab's region editor.
Torch-free.

Key declarations:
- `normalize_qwen21_params(params, *, require_prompt)` -> `EditWireParams`
  (a run and a forecast: every required field present);
- `normalize_qwen21_status_params(params)` -> `EditStatusParams` (the same checks
  on whatever was supplied: `.status` may be partial);
- `validate_region_size(width, height)`, `REGION_RULE` (mirrored by the Rust
  engine's `FrameConstraints`);
- `MAX_EXTRA_REFERENCES`, `FIELDS`.

Wire fields (`PROTOCOL.md`, Qwen section): `source_root` (the package root),
`dit_formats` (`[{id, path}]`, every id with an absolute path, `bf16` too),
`format` (one of the offered ids), `text_encoder_format` (`bf16` default, the
shards in `text_encoder/`; else one of `text_encoder_formats`),
`text_encoder_formats` (`[{id, path, vision_path}]`, GGUF only, both paths absolute;
`vision_path` required while either switch below is on), `prompt`, `seed`,
`vram_step`, `ram_step`, `encoder_on_cpu` (default `false`), `whole_region` (default
`false`), `region_to_encoder` and `references_to_encoder` (default `true` each: the
region, resp. every other image, goes to the encoder's vision tower as well as to
the AE; a references switch with no reference is off; both off encode the prompt
alone with the text build).

Notes:
- The readers of the whole object and the frame rule's checks are
  `edit_engine.wire_fields`'s, bound here to the owner string and `FIELDS`. Nothing
  here checks a file: presence is `.status`'s, the headers the service's (before the
  admission).
- 2 097 152 px (2 MP) and not the model's 2752x1536 preset: the VAE has no tiling, and
  stage 0 saw a 16.3 GB device allocation at 1536x1024, with no visible gain over 1024².
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from ..edit_engine.run_options import ENCODER_IMAGES_ALL
from ..edit_engine.wire_fields import ENCODER_IMAGE_FIELDS, EditStatusParams, EditWireParams, RegionRule, normalize_edit_params, normalize_edit_status_params
from .params import MAX_EXTRA_REFERENCES as MAX_EXTRA_REFERENCES
from .params import MODEL_NAME, Qwen21Options

#: Owner of every refusal of this module.
_OWNER = MODEL_NAME

#: Region frame rule (mirrored by the Rust engine's `FrameConstraints`). The area is 2 MP
#: because the VAE has no tiling: 1536x1024 already hit a 16.3 GB device allocation.
REGION_RULE = RegionRule(32, 128, 2_097_152, 4)

#: Every accepted `params` key.
FIELDS = frozenset({
    "source_root",
    "dit_formats",
    "format",
    "text_encoder_format",
    "text_encoder_formats",
    "prompt",
    "seed",
    "vram_step",
    "ram_step",
    "encoder_on_cpu",
    "whole_region",
    *ENCODER_IMAGE_FIELDS,
})


def normalize_qwen21_params(params: Mapping[str, Any] | None, *, require_prompt: bool) -> EditWireParams:
    """Validate a wire `params` object and fill in its defaults (`wire_fields.normalize_edit_params`).

    # Raises
    `ValueError` naming the field.
    """
    return normalize_edit_params(params, fields=FIELDS, owner=_OWNER, options_type=Qwen21Options, require_prompt=require_prompt, encoder_images_default=ENCODER_IMAGES_ALL, references=True)


def normalize_qwen21_status_params(params: Mapping[str, Any] | None) -> EditStatusParams:
    """The `.status` reading of `params` (`wire_fields.normalize_edit_status_params`).

    # Raises
    `ValueError` naming the field.
    """
    return normalize_edit_status_params(params, fields=FIELDS, owner=_OWNER, encoder_images_default=ENCODER_IMAGES_ALL, references=True)


def validate_region_size(width: int, height: int) -> None:
    """Refuse a region the Qwen region editor cannot take unchanged.

    # Raises
    `ValueError` with the numbers when a side is not a multiple of 32 or below 128,
    the area exceeds 2 097 152 pixels, or the aspect exceeds 4:1.
    """
    REGION_RULE.validate(width, height, owner=_OWNER)
