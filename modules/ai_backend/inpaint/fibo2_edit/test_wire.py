"""
File: modules/ai_backend/inpaint/fibo2_edit/test_wire.py

Purpose:
`wire.py`: the accepted keys, defaults and every refusal naming its field, the
region switch (default on, no references half, the mmproj optional while off), the
`.status` reading of partial params, the frame rule, the candidate paths' wording.
"""

from __future__ import annotations

import unittest
from typing import Any

from ...runtime.large_models.tiers import RamStep, VramStep
from ..edit_engine.formats import ENCODER_BF16
from ..edit_engine.run_options import ENCODER_IMAGES_NONE, EncoderImages
from ..edit_engine.wire_fields import absolute
from . import wire
from .wire import FIELDS, REGION_RULE, normalize_fibo2_params, normalize_fibo2_status_params, validate_region_size


def params(**overrides: Any) -> dict[str, Any]:
    base = {"source_root": "/m/fibo", "dit_formats": [{"id": "bf16", "path": "/m/fibo/dit.safetensors"}, {"id": "q4_k_m", "path": "/m/fibo/dit.gguf"}], "format": "q4_k_m", "prompt": " a door "}
    base.update(overrides)
    return {key: value for key, value in base.items() if value is not ...}


class FieldTests(unittest.TestCase):
    def test_the_accepted_keys_are_the_protocols(self) -> None:
        self.assertEqual(FIELDS, {"source_root", "dit_formats", "format", "text_encoder_format", "text_encoder_formats", "prompt", "seed", "vram_step", "ram_step", "encoder_on_cpu", "whole_region", "region_to_encoder"})

    def test_the_region_switch_defaults_on_and_has_no_references_half(self) -> None:
        # The model has no references, so their half is off whatever the default says.
        region_only = EncoderImages(region=True, references=False)
        self.assertEqual(normalize_fibo2_params(params(), require_prompt=True).options.encoder_images, region_only)
        self.assertEqual(normalize_fibo2_params(params(region_to_encoder=None), require_prompt=True).options.encoder_images, region_only)
        self.assertEqual(normalize_fibo2_params(params(region_to_encoder=False), require_prompt=True).options.encoder_images, ENCODER_IMAGES_NONE)
        self.assertEqual(normalize_fibo2_status_params(params(region_to_encoder=False)).encoder_images, ENCODER_IMAGES_NONE)
        with self.assertRaisesRegex(ValueError, "references_to_encoder"):
            normalize_fibo2_params(params(references_to_encoder=True), require_prompt=True)
        with self.assertRaisesRegex(ValueError, "«region_to_encoder»"):
            normalize_fibo2_params(params(region_to_encoder="no"), require_prompt=True)

    def test_without_the_region_in_the_tower_a_gguf_needs_no_mmproj(self) -> None:
        encoders = [{"id": "q8", "path": "/m/t.gguf"}]
        wired = normalize_fibo2_params(params(region_to_encoder=False, text_encoder_format="q8", text_encoder_formats=encoders), require_prompt=True)
        self.assertIsNone(wired.options.encoder.vision_path)
        with self.assertRaisesRegex(ValueError, r"text_encoder_formats\[0\]\.vision_path"):
            normalize_fibo2_params(params(text_encoder_format="q8", text_encoder_formats=encoders), require_prompt=True)

    def test_defaults(self) -> None:
        wired = normalize_fibo2_params(params(), require_prompt=True)
        options = wired.options
        self.assertEqual(wired.prompt, "a door")
        self.assertIsNone(wired.seed)
        self.assertFalse(wired.whole_region)
        self.assertFalse(options.encoder_on_cpu)
        self.assertEqual(options.encoder.id, ENCODER_BF16)
        self.assertEqual([source.id for source in options.encoder_formats], [ENCODER_BF16])
        self.assertEqual((options.vram_step, options.ram_step), (VramStep.AUTO, RamStep.AUTO))
        self.assertEqual([(source.id, source.is_gguf) for source in options.dit_formats], [("bf16", False), ("q4_k_m", True)])
        self.assertEqual(options.variant.id, "q4_k_m")

    def test_a_gguf_encoder_carries_its_mmproj(self) -> None:
        wired = normalize_fibo2_params(params(text_encoder_format="q8", text_encoder_formats=[{"id": "q8", "path": "/m/t.gguf", "vision_path": "/m/v.gguf"}]), require_prompt=True)
        self.assertEqual(str(wired.options.encoder.vision_path), "/m/v.gguf")

    def test_refusals_name_the_field(self) -> None:
        encoder = {"id": "q8", "path": "/m/t.gguf", "vision_path": "/m/v.gguf"}
        cases: dict[str, dict[str, Any]] = {
            "steps": {"steps": 4},
            "encoder_mode": {"encoder_mode": "text"},
            "ae_dtype": {"ae_dtype": "float32"},
            "fp8_compute": {"fp8_compute": "auto"},
            "reference_max_pixels": {"reference_max_pixels": 1},
            "prompt_library": {"prompt_library": "x"},
            "source_root": {"source_root": ...},
            r"dit_formats\[1\]\.path": {"dit_formats": [{"id": "a", "path": "/x"}, {"id": "b", "path": "x"}]},
            r"dit_formats\[0\]\.id": {"dit_formats": [{"id": "A B", "path": "/x"}]},
            r"dit_formats\[1\]\.id": {"dit_formats": [{"id": "a", "path": "/x"}, {"id": "a", "path": "/y"}]},
            "«dit_formats»": {"dit_formats": ..., "format": ...},
            "«format»": {"format": ...},
            "«text_encoder_format»": {"text_encoder_format": "q8"},
            r"text_encoder_formats\[0\]\.id": {"text_encoder_formats": [{"id": "bf16", "path": "/a", "vision_path": "/b"}]},
            r"text_encoder_formats\[0\]\.vision_path": {"text_encoder_formats": [{"id": "q8", "path": "/a"}]},
            r"text_encoder_formats\[0\]\.path": {"text_encoder_formats": [{**encoder, "path": "a"}]},
            "«seed»": {"seed": -1},
            "«vram_step»": {"vram_step": "huge"},
            "«encoder_on_cpu»": {"encoder_on_cpu": 1},
            "«whole_region»": {"whole_region": "yes"},
            "«prompt»": {"prompt": 3},
        }
        for pattern, overrides in cases.items():
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                normalize_fibo2_params(params(**overrides), require_prompt=True)

    def test_a_run_needs_a_prompt_and_a_forecast_does_not(self) -> None:
        with self.assertRaisesRegex(ValueError, "Пустой запрос"):
            normalize_fibo2_params(params(prompt="  "), require_prompt=True)
        self.assertEqual(normalize_fibo2_params(params(prompt=...), require_prompt=False).prompt, "")

    def test_the_path_refusal_reads_right_for_each_kind_of_file(self) -> None:
        with self.assertRaisesRegex(ValueError, "абсолютным путём к файлу весов"):
            normalize_fibo2_params(params(dit_formats=[{"id": "bf16", "path": "dit.safetensors"}], format="bf16"), require_prompt=True)
        with self.assertRaisesRegex(ValueError, "абсолютным путём к файлу mmproj"):
            normalize_fibo2_params(params(text_encoder_formats=[{"id": "q8", "path": "/a", "vision_path": "b"}]), require_prompt=True)
        with self.assertRaisesRegex(ValueError, "абсолютным путём к файлу GGUF"):
            normalize_fibo2_params(params(text_encoder_formats=[{"id": "q8", "path": "a", "vision_path": "/b"}]), require_prompt=True)

    def test_the_default_wording_is_flux3s(self) -> None:
        with self.assertRaises(ValueError) as caught:
            absolute("x", "поле", owner="O")
        self.assertEqual(str(caught.exception), "O: поле «поле» должно быть абсолютным путём к файлу GGUF, получено 'x'")


