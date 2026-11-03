"""
File: modules/ai_backend/inpaint/edit_engine/test_wire_fields.py

Purpose:
Unit tests for `edit_engine/wire_fields.py`: every refusal carries the caller's
owner and the field, `RegionRule` over the frames of the three models, the
`vision_path` candidate key, the «через энкодер» reader (`encoder_images_field`)
and how `normalize_edit_*` apply it (a GGUF `vision_path` required only while
an image goes to the encoder). Paths are fictional and never opened. FLUX.3's exact texts are pinned by
`flux3_klein/test_refactor_goldens.py`.
"""

from __future__ import annotations

import unittest
from enum import Enum
from pathlib import Path

from .formats import EncoderSource
from .run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EditOptions, EncoderImages
from .wire_fields import (
    ENCODER_IMAGE_FIELDS,
    REFERENCES_TO_ENCODER,
    REGION_TO_ENCODER,
    Candidate,
    RegionRule,
    absolute,
    bool_field,
    candidates,
    encoder_images_field,
    enum_field,
    int_field,
    normalize_edit_params,
    normalize_edit_status_params,
    selected,
)

OWNER = "Model"
VISION_KEYS = frozenset({"id", "path", "vision_path"})


class Color(Enum):
    RED = "red"
    BLUE = "blue"


class FieldTests(unittest.TestCase):
    def test_absent_and_null_read_the_default(self) -> None:
        for params in ({}, {"x": None}):
            self.assertIs(enum_field(params, "x", Color, Color.BLUE, owner=OWNER), Color.BLUE)
            self.assertTrue(bool_field(params, "x", True, owner=OWNER))
            self.assertIsNone(int_field(params, "x", low=0, high=1, owner=OWNER))

    def test_a_refusal_names_the_owner_and_the_field(self) -> None:
        cases = {
            "enum": lambda: enum_field({"x": "green"}, "x", Color, Color.BLUE, owner=OWNER),
            "bool": lambda: bool_field({"x": 1}, "x", True, owner=OWNER),
            "int range": lambda: int_field({"x": 2}, "x", low=0, high=1, owner=OWNER),
            "int bool": lambda: int_field({"x": True}, "x", low=0, high=1, owner=OWNER),
            "selected": lambda: selected({"x": "b"}, "x", {"a": 1}, "a", owner=OWNER),
            "absolute": lambda: absolute("relative.gguf", "x", owner=OWNER),
            "candidates": lambda: candidates({"x": []}, "x", owner=OWNER),
        }
        for name, read in cases.items():
            with self.subTest(name), self.assertRaisesRegex(ValueError, r"^Model: .*«x»"):
                read()

    def test_selected_takes_the_default_id(self) -> None:
        self.assertEqual(selected({}, "x", {"a": 1}, "a", owner=OWNER), 1)

    def test_absolute_strips_the_path(self) -> None:
        self.assertEqual(absolute(" /m/a.gguf ", "x", owner=OWNER), Path("/m/a.gguf"))


class CandidateTests(unittest.TestCase):
    def test_entries_keep_the_sent_order(self) -> None:
        raw = {"x": [{"id": "b", "path": "/b"}, {"id": "a"}]}
        self.assertEqual(candidates(raw, "x", owner=OWNER), [Candidate("b", "/b"), Candidate("a", None)])
        self.assertIsNone(candidates({}, "x", owner=OWNER))

    def test_the_vision_path_needs_its_key(self) -> None:
        raw = {"x": [{"id": "a", "path": "/a", "vision_path": "/v"}]}
        self.assertEqual(candidates(raw, "x", owner=OWNER, keys=VISION_KEYS), [Candidate("a", "/a", "/v")])
        with self.assertRaisesRegex(ValueError, "vision_path"):
            candidates(raw, "x", owner=OWNER)

    def test_refusals_name_the_entry(self) -> None:
        cases = {
            "x[0]": {"x": ["a"]},
            "x[0].id": {"x": [{"id": "Bad Id"}]},
            "x[0].path": {"x": [{"id": "a", "path": 1}]},
            "x[1].id": {"x": [{"id": "a"}, {"id": "a"}]},
        }
        for where, raw in cases.items():
            with self.subTest(where), self.assertRaisesRegex(ValueError, f"«{where.replace('[', chr(92) + '[')}"):
                candidates(raw, "x", owner=OWNER)
        with self.assertRaisesRegex(ValueError, r"«x\[0\]\.vision_path»"):
            candidates({"x": [{"id": "a", "vision_path": 1}]}, "x", owner=OWNER, keys=VISION_KEYS)

    def test_the_refusal_lists_the_keys_of_the_call(self) -> None:
        with self.assertRaisesRegex(ValueError, r"\{id, path, vision_path\}"):
            candidates({"x": ["a"]}, "x", owner=OWNER, keys=VISION_KEYS)


