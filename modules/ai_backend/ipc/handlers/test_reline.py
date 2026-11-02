"""
File: modules/ai_backend/ipc/handlers/test_reline.py

Unit tests for the reline IPC handler group
(modules/ai_backend/ipc/handlers/reline.py).

Covered:
    reline.models  — removed: not a method any more.
    reline.process — parses image_path/output_path/params from header,
                     calls process_image_file(), returns result dict verbatim,
                     empty blob.
    model_path     — an enabled upscale without one is refused by the real
                     service through the handler.
    cancel         — a cancel before start or a service error raised while the
                     event is set becomes ``Interrupted``.

Service calls are mocked unless a test says otherwise; no torch or real models
are needed.
"""

from __future__ import annotations

import threading
from types import SimpleNamespace
from unittest.mock import MagicMock

import pytest

from modules.ai_backend.ipc.handlers import reline as reline_mod
from modules.ai_backend.ipc.protocol import ALL_METHODS, METHOD_RELINE_PROCESS
from modules.ai_backend.ipc.registry import HandlerContext, Interrupted, METHOD_HANDLERS
from modules.ai_backend.reline.service import RelineService


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

def _make_ctx(reline_service=None):
    state = SimpleNamespace(reline=reline_service or MagicMock())
    return HandlerContext(
        state=state,
        events=MagicMock(),
        get_health_snapshot=lambda: {},
    )


def _call(handler_fn, ctx, header, blob=b""):
    return handler_fn(ctx, header, blob, threading.Event())


# ---------------------------------------------------------------------------
# Registration
# ---------------------------------------------------------------------------

def test_reline_models_is_gone():
    assert "reline.models" not in ALL_METHODS
    assert "reline.models" not in METHOD_HANDLERS


def test_reline_process_is_registered():
    assert METHOD_RELINE_PROCESS in METHOD_HANDLERS


# ---------------------------------------------------------------------------
# reline.process
# ---------------------------------------------------------------------------

_PROCESS_RESULT = {"ok": True, "output": "/tmp/out.png", "elapsed_ms": 123}


class TestRelineProcess:
    def _svc(self, result=None):
        svc = MagicMock()
        svc.process_image_file.return_value = result or dict(_PROCESS_RESULT)
        return svc

    def test_calls_process_image_file_with_required_args(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png", "output_path": "/out/page.png", "params": {}}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert svc.process_image_file.call_count == 1
        assert kwargs["image_path"] == "/in/page.png"
        assert kwargs["output_path"] == "/out/page.png"
        assert kwargs["params"] == {}

    def test_output_path_none_when_absent(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png"}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("output_path") is None

    def test_output_path_none_when_null(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png", "output_path": None}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("output_path") is None

    def test_output_path_none_when_empty_string(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png", "output_path": "  "}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("output_path") is None

    def test_result_dict_passed_through_verbatim(self):
        custom_result = {"ok": True, "some_extra_key": 42, "output": "/out/x.png"}
        svc = self._svc(custom_result)
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png"}

        resp, blob = _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        assert resp == custom_result
        assert blob == b""

    def test_params_default_to_empty_dict(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png"}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("params") == {}

    def test_params_none_treated_as_empty_dict(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png", "params": None}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("params") == {}

    def test_params_forwarded(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        params = {"upscale": {"enabled": False}, "sharp": 0.5}
        header = {"image_path": "/in/page.png", "params": params}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("params") == params

    def test_image_path_whitespace_stripped(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "  /in/page.png  "}

        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        _, kwargs = svc.process_image_file.call_args
        assert kwargs.get("image_path") == "/in/page.png"

    def test_missing_image_path_raises_value_error(self):
        svc = self._svc()
        ctx = _make_ctx(svc)

        with pytest.raises(ValueError, match="image_path"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, {})

    def test_empty_image_path_raises_value_error(self):
        svc = self._svc()
        ctx = _make_ctx(svc)

        with pytest.raises(ValueError, match="image_path"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, {"image_path": "   "})

    def test_non_string_image_path_raises_value_error(self):
        svc = self._svc()
        ctx = _make_ctx(svc)

        with pytest.raises(ValueError, match="image_path"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, {"image_path": 123})

    def test_non_string_output_path_raises_value_error(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png", "output_path": 42}

        with pytest.raises(ValueError, match="output_path"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

    def test_non_dict_params_raises_value_error(self):
        svc = self._svc()
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png", "params": "bad"}

        with pytest.raises(ValueError, match="params"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

    def test_service_file_not_found_propagates_as_file_not_found_error(self):
        # FileNotFoundError must propagate as-is (not wrapped in ValueError) so
        # callers and the dispatcher can distinguish it from a validation failure.
        svc = MagicMock()
        svc.process_image_file.side_effect = FileNotFoundError("no such file")
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/missing.png"}

        with pytest.raises(FileNotFoundError, match="no such file"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

    def test_service_value_error_re_raised(self):
        svc = MagicMock()
        svc.process_image_file.side_effect = ValueError("bad params")
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png"}

        with pytest.raises(ValueError, match="bad params"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

    def test_service_runtime_error_re_raised(self):
        svc = MagicMock()
        svc.process_image_file.side_effect = RuntimeError("gpu oom")
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png"}

        with pytest.raises(RuntimeError, match="gpu oom"):
            _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

    def test_response_blob_is_always_empty(self):
        svc = self._svc({"ok": True})
        ctx = _make_ctx(svc)
        header = {"image_path": "/in/page.png"}

        _, blob = _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)

        assert blob == b""


# ---------------------------------------------------------------------------
# model_path
# ---------------------------------------------------------------------------

def test_an_upscale_without_a_model_path_is_refused(tmp_path):
    # The real service: the field is required when upscaling, and nothing downloads.
    image = tmp_path / "in.png"
    image.write_bytes(b"not read")
    ctx = _make_ctx(RelineService())
    header = {"image_path": str(image), "output_path": str(tmp_path / "out.png"), "params": {"upscale": {"enabled": True, "model_name": "2x_model"}}}

    with pytest.raises(ValueError, match="upscale.model_path"):
        _call(METHOD_HANDLERS[METHOD_RELINE_PROCESS], ctx, header)


# ---------------------------------------------------------------------------
# cancel
# ---------------------------------------------------------------------------

_PROCESS_HEADER = {"image_path": "/in/page.png"}


def test_cancel_before_start_never_reaches_the_service():
    svc = MagicMock()
    cancel = threading.Event()
    cancel.set()

    with pytest.raises(Interrupted):
        METHOD_HANDLERS[METHOD_RELINE_PROCESS](_make_ctx(svc), _PROCESS_HEADER, b"", cancel)

    svc.process_image_file.assert_not_called()


def test_a_service_error_raised_while_cancelled_is_interrupted():
    svc = MagicMock()
    cancel = threading.Event()

    def run(**_kwargs):
        cancel.set()
        raise RuntimeError("the pipeline failed after the cancel")

    svc.process_image_file.side_effect = run

    with pytest.raises(Interrupted):
        METHOD_HANDLERS[METHOD_RELINE_PROCESS](_make_ctx(svc), _PROCESS_HEADER, b"", cancel)
