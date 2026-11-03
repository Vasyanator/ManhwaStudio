"""
File: modules/ai_backend/inpaint/edit_engine/test_formats.py

Purpose:
Unit tests for `edit_engine/formats.py`: the id and path rules of the sources, the
reserved native ids of a subclass and the `vision_path` rules.
"""

from __future__ import annotations

import unittest
from pathlib import Path

from .formats import ENCODER_BF16, ENCODER_BF16_SOURCE, EncoderSource, GgufDit

GGUF = Path("/models/dit.gguf")
MMPROJ = Path("/models/mmproj.gguf")


class GgufDitTests(unittest.TestCase):
    def test_a_candidate_names_its_format_like_a_native_one(self) -> None:
        self.assertEqual(GgufDit("q8_0", GGUF).value, "q8_0")

    def test_refusals(self) -> None:
        for format_id, path in (("Q 8", GGUF), ("q8_0", Path("dit.gguf"))):
            with self.subTest(format_id=format_id, path=path), self.assertRaises(ValueError):
                GgufDit(format_id, path)

    def test_no_id_is_reserved_unless_a_model_reserves_it(self) -> None:
        class Reserving(GgufDit):
            native_ids = frozenset({"fp8r"})

        self.assertEqual(GgufDit("fp8r", GGUF).id, "fp8r")
        with self.assertRaisesRegex(ValueError, "собственного формата"):
            Reserving("fp8r", GGUF)


class EncoderSourceTests(unittest.TestCase):
    def test_the_bf16_source_reads_the_package_directory(self) -> None:
        self.assertEqual((ENCODER_BF16_SOURCE.id, ENCODER_BF16_SOURCE.path, ENCODER_BF16_SOURCE.vision_path), (ENCODER_BF16, None, None))
        self.assertFalse(ENCODER_BF16_SOURCE.is_gguf)

    def test_a_gguf_encoder_may_name_its_mmproj(self) -> None:
        source = EncoderSource("q4_k_m", GGUF, MMPROJ)
        self.assertTrue(source.is_gguf)
        self.assertEqual(source.vision_path, MMPROJ)
        self.assertIsNone(EncoderSource("q4_k_m", GGUF).vision_path)

    def test_refusals(self) -> None:
        cases = {
            "bf16 with a path": lambda: EncoderSource(ENCODER_BF16, GGUF),
            "bf16 with a vision path": lambda: EncoderSource(ENCODER_BF16, None, MMPROJ),
            "gguf without a path": lambda: EncoderSource("q4_k_m"),
            "relative vision path": lambda: EncoderSource("q4_k_m", GGUF, Path("mmproj.gguf")),
        }
        for name, build in cases.items():
            with self.subTest(name), self.assertRaises(ValueError):
                build()
