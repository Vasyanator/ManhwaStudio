"""
File: modules/ai_backend/inpaint/qwen_image21/params.py

Purpose:
Typed run options and the request of one Qwen Image 2.1 Turbo generation.

Key declarations:
- `MODEL_NAME`, `DIT_OWNER`, `MAX_EXTRA_REFERENCES`;
- `Qwen21Options`: `edit_engine.run_options.EditOptions` plus the KV cache switch;
- `Qwen21Request`, `require_request()`.

Notes:
- Torch-free; PIL appears only as a type annotation.
- `kv_cache` is no wire field: it is on, and only the memory path turns it off
  (`large_model.without_kv_cache`, `MODULE_README.md` "KV cache").
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

from ..edit_engine.run_options import EditOptions, require_instruction, require_seed

if TYPE_CHECKING:
    from PIL.Image import Image

#: Display name in refusals, log lines and the two-handle rule's records.
MODEL_NAME = "Qwen Image 2.1"

#: The DiT's refusal owner (`dit._OWNER`, which needs torch; `test_large_model` guards the mirror).
DIT_OWNER = f"{MODEL_NAME} DiT"

#: User references a run takes after the region.
MAX_EXTRA_REFERENCES = 9


@dataclass(frozen=True)
class Qwen21Options(EditOptions):
    """The options of one Qwen run: `EditOptions` and `kv_cache`, whether the denoise keeps the prefix K/V.

    # Raises
    `ValueError` (construction) as `EditOptions`, also for a non-bool `kv_cache`.
    """

    kv_cache: bool = True

    def __post_init__(self) -> None:
        super().__post_init__()
        if not isinstance(self.kv_cache, bool):
            raise ValueError(f"kv_cache должен быть логическим значением, а не {self.kv_cache!r}")


@dataclass(frozen=True)
class Qwen21Request:
    """One generation: `instruction` over `image` (the region, RGB) with `references` (RGB, any size), which follow it as `<image2>` and up.

    The output has `image`'s size, the mask is not a model input. `seed` draws the
    starting noise.
    """

    instruction: str
    image: Image
    seed: int
    references: tuple[Image, ...] = ()


def require_request(request: Qwen21Request) -> None:
    """Refuse a request no run can take.

    # Raises
    `ValueError` for an empty instruction, a seed outside 0..2**64-1 or more than
    `MAX_EXTRA_REFERENCES` references.
    """
    require_instruction(request.instruction)
    require_seed(request.seed)
    if len(request.references) > MAX_EXTRA_REFERENCES:
        raise ValueError(f"{MODEL_NAME}: слишком много референсов: {len(request.references)}, максимум {MAX_EXTRA_REFERENCES}")
