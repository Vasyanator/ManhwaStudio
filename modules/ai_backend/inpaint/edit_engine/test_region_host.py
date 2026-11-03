"""
File: modules/ai_backend/inpaint/edit_engine/test_region_host.py

Purpose:
Unit tests for `edit_engine/region_host.py`: the caller's labels, cancel type and
owner reach the frames and refusals. The frames of a real run are pinned by
`flux3_klein/test_region.py` and `flux3_klein/test_refactor_goldens.py`.
"""

from __future__ import annotations

import io
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from PIL import Image

from .phases import Phase
from .region_host import FILE_COMPONENTS, PHASE_LABELS, STAGE_PREPARE, decode_references, progress_sinks, progress_stages, require_generated_size

LABELS = {STAGE_PREPARE: "Подготовка", **PHASE_LABELS}


class Canceled(Exception):
    pass


def _png(size: tuple[int, int] = (8, 8)) -> bytes:
    with io.BytesIO() as buffer:
        Image.new("RGB", size).save(buffer, "PNG")
        return buffer.getvalue()


def _sinks(callback: Any = None, should_cancel: Any = None) -> Any:
    return progress_sinks(callback, should_cancel, labels=LABELS, file_components=FILE_COMPONENTS, canceled=Canceled, owner="Model")


class ProgressSinksTests(unittest.TestCase):
    def setUp(self) -> None:
        self.frames: list[tuple[tuple[Any, ...], dict[str, Any]]] = []

    def _record(self, *args: Any, **kwargs: Any) -> None:
        self.frames.append((args, kwargs))

    def test_every_stage_has_a_label(self) -> None:
        self.assertEqual(set(progress_stages()), set(LABELS))

    def test_stage_and_step_frames(self) -> None:
        sinks = _sinks(self._record)
        sinks.prepare()
        sinks.observer(Phase.DIT_LOAD, "begin", {})
        sinks.observer(Phase.DIT_LOAD, "end", {})
        sinks.observer(Phase.DENOISE, "begin", {"steps": 4})
        sinks.on_step(1, 4)
        last = len(progress_stages()) - 1
        self.assertEqual([frame[0] for frame in self.frames], [
            ("load", 0, last, "Подготовка"),
            ("load", 1, last, LABELS[Phase.DIT_LOAD.value]),
            ("generate", 0, 4, LABELS[Phase.DENOISE.value]),
            ("generate", 1, 4, LABELS[Phase.DENOISE.value]),
        ])

    def test_a_read_is_a_frame_of_the_stage_in_force(self) -> None:
        sinks = _sinks(self._record)
        sinks.observer(Phase.AE_LOAD, "begin", {})
        self.assertIsNotNone(sinks.on_read)
        sinks.on_read(SimpleNamespace(done_bytes=1, total_bytes=2, files=(Path("/m/ae.safetensors"),), file=None, component="ae"))
        args, kwargs = self.frames[-1]
        self.assertEqual(args[0], "load")
        self.assertEqual(kwargs, {"stage": Phase.AE_LOAD.value, "file_step": 1, "file_total": 2, "file_label": "ae.safetensors", "file_component": "vae"})

    def test_no_callback_no_read_sink(self) -> None:
        self.assertIsNone(_sinks().on_read)

    def test_a_cancel_raises_the_callers_type_with_its_owner(self) -> None:
        sinks = _sinks(should_cancel=lambda: True)
        for call in (sinks.prepare, lambda: sinks.observer(Phase.DIT_LOAD, "begin", {}), lambda: sinks.on_step(1, 4)):
            with self.assertRaisesRegex(Canceled, "^Model: генерация отменена$"):
                call()


class DecodeReferencesTests(unittest.TestCase):
    def test_references_decode_in_order(self) -> None:
        images = decode_references([_png((8, 8)), _png((16, 8))], max_references=2, owner="Model")
        self.assertEqual([image.size for image in images], [(8, 8), (16, 8)])

    def test_refusals(self) -> None:
        cases = {"слишком много": [_png()], "№1 пуст": [b""], "№1 не читается": [b"not a png"]}
        for pattern, pngs in cases.items():
            limit = 0 if pattern == "слишком много" else 1
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, f"^Model: .*{pattern}"):
                decode_references(pngs, max_references=limit, owner="Model")


class GeneratedSizeTests(unittest.TestCase):
    def test_the_region_size_passes_as_rgb(self) -> None:
        self.assertEqual(require_generated_size(Image.new("L", (16, 8)), 16, 8, owner="Model").shape, (8, 16, 3))

    def test_another_size_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "^Model вернул изображение 8x8 вместо области 16x8$"):
            require_generated_size(Image.new("RGB", (8, 8)), 16, 8, owner="Model")
