"""
File: modules/ai_backend/inpaint/edit_engine/test_run_options.py

Purpose:
Unit tests for `edit_engine/run_options.py`: `EncoderImages` (`effective` with
and without images after the region, `indices` and `tag` for all four switch
combinations, the type refusals) and the `EditOptions` rules it changes (the
mmproj is required only while an image goes to the encoder; the default is
`ENCODER_IMAGES_ALL`). Paths are fictional and never opened.
"""

from __future__ import annotations

import unittest
from pathlib import Path

from .formats import DitFile, EncoderSource
from .run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EditOptions, EncoderImages

ROOT = Path("/m/model")
DIT = DitFile("bf16", Path("/m/model/dit.safetensors"))
GGUF_WITH_TOWER = EncoderSource("q8_0", Path("/m/te.gguf"), Path("/m/mmproj.gguf"))
GGUF_WITHOUT_TOWER = EncoderSource("q8_0", Path("/m/te.gguf"))

REGION_ONLY = EncoderImages(region=True, references=False)
REFERENCES_ONLY = EncoderImages(region=False, references=True)


class EncoderImagesTests(unittest.TestCase):
    def test_the_constants(self) -> None:
        self.assertEqual((ENCODER_IMAGES_ALL.region, ENCODER_IMAGES_ALL.references), (True, True))
        self.assertEqual((ENCODER_IMAGES_NONE.region, ENCODER_IMAGES_NONE.references), (False, False))

    def test_tag_any_and_indices_for_every_combination(self) -> None:
        table = {
            ENCODER_IMAGES_ALL: ("region+references", True, (0, 1, 2)),
            REGION_ONLY: ("region", True, (0,)),
            REFERENCES_ONLY: ("references", True, (1, 2)),
            ENCODER_IMAGES_NONE: ("none", False, ()),
        }
        for switches, (tag, any_image, indices) in table.items():
            with self.subTest(tag):
                self.assertEqual(switches.tag, tag)
                self.assertIs(switches.any, any_image)
                self.assertEqual(switches.indices(3), indices)

    def test_indices_of_a_lone_region(self) -> None:
        self.assertEqual(ENCODER_IMAGES_ALL.indices(1), (0,))
        self.assertEqual(REFERENCES_ONLY.indices(1), ())

    def test_effective_without_images_after_the_region_drops_references(self) -> None:
        self.assertEqual(ENCODER_IMAGES_ALL.effective(0), REGION_ONLY)
        self.assertEqual(REFERENCES_ONLY.effective(0), ENCODER_IMAGES_NONE)
        self.assertFalse(REFERENCES_ONLY.effective(0).any)
        self.assertEqual(REGION_ONLY.effective(0), REGION_ONLY)
        self.assertEqual(ENCODER_IMAGES_NONE.effective(0), ENCODER_IMAGES_NONE)

    def test_effective_with_images_after_the_region_keeps_the_switches(self) -> None:
        for switches in (ENCODER_IMAGES_ALL, REGION_ONLY, REFERENCES_ONLY, ENCODER_IMAGES_NONE):
            for extra in (1, 9):
                with self.subTest(switches.tag, extra=extra):
                    self.assertEqual(switches.effective(extra), switches)

    def test_refusals(self) -> None:
        with self.assertRaisesRegex(ValueError, "EncoderImages.region"):
            EncoderImages(region=1, references=True)  # type: ignore[arg-type]
        with self.assertRaisesRegex(ValueError, "EncoderImages.references"):
            EncoderImages(region=True, references=None)  # type: ignore[arg-type]
        for count in (-1, True, 1.0):
            with self.subTest(extra=count), self.assertRaisesRegex(ValueError, "extra_references"):
                ENCODER_IMAGES_ALL.effective(count)  # type: ignore[arg-type]
        for count in (0, -1, False):
            with self.subTest(images=count), self.assertRaisesRegex(ValueError, "image_count"):
                ENCODER_IMAGES_ALL.indices(count)


class EditOptionsEncoderImagesTests(unittest.TestCase):
    def test_the_default_is_all(self) -> None:
        self.assertIs(EditOptions(model_root=ROOT, variant=DIT).encoder_images, ENCODER_IMAGES_ALL)

    def test_a_gguf_without_mmproj_is_taken_only_when_no_image_goes_to_the_encoder(self) -> None:
        options = EditOptions(model_root=ROOT, variant=DIT, encoder=GGUF_WITHOUT_TOWER, encoder_images=ENCODER_IMAGES_NONE)
        self.assertIsNone(options.encoder.vision_path)
        for switches in (ENCODER_IMAGES_ALL, REGION_ONLY, REFERENCES_ONLY):
            with self.subTest(switches.tag), self.assertRaisesRegex(ValueError, "mmproj"):
                EditOptions(model_root=ROOT, variant=DIT, encoder=GGUF_WITHOUT_TOWER, encoder_images=switches)

    def test_an_offered_gguf_without_mmproj_counts_too(self) -> None:
        offered = (EncoderSource("bf16"), GGUF_WITHOUT_TOWER)
        with self.assertRaisesRegex(ValueError, "mmproj"):
            EditOptions(model_root=ROOT, variant=DIT, encoder_formats=offered)
        EditOptions(model_root=ROOT, variant=DIT, encoder_formats=offered, encoder_images=ENCODER_IMAGES_NONE)

    def test_a_gguf_with_mmproj_takes_every_combination(self) -> None:
        for switches in (ENCODER_IMAGES_ALL, REGION_ONLY, REFERENCES_ONLY, ENCODER_IMAGES_NONE):
            with self.subTest(switches.tag):
                self.assertEqual(EditOptions(model_root=ROOT, variant=DIT, encoder=GGUF_WITH_TOWER, encoder_images=switches).encoder_images, switches)

    def test_a_non_encoder_images_value_is_refused(self) -> None:
        for value in (True, "all", (True, True)):
            with self.subTest(value), self.assertRaisesRegex(ValueError, "encoder_images"):
                EditOptions(model_root=ROOT, variant=DIT, encoder_images=value)  # type: ignore[arg-type]


if __name__ == "__main__":
    unittest.main()