class StatusTests(unittest.TestCase):
    def test_nothing_is_required(self) -> None:
        for raw in (None, {}):
            found = normalize_fibo2_status_params(raw)
            self.assertIsNone(found.root)
            self.assertEqual(found.dit_formats, ())
            self.assertIsNone(found.variant)
            self.assertEqual(found.encoder.id, ENCODER_BF16)

    def test_supplied_fields_are_read_without_a_root(self) -> None:
        found = normalize_fibo2_status_params(params(source_root=...))
        self.assertIsNone(found.root)
        self.assertEqual([source.id for source in found.dit_formats], ["bf16", "q4_k_m"])
        self.assertEqual(found.variant.id, "q4_k_m")

    def test_a_blank_root_reads_as_absent(self) -> None:
        self.assertIsNone(normalize_fibo2_status_params({"source_root": "  "}).root)

    def test_malformed_fields_are_refused_without_a_root(self) -> None:
        cases = ({"steps": 1}, {"format": "q4"}, {"seed": "1"}, {"source_root": 1}, {"text_encoder_format": "x"}, {"dit_formats": []})
        for raw in cases:
            with self.subTest(raw), self.assertRaises(ValueError):
                normalize_fibo2_status_params(raw)
        with self.assertRaisesRegex(ValueError, "«params»"):
            normalize_fibo2_status_params([])  # type: ignore[arg-type]


class FrameTests(unittest.TestCase):
    def test_the_rule(self) -> None:
        self.assertEqual((REGION_RULE.multiple, REGION_RULE.min_side, REGION_RULE.max_pixels, REGION_RULE.max_aspect), (16, 128, 2_097_152, 4))
        self.assertEqual(wire.MAX_EXTRA_REFERENCES, 0)
        validate_region_size(128, 512)
        validate_region_size(1440, 1440)
        for width, height in ((120, 128), (112, 128), (2048, 1040), (128, 528)):
            with self.subTest(width=width, height=height), self.assertRaisesRegex(ValueError, "^Fibo 2.0 Edit: "):
                validate_region_size(width, height)
