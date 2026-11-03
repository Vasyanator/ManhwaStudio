"""
File: modules/ai_backend/inpaint/test_mask_region.py

Purpose:
Unit tests for `mask_region.py`: the working-size geometry of the mask-only
inpainters (ZITS, ZITS++).

Main responsibilities:
- `fit_working`: downscale with the aspect kept, never upscale, the binarized
  working mask covers every masked source pixel, refusals;
- `pad_square_mod` / `Padding.crop`: square multiple of `mod`, `min_size`,
  bottom/right symmetric padding (a mask like its image), exact round trip, refusals;
- `extent_mod`: per-axis multiple and floor, the square is its larger side;
- `structure_crop` / `resample_to_extent`: the crop plus margin, and a cropped
  resample equal to the whole-square resize restricted to the extent;
- `restore_and_composite`: outside pixels byte-equal, inside from the result,
  an empty mask returns the original, refusals.
"""

from __future__ import annotations

import unittest

import numpy as np

from modules.ai_backend.inpaint import mask_region as mr


def _image(height: int, width: int, seed: int = 0) -> np.ndarray:
    """A random (H, W, 3) uint8 image."""
    return np.random.default_rng(seed).integers(0, 256, size=(height, width, 3), dtype=np.uint8)


class FitWorkingTests(unittest.TestCase):
    def test_a_larger_image_is_downscaled_with_its_aspect(self) -> None:
        image = _image(300, 1000)
        mask = np.zeros((300, 1000), dtype=np.uint8)
        fitted = mr.fit_working(image, mask, 500)
        self.assertEqual(fitted.image.shape, (150, 500, 3))
        self.assertEqual(fitted.mask.shape, (150, 500))
        self.assertEqual(fitted.source_hw, (300, 1000))
        self.assertAlmostEqual(fitted.scale, 0.5)

    def test_a_smaller_image_is_never_upscaled(self) -> None:
        image = _image(40, 60)
        mask = np.zeros((40, 60), dtype=np.uint8)
        mask[5, 5] = 1
        fitted = mr.fit_working(image, mask, 1024)
        self.assertEqual(fitted.scale, 1.0)
        np.testing.assert_array_equal(fitted.image, image)
        self.assertIsNot(fitted.image, image)
        self.assertEqual(int(fitted.mask[5, 5]), 255)
        self.assertEqual(int(fitted.mask.sum()), 255)

    def test_the_working_mask_covers_a_single_masked_source_pixel(self) -> None:
        image = _image(1000, 1000)
        mask = np.zeros((1000, 1000), dtype=np.uint8)
        mask[501, 777] = 255
        fitted = mr.fit_working(image, mask, 100)
        self.assertEqual(fitted.mask.shape, (100, 100))
        self.assertEqual(int(fitted.mask[50, 77]), 255)
        self.assertTrue(set(np.unique(fitted.mask).tolist()) <= {0, 255})

    def test_the_working_mask_keeps_a_lone_pixel_at_a_large_factor(self) -> None:
        # 2048 -> 64: one working pixel spans 1024 source pixels.
        image = np.zeros((2048, 2048, 3), dtype=np.uint8)
        mask = np.zeros((2048, 2048), dtype=np.uint8)
        mask[1000, 1500] = 1
        fitted = mr.fit_working(image, mask, 64)
        self.assertEqual(int(fitted.mask[31, 46]), 255)
        self.assertEqual(int(np.count_nonzero(fitted.mask)), 1)

    def test_refusals(self) -> None:
        image = _image(10, 10)
        mask = np.zeros((10, 10), dtype=np.uint8)
        with self.assertRaises(ValueError):
            mr.fit_working(image, np.zeros((10, 11), dtype=np.uint8), 64)
        with self.assertRaises(ValueError):
            mr.fit_working(image.astype(np.float32), mask, 64)
        with self.assertRaises(ValueError):
            mr.fit_working(image[..., :2], mask, 64)
        with self.assertRaises(ValueError):
            mr.fit_working(image, mask, 0)
        with self.assertRaises(ValueError):
            mr.fit_working(image, mask.astype(bool), 64)


