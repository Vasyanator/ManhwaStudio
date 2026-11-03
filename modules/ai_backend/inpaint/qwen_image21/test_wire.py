"""
File: modules/ai_backend/inpaint/qwen_image21/test_wire.py

Purpose:
`wire.py`: the accepted keys (both encoder switches) and the frame rule, and that the
shared reader answers this model's type and owner. The reader itself is
`fibo2_edit/test_wire.py`'s subject.
"""

from __future__ import annotations

import unittest
from typing import Any

from ..edit_engine.formats import ENCODER_BF16
from ..edit_engine.run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EncoderImages
from . import wire
from .params import Qwen21Options
from .wire import FIELDS, REGION_RULE, normalize_qwen21_params, normalize_qwen21_status_params, validate_region_size


def params(**overrides: Any) -> dict[str, Any]:
    base = {"source_root": "/m/qwen", "dit_formats": [{"id": "bf16", "path": "/m/qwen/dit.safetensors"}, {"id": "q4_k_m", "path": "/m/qwen/dit.gguf"}], "format": "q4_k_m", "prompt": " a door "}
    base.update(overrides)
    return {key: value for key, value in base.items() if value is not ...}


class FieldTests(unittest.TestCase):
    def test_the_accepted_keys_are_the_protocols(self) -> None:
        # The literal of `reference_edit/models/test_edit_models.rs`.
        self.assertEqual(
            FIELDS,
            {"dit_formats", "encoder_on_cpu", "format", "prompt", "ram_step", "seed", "source_root", "text_encoder_format", "text_encoder_formats", "vram_step", "whole_region", "region_to_encoder", "references_to_encoder"},
        )

    def test_both_switches_default_on(self) -> None:
        self.assertEqual(normalize_qwen21_params(params(), require_prompt=True).options.encoder_images, ENCODER_IMAGES_ALL)
        cases = {
            (False, True): EncoderImages(region=False, references=True),
            (True, False): EncoderImages(region=True, references=False),
            (False, False): ENCODER_IMAGES_NONE,
        }
        for (region, references), expected in cases.items():
            with self.subTest(region=region, references=references):
                wired = normalize_qwen21_params(params(region_to_encoder=region, references_to_encoder=references), require_prompt=True)
                self.assertEqual(wired.options.encoder_images, expected)
        with self.assertRaisesRegex(ValueError, "^Qwen Image 2.1: .*«references_to_encoder»"):
            normalize_qwen21_params(params(references_to_encoder=1), require_prompt=True)

    def test_a_gguf_needs_its_mmproj_only_while_an_image_goes_to_the_tower(self) -> None:
        encoders = [{"id": "q8", "path": "/m/t.gguf"}]
        wired = normalize_qwen21_params(params(region_to_encoder=False, references_to_encoder=False, text_encoder_formats=encoders), require_prompt=True)
        self.assertIsNone(wired.options.encoder_formats[1].vision_path)
        with self.assertRaisesRegex(ValueError, r"vision_path"):
            normalize_qwen21_params(params(region_to_encoder=False, text_encoder_formats=encoders), require_prompt=True)

    def test_a_run_has_the_kv_cache_on(self) -> None:
        wired = normalize_qwen21_params(params(), require_prompt=True)
        self.assertIsInstance(wired.options, Qwen21Options)
        self.assertTrue(wired.options.kv_cache)
        self.assertEqual(wired.prompt, "a door")
        self.assertEqual(wired.options.encoder.id, ENCODER_BF16)
        self.assertFalse(wired.options.encoder_on_cpu)

    def test_the_kv_cache_is_no_wire_field(self) -> None:
        with self.assertRaisesRegex(ValueError, "kv_cache"):
            normalize_qwen21_params(params(kv_cache=False), require_prompt=True)

    def test_refusals_carry_the_owner_and_the_field(self) -> None:
        for field, overrides in (("steps", {"steps": 8}), ("ae_dtype", {"ae_dtype": "float32"}), ("«format»", {"format": ...}), ("«seed»", {"seed": -1}), (r"text_encoder_formats\[0\]\.vision_path", {"text_encoder_formats": [{"id": "q8", "path": "/a"}]})):
            with self.subTest(field), self.assertRaisesRegex(ValueError, f"^Qwen Image 2.1: .*{field}"):
                normalize_qwen21_params(params(**overrides), require_prompt=True)

    def test_status_reads_a_partial_request(self) -> None:
        found = normalize_qwen21_status_params({"source_root": "  "})
        self.assertIsNone(found.root)
        self.assertEqual(found.encoder.id, ENCODER_BF16)


class FrameTests(unittest.TestCase):
    def test_the_rule(self) -> None:
        self.assertEqual((REGION_RULE.multiple, REGION_RULE.min_side, REGION_RULE.max_pixels, REGION_RULE.max_aspect), (32, 128, 2_097_152, 4))
        self.assertEqual(wire.MAX_EXTRA_REFERENCES, 9)
        validate_region_size(128, 512)
        validate_region_size(2048, 1024)
        for width, height in ((112, 128), (144, 128 + 16), (2080, 1024), (128, 544)):
            with self.subTest(width=width, height=height), self.assertRaisesRegex(ValueError, "^Qwen Image 2.1: "):
                validate_region_size(width, height)
