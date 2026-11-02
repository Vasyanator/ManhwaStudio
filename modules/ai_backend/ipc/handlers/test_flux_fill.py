"""
File: modules/ai_backend/ipc/handlers/test_flux_fill.py

Purpose:
Unit tests for the `inpaint.flux_fill` IPC handler
(`modules/ai_backend/ipc/handlers/flux_fill.py`), called directly with a fake
`AppState.flux_fill_inpaint` service (no torch, no weights, no network).

Coverage:
- `gguf_path` and `components_dir` are required, a missing or empty one is a
  `ValueError` naming it, and both reach the service verbatim;
- `quant` is gone from the response, `inpaint.flux_fill.status` from the registry;
- a set cancel event becomes the dispatcher's `Interrupted`;
- progress reaches the wire as a `generate` frame.
"""

from __future__ import annotations

import threading
from types import SimpleNamespace
from typing import Any, Callable

import pytest

from modules.ai_backend.ipc.protocol import ALL_METHODS, METHOD_INPAINT_FLUX_FILL
from modules.ai_backend.ipc.registry import HandlerContext, Interrupted, get_handler

IMAGE_PNG = b"\x89PNG-image"
MASK_PNG = b"MASK"
GGUF = "/m/flux/flux1-fill-dev-Q8_0.gguf"
COMPONENTS = "/m/flux/components"


class _FakeFluxService:
    """Stand-in for `AppState.flux_fill_inpaint` that records the call.

    `behaviour(progress_callback)` runs inside `inpaint_image_bytes` and may raise.
    """

    def __init__(self, behaviour: Callable[[Any], None] = lambda _cb: None) -> None:
        self._behaviour = behaviour
        self.kwargs: dict[str, Any] | None = None

    def inpaint_image_bytes(self, image_bytes: bytes, mask_bytes: bytes, **kwargs: Any) -> dict[str, Any]:
        self.kwargs = kwargs
        self._behaviour(kwargs["progress_callback"])
        return {"image_png": b"RESULT", "source_size": [1, 1], "device": "cpu", "mode": "inpaint"}


class _RecordingEmitter:
    """Collects the progress headers the handler emits."""

    def __init__(self) -> None:
        self.frames: list[dict[str, Any]] = []

    def emit(self, fields: dict[str, Any], blob: bytes) -> None:
        self.frames.append(dict(fields))


def _ctx(svc: _FakeFluxService, emitter: _RecordingEmitter | None = None) -> HandlerContext:
    ctx = HandlerContext(state=SimpleNamespace(flux_fill_inpaint=svc), events=None, get_health_snapshot=lambda: {})
    if emitter is not None:
        ctx.progress_emitter = emitter  # type: ignore[attr-defined]
    return ctx


def _header(**overrides: Any) -> dict[str, Any]:
    header = {"image_len": len(IMAGE_PNG), "mask_len": len(MASK_PNG), "gguf_path": GGUF, "components_dir": COMPONENTS, "params": {}}
    header.update(overrides)
    return header


def test_the_paths_reach_the_service_and_quant_leaves_the_response() -> None:
    svc = _FakeFluxService()

    fields, blob = get_handler(METHOD_INPAINT_FLUX_FILL)(_ctx(svc), _header(), IMAGE_PNG + MASK_PNG, threading.Event())

    assert svc.kwargs is not None
    assert (svc.kwargs["gguf_path"], svc.kwargs["components_dir"]) == (GGUF, COMPONENTS)
    assert fields == {"engine": "flux_fill", "source_size": [1, 1], "device": "cpu", "mode": "inpaint"}
    assert blob == b"RESULT"


@pytest.mark.parametrize("field", ["gguf_path", "components_dir"])
@pytest.mark.parametrize("value", [None, "", "   ", 7])
def test_a_missing_path_field_is_refused_naming_it(field: str, value: Any) -> None:
    svc = _FakeFluxService()

    with pytest.raises(ValueError, match=field):
        get_handler(METHOD_INPAINT_FLUX_FILL)(_ctx(svc), _header(**{field: value}), IMAGE_PNG + MASK_PNG, threading.Event())

    assert svc.kwargs is None


def test_the_status_method_is_gone() -> None:
    assert "inpaint.flux_fill.status" not in ALL_METHODS


def test_a_cancel_during_the_run_becomes_interrupted() -> None:
    cancel = threading.Event()

    def cancel_then_fail(_cb: Any) -> None:
        cancel.set()
        raise RuntimeError("the run failed after the cancel")

    with pytest.raises(Interrupted):
        get_handler(METHOD_INPAINT_FLUX_FILL)(_ctx(_FakeFluxService(cancel_then_fail)), _header(), IMAGE_PNG + MASK_PNG, cancel)


def test_a_cancel_before_the_start_never_reaches_the_service() -> None:
    svc = _FakeFluxService()
    cancel = threading.Event()
    cancel.set()

    with pytest.raises(Interrupted):
        get_handler(METHOD_INPAINT_FLUX_FILL)(_ctx(svc), _header(), IMAGE_PNG + MASK_PNG, cancel)

    assert svc.kwargs is None


def test_progress_travels_as_a_generate_frame() -> None:
    emitter = _RecordingEmitter()
    svc = _FakeFluxService(lambda cb: cb("generate", 3, 28, "Генерация"))

    get_handler(METHOD_INPAINT_FLUX_FILL)(_ctx(svc, emitter), _header(), IMAGE_PNG + MASK_PNG, threading.Event())

    assert emitter.frames == [{"phase": "generate", "step": 3, "total": 28, "label": "Генерация"}]
