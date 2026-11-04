"""
File: modules/ai_backend/ipc/handlers/edit_engine.py

Purpose:
The three methods every two-handle region-edit model has: the streaming run with
a mid-run cancel, `.status` and `.unload`. Registers nothing at import and is not
a group, so `__init__.py` does not import it: a group calls `register_edit_engine`
once with its method names.

The group stays torch-free at import by passing `edit_region` and `canceled` as
functions that import the model package when called.

Cancellation is observed INSIDE the run (`cancel_event.is_set` is the region
editor's `should_cancel`); the model's cancel exception becomes `Interrupted`.

Every admitted run also streams ONE memory-record frame
(`streaming.memory_report_forwarder`, `PROTOCOL.md` §5.10), before the
terminal frame, on success, failure and cancel alike.
"""

from __future__ import annotations

import threading
import traceback
from collections.abc import Callable
from typing import Any

from ..registry import HandlerContext, Interrupted, register
from .region_blob import split_region_blob
from .streaming import memory_report_forwarder, progress_forwarder, require_params


def register_edit_engine(
    *,
    run_method: str,
    status_method: str,
    unload_method: str,
    service_of: Callable[[HandlerContext], Any],
    edit_region: Callable[..., dict[str, Any]],
    canceled: Callable[[], type[Exception]],
    max_references: int,
) -> None:
    """Register `run_method`, `status_method` and `unload_method` over the service `service_of(ctx)`.

    `edit_region(service, image_png, mask_png, references, params, *,
    progress_callback, should_cancel, memory_report)` runs one region and
    answers the header fields plus `image_png` (`memory_report`: the run's
    memory-record sink, `streaming.memory_report_forwarder`); `canceled()` returns the model's cancel exception;
    `max_references` caps the request's `reference_lens`.
    """

    def handle_run(ctx: HandlerContext, header: dict[str, Any], blob: bytes, cancel_event: threading.Event) -> tuple[dict[str, Any], bytes]:
        """Edit one region; readable refusals reach the user verbatim, a cancel is `Interrupted`."""
        canceled_type = canceled()
        if cancel_event.is_set():
            raise Interrupted(f"{run_method} canceled before start.")
        image_png, mask_png, references = split_region_blob(header, blob, method=run_method, max_references=max_references)
        params = require_params(header)
        try:
            result = edit_region(
                service_of(ctx),
                image_png,
                mask_png,
                references,
                params,
                progress_callback=progress_forwarder(ctx, run_method),
                should_cancel=cancel_event.is_set,
                memory_report=memory_report_forwarder(ctx, run_method),
            )
        except canceled_type:
            raise Interrupted(f"{run_method} canceled.") from None
        except (ValueError, FileNotFoundError):
            raise
        except Exception:  # noqa: BLE001 - logged with the traceback, then re-raised
            if cancel_event.is_set():
                raise Interrupted(f"{run_method} canceled.") from None
            traceback.print_exc()
            raise
        image = result.pop("image_png")
        return {"image_len": len(image), **result}, image

    def handle_status(ctx: HandlerContext, header: dict[str, Any], blob: bytes, cancel_event: threading.Event) -> tuple[dict[str, Any], bytes]:
        """The service's `status(params)`: file checks only, never a load."""
        return dict(service_of(ctx).status(require_params(header))), b""

    def handle_unload(ctx: HandlerContext, header: dict[str, Any], blob: bytes, cancel_event: threading.Event) -> tuple[dict[str, Any], bytes]:
        """`{unloaded}`: whether any idle handle of the model held weights."""
        return {"unloaded": bool(service_of(ctx).unload())}, b""

    register(run_method, handle_run)
    register(status_method, handle_status)
    register(unload_method, handle_unload)
