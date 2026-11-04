"""
File: modules/ai_backend/ipc/handlers/test_qwen_image21.py

Purpose:
The `inpaint.qwen_image21*` handlers over the REAL service and manager (stand-in
models on the CPU): the blob split with references, the response header and its
frames, the two encoder switches on the wire (`applied.encoder_mode`), a mid-run
cancel answered as `Interrupted` with a follow-up run that succeeds, `.status`,
`.unload`, the `MAX_REFERENCES` mirror and the registration of the three methods.
"""

from __future__ import annotations

import io
import threading
import unittest
from types import SimpleNamespace
from typing import Any

import numpy as np
from PIL import Image

from modules.ai_backend.inpaint.qwen_image21 import wire
from modules.ai_backend.inpaint.qwen_image21._service_test_fixtures import SIZE, ServiceRig
from modules.ai_backend.ipc.dispatcher import ProgressEmitter
from modules.ai_backend.ipc.handlers import qwen_image21 as handlers
from modules.ai_backend.ipc.protocol import ALL_METHODS, METHOD_INPAINT_QWEN_IMAGE21, METHOD_INPAINT_QWEN_IMAGE21_STATUS, METHOD_INPAINT_QWEN_IMAGE21_UNLOAD
from modules.ai_backend.ipc.registry import HandlerContext, Interrupted, get_handler

REQUEST_ID = 7


def _png(array: np.ndarray, mode: str) -> bytes:
    with io.BytesIO() as buffer:
        Image.fromarray(array, mode).save(buffer, format="PNG")
        return buffer.getvalue()


REGION = _png(np.full((SIZE, SIZE, 3), 120, dtype=np.uint8), "RGB")
REFERENCE = _png(np.full((64, 64, 3), 40, dtype=np.uint8), "RGB")
_MASK = np.zeros((SIZE, SIZE), dtype=np.uint8)
_MASK[32:96, 32:96] = 255
MASK = _png(_MASK, "L")


class _Dispatcher:
    """Fake dispatcher: records the frames a real `ProgressEmitter` writes."""

    def __init__(self) -> None:
        self.frames: list[dict[str, Any]] = []

    def _write(self, header: dict[str, Any], blob: bytes = b"") -> None:
        self.frames.append(dict(header))


class HandlerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.rig = ServiceRig(self)
        self.dispatcher = _Dispatcher()

    def _ctx(self) -> HandlerContext:
        state = SimpleNamespace(qwen_image21=self.rig.service, large_model_adapters={"qwen_image21": self.rig.service})
        ctx = HandlerContext(state=state, events=None, get_health_snapshot=lambda: {})
        ctx.progress_emitter = ProgressEmitter(self.dispatcher, REQUEST_ID)  # type: ignore[attr-defined]
        return ctx

    def _run(self, cancel: threading.Event | None = None, *, references: tuple[bytes, ...] = (), **params: Any) -> tuple[dict[str, Any], bytes]:
        header = {"image_len": len(REGION), "mask_len": len(MASK), "reference_lens": [len(reference) for reference in references], "params": self.rig.params(**params)}
        return get_handler(METHOD_INPAINT_QWEN_IMAGE21)(self._ctx(), header, REGION + MASK + b"".join(references), cancel or threading.Event())

    def test_the_methods_are_registered(self) -> None:
        for method in (METHOD_INPAINT_QWEN_IMAGE21, METHOD_INPAINT_QWEN_IMAGE21_STATUS, METHOD_INPAINT_QWEN_IMAGE21_UNLOAD):
            self.assertIn(method, ALL_METHODS)
            self.assertIsNotNone(get_handler(method))

    def test_the_reference_mirror(self) -> None:
        self.assertEqual(handlers.MAX_REFERENCES, wire.MAX_EXTRA_REFERENCES)

    def test_a_run_answers_the_region_and_streams_stages(self) -> None:
        header, blob = self._run(seed=5)
        self.assertEqual(header["image_len"], len(blob))
        with Image.open(io.BytesIO(blob)) as image:
            self.assertEqual(image.size, (SIZE, SIZE))
        self.assertEqual(set(header["applied"]), {"format", "fp8_compute", "compute_path", "encoder_mode", "ae_dtype"})
        self.assertEqual(set(header) - {"applied"}, {"image_len", "seed", "steps", "width", "height", "text_tokens", "vram_step", "ram_step", "vram_step_effective", "ram_step_effective", "degraded", "degrade_reason", "ring_box"})
        # The run's memory record (protocol 31) is one frame without counters: exactly one, never a stage.
        self.assertEqual(sum("memory_report" in frame for frame in self.dispatcher.frames), 1)
        stages = [frame["stage"] for frame in self.dispatcher.frames if "memory_report" not in frame]
        self.assertEqual(stages[0], "prepare")
        self.assertIn("denoise", stages)

    def test_the_references_are_split_and_reach_the_encoders(self) -> None:
        self._run(references=(REFERENCE, REFERENCE))
        self.assertEqual([image.size for image in self.rig.batches[-1][1]], [(SIZE, SIZE), (64, 64), (64, 64)])

    def test_the_switches_choose_what_the_encoder_sees(self) -> None:
        header, _blob = self._run(references=(REFERENCE,), references_to_encoder=False)
        self.assertEqual([image.size for image in self.rig.batches[-1][1]], [(SIZE, SIZE)])
        self.assertEqual(header["applied"]["encoder_mode"], "vl")
        header, _blob = self._run(references=(REFERENCE,), region_to_encoder=False, references_to_encoder=False)
        self.assertEqual(self.rig.batches[-1][1], ())
        self.assertEqual(header["applied"]["encoder_mode"], "text")
        self.assertIsNotNone(header["ring_box"], "the ring is drawn for the VAE either way")

    def test_ten_references_are_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "reference_lens"):
            self._run(references=(REFERENCE,) * 10)
        self.assertEqual(self.rig.dits, [])

    def test_a_mid_run_cancel_is_interrupted_and_the_next_run_succeeds(self) -> None:
        cancel = threading.Event()
        original = self.dispatcher._write

        def write(header: dict[str, Any], blob: bytes = b"") -> None:
            original(header, blob)
            if header.get("stage") == "denoise" and header.get("step") == 1:
                cancel.set()

        self.dispatcher._write = write  # type: ignore[method-assign]
        with self.assertRaises(Interrupted):
            self._run(cancel=cancel)
        self.assertEqual(self.rig.holdings()[1:], (0, 0))
        self.dispatcher._write = original  # type: ignore[method-assign]
        self.assertEqual(self._run()[0]["width"], SIZE)

    def test_status_and_unload(self) -> None:
        status, _blob = get_handler(METHOD_INPAINT_QWEN_IMAGE21_STATUS)(self._ctx(), {"params": self.rig.params()}, b"", threading.Event())
        self.assertTrue(status["available"])
        self.assertEqual(get_handler(METHOD_INPAINT_QWEN_IMAGE21_UNLOAD)(self._ctx(), {}, b"", threading.Event()), ({"unloaded": False}, b""))
        self._run()
        self.assertEqual(get_handler(METHOD_INPAINT_QWEN_IMAGE21_UNLOAD)(self._ctx(), {}, b"", threading.Event())[0], {"unloaded": True})