class RegionRuleTests(unittest.TestCase):
    FLUX3 = RegionRule(16, 128, 4 * 1024 * 1024, 4)
    FIBO = RegionRule(16, 128, 2_097_152, 4)
    FRACTIONAL = RegionRule(32, 128, 4_227_072, 4)

    def test_a_frame_inside_the_rule_passes(self) -> None:
        self.FLUX3.validate(2048, 2048, owner=OWNER)
        self.FIBO.validate(1024, 1024, owner=OWNER)
        self.FRACTIONAL.validate(2752, 1536, owner=OWNER)

    def test_each_rule_is_refused_with_its_numbers(self) -> None:
        cases = {
            "кратны 16": (self.FLUX3, 130, 128),
            "минимальной стороны 128": (self.FLUX3, 112, 256),
            r"соотношение сторон области 1024x128 больше 4:1": (self.FLUX3, 1024, 128),
            r"больше 4194304 пикселей \(4 Мп\)": (self.FLUX3, 2064, 2048),
            r"больше 2097152 пикселей \(2 Мп\)": (self.FIBO, 1472, 1472),
            r"больше 4227072 пикселей \(4\.03125 Мп\)": (self.FRACTIONAL, 2752, 1568),
        }
        for pattern, (rule, width, height) in cases.items():
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, f"^Model: .*{pattern}"):
                rule.validate(width, height, owner=OWNER)


#: The base fields of a model run, as `fibo2_edit.wire.FIELDS` / `qwen_image21.wire.FIELDS` list them.
BASE_FIELDS = frozenset({"source_root", "dit_formats", "format", "text_encoder_format", "text_encoder_formats", "prompt", "seed", "vram_step", "ram_step", "encoder_on_cpu", "whole_region"})
WITH_REFERENCES = BASE_FIELDS | ENCODER_IMAGE_FIELDS
REGION_ONLY_FIELDS = BASE_FIELDS | {REGION_TO_ENCODER}


def _run_params(**overrides: object) -> dict[str, object]:
    params: dict[str, object] = {"source_root": "/m/model", "dit_formats": [{"id": "bf16", "path": "/m/model/dit.safetensors"}], "format": "bf16", "prompt": "p"}
    params.update(overrides)
    return {key: value for key, value in params.items() if value is not ...}


class EncoderImagesFieldTests(unittest.TestCase):
    def test_the_field_names(self) -> None:
        self.assertEqual((REGION_TO_ENCODER, REFERENCES_TO_ENCODER), ("region_to_encoder", "references_to_encoder"))
        self.assertEqual(ENCODER_IMAGE_FIELDS, {"region_to_encoder", "references_to_encoder"})

    def test_absent_and_null_read_the_default(self) -> None:
        for default in (ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EncoderImages(False, True)):
            for params in ({}, {REGION_TO_ENCODER: None, REFERENCES_TO_ENCODER: None}):
                with self.subTest(default.tag, params=params):
                    self.assertEqual(encoder_images_field(params, default=default, references=True, owner=OWNER), default)

    def test_sent_values_win(self) -> None:
        read = encoder_images_field({REGION_TO_ENCODER: False, REFERENCES_TO_ENCODER: True}, default=EncoderImages(True, False), references=True, owner=OWNER)
        self.assertEqual(read, EncoderImages(False, True))

    def test_a_wrong_type_names_the_field(self) -> None:
        for field in (REGION_TO_ENCODER, REFERENCES_TO_ENCODER):
            for value in (1, "true", [True]):
                with self.subTest(field, value=value), self.assertRaisesRegex(ValueError, f"^Model: .*«{field}»"):
                    encoder_images_field({field: value}, default=ENCODER_IMAGES_ALL, references=True, owner=OWNER)

    def test_without_references_the_flag_is_off_and_the_key_refused(self) -> None:
        self.assertEqual(encoder_images_field({}, default=ENCODER_IMAGES_ALL, references=False, owner=OWNER), EncoderImages(True, False))
        self.assertEqual(encoder_images_field({REGION_TO_ENCODER: False}, default=ENCODER_IMAGES_ALL, references=False, owner=OWNER), ENCODER_IMAGES_NONE)
        for value in (True, False):
            with self.subTest(value), self.assertRaisesRegex(ValueError, f"^Model: .*«{REFERENCES_TO_ENCODER}»"):
                encoder_images_field({REFERENCES_TO_ENCODER: value}, default=ENCODER_IMAGES_ALL, references=False, owner=OWNER)


