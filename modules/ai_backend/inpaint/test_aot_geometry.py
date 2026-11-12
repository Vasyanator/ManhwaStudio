"""
File: modules/ai_backend/inpaint/test_aot_geometry.py

Purpose:
Contract tests of `aot.py`'s working-size geometry and decoding, run through
`AotInpaintService._inpaint_locked` with a stub network (no weights, CPU
only), plus the generator's real input-size constraints on random weights.

Main responsibilities:
- the geometry is `mask_region.py`'s: the network input is the top-left
  `extent_mod(_PAD_MOD, _MIN_WORKING_SIZE)` extent of `pad_square_mod` over
  `fit_working`'s image and coverage mask, zeroed inside the mask;
- shapes: every working side is a multiple of `_PAD_MOD` and at least
  `_MIN_WORKING_SIZE`, and the answer has the source size;
- the composite: outside the mask byte-equal to the source, inside the
  network answer; an empty mask skips the network; a malformed mask raises;
- `_PAD_MOD` / `_MIN_WORKING_SIZE` satisfy the real `AOTGenerator`;
- decoding: a `cv2.error` is logged and the PIL fallback decides.
"""

from __future__ import annotations

import io
import unittest
from typing import Any
from unittest import mock

import cv2
import numpy as np
import torch
from PIL import Image

from modules.ai_backend.inpaint import aot, mask_region

#: The stub network's constant answer, in the model's [-1, 1] range.
_STUB_VALUE = 0.5
#: `_STUB_VALUE` as the service maps it to bytes: round((0.5 + 1) * 127.5) = 191.
_STUB_BYTE = 191


class _StubNetwork:
    """Stands in for `AOTGenerator`: records its inputs, answers a constant image."""

    def __init__(self) -> None:
        self.calls: list[tuple[torch.Tensor, torch.Tensor]] = []

    def __call__(self, img: torch.Tensor, mask: torch.Tensor) -> torch.Tensor:
        self.calls.append((img.clone(), mask.clone()))
        return torch.full_like(img, _STUB_VALUE)


def _service() -> aot.AotInpaintService:
    """A service without `__init__`: the geometry and decode paths touch no instance state."""
    return object.__new__(aot.AotInpaintService)


def _image(height: int, width: int, seed: int = 0) -> np.ndarray:
    """A random (H, W, 3) uint8 RGB image."""
    return np.random.default_rng(seed).integers(0, 256, size=(height, width, 3), dtype=np.uint8)


def _run(image: np.ndarray, mask: np.ndarray, inpaint_size: int) -> tuple[np.ndarray, _StubNetwork]:
    """`_inpaint_locked` on CPU with a fresh stub network."""
    network = _StubNetwork()
    out = _service()._inpaint_locked(network, image_rgb=image, mask_u8=mask, inpaint_size=inpaint_size, device="cpu")  # type: ignore[arg-type]
    return out, network


def _png(array: np.ndarray, mode: str) -> bytes:
    """`array` encoded as PNG through PIL."""
    with io.BytesIO() as buffer:
        Image.fromarray(array, mode=mode).save(buffer, format="PNG")
        return buffer.getvalue()


def _expected_network_input(image: np.ndarray, mask: np.ndarray, inpaint_size: int) -> tuple[torch.Tensor, torch.Tensor]:
    """The (image, mask) tensors `mask_region`'s geometry gives the network, built from its public functions."""
    fitted = mask_region.fit_working(image, mask, inpaint_size)
    square_image, _ = mask_region.pad_square_mod(fitted.image, aot._PAD_MOD, aot._MIN_WORKING_SIZE)
    square_mask, _ = mask_region.pad_square_mod(fitted.mask, aot._PAD_MOD, aot._MIN_WORKING_SIZE)
    extent_h, extent_w = mask_region.extent_mod(fitted.image.shape[0], fitted.image.shape[1], aot._PAD_MOD, aot._MIN_WORKING_SIZE)
    mask_t = torch.from_numpy((square_mask[:extent_h, :extent_w] > 0).astype(np.float32))[None, None]
    img_t = torch.from_numpy(np.ascontiguousarray(square_image[:extent_h, :extent_w])).permute(2, 0, 1).unsqueeze(0).float() / 127.5 - 1.0
    return img_t * (1 - mask_t), mask_t


