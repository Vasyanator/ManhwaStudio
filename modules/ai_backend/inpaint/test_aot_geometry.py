"""
File: modules/ai_backend/inpaint/test_aot_geometry.py

Purpose:
Characterization tests of `aot.py`'s own working-size geometry and decoding,
run through `AotInpaintService._inpaint_locked` with a stub network (no
weights, CPU only).

Main responsibilities:
- the fit: a larger image is resized with the aspect kept by `INTER_LINEAR`
  (mask `INTER_NEAREST`), a smaller one is left at its size;
- the pad: each axis below 128 px is reflect-padded at the bottom / right on
  its own (no square, no multiple), and the padding is cropped off the answer;
- the network input: the image in [-1, 1] zeroed inside the binary mask;
- the composite: outside the mask byte-equal to the source, inside the
  network answer resized back with `INTER_LINEAR`; an empty mask skips the
  network;
- decoding: a `cv2.error` is logged and the PIL fallback decides.

Notes:
These pin AOT's CURRENT pixels. They differ from `mask_region.py` (INTER_AREA
fit, coverage mask, square multiple-of-`mod` pad), which is why AOT is not
routed through it.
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

from modules.ai_backend.inpaint import aot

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


class AotFitAndPadTests(unittest.TestCase):
    def test_a_larger_image_is_fitted_by_inter_linear_and_padded_per_axis(self) -> None:
        image = _image(300, 200)
        mask = np.zeros((300, 200), dtype=np.uint8)
        mask[40:90, 30:120] = 255
        _out, network = _run(image, mask, 128)

        self.assertEqual(len(network.calls), 1)
        img_t, mask_t = network.calls[0]
        # 300x200 fitted into 128 -> 128x85, then the width alone is padded to 128.
        self.assertEqual(tuple(img_t.shape), (1, 3, 128, 128))
        self.assertEqual(tuple(mask_t.shape), (1, 1, 128, 128))

        working = cv2.resize(image, (85, 128), interpolation=cv2.INTER_LINEAR)
        working_mask = cv2.resize(mask, (85, 128), interpolation=cv2.INTER_NEAREST)
        padded = cv2.copyMakeBorder(working, 0, 0, 0, 43, cv2.BORDER_REFLECT)
        padded_mask = cv2.copyMakeBorder(working_mask, 0, 0, 0, 43, cv2.BORDER_REFLECT)
        expected_mask = torch.from_numpy((padded_mask >= 128).astype(np.float32))[None, None]
        self.assertTrue(torch.equal(mask_t, expected_mask))
        expected_img = torch.from_numpy(padded).permute(2, 0, 1).unsqueeze(0).float() / 127.5 - 1.0
        self.assertTrue(torch.equal(img_t, expected_img * (1 - expected_mask)))

    def test_an_image_within_the_size_is_neither_resized_nor_padded(self) -> None:
        image = _image(200, 150, seed=1)
        mask = np.zeros((200, 150), dtype=np.uint8)
        mask[10:20, 10:20] = 255
        _out, network = _run(image, mask, 2048)
        self.assertEqual(tuple(network.calls[0][0].shape), (1, 3, 200, 150))

    def test_both_axes_below_128_are_padded_independently(self) -> None:
        image = _image(100, 60, seed=2)
        mask = np.zeros((100, 60), dtype=np.uint8)
        mask[5:15, 5:15] = 255
        out, network = _run(image, mask, 2048)
        self.assertEqual(tuple(network.calls[0][0].shape), (1, 3, 128, 128))
        # The padding is cropped off: the answer has the source size.
        self.assertEqual(out.shape, (100, 60, 3))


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
        # A constant answer stays constant through the INTER_LINEAR resize back.
        self.assertTrue(np.all(out[inside] == _STUB_BYTE))

    def test_an_empty_mask_skips_the_network(self) -> None:
        image = _image(64, 64, seed=4)
        out, network = _run(image, np.zeros((64, 64), dtype=np.uint8), 2048)
        self.assertEqual(network.calls, [])
        np.testing.assert_array_equal(out, image)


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
