"""
File: modules/ai_backend/inpaint/fibo2_edit/params.py

Purpose:
Typed run options and the request of one Fibo 2.0 Edit generation.

Key declarations:
- `Fibo2Options`: `edit_engine.run_options.EditOptions` under this model's name;
- `Fibo2Request`, `require_request()`.

Notes:
- Torch-free; PIL appears only as a type annotation.
- There is no native package layout for the DiT: every format, `bf16` included,
  is one file at a path the client sends (`edit_engine.formats.DitFile`).
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

from ..edit_engine.run_options import EditOptions, require_instruction, require_seed

if TYPE_CHECKING:
    from PIL.Image import Image


@dataclass(frozen=True)
class Fibo2Options(EditOptions):
    """The options of one Fibo run; the model adds nothing to `EditOptions`."""


@dataclass(frozen=True)
class Fibo2Request:
    """One generation: `instruction` over `image`, the RGB pixels BOTH encoders see.

    `image` already went through the mask rule (`region.grey_out`): the service
    knows no mask. The output has `image`'s size. `seed` draws the starting noise.
    """

    instruction: str
    image: Image
    seed: int


def require_request(request: Fibo2Request) -> None:
    """Refuse a request no run can take.

    # Raises
    `ValueError` for an empty instruction or a seed outside 0..2**64-1.
    """
    require_instruction(request.instruction)
    require_seed(request.seed)