class PadSquareModTests(unittest.TestCase):
    def test_pads_to_a_square_multiple_and_crops_back_exactly(self) -> None:
        image = _image(300, 200)
        padded, padding = mr.pad_square_mod(image, 32, 256)
        self.assertEqual(padded.shape, (320, 320, 3))
        self.assertEqual((padding.bottom, padding.right), (20, 120))
        np.testing.assert_array_equal(padded[:300, :200], image)
        np.testing.assert_array_equal(padding.crop(padded), image)

    def test_min_size_wins_for_a_small_input(self) -> None:
        mask = np.zeros((10, 20), dtype=np.uint8)
        padded, padding = mr.pad_square_mod(mask, 32, 256)
        self.assertEqual(padded.shape, (256, 256))
        self.assertEqual((padding.bottom, padding.right), (246, 236))

    def test_an_exact_square_multiple_is_unchanged(self) -> None:
        image = _image(64, 64)
        padded, padding = mr.pad_square_mod(image, 32, 0)
        self.assertEqual((padding.bottom, padding.right), (0, 0))
        np.testing.assert_array_equal(padded, image)
        np.testing.assert_array_equal(padding.crop(padded), image)

    def test_padding_mirrors_the_edge(self) -> None:
        arr = np.arange(6, dtype=np.uint8).reshape(2, 3)
        padded, _ = mr.pad_square_mod(arr, 4, 0)
        # numpy "symmetric": the first padded column repeats the last one.
        np.testing.assert_array_equal(padded[:2, 3], arr[:, 2])
        np.testing.assert_array_equal(padded[2, :3], arr[1])

    def test_refusals(self) -> None:
        image = _image(8, 8)
        with self.assertRaises(ValueError):
            mr.pad_square_mod(image, 0, 0)
        with self.assertRaises(ValueError):
            mr.pad_square_mod(image, 32, 100)
        with self.assertRaises(ValueError):
            mr.pad_square_mod(image, 32, -32)
        with self.assertRaises(ValueError):
            mr.pad_square_mod(np.zeros((2, 2, 2, 2), dtype=np.uint8), 32, 0)
        with self.assertRaises(ValueError):
            mr.Padding(bottom=8, right=0).crop(image)

    def test_a_hole_on_the_edge_continues_into_the_padding_like_the_image(self) -> None:
        # Mirrored like the image: a padded pixel is a hole exactly where its mirrored
        # source is one, so no masked content becomes known context.
        mask = np.zeros((40, 50), dtype=np.uint8)
        mask[30:, 45:] = 255
        padded, padding = mr.pad_square_mod(mask, 32, 0)
        self.assertEqual(padded.shape, (64, 64))
        np.testing.assert_array_equal(padding.crop(padded), mask)
        np.testing.assert_array_equal(padded[40:50, :50], mask[::-1][:10])
        np.testing.assert_array_equal(padded[:40, 50:60], mask[:, ::-1][:, :10])


class ExtentModTests(unittest.TestCase):
    def test_each_axis_takes_its_own_multiple_and_floor(self) -> None:
        self.assertEqual(mr.extent_mod(1024, 205, 32, 256), (1024, 256))
        self.assertEqual(mr.extent_mod(205, 1024, 32, 512), (512, 1024))
        self.assertEqual(mr.extent_mod(300, 1500, 32, 256), (320, 1504))
        self.assertEqual(mr.extent_mod(10, 20, 32, 256), (256, 256))

    def test_the_square_side_is_the_larger_extent(self) -> None:
        for height, width in ((300, 200), (1024, 205), (7, 900), (640, 640)):
            padded, _ = mr.pad_square_mod(np.zeros((height, width), np.uint8), 32, 256)
            self.assertEqual(padded.shape[0], max(mr.extent_mod(height, width, 32, 256)))
        self.assertEqual(mr.extent_mod(640, 640, 32, 256), (640, 640))

    def test_refusals(self) -> None:
        for args in ((0, 10, 32, 256), (10, -1, 32, 256), (10, 10, 0, 0), (10, 10, 32, 100), (True, 10, 32, 0)):
            with self.subTest(args=args), self.assertRaises(ValueError):
                mr.extent_mod(*args)


class StructureCropTests(unittest.TestCase):
    def test_the_crop_covers_the_extent_plus_the_margin(self) -> None:
        # 205 of 1024 rows -> ceil(205 * 256 / 1024) = 52 cells, + 8.
        self.assertEqual(mr.structure_crop((1024, 256), 1024, 256, 8), (256, 72))
        self.assertEqual(mr.structure_crop((320, 1504), 1504, 256, 8), (63, 256))
        # Never past the grid, and a whole axis takes no margin.
        self.assertEqual(mr.structure_crop((1000, 1024), 1024, 256, 8), (256, 256))
        self.assertEqual(mr.structure_crop((256, 256), 256, 256, 8), (256, 256))

    def test_refusals(self) -> None:
        for args in (((0, 10), 10, 256, 8), ((11, 10), 10, 256, 8), ((5, 5), 10, 0, 8), ((5, 5), 10, 256, -1)):
            with self.subTest(args=args), self.assertRaises(ValueError):
                mr.structure_crop(*args)


