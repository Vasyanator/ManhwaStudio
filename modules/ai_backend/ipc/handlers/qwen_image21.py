"""
File: modules/ai_backend/ipc/handlers/qwen_image21.py

Methods hosted here (protocol v27, `PROTOCOL.md` "Qwen Image 2.1 Turbo"):
    inpaint.qwen_image21        — Qwen Image 2.1 region editing, streaming, mid-run cancel.
    inpaint.qwen_image21.status — package files per format + the service health.
    inpaint.qwen_image21.unload — drop every idle Qwen handle.
The package is downloaded by the application's model catalog (Rust).

Blob convention of `inpaint.qwen_image21`: request blob = region_png ++ mask_png ++
reference PNGs (`reference_lens`, 0..9 entries). The response blob is the RAW
generated region as an RGB PNG, the header `seed`, `steps`, `width`, `height`,
`text_tokens`, `applied` and the step keys (`region.edit_region_bytes`).

All three are `edit_engine.register_edit_engine`'s. The service is
`ctx.state.qwen_image21` (`Qwen21EditService`). Torch-free at import.
"""

from __future__ import annotations

from typing import Any

from ..protocol import METHOD_INPAINT_QWEN_IMAGE21, METHOD_INPAINT_QWEN_IMAGE21_STATUS, METHOD_INPAINT_QWEN_IMAGE21_UNLOAD
from .edit_engine import register_edit_engine

#: Most user references a request may carry (`inpaint.qwen_image21.wire.MAX_EXTRA_REFERENCES`,
#: mirrored here so this layer stays import-free; `test_qwen_image21` guards the mirror).
MAX_REFERENCES = 9


def _edit_region(service: Any, image_png: bytes, mask_png: bytes, references: list[bytes], params: dict[str, Any], **streaming: Any) -> dict[str, Any]:
    """`region.edit_region_bytes`, imported on call so this module stays torch-free."""
    from ...inpaint.qwen_image21 import region

    return region.edit_region_bytes(service, image_png, mask_png, references, params, **streaming)


def _canceled() -> type[Exception]:
    """`Qwen21Canceled`, imported on call so this module stays torch-free."""
    from ...inpaint.qwen_image21.service import Qwen21Canceled

    return Qwen21Canceled


register_edit_engine(
    run_method=METHOD_INPAINT_QWEN_IMAGE21,
    status_method=METHOD_INPAINT_QWEN_IMAGE21_STATUS,
    unload_method=METHOD_INPAINT_QWEN_IMAGE21_UNLOAD,
    service_of=lambda ctx: ctx.state.qwen_image21,
    edit_region=_edit_region,
    canceled=_canceled,
    max_references=MAX_REFERENCES,
)
