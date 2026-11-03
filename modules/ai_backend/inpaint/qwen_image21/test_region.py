"""
File: modules/ai_backend/inpaint/qwen_image21/test_region.py

Purpose:
`region.py` over the real service (`ServiceRig`): the ring `draw_mask_ring` draws and
what reaches the encoders (the ring stays on the VAE's region when the tower does not
see it), the region and the references in order, the raw answer and its encoder mode,
the refusals before any load, the progress frames and a cancel.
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
from .config import PASSES
from .service import Qwen21Canceled


def png(array: np.ndarray, mode: str) -> bytes:
    with io.BytesIO() as buffer:
        Image.fromarray(array, mode).save(buffer, format="PNG")
        return buffer.getvalue()


def checker() -> np.ndarray:
    array = np.zeros((SIZE, SIZE, 3), dtype=np.uint8)
    array[..., 0] = 200
    array[::2, ::2, 1] = 90
    return array


def box_mask() -> np.ndarray:
    mask = np.zeros((SIZE, SIZE), dtype=np.uint8)
    mask[32:96, 32:96] = 255
    return mask


def red_pixels(array: np.ndarray) -> np.ndarray:
    """Where `array` holds exactly the ring's colour."""
    return (array == np.array(region.RING_RGB, dtype=np.uint8)).all(axis=-1)


