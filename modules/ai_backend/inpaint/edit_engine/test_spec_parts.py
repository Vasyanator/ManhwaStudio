"""
File: modules/ai_backend/inpaint/edit_engine/test_spec_parts.py

Purpose:
Unit tests for `edit_engine/spec_parts.py`: the encoder component's conversion and
sizing rules, a late-bound `state_key`, and the encoder format rows.
"""

from __future__ import annotations

import unittest
from pathlib import Path
from typing import Any

import torch

from ...runtime.large_models.spec import ExecDevice, Role
from .formats import ENCODER_BF16_SOURCE, EncoderSource
from .spec_parts import COMPONENT_ENCODER, encoder_component, encoder_format_rows

GGUF = EncoderSource("q8_0", Path("/models/encoder.gguf"))


def _component(state_key: Any) -> Any:
    return encoder_component(state_key=state_key, files=lambda options, fmt: [], block_of=lambda key: None, build_meta=lambda options, fmt: None)


class EncoderComponentTests(unittest.TestCase):
    def test_identity(self) -> None:
        component = _component(lambda key: key)
        self.assertEqual((component.name, component.role), (COMPONENT_ENCODER, Role.ENCODER))
        self.assertEqual(component.exec_devices_allowed, frozenset({ExecDevice.RUN_DEVICE, ExecDevice.CPU}))

    def test_floats_become_bf16_and_quantized_rows_stay_as_stored(self) -> None:
        component = _component(lambda key: f"model.{key}")
        ((key, floats),) = component.convert("a", torch.zeros(2, dtype=torch.float32))
        ((_, rows),) = component.convert("b", torch.zeros(2, dtype=torch.uint8))
        self.assertEqual((key, floats.dtype, rows.dtype), ("model.a", torch.bfloat16, torch.uint8))
        self.assertEqual((component.device_itemsize("a", "F32"), component.device_itemsize("b", "U8")), (2, None))

    def test_a_key_the_map_drops_is_never_read(self) -> None:
        component = _component(lambda key: None)
        self.assertEqual(component.state_keys_of("a"), ())
        self.assertEqual(list(component.convert("a", torch.zeros(1))), [])

    def test_the_key_map_is_called_on_every_tensor(self) -> None:
        # A model's patch point sits behind `state_key`: nothing may cache its answer.
        answers = ["first", "second"]
        component = _component(lambda key: answers.pop(0))
        self.assertEqual(component.state_keys_of("a"), ("first",))
        self.assertEqual(component.state_keys_of("a"), ("second",))


class EncoderFormatRowsTests(unittest.TestCase):
    def test_rows_follow_the_offer(self) -> None:
        answers = {ENCODER_BF16_SOURCE.id: (None, 10), GGUF.id: ("нет файла", 0)}
        rows = encoder_format_rows((ENCODER_BF16_SOURCE, GGUF), availability=lambda source: answers[source.id], compute_path=lambda source: "gguf" if source.is_gguf else "native")
        self.assertEqual(list(rows), ["bf16", "q8_0"])
        bf16, gguf = rows["bf16"], rows["q8_0"]
        self.assertEqual((bf16.available, bf16.reason, bf16.dit_bytes, bf16.compute_path, bf16.quality_rank), (True, None, 10, "native", 2))
        self.assertEqual((gguf.available, gguf.reason, gguf.dit_bytes, gguf.compute_path, gguf.quality_rank), (False, "нет файла", 0, "gguf", 1))
