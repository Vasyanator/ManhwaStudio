"""
File: modules/ai_backend/inpaint/lsm_hawp/loader.py

Purpose:
Turns LSM-HAWP weights into a ready `WireframeDetector`: the one place that
reads the authors' `best_lsm_hawp.pth` and the one place that loads a state
dict into the detector. Not vendored: written for ManhwaStudio.

Main responsibilities:
- `read_pth_state_dict` - read the upstream `.pth` checkpoint with
  `torch.load(..., weights_only=True)` and return its `model` state dict;
- `build_detector` - build on the CPU, strict key check, load, eval, then
  place the complete detector on a device in float32.

Notes:
- A checkpoint that `weights_only` refuses is an error naming the file; it is
  never retried with `weights_only=False` (that would run pickled code from a
  downloaded file).
- ZITS++ ships the same weights as safetensors; its service reads them itself
  and calls `build_detector`.
- The only weight placement is `runtime.rocm_mmap_transfer.move_module_to`
  (`PROJECT_RULES.md` "Python backend on ROCm"): the detector is constructed
  and loaded on the CPU, never on the target device, so no checkpoint tensor
  is copied host -> device outside that seam.
"""

from __future__ import annotations

import logging
import pickle
from collections.abc import Mapping
from pathlib import Path

import torch

from ...runtime.rocm_mmap_transfer import move_module_to
from .detector import WireframeDetector

log = logging.getLogger(__name__)

# The upstream checkpoint is `{"model": state_dict, ...}` (ZITS `single_image_test.py`:
# `torch.load(path)['model']`).
_PTH_STATE_DICT_ENTRY = "model"
# How many keys of a mismatch an error message names.
_KEYS_IN_MESSAGE = 8


def read_pth_state_dict(path: Path) -> dict[str, torch.Tensor]:
    """Read the `model` state dict of an upstream `best_lsm_hawp.pth` onto the CPU.

    Raises `FileNotFoundError` when `path` does not exist, and `ValueError` naming
    the file when `torch.load(..., weights_only=True)` refuses it, when it holds no
    `model` mapping, or when an entry of that mapping is not a tensor.
    """
    if not path.is_file():
        raise FileNotFoundError(f"LSM-HAWP checkpoint not found: {path}")
    try:
        checkpoint = torch.load(path, map_location="cpu", weights_only=True)
    except pickle.UnpicklingError as err:
        log.error("LSM-HAWP checkpoint %s refused by torch.load(weights_only=True): %s", path, err)
        raise ValueError(f"LSM-HAWP checkpoint {path} holds objects other than weights: {err}") from err

    if not isinstance(checkpoint, Mapping):
        raise ValueError(f"LSM-HAWP checkpoint {path} is a {type(checkpoint).__name__}, expected a mapping")
    state = checkpoint.get(_PTH_STATE_DICT_ENTRY)
    if not isinstance(state, Mapping):
        raise ValueError(
            f"LSM-HAWP checkpoint {path} has no '{_PTH_STATE_DICT_ENTRY}' state dict "
            f"(top-level keys: {sorted(str(k) for k in checkpoint)[:_KEYS_IN_MESSAGE]})"
        )
    not_tensors = [str(k) for k, v in state.items() if not isinstance(v, torch.Tensor)]
    if not_tensors:
        raise ValueError(f"LSM-HAWP checkpoint {path}: non-tensor entries {not_tensors[:_KEYS_IN_MESSAGE]}")
    return {str(k): v for k, v in state.items()}


def build_detector(state_dict: Mapping[str, torch.Tensor], device: torch.device | str) -> WireframeDetector:
    """Build a `WireframeDetector`, load `state_dict` into it, and return it on `device` in float32 eval mode.

    The detector is built and loaded on the CPU, then moved as one complete
    module through `move_module_to` (the ROCm weight-transfer seam; plain
    `Module.to` everywhere else). The key set must equal the detector's
    exactly. Raises `ValueError` listing the missing and unexpected keys
    otherwise; a shape mismatch raises torch's `RuntimeError` from
    `load_state_dict`; a placement failure (device memory) propagates.
    """
    detector = WireframeDetector()
    expected = set(detector.state_dict().keys())
    given = set(state_dict.keys())
    missing = sorted(expected - given)
    unexpected = sorted(given - expected)
    if missing or unexpected:
        raise ValueError(
            f"LSM-HAWP weights do not match the detector: {len(missing)} missing "
            f"{missing[:_KEYS_IN_MESSAGE]}, {len(unexpected)} unexpected {unexpected[:_KEYS_IN_MESSAGE]}"
        )
    # Loading copies into the module's float32 CPU parameters, so a half-precision
    # file still runs in float32; the placement below casts to float32 as well.
    detector.load_state_dict(dict(state_dict), strict=True)
    move_module_to(detector, device, torch.float32)
    detector.eval()
    log.info("LSM-HAWP detector loaded: %d tensors on %s", len(given), device)
    return detector
