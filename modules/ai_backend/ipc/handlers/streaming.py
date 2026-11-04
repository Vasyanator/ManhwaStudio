"""
File: modules/ai_backend/ipc/handlers/streaming.py

Purpose:
Request-reading and progress-streaming helpers shared by the handler groups of
the region editors (`flux2_klein.py`, `edit_engine.py`). Registers NO method:
it is a helper module, not a handler group, so `__init__.py` does not import it.

Key functions:
- `require_segment_len()` — one blob-segment length field (strict, non-negative);
- `require_params()` — the `params` object (`null` / absent = `{}`);
- `progress_forwarder()` — the request's `ProgressEmitter` as a service
  `progress_callback` (`{phase, step, total, label}` plus the optional
  `file_step` / `file_total` / `file_label` / `file_component` and `stage`; a dead peer never
  aborts the work, the first failure is logged once);
- `memory_report_forwarder()` — the request's `ProgressEmitter` as the run's
  memory-record sink (`run_report.MemoryReportSink`): one `progress` frame
  `{memory_report: <record>}` with no counters (`PROTOCOL.md` §3.2, §5.10),
  emitted by the service before it returns or raises, so it always precedes
  the terminal frame; same dead-peer rule.
"""

from __future__ import annotations

import logging
from typing import Any

from ...runtime.large_models.run_report import MemoryReportSink
from ..registry import HandlerContext

log = logging.getLogger(__name__)

#: The `HandlerContext` attribute the dispatcher sets for a streaming method.
PROGRESS_EMITTER_ATTR = "progress_emitter"


def require_segment_len(header: dict[str, Any], field: str, *, optional: bool) -> int:
    """Read one blob-segment length; an absent OPTIONAL field reads as 0."""
    value = header.get(field)
    if value is None and optional:
        return 0
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ValueError(f"Field '{field}' must be a non-negative integer.")
    return value


def require_params(header: dict[str, Any]) -> dict[str, Any]:
    """Read the `params` object; `null`/absent means an empty object."""
    params_raw = header.get("params", {})
    if params_raw is None:
        params_raw = {}
    if not isinstance(params_raw, dict):
        raise ValueError("Field 'params' must be an object.")
    return params_raw


def progress_forwarder(ctx: HandlerContext, method: str) -> "Any":
    """Bind the request's `ProgressEmitter` into a service `progress_callback` for `method`.

    Shared by every streaming method of the FLUX handler groups (generation,
    `component_action`, `prompt_cache.build`): all stream the same
    `{phase, step, total, label}` frame with an empty blob. A dead peer must never abort the work (a run
    outlives one client connection), so an emit failure never reaches
    the service: the FIRST one of the request is logged at WARNING with the
    method and the frame (later frames are still attempted; their failures are
    not logged again). A disconnect therefore does not cancel a FLUX.2 run;
    the `cancel` frame is observed only before the service call and after it
    returns (mid-run cancellation is a separate, future feature).

    The `file_*` keyword-only arguments are a SECOND, per-file progress level and
    are additive: `step`/`total` keep meaning the OVERALL level, so a single-level
    consumer stays correct, and a caller that passes four positional arguments
    emits exactly the four-field frame. A field left `None` is omitted from the
    frame; a consumer that does not know the three ignores them. `stage` is
    likewise optional: a stable machine id of the step (FLUX.3 klein's
    `region.progress_stages()`) the client localizes, omitted when `None`.
    `file_component` (v21, optional) names WHICH component a load-phase byte
    level reads (FLUX.2 klein: `"transformer"` / `"text_encoder"`; absent
    means the transformer to the client), omitted when `None`.
    """
    emitter = getattr(ctx, PROGRESS_EMITTER_ATTR, None)
    failed = False

    def on_progress(
        phase: str,
        step: int,
        total: int,
        label: str,
        *,
        file_step: int | None = None,
        file_total: int | None = None,
        file_label: str | None = None,
        file_component: str | None = None,
        stage: str | None = None,
    ) -> None:
        if emitter is None:
            return
        fields: dict[str, Any] = {
            "phase": str(phase),
            "step": int(step),
            "total": int(total),
            "label": str(label),
        }
        if file_step is not None:
            fields["file_step"] = int(file_step)
        if file_total is not None:
            fields["file_total"] = int(file_total)
        if file_label is not None:
            fields["file_label"] = str(file_label)
        if file_component is not None:
            fields["file_component"] = str(file_component)
        if stage is not None:
            fields["stage"] = str(stage)
        nonlocal failed
        try:
            emitter.emit(fields, b"")
        except Exception as exc:  # noqa: BLE001 - a write failure means the peer is gone; the work goes on (docstring)
            if not failed:
                failed = True
                log.warning("%s: progress frame not delivered (%s: %s), phase=%s step=%s/%s; the work continues, later failures of this request are not logged again", method, type(exc).__name__, exc, fields["phase"], fields["step"], fields["total"])

    return on_progress


#: The frame-header key of a memory-record frame (`PROTOCOL.md` §3.2).
MEMORY_REPORT_KEY = "memory_report"


def memory_report_forwarder(ctx: HandlerContext, method: str) -> MemoryReportSink:
    """Bind the request's `ProgressEmitter` into the run's memory-record sink for `method`.

    The record goes out as ONE `progress` frame whose header carries
    `memory_report` and none of `phase` / `step` / `total` / `label` (the
    client routes it to its memory log, never to a progress bar), with an
    empty blob. The service emits it inside the run, before it returns or
    re-raises, so on this handler thread it always precedes the terminal
    frame. A dead peer never aborts the work: an emit failure is logged at
    WARNING with the method and swallowed. Without an emitter (a
    non-streaming call) the record is dropped.
    """
    emitter = getattr(ctx, PROGRESS_EMITTER_ATTR, None)

    def emit(record: dict[str, Any]) -> None:
        if emitter is None:
            return
        try:
            emitter.emit({MEMORY_REPORT_KEY: record}, b"")
        except Exception as exc:  # noqa: BLE001 - a write failure means the peer is gone; the work goes on (docstring)
            log.warning("%s: memory record frame not delivered (%s: %s); the work continues", method, type(exc).__name__, exc)

    return MemoryReportSink(method=method, emit=emit)