class NormalizeEncoderImagesTests(unittest.TestCase):
    GGUF_NO_TOWER = [{"id": "q8_0", "path": "/m/te.gguf"}]
    GGUF_TOWER = [{"id": "q8_0", "path": "/m/te.gguf", "vision_path": "/m/mmproj.gguf"}]

    def _run(self, params: dict[str, object], *, fields: frozenset[str] = WITH_REFERENCES, default: EncoderImages = ENCODER_IMAGES_ALL, references: bool = True) -> EditOptions:
        return normalize_edit_params(params, fields=fields, owner=OWNER, options_type=EditOptions, require_prompt=True, encoder_images_default=default, references=references).options

    def test_the_options_carry_the_switches_as_sent(self) -> None:
        self.assertEqual(self._run(_run_params()).encoder_images, ENCODER_IMAGES_ALL)
        self.assertEqual(self._run(_run_params(), default=ENCODER_IMAGES_NONE).encoder_images, ENCODER_IMAGES_NONE)
        self.assertEqual(self._run(_run_params(region_to_encoder=False)).encoder_images, EncoderImages(False, True))
        # As sent: no request here, so a references switch is not yet `effective`.
        self.assertEqual(self._run(_run_params(region_to_encoder=False, references_to_encoder=True), default=ENCODER_IMAGES_NONE).encoder_images, EncoderImages(False, True))

    def test_a_model_without_the_field_refuses_it_by_its_fields(self) -> None:
        with self.assertRaisesRegex(ValueError, f"неизвестные поля запроса \\['{REFERENCES_TO_ENCODER}'\\]"):
            self._run(_run_params(references_to_encoder=True), fields=REGION_ONLY_FIELDS, references=False)
        self.assertEqual(self._run(_run_params(region_to_encoder=False), fields=REGION_ONLY_FIELDS, references=False).encoder_images, ENCODER_IMAGES_NONE)
        with self.assertRaisesRegex(ValueError, f"неизвестные поля запроса \\['{REGION_TO_ENCODER}'\\]"):
            self._run(_run_params(region_to_encoder=True), fields=BASE_FIELDS)

    def test_the_vision_path_is_required_only_while_an_image_goes_to_the_encoder(self) -> None:
        for switches in ({}, {"region_to_encoder": True, "references_to_encoder": False}, {"region_to_encoder": False, "references_to_encoder": True}):
            with self.subTest(switches), self.assertRaisesRegex(ValueError, r"^Model: .*«text_encoder_formats\[0\]\.vision_path»"):
                self._run(_run_params(text_encoder_formats=self.GGUF_NO_TOWER, text_encoder_format="q8_0", **switches))
        off = self._run(_run_params(text_encoder_formats=self.GGUF_NO_TOWER, text_encoder_format="q8_0", region_to_encoder=False, references_to_encoder=False))
        self.assertEqual(off.encoder, EncoderSource("q8_0", Path("/m/te.gguf")))
        self.assertEqual(off.encoder_images, ENCODER_IMAGES_NONE)

    def test_a_sent_vision_path_is_kept_and_checked_without_vision(self) -> None:
        kept = self._run(_run_params(text_encoder_formats=self.GGUF_TOWER, text_encoder_format="q8_0"), default=ENCODER_IMAGES_NONE)
        self.assertEqual(kept.encoder.vision_path, Path("/m/mmproj.gguf"))
        with self.assertRaisesRegex(ValueError, r"«text_encoder_formats\[0\]\.vision_path»"):
            self._run(_run_params(text_encoder_formats=[{"id": "q8_0", "path": "/m/te.gguf", "vision_path": "mmproj.gguf"}]), default=ENCODER_IMAGES_NONE)

    def test_status_reads_the_switches_as_sent(self) -> None:
        status = normalize_edit_status_params({REGION_TO_ENCODER: False, "text_encoder_formats": self.GGUF_NO_TOWER}, fields=WITH_REFERENCES, owner=OWNER, encoder_images_default=ENCODER_IMAGES_NONE, references=True)
        self.assertEqual(status.encoder_images, ENCODER_IMAGES_NONE)
        self.assertIsNone(status.encoder_formats[1].vision_path)
        # Conservative: a references switch counts although `.status` knows no references.
        with self.assertRaisesRegex(ValueError, "vision_path"):
            normalize_edit_status_params({REFERENCES_TO_ENCODER: True, "text_encoder_formats": self.GGUF_NO_TOWER}, fields=WITH_REFERENCES, owner=OWNER, encoder_images_default=ENCODER_IMAGES_NONE, references=True)
        self.assertEqual(normalize_edit_status_params({}, fields=WITH_REFERENCES, owner=OWNER, encoder_images_default=ENCODER_IMAGES_ALL, references=True).encoder_images, ENCODER_IMAGES_ALL)
