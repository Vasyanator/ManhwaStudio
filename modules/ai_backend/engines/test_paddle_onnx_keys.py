"""
File: modules/ai_backend/engines/test_paddle_onnx_keys.py

Purpose:
Pins the PaddleOCR recognizer-key contract of `paddle_onnx.normalize_model_key`:
canonical keys (any case, surrounding whitespace) are accepted, anything else is
refused with `UnknownPaddleModelKeyError` naming the value, never mapped to a
default model.

Notes:
- Pure function tests: no onnxruntime session, no model files, no network.
"""

from __future__ import annotations

import unittest

from modules.ai_backend.engines.paddle_onnx import REC_MODEL_DIRS, UnknownPaddleModelKeyError, normalize_model_key


class NormalizeModelKeyTests(unittest.TestCase):
    def test_every_canonical_key_is_accepted(self) -> None:
        for key in REC_MODEL_DIRS:
            self.assertEqual(normalize_model_key(key), key)
        self.assertEqual(normalize_model_key("  Korean_V5 "), "korean_v5")

    def test_an_unknown_key_is_refused_naming_it(self) -> None:
        for raw in ("klingon_v9", "fr", "cyrillic_v3", ""):
            with self.subTest(raw=raw):
                with self.assertRaises(UnknownPaddleModelKeyError) as caught:
                    normalize_model_key(raw)
                self.assertEqual(caught.exception.key, raw)
                self.assertIn(repr(raw), str(caught.exception))
                self.assertIsInstance(caught.exception, ValueError)


if __name__ == "__main__":
    unittest.main()
