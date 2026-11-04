"""
File: modules/ai_backend/ipc/handlers/test_edit_engine.py

Purpose:
Unit tests for `edit_engine.py` and `region_blob.py` with a stand-in model: method
names reach the refusals and cancel texts, the blob split, the run / status /
unload bodies, the memory-record frame (named by the method, before the
terminal on success, refusal and cancel). FLUX.3's refusal texts are pinned by
`inpaint/flux3_klein/test_refactor_goldens.py`.
"""

from __future__ import annotations

import threading
import unittest
from types import SimpleNamespace
from typing import Any

from modules.ai_backend.ipc.dispatcher import ProgressEmitter
from modules.ai_backend.ipc.handlers.edit_engine import register_edit_engine
from modules.ai_backend.ipc.handlers.region_blob import split_region_blob
from modules.ai_backend.ipc.registry import METHOD_HANDLERS, HandlerContext, Interrupted, get_handler

RUN, STATUS, UNLOAD = "test.engine", "test.engine.status", "test.engine.unload"


class Canceled(Exception):
    pass


class SplitTests(unittest.TestCase):
    def test_the_segments_split_by_length(self) -> None:
        header = {"image_len": 2, "mask_len": 1, "reference_lens": [1, 2]}
        self.assertEqual(split_region_blob(header, b"iimrrr", method=RUN, max_references=2), (b"ii", b"m", [b"r", b"rr"]))

    def test_refusals(self) -> None:
        cases = {
            "at most 1 integers": ({"image_len": 1, "mask_len": 1, "reference_lens": [1, 1]}, b"imrr"),
            r"reference_lens\[0\]": ({"image_len": 1, "mask_len": 1, "reference_lens": [0]}, b"im"),
            "length mismatch": ({"image_len": 1, "mask_len": 1}, b"imm"),
            "test.engine requires a non-empty region": ({"image_len": 0, "mask_len": 1}, b"m"),
            "test.engine requires a non-empty mask": ({"image_len": 1, "mask_len": 0}, b"i"),
        }
        for pattern, (header, blob) in cases.items():
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                split_region_blob(header, blob, method=RUN, max_references=1)


class EngineTests(unittest.TestCase):
    def setUp(self) -> None:
        self.calls: list[tuple[Any, ...]] = []
        self.outcome: Any = {"image_png": b"out", "seed": 1}
        register_edit_engine(run_method=RUN, status_method=STATUS, unload_method=UNLOAD, service_of=lambda ctx: ctx.state.engine, edit_region=self._edit, canceled=lambda: Canceled, max_references=1)
        self.addCleanup(lambda: [METHOD_HANDLERS.pop(method) for method in (RUN, STATUS, UNLOAD)])
        service = SimpleNamespace(status=lambda params: {"available": params["x"]}, unload=lambda: True)
        self.ctx = HandlerContext(state=SimpleNamespace(engine=service), events=None, get_health_snapshot=dict)
        self.header = {"image_len": 1, "mask_len": 1, "params": {"x": 1}}
        self.cancel = threading.Event()
        self.sinks: list[Any] = []

    def _edit(self, service: Any, image: bytes, mask: bytes, references: list[bytes], params: dict[str, Any], *, progress_callback: Any, should_cancel: Any, memory_report: Any) -> dict[str, Any]:
        self.calls.append((image, mask, references, params, should_cancel))
        self.sinks.append(memory_report)
        try:
            if isinstance(self.outcome, BaseException):
                raise self.outcome
            return dict(self.outcome)
        finally:
            # As the service does: the record goes out inside the run, before it returns or raises.
            memory_report.emit({"schema": 1, "outcome": "failed" if isinstance(self.outcome, BaseException) else "ok"})

    def _run(self) -> tuple[dict[str, Any], bytes]:
        handler = get_handler(RUN)
        assert handler is not None
        return handler(self.ctx, self.header, b"im", self.cancel)

    def test_the_run_answers_the_header_and_the_blob(self) -> None:
        self.assertEqual(self._run(), ({"image_len": 3, "seed": 1}, b"out"))
        image, mask, references, params, should_cancel = self.calls[0]
        self.assertEqual((image, mask, references, params), (b"i", b"m", [], {"x": 1}))
        self.assertFalse(should_cancel())

    def test_a_set_event_refuses_before_the_blob_is_read(self) -> None:
        self.cancel.set()
        with self.assertRaisesRegex(Interrupted, "^test.engine canceled before start"):
            self._run()
        self.assertEqual(self.calls, [])

    def test_the_models_cancel_is_interrupted(self) -> None:
        self.outcome = Canceled("стоп")
        with self.assertRaisesRegex(Interrupted, "^test.engine canceled"):
            self._run()

    def test_a_refusal_reaches_the_user_verbatim(self) -> None:
        self.outcome = ValueError("причина")
        with self.assertRaisesRegex(ValueError, "^причина$"):
            self._run()

    def test_a_failure_after_the_cancel_reads_as_a_cancel(self) -> None:
        def edit_then_fail(*args: Any, **kwargs: Any) -> dict[str, Any]:
            self.cancel.set()
            raise RuntimeError("late")

        register_edit_engine(run_method=RUN, status_method=STATUS, unload_method=UNLOAD, service_of=lambda ctx: ctx.state.engine, edit_region=edit_then_fail, canceled=lambda: Canceled, max_references=1)
        with self.assertRaisesRegex(Interrupted, "^test.engine canceled"):
            self._run()

    def _streamed(self) -> list[dict[str, Any]]:
        """Run with a recording emitter; answers the frames written before the handler returned or raised."""
        frames: list[dict[str, Any]] = []
        self.ctx.progress_emitter = ProgressEmitter(SimpleNamespace(_write=lambda header, blob=b"": frames.append(dict(header))), 9)  # type: ignore[attr-defined]
        try:
            self._run()
        except (Interrupted, ValueError):
            pass
        return frames

    def test_the_memory_record_frame_is_named_by_the_method_and_precedes_the_terminal(self) -> None:
        for outcome in ({"image_png": b"out"}, ValueError("причина"), Canceled("стоп")):
            with self.subTest(outcome=type(outcome).__name__):
                self.outcome = outcome
                frames = self._streamed()
                self.assertEqual(self.sinks[-1].method, RUN)
                self.assertEqual(len(frames), 1)
                self.assertIn("memory_report", frames[0])
                self.assertFalse({"phase", "step", "total", "label"} & set(frames[0]))

    def test_status_and_unload(self) -> None:
        status, unload = get_handler(STATUS), get_handler(UNLOAD)
        assert status is not None and unload is not None
        self.assertEqual(status(self.ctx, {"params": {"x": 1}}, b"", self.cancel), ({"available": 1}, b""))
        self.assertEqual(unload(self.ctx, {}, b"", self.cancel), ({"unloaded": True}, b""))
