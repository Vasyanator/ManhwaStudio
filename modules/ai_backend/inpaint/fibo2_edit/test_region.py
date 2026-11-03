"""
File: modules/ai_backend/inpaint/fibo2_edit/test_region.py

Purpose:
`region.py` over the real service (`ServiceRig`): `grey_out`, what the encoders
receive with and without a mask, the raw answer, the refusals before any load, the
progress frames and a cancel.
"""

from __future__ import annotations

import io
import unittest
from typing import Any

import numpy as np
from PIL import Image

from ..edit_engine.region_host import progress_stages
from . import region
from ._service_test_fixtures import SIZE, ServiceRig
from .service import Fibo2Canceled


def png(array: np.ndarray, mode: str) -> bytes:
    with io.BytesIO() as buffer:
        Image.fromarray(array, mode).save(buffer, format="PNG")
        return buffer.getvalue()


def checker() -> np.ndarray:
    array = np.zeros((SIZE, SIZE, 3), dtype=np.uint8)
    array[..., 0] = 200
    array[::2, ::2, 1] = 90
    return array


def box_mask(value: int = 255) -> np.ndarray:
    mask = np.zeros((SIZE, SIZE), dtype=np.uint8)
    mask[32:96, 32:96] = value
    return mask


class GreyOutTests(unittest.TestCase):
    def test_at_128_and_above_becomes_flat_grey(self) -> None:
        region_rgb = np.full((2, 2, 3), 7, dtype=np.uint8)
        mask = np.array([[127, 128], [255, 0]], dtype=np.uint8)
        greyed = region.grey_out(region_rgb, mask)
        self.assertEqual(greyed.tolist(), [[[7, 7, 7], [128, 128, 128]], [[128, 128, 128], [7, 7, 7]]])

    def test_the_input_is_left_untouched(self) -> None:
        region_rgb = np.full((2, 2, 3), 7, dtype=np.uint8)
        region.grey_out(region_rgb, np.full((2, 2), 255, dtype=np.uint8))
        self.assertEqual(int(region_rgb.max()), 7)

    def test_shapes_must_agree(self) -> None:
        with self.assertRaisesRegex(ValueError, "форма"):
            region.grey_out(np.zeros((2, 2, 3), dtype=np.uint8), np.zeros((2, 3), dtype=np.uint8))
        with self.assertRaisesRegex(ValueError, "форма"):
            region.grey_out(np.zeros((2, 2), dtype=np.uint8), np.zeros((2, 2), dtype=np.uint8))


