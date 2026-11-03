"""
File: modules/ai_backend/inpaint/fibo2_edit/wire.py

Purpose:
The ONE mapping of the `inpaint.fibo2_edit` wire `params` (also read by `.status`
and by `large_models.profiles` with `model: "fibo2_edit"`) onto the service's typed
options, and the region-size rule of the cleaning tab's region editor. Torch-free.

Key declarations:
- `normalize_fibo2_params(params, *, require_prompt)` -> `EditWireParams`
  (a run and a forecast: every required field present);
- `normalize_fibo2_status_params(params)` -> `EditStatusParams` (the same checks
  on whatever was supplied: `.status` may be partial);
- `validate_region_size(width, height)`, `REGION_RULE` (mirrored by the Rust
  engine's `FrameConstraints`);
- `MAX_EXTRA_REFERENCES`, `FIELDS`.

Wire fields (`PROTOCOL.md`, Fibo section): `source_root` (the package root),
`dit_formats` (`[{id, path}]`, every id with an absolute path, `bf16` too),
`format` (one of the offered ids), `text_encoder_format` (`bf16` default, the
shards in `text_encoder/`; else one of `text_encoder_formats`),
`text_encoder_formats` (`[{id, path, vision_path}]`, GGUF only, both paths absolute;
`vision_path` required while `region_to_encoder` is on), `prompt`, `seed`,
`vram_step`, `ram_step`, `encoder_on_cpu` (default `false`), `whole_region` (default
`false`), `region_to_encoder` (default `true`: the region goes to the encoder's
vision tower as well as to the AE; `false` encodes the prompt alone with the text
build). The model takes no reference, so `references_to_encoder` is no field.

Notes:
- The readers of the whole object and the frame rule's checks are
  `edit_engine.wire_fields`'s, bound here to the owner string and `FIELDS`. Nothing
  here checks a file: presence is `.status`'s, the headers the service's (before the
  admission).
- The mirror of the frame rule is provisional, `dev-docs/fibo_qwen_image/`
  G4: no hard limit exists, 2 MP is a ceiling around the training size.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from ..edit_engine.run_options import ENCODER_IMAGES_ALL
from ..edit_engine.wire_fields import REGION_TO_ENCODER, EditStatusParams, EditWireParams, RegionRule, normalize_edit_params, normalize_edit_status_params
from .config import MODEL_NAME
from .params import Fibo2Options

#: Owner of every refusal of this module.
_OWNER = MODEL_NAME

#: One run is one image: the region. A reference is a request error.
MAX_EXTRA_REFERENCES = 0

#: Region frame rule (mirrored by the Rust engine's `FrameConstraints`).
REGION_RULE = RegionRule(16, 128, 2_097_152, 4)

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
    REGION_TO_ENCODER,
})


def normalize_fibo2_params(params: Mapping[str, Any] | None, *, require_prompt: bool) -> EditWireParams:
    """Validate a wire `params` object and fill in its defaults (`wire_fields.normalize_edit_params`).

    # Raises
    `ValueError` naming the field.
    """
    return normalize_edit_params(params, fields=FIELDS, owner=_OWNER, options_type=Fibo2Options, require_prompt=require_prompt, encoder_images_default=ENCODER_IMAGES_ALL, references=False)


def normalize_fibo2_status_params(params: Mapping[str, Any] | None) -> EditStatusParams:
    """The `.status` reading of `params` (`wire_fields.normalize_edit_status_params`).

    # Raises
    `ValueError` naming the field.
    """
    return normalize_edit_status_params(params, fields=FIELDS, owner=_OWNER, encoder_images_default=ENCODER_IMAGES_ALL, references=False)


def validate_region_size(width: int, height: int) -> None:
    """Refuse a region the Fibo region editor cannot take unchanged.

    # Raises
    `ValueError` with the numbers when a side is not a multiple of 16 or below 128,
    the area exceeds 2 MP (2 097 152 pixels), or the aspect exceeds 4:1.
    """
    REGION_RULE.validate(width, height, owner=_OWNER)
