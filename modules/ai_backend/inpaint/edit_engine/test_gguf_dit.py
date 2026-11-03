"""
File: modules/ai_backend/inpaint/edit_engine/test_gguf_dit.py

Purpose:
Unit tests for `edit_engine/gguf_dit.py` over stand-in header spans: the order of
the checks and the owner / model strings in the refusals. The real files and
FLUX.3's exact texts are pinned by `flux3_klein/test_gguf.py` and
`flux3_klein/test_refactor_goldens.py`.
"""

from __future__ import annotations

import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from ...runtime.gguf_layers import bytes_per_row, dequantizable_types
from . import gguf_dit
from .gguf_dit import dit_refusal, gguf_dit_layout, gguf_dit_quant_types, require_dit_keys

SOURCE = Path("/models/dit.gguf")
QUANT_TYPE = min(dequantizable_types())
EXPECTED = {"linear.weight": (4, 32), "norm.scale": (32,)}
LINEARS = frozenset({"linear.weight"})
PLAIN = frozenset({"F32"})


def _span(name: str, shape: tuple[int, ...], *, token: str = "F32", quant: int | None = None) -> Any:
    return SimpleNamespace(name=name, shape=shape, dtype_token=token, quant_type=quant)


def _good_spans() -> list[Any]:
    return [_span("linear.weight", (4, bytes_per_row(QUANT_TYPE, 32)), token="U8", quant=QUANT_TYPE), _span("norm.scale", (32,))]


def _check(spans: list[Any], linear_weights: frozenset[str] = LINEARS) -> dict[str, int]:
    return require_dit_keys(spans, EXPECTED, linear_weights=linear_weights, source=SOURCE, format_id="q8_0", owner="Model DiT", model="Model", plain_tokens=PLAIN)


class RequireDitKeysTests(unittest.TestCase):
    def test_a_matching_header_answers_the_quantized_types(self) -> None:
        self.assertEqual(_check(_good_spans()), {"linear.weight": QUANT_TYPE})

    def test_refusals_name_the_format_the_field_and_the_file(self) -> None:
        good = _good_spans()
        cases = {
            "не Model": good[:1],
            "не относятся к DiT Model": [*good, _span("extra", (1,))],
            "F64": [good[0], _span("norm.scale", (32,), token="F64")],
            r"модель \[32\]": [good[0], _span("norm.scale", (31,))],
            "не поддерживаются": [_span("linear.weight", (4, 1), token="U8", quant=-1), good[1]],
            r"модель \[4, 32\]": [_span("linear.weight", (5, bytes_per_row(QUANT_TYPE, 32)), token="U8", quant=QUANT_TYPE), good[1]],
        }
        for pattern, spans in cases.items():
            with self.subTest(pattern), self.assertLogs(gguf_dit.log, "ERROR"), self.assertRaisesRegex(ValueError, rf"^Model DiT: формат «q8_0» \(поле «format», dit\.gguf\): .*{pattern}"):
                _check(spans)

    def test_only_a_linear_weight_may_be_quantized(self) -> None:
        with self.assertLogs(gguf_dit.log, "ERROR"), self.assertRaisesRegex(ValueError, "не является весом линейного слоя"):
            _check(_good_spans(), linear_weights=frozenset())


class LayoutTests(unittest.TestCase):
    def test_an_absent_file_is_refused_by_name(self) -> None:
        with self.assertLogs(gguf_dit.log, "ERROR"), self.assertRaisesRegex(ValueError, "^Model DiT: формат «q8_0» .*absent\\.gguf"):
            gguf_dit_layout(Path("/nowhere/absent.gguf"), format_id="q8_0", owner="Model DiT")

    def test_quant_types_skip_plain_tensors(self) -> None:
        self.assertEqual(gguf_dit_quant_types(_good_spans()), {"linear.weight": QUANT_TYPE})

    def test_a_refusal_is_returned_for_the_caller_to_raise(self) -> None:
        with self.assertLogs(gguf_dit.log, "ERROR"):
            refusal = dit_refusal("причина", source=SOURCE, format_id="q8_0", owner="Model DiT")
        self.assertEqual(str(refusal), "Model DiT: формат «q8_0» (поле «format», dit.gguf): причина")
