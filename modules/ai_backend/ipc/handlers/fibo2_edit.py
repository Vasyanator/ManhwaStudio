"""
File: modules/ai_backend/ipc/handlers/fibo2_edit.py

Methods hosted here (protocol v27, `PROTOCOL.md` "Fibo 2.0 Edit Turbo"):
    inpaint.fibo2_edit        — Fibo 2.0 Edit region editing, streaming, mid-run cancel.
    inpaint.fibo2_edit.status — package files per format + the service health.
    inpaint.fibo2_edit.unload — drop every idle Fibo handle.
The package is downloaded by the application's model catalog (Rust).

Blob convention of `inpaint.fibo2_edit`: request blob = region_png ++ mask_png
(`reference_lens` must be empty; a reference is a request error naming it). The
response blob is the RAW generated region as an RGB PNG, the header `seed`, `steps`,
`width`, `height`, `text_tokens`, `applied` and the step keys
(`region.edit_region_bytes`).

All three are `edit_engine.register_edit_engine`'s. The service is
`ctx.state.fibo2_edit` (`Fibo2EditService`); the mask rule lives in
`inpaint/fibo2_edit/region.py`. Torch-free at import.
"""

from __future__ import annotations

from typing import Any

from ..protocol import METHOD_INPAINT_FIBO2_EDIT, METHOD_INPAINT_FIBO2_EDIT_STATUS, METHOD_INPAINT_FIBO2_EDIT_UNLOAD
from .edit_engine import register_edit_engine

#: Most user references a request may carry (`inpaint.fibo2_edit.wire.MAX_EXTRA_REFERENCES`,
#: mirrored here so this layer stays import-free; `test_fibo2_edit` guards the mirror).
MAX_REFERENCES = 0


def _edit_region(service: Any, image_png: bytes, mask_png: bytes, references: list[bytes], params: dict[str, Any], **streaming: Any) -> dict[str, Any]:
    """`region.edit_region_bytes`, imported on call so this module stays torch-free."""
    from ...inpaint.fibo2_edit import region

    return region.edit_region_bytes(service, image_png, mask_png, references, params, **streaming)


def _canceled() -> type[Exception]:
    """`Fibo2Canceled`, imported on call so this module stays torch-free."""
    from ...inpaint.fibo2_edit.service import Fibo2Canceled

    return Fibo2Canceled


register_edit_engine(
    run_method=METHOD_INPAINT_FIBO2_EDIT,
    status_method=METHOD_INPAINT_FIBO2_EDIT_STATUS,
    unload_method=METHOD_INPAINT_FIBO2_EDIT_UNLOAD,
    service_of=lambda ctx: ctx.state.fibo2_edit,
    edit_region=_edit_region,
    canceled=_canceled,
    max_references=MAX_REFERENCES,
)
