"""
File: modules/ai_backend/ipc/handlers/flux3_klein.py

Methods hosted here (protocol v15, `PROTOCOL.md` "FLUX.3 klein"):
    inpaint.flux3_klein        — FLUX.3 klein region editing, streaming, mid-run cancel.
    inpaint.flux3_klein.status — package files per format, the prompt-cache keys + the service health.
    inpaint.flux3_klein.unload — drop every idle FLUX.3 handle.
    inpaint.flux3_klein.prompt_cache.build  — save the caption as a named preset of the FLUX.3 library (TEXT mode; encodes when needed), streaming.
    inpaint.flux3_klein.prompt_cache.list   — the presets of the FLUX.3 library.
    inpaint.flux3_klein.prompt_cache.export — copy an entry (by file) to any `.msprompt` path.
    inpaint.flux3_klein.prompt_cache.import — copy a v2 `.msprompt` file of the FLUX.3 library into it.
The package is downloaded by the application's model catalog (Rust); the
former `inpaint.flux3_klein.download.*` methods are gone since v24 and the
dispatcher answers them as unknown methods.

Blob convention of `inpaint.flux3_klein`:
    request blob = region_png ++ mask_png ++ reference_png_0 ++ ... ++ reference_png_{n-1}
                   (split via image_len / mask_len / reference_lens, n <= 9)
The lengths must sum to the blob length exactly; a reference length of 0 is a
request error. The mask travels for validation only. The response blob is the
RAW generated region as an RGB PNG, with no colour match and no composite (the
client post-processes it, protocol 17; its length repeated as `image_len`); the header carries `seed`, `steps`, `width`, `height`,
`text_tokens`, `applied` and the step keys (`region.edit_region_bytes`).

Streaming: `progress{id}` frames through the request's `ProgressEmitter`
(`streaming.progress_forwarder`) with `phase` `load` / `generate`,
`step`, `total`, `label` and a stable `stage` id; a run's
checkpoint reads add the byte level `file_step` / `file_total` / `file_label` /
`file_component` (`ipc/PROTOCOL.md`, FLUX.3 streaming detail).

Cancellation is observed INSIDE the run (every phase begin and every denoise
step: `Flux3Canceled` -> `Interrupted`).

The four `.prompt_cache.*` methods run the bodies shared with every model
library (`prompt_cache_handlers.py`); the build goes through
`region.build_prompt_cache` (`_RegionPromptBuild`), so its frames are the run's
(`stage` `prepare` / `encoder_load` / `encode` / `encoder_release`) and its
cancel is checked at every phase begin as well as around the call.

The run, `.status` and `.unload` are `edit_engine.register_edit_engine`'s, shared
with the other two-handle region-edit models.

The service is `ctx.state.flux3_klein` (`Flux3KleinService`); the run's
region semantics live in `inpaint/flux3_klein/region.py`. Torch-free at import.
"""

from __future__ import annotations

import threading
from typing import Any

from ..protocol import (
    METHOD_INPAINT_FLUX3_KLEIN,
    METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD,
    METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT,
    METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT,
    METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST,
    METHOD_INPAINT_FLUX3_KLEIN_STATUS,
    METHOD_INPAINT_FLUX3_KLEIN_UNLOAD,
)
from ..registry import HandlerContext, register
from .edit_engine import register_edit_engine
from .prompt_cache_handlers import handle_build, handle_export, handle_import, handle_list

#: Most user references a request may carry (`inpaint.flux3_klein.wire.MAX_EXTRA_REFERENCES`,
#: mirrored here so this layer stays import-free; `test_flux3_klein` guards the mirror).
MAX_REFERENCES = 9


def _edit_region(service: Any, image_png: bytes, mask_png: bytes, references: list[bytes], params: dict[str, Any], **streaming: Any) -> dict[str, Any]:
    """`region.edit_region_bytes`, imported on call so this module stays torch-free."""
    from ...inpaint.flux3_klein import region

    return region.edit_region_bytes(service, image_png, mask_png, references, params, **streaming)


def _canceled() -> type[Exception]:
    """`Flux3Canceled`, imported on call so this module stays torch-free."""
    from ...inpaint.flux3_klein.service import Flux3Canceled

    return Flux3Canceled


register_edit_engine(
    run_method=METHOD_INPAINT_FLUX3_KLEIN,
    status_method=METHOD_INPAINT_FLUX3_KLEIN_STATUS,
    unload_method=METHOD_INPAINT_FLUX3_KLEIN_UNLOAD,
    service_of=lambda ctx: ctx.state.flux3_klein,
    edit_region=_edit_region,
    canceled=_canceled,
    max_references=MAX_REFERENCES,
)


# ---------------------------------------------------------------------------
# Prompt-cache library (bodies shared with every model library:
# `prompt_cache_handlers`; the cancel and error texts name the method)
# ---------------------------------------------------------------------------
class _RegionPromptBuild:
    """The `prompt_cache_build(params, *, name, progress_callback)` shape `handle_build` calls, over `region.build_prompt_cache`.

    It adds the run's frame builder (stages, disk-read frames) and the
    in-call cancel check (`Flux3Canceled` at a phase begin, which
    `handle_build` answers as `Interrupted` because `cancel_event` is set).
    """

    def __init__(self, service: Any, cancel_event: threading.Event) -> None:
        self._service = service
        self._cancel_event = cancel_event

    def prompt_cache_build(self, params: dict[str, Any], *, name: str | None, progress_callback: Any) -> dict[str, Any]:
        from ...inpaint.flux3_klein import region

        return region.build_prompt_cache(self._service, params, name=name, progress_callback=progress_callback, should_cancel=self._cancel_event.is_set)


def _handle_prompt_cache_build(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """Save the caption as a named preset of the FLUX.3 library (`prompt_cache_handlers.handle_build`); only the encoder stages stream."""
    service = _RegionPromptBuild(ctx.state.flux3_klein, cancel_event)
    return handle_build(ctx, header, cancel_event, service=service, method=METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD)


register(METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD, _handle_prompt_cache_build)


def _handle_prompt_cache_list(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """List the presets of the library named in `params.prompt_library` (`prompt_cache_handlers.handle_list`)."""
    return handle_list(ctx, header, cancel_event, service=ctx.state.flux3_klein, method=METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST)


register(METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST, _handle_prompt_cache_list)


def _handle_prompt_cache_export(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """Copy the library entry `file` to the `.msprompt` path in `path` (`prompt_cache_handlers.handle_export`)."""
    return handle_export(ctx, header, cancel_event, service=ctx.state.flux3_klein, method=METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT)


register(METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT, _handle_prompt_cache_export)


def _handle_prompt_cache_import(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """Copy a v2 `.msprompt` file of the FLUX.3 library into it (`prompt_cache_handlers.handle_import`)."""
    return handle_import(ctx, header, cancel_event, service=ctx.state.flux3_klein, method=METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT)


register(METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT, _handle_prompt_cache_import)