class ResampleToExtentTests(unittest.TestCase):
    def test_a_crop_samples_the_whole_square_grid(self) -> None:
        import torch
        import torch.nn.functional as F

        generator = torch.Generator().manual_seed(0)
        for full, side, extent in ((1024, 800, (800, 256)), (256, 1504, (320, 1504)), (512, 768, (288, 768)), (2048, 1056, (1056, 512))):
            with self.subTest(full=full, side=side, extent=extent):
                grid_full = torch.rand(1, 1, full, full, generator=generator)
                reference = F.interpolate(grid_full, size=(side, side), mode="bilinear", align_corners=False)
                rows, cols = mr.structure_crop(extent, side, full, 2)
                out = mr.resample_to_extent(grid_full[:, :, :rows, :cols], full, side, extent)
                self.assertEqual(tuple(out.shape), (1, 1, *extent))
                torch.testing.assert_close(out, reference[:, :, : extent[0], : extent[1]], rtol=0, atol=1e-6)

    def test_the_whole_square_is_the_plain_resize(self) -> None:
        import torch
        import torch.nn.functional as F

        grid_full = torch.rand(1, 1, 512, 512, generator=torch.Generator().manual_seed(1))
        out = mr.resample_to_extent(grid_full, 512, 736, (736, 736))
        self.assertTrue(torch.equal(out, F.interpolate(grid_full, size=(736, 736), mode="bilinear", align_corners=False)))

    def test_a_crop_too_small_for_the_extent_is_refused(self) -> None:
        import torch

        with self.assertRaises(ValueError):
            mr.resample_to_extent(torch.zeros(1, 1, 10, 256), 256, 1024, (256, 1024))


class RestoreAndCompositeTests(unittest.TestCase):
    def test_outside_pixels_stay_byte_equal_and_inside_come_from_the_result(self) -> None:
        original = _image(100, 80, seed=1)
        mask = np.zeros((100, 80), dtype=np.uint8)
        mask[20:60, 10:50] = 255
        result = np.full((50, 40, 3), 7, dtype=np.uint8)
        out = mr.restore_and_composite(result, original, mask)
        self.assertEqual(out.shape, original.shape)
        self.assertEqual(out.dtype, np.uint8)
        outside = mask == 0
        np.testing.assert_array_equal(out[outside], original[outside])
        self.assertTrue(np.all(out[mask > 0] == 7))

    def test_any_non_zero_mask_value_takes_the_result(self) -> None:
        original = _image(4, 4, seed=2)
        mask = np.zeros((4, 4), dtype=np.uint8)
        mask[1, 1] = 1
        result = np.zeros((4, 4, 3), dtype=np.uint8)
        out = mr.restore_and_composite(result, original, mask)
        np.testing.assert_array_equal(out[1, 1], [0, 0, 0])
        np.testing.assert_array_equal(out[0, 0], original[0, 0])

    def test_an_empty_mask_returns_the_original(self) -> None:
        original = _image(30, 30, seed=3)
        mask = np.zeros((30, 30), dtype=np.uint8)
        out = mr.restore_and_composite(_image(15, 15, seed=4), original, mask)
        np.testing.assert_array_equal(out, original)
        self.assertIsNot(out, original)

    def test_the_full_path_round_trips_the_geometry(self) -> None:
        original = _image(333, 517, seed=5)
        mask = np.zeros((333, 517), dtype=np.uint8)
        mask[100:200, 300:400] = 255
        fitted = mr.fit_working(original, mask, 256)
        padded, padding = mr.pad_square_mod(fitted.image, 32, 256)
        self.assertEqual(padded.shape[0], padded.shape[1])
        self.assertEqual(padded.shape[0] % 32, 0)
        model_out = 255 - padded
        out = mr.restore_and_composite(padding.crop(model_out), original, mask)
        np.testing.assert_array_equal(out[mask == 0], original[mask == 0])

    def test_refusals(self) -> None:
        original = _image(10, 10)
        mask = np.zeros((10, 10), dtype=np.uint8)
        with self.assertRaises(ValueError):
            mr.restore_and_composite(original.astype(np.float32), original, mask)
        with self.assertRaises(ValueError):
            mr.restore_and_composite(original, original, np.zeros((9, 10), dtype=np.uint8))
        with self.assertRaises(ValueError):
            mr.restore_and_composite(original[..., 0], original, mask)


if __name__ == "__main__":
    unittest.main()