class RingTests(unittest.TestCase):
    def grey(self, width: int, height: int) -> np.ndarray:
        return np.full((height, width, 3), 77, dtype=np.uint8)

    def test_the_ring_at_the_reference_side(self) -> None:
        mask = np.zeros((1024, 1024), dtype=np.uint8)
        mask[100:201, 300:501] = 255
        red = red_pixels(region.draw_mask_ring(self.grey(1024, 1024), mask)[0])
        expected = np.zeros((1024, 1024), dtype=bool)
        expected[94:207, 294:507] = True
        expected[98:203, 298:503] = False
        self.assertEqual(red.tolist(), expected.tolist())

    def test_the_ring_never_touches_an_inner_mask(self) -> None:
        mask = np.zeros((SIZE, SIZE), dtype=np.uint8)
        mask[40:90, 50:120] = 255
        mask[90:100, 110:120] = 255
        mask[60:70, 70:80] = 0
        source = checker()
        ringed, _ = region.draw_mask_ring(source, mask)
        changed = (ringed != source).any(axis=-1)
        self.assertTrue(changed.any())
        self.assertFalse((changed & (mask > 0)).any(), "no ring pixel lies inside the mask")
        self.assertEqual(ringed[mask > 0].tolist(), source[mask > 0].tolist())
        self.assertTrue(red_pixels(ringed)[changed].all())
        rows, columns = np.flatnonzero(changed.any(axis=1)), np.flatnonzero(changed.any(axis=0))
        self.assertTrue(rows[0] < 40 and rows[-1] >= 100 and columns[0] < 50 and columns[-1] >= 120, "the whole box is enclosed")

    def test_the_sizes_scale_with_the_longer_side(self) -> None:
        # (width, height) -> (stroke, outer margin).
        cases = {(128, 128): (2, 3), (512, 512): (2, 3), (1024, 512): (4, 6), (1440, 1440): (6, 8)}
        for (width, height), (stroke, margin) in cases.items():
            with self.subTest(width=width, height=height):
                mask = np.zeros((height, width), dtype=np.uint8)
                mask[height // 2, width // 2] = 255
                red = red_pixels(region.draw_mask_ring(self.grey(width, height), mask)[0])
                column = np.flatnonzero(red[:, width // 2])
                self.assertEqual(column[0], height // 2 - margin)
                self.assertEqual(int(np.count_nonzero(column < height // 2)), stroke)

    def test_a_side_outside_the_frame_is_not_drawn(self) -> None:
        mask = np.zeros((SIZE, SIZE), dtype=np.uint8)
        mask[0:40, 50:80] = 255
        red = red_pixels(region.draw_mask_ring(self.grey(SIZE, SIZE), mask)[0])
        self.assertFalse(red[0:40, 50:80].any(), "no top side")
        self.assertTrue(red[0, 40:50].any(), "the left side runs to the frame's edge")
        self.assertTrue(red[42, 50:80].all(), "the bottom side is there")

    def test_a_side_partly_outside_the_frame_keeps_what_fits(self) -> None:
        mask = np.zeros((SIZE, SIZE), dtype=np.uint8)
        mask[2:40, 50:80] = 255
        red = red_pixels(region.draw_mask_ring(self.grey(SIZE, SIZE), mask)[0])
        self.assertEqual(np.flatnonzero(red[:, 65]).tolist()[:1], [0], "the row a stroke of 2 at margin 3 leaves")
        self.assertFalse(red[1:40, 50:80].any())

    def test_no_side_fits_and_the_copy_is_unchanged(self) -> None:
        source = checker()
        ringed, box = region.draw_mask_ring(source, np.full((SIZE, SIZE), 255, dtype=np.uint8))
        self.assertEqual(ringed.tolist(), source.tolist())
        self.assertIsNot(ringed, source)
        self.assertIsNone(box)

    def test_the_box_is_the_rings_outer_rectangle_with_exclusive_ends(self) -> None:
        mask = np.zeros((1024, 1024), dtype=np.uint8)
        mask[100:201, 300:501] = 255
        ringed, box = region.draw_mask_ring(self.grey(1024, 1024), mask)
        self.assertEqual(box, [294, 94, 507, 207])
        rows, columns = np.flatnonzero(red_pixels(ringed).any(axis=1)), np.flatnonzero(red_pixels(ringed).any(axis=0))
        self.assertEqual([columns[0], rows[0], columns[-1] + 1, rows[-1] + 1], box)

    def test_the_box_is_clamped_to_the_frame(self) -> None:
        mask = np.zeros((SIZE, SIZE), dtype=np.uint8)
        mask[0:40, 100:SIZE] = 255
        self.assertEqual(region.draw_mask_ring(self.grey(SIZE, SIZE), mask)[1], [97, 0, SIZE, 43])

    def test_refusals(self) -> None:
        with self.assertRaisesRegex(ValueError, "не совпадает"):
            region.draw_mask_ring(checker(), np.zeros((SIZE, SIZE // 2), dtype=np.uint8))
        with self.assertRaisesRegex(ValueError, "маска пуста"):
            region.draw_mask_ring(checker(), np.zeros((SIZE, SIZE), dtype=np.uint8))

    def test_the_source_array_is_left_alone(self) -> None:
        source = checker()
        region.draw_mask_ring(source, box_mask())
        self.assertEqual(source.tolist(), checker().tolist())


class EditTests(unittest.TestCase):
    def setUp(self) -> None:
        self.rig = ServiceRig(self)

    def edit(self, *, region_png: bytes | None = None, mask: np.ndarray | None = None, references: tuple[bytes, ...] = (), **kwargs: Any) -> dict[str, Any]:
        params = kwargs.pop("params", {})
        return region.edit_region_bytes(self.rig.service, region_png or png(checker(), "RGB"), png(box_mask() if mask is None else mask, "L"), references, self.rig.params(**params), **kwargs)

    def test_the_encoders_see_the_ring_and_the_image_digest_covers_it(self) -> None:
        self.edit()
        self.assertEqual(np.asarray(self.rig.batches[-1][1][0]).tolist(), region.draw_mask_ring(checker(), box_mask())[0].tolist())
        self.edit(params={"seed": 3})
        self.assertEqual(len(self.rig.encodes), 1, "the same ring is the same input")
        other = np.zeros((SIZE, SIZE), dtype=np.uint8)
        other[16:48, 16:48] = 255
        self.edit(mask=other, params={"seed": 3})
        self.assertEqual(len(self.rig.encodes), 2, "another ring is another input")

    def test_without_the_region_in_the_tower_the_vae_still_sees_the_ring(self) -> None:
        answer = self.edit(params={"region_to_encoder": False, "references_to_encoder": False})
        self.assertEqual(self.rig.batches[-1][1], ())
        self.assertEqual(answer["ring_box"], [29, 29, 99, 99])
        self.assertEqual(answer["applied"]["encoder_mode"], "text")
        seen = self.rig.vaes[-1].encoded[0]
        ringed = region.draw_mask_ring(checker(), box_mask())[0]
        # The VAE's input is the ringed region scaled to -1..1.
        self.assertAlmostEqual(float(seen[0, 29, 50]), ringed[29, 50, 0] / 127.5 - 1, places=5)
        self.assertAlmostEqual(float(seen[1, 29, 50]), ringed[29, 50, 1] / 127.5 - 1, places=5)

    def test_the_answer_reports_the_ring_box(self) -> None:
        self.assertEqual(self.edit()["ring_box"], region.draw_mask_ring(checker(), box_mask())[1])
        self.assertEqual(self.edit()["ring_box"], [29, 29, 99, 99])
        self.assertIsNone(self.edit(mask=np.full((SIZE, SIZE), 255, dtype=np.uint8), params={"whole_region": True})["ring_box"], "a whole-region run")
        self.assertIsNone(self.edit(mask=np.full((SIZE, SIZE), 255, dtype=np.uint8))["ring_box"], "no side fits")

    def test_a_marks_overlay_stays_under_the_ring(self) -> None:
        marked = checker()
        marked[24:36, 20:108] = (0, 255, 0)
        self.edit(region_png=png(marked, "RGB"))
        seen = np.asarray(self.rig.batches[-1][1][0])
        self.assertEqual(seen.tolist(), region.draw_mask_ring(marked, box_mask())[0].tolist())
        self.assertTrue(red_pixels(seen)[29, 40:90].all(), "the ring's top side crosses the marks")

    def test_a_whole_region_run_shows_the_source_unchanged(self) -> None:
        self.edit(mask=np.full((SIZE, SIZE), 255, dtype=np.uint8), params={"whole_region": True})
        self.assertEqual(np.asarray(self.rig.batches[-1][1][0]).tolist(), checker().tolist())

    def test_the_references_follow_the_region(self) -> None:
        self.edit(references=(png(np.full((64, 64, 3), 9, dtype=np.uint8), "RGB"),))
        self.assertEqual([image.size for image in self.rig.batches[-1][1]], [(SIZE, SIZE), (64, 64)])

    def test_the_answer_has_the_protocols_keys(self) -> None:
        answer = self.edit(params={"seed": 5, "format": "q4_k_m"})
        self.assertEqual(set(answer), {"image_png", "seed", "steps", "width", "height", "text_tokens", "applied", "vram_step", "ram_step", "vram_step_effective", "ram_step_effective", "degraded", "degrade_reason", "ring_box"})
        self.assertEqual(answer["applied"], {"format": "q4_k_m", "fp8_compute": None, "compute_path": "gguf", "encoder_mode": "vl", "ae_dtype": "float32"})
        self.assertEqual((answer["seed"], answer["steps"], answer["width"], answer["height"]), (5, PASSES, SIZE, SIZE))
        with Image.open(io.BytesIO(answer["image_png"])) as image:
            self.assertEqual((image.size, image.mode), ((SIZE, SIZE), "RGB"))

    def test_a_null_seed_is_drawn_and_echoed(self) -> None:
        self.assertIsInstance(self.edit()["seed"], int)

    def test_whole_region_needs_a_solid_mask(self) -> None:
        self.edit(mask=np.full((SIZE, SIZE), 255, dtype=np.uint8), params={"whole_region": True})
        with self.assertRaises(ValueError):
            self.edit(params={"whole_region": True})

    def test_refusals_before_any_load(self) -> None:
        cases: list[tuple[str, dict[str, Any]]] = [
            ("маска пуста", {"mask": np.zeros((SIZE, SIZE), dtype=np.uint8)}),
            ("Пустой запрос", {"params": {"prompt": " "}}),
            ("кратны 32", {"region_png": png(np.zeros((144, 128, 3), dtype=np.uint8), "RGB"), "mask": np.zeros((144, 128), dtype=np.uint8)}),
            ("слишком много референсов", {"references": (png(np.zeros((64, 64, 3), dtype=np.uint8), "RGB"),) * 10}),
            ("референс №1 не читается", {"references": (b"nonsense",)}),
            ("референс №1 пуст", {"references": (b"",)}),
            (r"референс №1 \(поле «reference_lens»\)", {"references": (png(np.zeros((16, 16, 3), dtype=np.uint8), "RGB"),)}),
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
        generate = [frame for frame in frames if frame["phase"] == "generate" and frame["step"]]
        self.assertEqual([(frame["step"], frame["total"]) for frame in generate], [(step, PASSES) for step in range(1, PASSES + 1)])
        self.assertTrue({frame.get("file_component") for frame in frames} >= {"transformer", "text_encoder", "vae"})

    def test_should_cancel_stops_the_run(self) -> None:
        with self.assertRaises(Qwen21Canceled):
            self.edit(should_cancel=lambda: True)
        self.assertEqual(self.rig.dits, [])
