"""
File: modules/ai_backend/inpaint/mask_region.py

Purpose:
The working-size geometry of the mask-only inpainters that answer FINAL pixels
(ZITS, ZITS++): fit the image and mask into the working resolution, pad to the
square multiple their structure stage needs, name the per-axis extent their
texture stage runs on, and bring the result back to the source size
composited inside the mask. Model-agnostic: uint8 numpy arrays in and out.

Main responsibilities:
- `fit_working` - downscale image + mask so the longest side is at most
  `inpaint_size` (never upscale);
- `pad_square_mod` / `Padding.crop` - pad to a square multiple of `mod` (at
  least `min_size`) by mirroring the edge, and undo it;
- `extent_mod` - the per-axis extent (each side its own multiple of `mod`, at
  least `min_size`); the square of `pad_square_mod` is its larger side;
- `structure_crop` / `resample_to_extent` - crop a structure map computed for
  the whole square to the cells an extent needs (plus a margin), and resample
  it onto the square's pixel grid restricted to the extent, so a stage that
  runs on the crop sees the same sampling grid as on the whole square;
- `restore_and_composite` - resize the result back and keep every pixel outside
  the mask byte-equal to the source.

Key declarations:
- `Fitted`, `Padding`, `binarize_mask`.

Notes:
- One mask rule for the whole path: a pixel is to be inpainted when its mask
  value is non-zero (`binarize_mask`).
- The image and its mask are padded the same way (mirrored): a padded pixel is
  known exactly when the source pixel it mirrors is known. A hole touching the
  bottom or right edge therefore continues into the padding. Padding the mask
  with zeros instead would hand the network mirrored copies of the masked
  (to-be-removed) pixels as known context next to the hole: measured with the
  real ZITS weights, text inside such a hole came back (PSNR 15.5 dB against
  20.6 dB mirrored).
- numpy, cv2 and torch are imported lazily inside the functions, so importing
  this module stays cheap.
- `aot.py` keeps its own fit and pad (INTER_LINEAR / INTER_NEAREST fit,
  per-axis reflect pad to >= 128 px); they differ from this module's, so
  routing AOT here would change its pixels (`test_aot_geometry.py`).
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import numpy as np
    import torch


@dataclass(frozen=True)
class Fitted:
    """An image and its mask at the working size.

    `image` is (h, w, 3) uint8 RGB, `mask` (h, w) uint8 with values 0 / 255,
    `source_hw` the (height, width) before fitting, `scale` = working / source
    (1.0 when nothing was resized).
    """

    image: np.ndarray
    mask: np.ndarray
    source_hw: tuple[int, int]
    scale: float


@dataclass(frozen=True)
class Padding:
    """Rows added at the bottom and columns added at the right: by `pad_square_mod`, or to reach an `extent_mod` extent."""

    bottom: int
    right: int

    def crop(self, arr: np.ndarray) -> np.ndarray:
        """Remove this padding from `arr` (H, W) or (H, W, C).

        Raises `ValueError` when `arr` is smaller than the padding.
        """
        height, width = int(arr.shape[0]), int(arr.shape[1])
        if height <= self.bottom or width <= self.right:
            raise ValueError(f"cannot crop padding {self.bottom}x{self.right} from {height}x{width}")
        return arr[: height - self.bottom, : width - self.right]


def binarize_mask(mask: np.ndarray) -> np.ndarray:
    """Map a uint8 (H, W) mask to 0 / 255: non-zero means "inpaint this pixel"."""
    import numpy as np

    return np.where(mask > 0, np.uint8(255), np.uint8(0)).astype(np.uint8)


def _require_image(image: np.ndarray, what: str) -> None:
    """Refuse anything but an (H, W, 3) uint8 array with H, W >= 1."""
    import numpy as np

    if not isinstance(image, np.ndarray) or image.dtype != np.uint8 or image.ndim != 3 or image.shape[2] != 3:
        raise ValueError(f"{what}: expected an (H, W, 3) uint8 array, got {_describe(image)}")
    if image.shape[0] < 1 or image.shape[1] < 1:
        raise ValueError(f"{what}: empty image {image.shape}")


def _require_mask(mask: np.ndarray, hw: tuple[int, int], what: str) -> None:
    """Refuse anything but an (H, W) uint8 array matching `hw`."""
    import numpy as np

    if not isinstance(mask, np.ndarray) or mask.dtype != np.uint8 or mask.ndim != 2:
        raise ValueError(f"{what}: expected an (H, W) uint8 mask, got {_describe(mask)}")
    if (int(mask.shape[0]), int(mask.shape[1])) != hw:
        raise ValueError(f"{what}: mask is {mask.shape[0]}x{mask.shape[1]}, image is {hw[0]}x{hw[1]}")


def _describe(value: object) -> str:
    """Shape and dtype of an array, or the type name of anything else (for error text)."""
    shape = getattr(value, "shape", None)
    dtype = getattr(value, "dtype", None)
    if shape is None:
        return type(value).__name__
    return f"shape {tuple(shape)} dtype {dtype}"


def fit_working(image: np.ndarray, mask: np.ndarray, inpaint_size: int) -> Fitted:
    """Fit `image` (H, W, 3) uint8 and `mask` (H, W) uint8 into `inpaint_size` on the longest side.

    A larger input is downscaled with the aspect kept (each side rounded, at
    least 1) using `INTER_AREA`; a smaller one is returned at its size, never
    upscaled. The working mask is the area-downscaled source mask binarized with
    `> 0`, so every working pixel that covers any masked source pixel is masked:
    the model fills at least everything `restore_and_composite` takes from it.

    Raises `ValueError` for a malformed image or mask, a size mismatch, or
    `inpaint_size < 1`.
    """
    import cv2
    import numpy as np

    _require_image(image, "fit_working image")
    source_hw = (int(image.shape[0]), int(image.shape[1]))
    _require_mask(mask, source_hw, "fit_working")
    if isinstance(inpaint_size, bool) or not isinstance(inpaint_size, int) or inpaint_size < 1:
        raise ValueError(f"fit_working: inpaint_size must be a positive int, got {inpaint_size!r}")

    longest = max(source_hw)
    if longest <= inpaint_size:
        return Fitted(
            image=np.ascontiguousarray(image.copy()),
            mask=binarize_mask(mask),
            source_hw=source_hw,
            scale=1.0,
        )

    scale = inpaint_size / longest
    work_h = max(1, min(inpaint_size, round(source_hw[0] * scale)))
    work_w = max(1, min(inpaint_size, round(source_hw[1] * scale)))
    work_image = cv2.resize(image, (work_w, work_h), interpolation=cv2.INTER_AREA)
    # Area-average the coverage in float32: a uint8 average rounds a lone masked pixel
    # to 0 once a working pixel spans more than ~510 source pixels.
    coverage = cv2.resize((mask > 0).astype(np.float32), (work_w, work_h), interpolation=cv2.INTER_AREA)
    return Fitted(
        image=np.ascontiguousarray(work_image),
        mask=np.where(coverage > 0, np.uint8(255), np.uint8(0)).astype(np.uint8),
        source_hw=source_hw,
        scale=scale,
    )


def _ceil_to_multiple(value: int, mod: int) -> int:
    """The smallest multiple of `mod` (>= 1) that is >= `value` (>= 0)."""
    return (value + mod - 1) // mod * mod


def _require_mod_and_min(mod: object, min_size: object, what: str) -> None:
    """Refuse a `mod` that is not a positive int and a `min_size` that is not a non-negative multiple of it."""
    if isinstance(mod, bool) or not isinstance(mod, int) or mod < 1:
        raise ValueError(f"{what}: mod must be a positive int, got {mod!r}")
    if isinstance(min_size, bool) or not isinstance(min_size, int) or min_size < 0 or min_size % mod != 0:
        raise ValueError(f"{what}: min_size must be a non-negative multiple of {mod}, got {min_size!r}")


def extent_mod(height: int, width: int, mod: int, min_size: int) -> tuple[int, int]:
    """The per-axis working extent `(extent_h, extent_w)` of a `height` x `width` image.

    Each side is rounded up to a multiple of `mod` on its own and is at least
    `min_size`. The square side `pad_square_mod` pads to is the larger of the
    two, so a square input answers `(side, side)`.

    Raises `ValueError` for `height` or `width` < 1 and for the `mod` /
    `min_size` refusals of `pad_square_mod`.
    """
    _require_mod_and_min(mod, min_size, "extent_mod")
    for name, value in (("height", height), ("width", width)):
        if isinstance(value, bool) or not isinstance(value, int) or value < 1:
            raise ValueError(f"extent_mod: {name} must be a positive int, got {value!r}")
    return max(min_size, _ceil_to_multiple(height, mod)), max(min_size, _ceil_to_multiple(width, mod))


def pad_square_mod(arr: np.ndarray, mod: int, min_size: int) -> tuple[np.ndarray, Padding]:
    """Pad `arr` (H, W) or (H, W, C) at the bottom and right to a square side.

    The side is the larger side of `extent_mod(H, W, mod, min_size)`: the
    larger of H and W rounded up to a multiple of `mod`, and at least
    `min_size`. This is IOPaint's `pad_img_to_modulo(square=True)` rule, which
    ZITS runs with `mod = 32`, `min_size = 256`. The new pixels mirror the edge
    (`numpy.pad` mode `symmetric`); pad an image and its mask with this same
    rule (module notes). Returns the padded array and the `Padding` that
    `Padding.crop` removes.

    Raises `ValueError` for `mod < 1`, `min_size < 0`, a `min_size` that is not a
    multiple of `mod`, or an array that is not 2D / 3D with H, W >= 1.
    """
    import numpy as np

    _require_mod_and_min(mod, min_size, "pad_square_mod")
    if not isinstance(arr, np.ndarray) or arr.ndim not in (2, 3) or arr.shape[0] < 1 or arr.shape[1] < 1:
        raise ValueError(f"pad_square_mod: expected an (H, W) or (H, W, C) array, got {_describe(arr)}")

    height, width = int(arr.shape[0]), int(arr.shape[1])
    side = max(extent_mod(height, width, mod, min_size))
    padding = Padding(bottom=side - height, right=side - width)
    pad_width: list[tuple[int, int]] = [(0, padding.bottom), (0, padding.right)]
    if arr.ndim == 3:
        pad_width.append((0, 0))
    return np.ascontiguousarray(np.pad(arr, pad_width, mode="symmetric")), padding


def structure_crop(extent_hw: tuple[int, int], side: int, grid: int, margin: int) -> tuple[int, int]:
    """The (rows, cols) of a `grid` x `grid` structure map to keep for an `extent_hw` region of a `side` square.

    The map covers the whole `side` x `side` square; the region is its top-left
    `extent_hw` (the padding is bottom / right). Each axis keeps the cells the
    region covers plus `margin` cells (the receptive field of whatever runs on
    the cropped map before `resample_to_extent`), never more than `grid`. An
    axis whose extent is the whole side keeps the whole axis.

    Raises `ValueError` for an extent outside `1..side` or a non-positive
    `side` / `grid`, or a negative `margin`.
    """
    if side < 1 or grid < 1 or margin < 0:
        raise ValueError(f"structure_crop: side {side} and grid {grid} must be positive, margin {margin} non-negative")
    kept: list[int] = []
    for extent in extent_hw:
        if not 1 <= extent <= side:
            raise ValueError(f"structure_crop: extent {extent_hw} must lie within 1..{side}")
        cells = 0 if extent == side else margin
        # Ceiling of extent * grid / side in integers: the last cell the region touches.
        kept.append(min(grid, -(-extent * grid // side) + cells))
    return kept[0], kept[1]


def resample_to_extent(cropped: torch.Tensor, full: int, side: int, extent_hw: tuple[int, int]) -> torch.Tensor:
    """Bilinearly bring a top-left crop of a `full` x `full` map onto the `side` x `side` grid; answer the extent.

    `cropped` (B, C, h, w) is rows `:h` and columns `:w` of a map that, uncropped,
    is `full` x `full` and stands for the whole `side` x `side` square. The
    answer (B, C, extent_h, extent_w) holds the values
    `F.interpolate(uncropped, size=(side, side), mode="bilinear",
    align_corners=False)[..., :extent_h, :extent_w]` would hold, as long as the
    crop reaches far enough (`structure_crop`): an uncropped map whose extent is
    the whole square takes exactly that call, a crop the same sampling grid
    through `scale_factor=side / full` without recomputing the scale.

    Raises `ValueError` when the crop is too small to cover the extent.
    """
    import torch.nn.functional as F

    height, width = int(cropped.shape[2]), int(cropped.shape[3])
    if (height, width) == (full, full) and tuple(extent_hw) == (side, side):
        return F.interpolate(cropped, size=(side, side), mode="bilinear", align_corners=False)
    resampled = F.interpolate(cropped, scale_factor=side / full, mode="bilinear", align_corners=False, recompute_scale_factor=False)
    if resampled.shape[2] < extent_hw[0] or resampled.shape[3] < extent_hw[1]:
        raise ValueError(
            f"resample_to_extent: a {height}x{width} crop of a {full} map gives {tuple(resampled.shape[2:])} "
            f"on the {side} grid, smaller than the extent {tuple(extent_hw)}"
        )
    return resampled[:, :, : extent_hw[0], : extent_hw[1]]


def restore_and_composite(result: np.ndarray, original: np.ndarray, mask_u8: np.ndarray) -> np.ndarray:
    """Resize `result` (h, w, 3) uint8 to the size of `original` and composite it inside `mask_u8`.

    The resize is `INTER_LINEAR` (skipped when the sizes already match). Every
    pixel where `mask_u8` (H, W) uint8 is non-zero comes from the resized result,
    every other pixel is `original`'s byte for byte. Returns a new contiguous
    (H, W, 3) uint8 array.

    Raises `ValueError` for a malformed array or a mask that does not match
    `original`.
    """
    import cv2
    import numpy as np

    _require_image(result, "restore_and_composite result")
    _require_image(original, "restore_and_composite original")
    source_hw = (int(original.shape[0]), int(original.shape[1]))
    _require_mask(mask_u8, source_hw, "restore_and_composite")

    if (int(result.shape[0]), int(result.shape[1])) != source_hw:
        result = cv2.resize(result, (source_hw[1], source_hw[0]), interpolation=cv2.INTER_LINEAR)
    inside = (mask_u8 > 0)[..., None]
    return np.ascontiguousarray(np.where(inside, result, original).astype(np.uint8))