class EditTests(unittest.TestCase):
    def setUp(self) -> None:
        self.rig = ServiceRig(self)

    def edit(self, *, region_png: bytes | None = None, mask: np.ndarray | None = None, references: tuple[bytes, ...] = (), **kwargs: Any) -> dict[str, Any]:
        params = kwargs.pop("params", {})
        return region.edit_region_bytes(self.rig.service, region_png or png(checker(), "RGB"), png(box_mask() if mask is None else mask, "L"), references, self.rig.params(**params), **kwargs)

    def test_both_encoders_receive_the_greyed_pixels(self) -> None:
        self.edit()
        _instruction, shown = self.rig.batches[-1]
        pixels = np.asarray(shown)
        self.assertEqual(pixels[40, 40].tolist(), [128, 128, 128])
        self.assertEqual(pixels[0, 0].tolist(), [200, 90, 0])
        ae_image = self.rig.aes[-1].encoded[-1]
        self.assertAlmostEqual(float(ae_image[0, 40, 40]), 128 / 127.5 - 1, places=5)
        self.assertAlmostEqual(float(ae_image[0, 0, 0]), 200 / 127.5 - 1, places=5)

    def test_a_faint_mask_pixel_stays_visible(self) -> None:
        mask = box_mask()
        mask[0, 0] = 127
        self.edit(mask=mask)
        self.assertEqual(np.asarray(self.rig.batches[-1][1])[0, 0].tolist(), [200, 90, 0])

    def test_whole_region_shows_the_source(self) -> None:
        self.edit(mask=np.full((SIZE, SIZE), 255, dtype=np.uint8), params={"whole_region": True})
        self.assertEqual(np.asarray(self.rig.batches[-1][1])[40, 40].tolist(), np.asarray(checker())[40, 40].tolist())

    def test_a_changed_mask_encodes_again_and_a_same_one_does_not(self) -> None:
        self.edit(params={"seed": 1})
        self.edit(params={"seed": 2})
        self.assertEqual(len(self.rig.encodes), 1)
        self.edit(mask=box_mask() // 2 + (box_mask() // 2).clip(0, 1), params={"seed": 3})
        self.assertEqual(len(self.rig.encodes), 1, "an equal binarization is an equal input")
        other = np.zeros((SIZE, SIZE), dtype=np.uint8)
        other[0:16, 0:16] = 255
        self.edit(mask=other, params={"seed": 3})
        self.assertEqual(len(self.rig.encodes), 2)

    def test_the_answer_has_the_protocols_keys(self) -> None:
        answer = self.edit(params={"seed": 5, "format": "q4_k_m"})
        self.assertEqual(set(answer), {"image_png", "seed", "steps", "width", "height", "text_tokens", "applied", "vram_step", "ram_step", "vram_step_effective", "ram_step_effective", "degraded", "degrade_reason"})
        self.assertEqual(answer["applied"], {"format": "q4_k_m", "fp8_compute": None, "compute_path": "gguf", "encoder_mode": "vl", "ae_dtype": "float32"})
        self.assertEqual((answer["seed"], answer["steps"], answer["width"], answer["height"]), (5, 4, SIZE, SIZE))
        with Image.open(io.BytesIO(answer["image_png"])) as image:
            self.assertEqual((image.size, image.mode), ((SIZE, SIZE), "RGB"))

    def test_a_null_seed_is_drawn_and_echoed(self) -> None:
        self.assertIsInstance(self.edit()["seed"], int)

    def test_refusals_before_any_load(self) -> None:
        cases: list[tuple[str, dict[str, Any]]] = [
            ("reference_lens", {"references": (b"x",)}),
            ("маска пуста", {"mask": np.zeros((SIZE, SIZE), dtype=np.uint8)}),
            ("маска пуста", {"mask": np.full((SIZE, SIZE), 127, dtype=np.uint8)}),
            ("Пустой запрос", {"params": {"prompt": " "}}),
            ("кратны 16", {"region_png": png(np.zeros((120, 128, 3), dtype=np.uint8), "RGB"), "mask": np.zeros((120, 128), dtype=np.uint8)}),
            ("", {"mask": box_mask(), "params": {"whole_region": True}}),
        ]
        for pattern, kwargs in cases:
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                self.edit(**kwargs)
        self.assertEqual(self.rig.dits, [])

    def test_frames_walk_the_stages(self) -> None:
        frames: list[dict[str, Any]] = []
        self.edit(progress_callback=lambda phase, step, total, label, **extra: frames.append({"phase": phase, "step": step, "total": total, **extra}))
        stages = [frame["stage"] for frame in frames]
        self.assertEqual(stages[0], "prepare")
        self.assertEqual(sorted(set(stages), key=stages.index), [stage for stage in progress_stages() if stage in set(stages)])
        self.assertEqual({frame["phase"] for frame in frames}, {"load", "generate"})
        generate = [frame for frame in frames if frame["phase"] == "generate" and frame["step"]]
        self.assertEqual([(frame["step"], frame["total"]) for frame in generate], [(1, 4), (2, 4), (3, 4), (4, 4)])
        self.assertTrue({frame.get("file_component") for frame in frames} >= {"transformer", "text_encoder", "vae"})

    def test_should_cancel_stops_the_run(self) -> None:
        with self.assertRaises(Fibo2Canceled):
            self.edit(should_cancel=lambda: True)
        self.assertEqual(self.rig.dits, [])