class AotGeometryTests(unittest.TestCase):
    def test_the_network_input_is_mask_regions_fit_and_pad(self) -> None:
        image = _image(300, 200)
        mask = np.zeros((300, 200), dtype=np.uint8)
        mask[40:90, 30:120] = 255
        _out, network = _run(image, mask, 128)

        self.assertEqual(len(network.calls), 1)
        img_t, mask_t = network.calls[0]
        # 300x200 fitted into 128 -> 128x85; the width is padded to the 128 floor.
        self.assertEqual(tuple(img_t.shape), (1, 3, 128, 128))
        expected_img, expected_mask = _expected_network_input(image, mask, 128)
        self.assertTrue(torch.equal(mask_t, expected_mask))
        self.assertTrue(torch.equal(img_t, expected_img))

    def test_a_long_image_runs_on_its_per_axis_extent_not_the_square(self) -> None:
        image = _image(300, 1000, seed=6)
        mask = np.zeros((300, 1000), dtype=np.uint8)
        mask[100:120, 400:700] = 255
        out, network = _run(image, mask, 2048)
        # 300 and 1000 are multiples of 4 above the floor: no resize, no pad.
        self.assertEqual(tuple(network.calls[0][0].shape), (1, 3, 300, 1000))
        self.assertEqual(out.shape, image.shape)

    def test_every_working_side_is_a_padded_multiple_of_the_mod(self) -> None:
        for height, width in ((100, 60), (130, 201), (257, 333), (5, 3)):
            with self.subTest(size=(height, width)):
                image = _image(height, width, seed=height)
                mask = np.zeros((height, width), dtype=np.uint8)
                mask[: max(1, height // 3), : max(1, width // 3)] = 255
                out, network = _run(image, mask, 2048)
                _, _, net_h, net_w = network.calls[0][0].shape
                for side, source in ((net_h, height), (net_w, width)):
                    self.assertEqual(side % aot._PAD_MOD, 0)
                    self.assertGreaterEqual(side, max(aot._MIN_WORKING_SIZE, source))
                # The padding is cropped off: the answer has the source size.
                self.assertEqual(out.shape, (height, width, 3))

    def test_a_tiny_masked_pixel_survives_the_downscale(self) -> None:
        # The coverage rule: any working pixel touching a masked source pixel is masked.
        image = _image(1000, 1000, seed=7)
        mask = np.zeros((1000, 1000), dtype=np.uint8)
        mask[501, 333] = 255
        out, network = _run(image, mask, 256)
        self.assertGreater(int(network.calls[0][1].sum()), 0)
        self.assertEqual(int(out[501, 333, 0]), _STUB_BYTE)


class AotCompositeTests(unittest.TestCase):
    def test_outside_the_mask_is_byte_equal_and_inside_is_the_network_answer(self) -> None:
        image = _image(300, 200, seed=3)
        mask = np.zeros((300, 200), dtype=np.uint8)
        mask[40:90, 30:120] = 255
        out, _network = _run(image, mask, 128)
        self.assertEqual(out.shape, image.shape)
        self.assertEqual(out.dtype, np.uint8)
        inside = mask > 0
        np.testing.assert_array_equal(out[~inside], image[~inside])
        # A constant answer stays constant through the resize back.
        self.assertTrue(np.all(out[inside] == _STUB_BYTE))

    def test_the_answer_equals_mask_regions_restore_and_composite(self) -> None:
        image = _image(130, 201, seed=8)
        mask = np.zeros((130, 201), dtype=np.uint8)
        mask[20:70, 50:150] = 255
        out, _network = _run(image, mask, 2048)
        expected = mask_region.restore_and_composite(np.full_like(image, _STUB_BYTE), image, mask)
        np.testing.assert_array_equal(out, expected)

    def test_an_empty_mask_skips_the_network(self) -> None:
        image = _image(64, 64, seed=4)
        out, network = _run(image, np.zeros((64, 64), dtype=np.uint8), 2048)
        self.assertEqual(network.calls, [])
        np.testing.assert_array_equal(out, image)

    def test_a_mismatched_mask_raises(self) -> None:
        with self.assertRaises(ValueError):
            _run(_image(64, 64), np.zeros((64, 63), dtype=np.uint8), 2048)


class AotGeneratorConstraintTests(unittest.TestCase):
    """`_PAD_MOD` / `_MIN_WORKING_SIZE` against the real generator (random weights)."""

    def test_the_pad_parameters_satisfy_the_generator(self) -> None:
        torch.manual_seed(0)
        model = aot.AOTGenerator().eval()
        side = aot._MIN_WORKING_SIZE
        with torch.no_grad():
            # A mod-aligned input comes back at its own size.
            out = model(torch.zeros(1, 3, side, side + aot._PAD_MOD), torch.zeros(1, 1, side, side + aot._PAD_MOD))
            self.assertEqual(tuple(out.shape[2:]), (side, side + aot._PAD_MOD))
            # An unaligned one does not: the reason for `_PAD_MOD`.
            out = model(torch.zeros(1, 3, side + 2, side), torch.zeros(1, 1, side + 2, side))
            self.assertNotEqual(tuple(out.shape[2:]), (side + 2, side))
            # Below the reflection-pad limit the generator refuses: the reason for a floor.
            with self.assertRaises(RuntimeError):
                model(torch.zeros(1, 3, 64, 64), torch.zeros(1, 1, 64, 64))


class AotDecodeTests(unittest.TestCase):
    def _failing_imdecode(self, *_args: Any) -> None:
        raise cv2.error("refused by the test")

    def test_a_cv2_error_on_the_image_is_logged_and_pil_decodes(self) -> None:
        image = _image(8, 6, seed=5)
        with mock.patch.object(cv2, "imdecode", self._failing_imdecode), self.assertLogs(aot.log, "WARNING") as logs:
            decoded = _service()._decode_image_rgb(_png(image, "RGB"))
        np.testing.assert_array_equal(decoded, image)
        self.assertIn("cv2 could not decode the image", logs.output[0])

    def test_a_cv2_error_on_the_mask_is_logged_and_pil_decodes(self) -> None:
        mask = np.zeros((8, 6), dtype=np.uint8)
        mask[2:4, 1:3] = 9
        with mock.patch.object(cv2, "imdecode", self._failing_imdecode), self.assertLogs(aot.log, "WARNING") as logs:
            decoded = _service()._decode_mask(_png(mask, "L"), expected_hw=(8, 6))
        np.testing.assert_array_equal(decoded, np.where(mask > 0, 255, 0).astype(np.uint8))
        self.assertIn("cv2 could not decode the mask", logs.output[0])

    def test_bytes_neither_decoder_reads_raise_from_pil(self) -> None:
        with self.assertLogs(aot.log, "WARNING"), self.assertRaises(Exception) as caught:
            _service()._decode_image_rgb(b"")
        self.assertIsInstance(caught.exception, (OSError, ValueError))


if __name__ == "__main__":
    unittest.main()
