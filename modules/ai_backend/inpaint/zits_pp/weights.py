"""
File: modules/ai_backend/inpaint/zits_pp/weights.py

Purpose:
Turns the two pinned ZITS++ safetensors files into ready networks: the one
place that reads `last.safetensors` / `best_lsm_hawp.safetensors`, picks the
inference tensors and builds the frozen architecture around them.

Main responsibilities:
- `read_inference_state` - the `structure_upsample`, `edgeline_tsr` and
  `ftr_ema` tensors of `last.safetensors`, grouped; the groups inference never reads
  are dropped by name with a logged count; anything else is refused;
- `read_lsm_hawp_state` - the detector's tensors;
- `build_networks` - strict key check per network and load on the CPU, then
  placement on a device in float32, eval (`ZitsPpNetworks`);
- `load_line_detector` - `inpaint.lsm_hawp.loader.build_detector` over the
  safetensors copy (its key names equal the vendored detector's).

Notes:
- `safetensors.safe_open` maps the file and only the selected tensors are
  copied out, so the ~454 MB of training-only groups are never read into
  process memory.
- The architecture comes from `config.py` constants and the vendored classes;
  no class name is ever taken from a file.
- Every network is placed as one complete module through
  `runtime.rocm_mmap_transfer.move_module_to` (the mandatory ROCm
  weight-transfer seam, `PROJECT_RULES.md`); never a bare `Module.to(device)`.
"""

from __future__ import annotations

import logging
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from ...runtime.rocm_mmap_transfer import move_module_to
from . import config as cfg

if TYPE_CHECKING:
    import torch
    from torch import nn

    from ..lsm_hawp.detector import WireframeDetector

log = logging.getLogger(__name__)

# How many keys of a mismatch an error message names.
_KEYS_IN_MESSAGE = 8


@dataclass
class ZitsPpNetworks:
    """The three ZITS++ inference networks, in eval mode on one device, float32."""

    structure_upsample: nn.Module
    edgeline_tsr: nn.Module
    ftr: nn.Module


@dataclass(frozen=True)
class InferenceState:
    """The inference tensors of `last.safetensors`, by group, with the group prefix stripped.

    `groups` maps each name of `config.INFERENCE_PREFIXES` to its state dict;
    `loaded_bytes` counts the bytes of those tensors, `dropped_tensors` the
    tensors skipped on purpose (never read).
    """

    groups: dict[str, dict[str, torch.Tensor]]
    loaded_bytes: int
    dropped_tensors: int


def _tensor_bytes(tensor: torch.Tensor) -> int:
    """Storage bytes of `tensor`'s elements."""
    return int(tensor.numel()) * int(tensor.element_size())


def read_inference_state(path: Path) -> InferenceState:
    """Read the inference groups of the ZITS++ `last.safetensors` onto the CPU.

    Every key is `<group>.<rest>`. Groups in `config.INFERENCE_PREFIXES` are
    returned; groups in `config.DROPPED_PREFIXES` are skipped and counted.
    Raises `FileNotFoundError` for a missing file, and `ValueError` naming the
    file when it is not a readable safetensors file, holds a key without a
    group, a group outside both sets, or lacks an inference group entirely.
    """
    from safetensors import SafetensorError, safe_open

    if not path.is_file():
        raise FileNotFoundError(f"ZITS++ model file not found: {path}")
    groups: dict[str, dict[str, torch.Tensor]] = {prefix: {} for prefix in cfg.INFERENCE_PREFIXES}
    loaded_bytes = 0
    dropped_tensors = 0
    try:
        with safe_open(str(path), framework="pt", device="cpu") as handle:
            keys = list(handle.keys())
            for key in keys:
                group, sep, rest = key.partition(".")
                if not sep or not rest:
                    raise ValueError(f"ZITS++ model file {path}: key {key!r} has no network prefix")
                if group in groups:
                    tensor = handle.get_tensor(key)
                    groups[group][rest] = tensor
                    loaded_bytes += _tensor_bytes(tensor)
                elif group in cfg.DROPPED_PREFIXES:
                    dropped_tensors += 1
                else:
                    raise ValueError(
                        f"ZITS++ model file {path}: unexpected network {group!r} (key {key!r}); "
                        f"expected {sorted(groups)} or the training-only {sorted(cfg.DROPPED_PREFIXES)}"
                    )
    except SafetensorError as err:
        log.error("ZITS++ model file %s is not a readable safetensors file: %s", path, err)
        raise ValueError(f"ZITS++ model file {path} is not a readable safetensors file: {err}") from err

    empty = [prefix for prefix, state in groups.items() if not state]
    if empty:
        raise ValueError(f"ZITS++ model file {path} has no tensors for {empty}")
    log.info(
        "ZITS++ weights read from %s: %d tensors (%d bytes) for %s; dropped %d training-only tensors",
        path, sum(len(state) for state in groups.values()), loaded_bytes, list(groups), dropped_tensors,
    )
    return InferenceState(groups=groups, loaded_bytes=loaded_bytes, dropped_tensors=dropped_tensors)


def read_lsm_hawp_state(path: Path) -> dict[str, torch.Tensor]:
    """Read every tensor of `best_lsm_hawp.safetensors` onto the CPU.

    Raises `FileNotFoundError` for a missing file and `ValueError` naming the
    file when it is not a readable safetensors file.
    """
    from safetensors import SafetensorError, safe_open

    if not path.is_file():
        raise FileNotFoundError(f"LSM-HAWP file not found: {path}")
    try:
        with safe_open(str(path), framework="pt", device="cpu") as handle:
            return {key: handle.get_tensor(key) for key in handle.keys()}
    except SafetensorError as err:
        log.error("LSM-HAWP file %s is not a readable safetensors file: %s", path, err)
        raise ValueError(f"LSM-HAWP file {path} is not a readable safetensors file: {err}") from err


def _load_strict(name: str, module: nn.Module, state: dict[str, torch.Tensor], source: Path) -> None:
    """Load `state` into `module` after an exact key-set check; `ValueError` lists the mismatch."""
    expected = set(module.state_dict().keys())
    given = set(state.keys())
    missing = sorted(expected - given)
    unexpected = sorted(given - expected)
    if missing or unexpected:
        raise ValueError(
            f"ZITS++ {name} weights in {source} do not match the network: {len(missing)} missing "
            f"{missing[:_KEYS_IN_MESSAGE]}, {len(unexpected)} unexpected {unexpected[:_KEYS_IN_MESSAGE]}"
        )
    # Loading copies into the module's float32 parameters (the file is float32 too).
    module.load_state_dict(state, strict=True)


def build_networks(state: InferenceState, device: torch.device | str, *, source: Path) -> ZitsPpNetworks:
    """Build the three networks of the frozen 512 architecture, load `state` strictly and move them to `device`.

    Each network is built and loaded on the CPU, then placed in float32
    through `move_module_to`.

    `source` only names the file in errors. Raises `ValueError` on a key
    mismatch; a shape mismatch raises torch's `RuntimeError`.
    """
    import torch

    from .vendor.generators import FTRModel
    from .vendor.tsr import EdgeLineGPT256RelBCE_edge_pred_infer
    from .vendor.upsample import StructureUpsampling4

    networks = {
        cfg.SSU_PREFIX: StructureUpsampling4(),
        cfg.TSR_PREFIX: EdgeLineGPT256RelBCE_edge_pred_infer(),
        cfg.FTR_PREFIX: FTRModel(config=cfg.FTR_ARGS),
    }
    for name, module in networks.items():
        _load_strict(name, module, state.groups[name], source)
        move_module_to(module, device, torch.float32)
        module.requires_grad_(False)
        module.eval()
    return ZitsPpNetworks(
        structure_upsample=networks[cfg.SSU_PREFIX],
        edgeline_tsr=networks[cfg.TSR_PREFIX],
        ftr=networks[cfg.FTR_PREFIX],
    )


def load_line_detector(path: Path, device: torch.device | str) -> WireframeDetector:
    """Build the LSM-HAWP detector from `best_lsm_hawp.safetensors` (strict keys, float32, eval)."""
    from ..lsm_hawp.loader import build_detector

    return build_detector(read_lsm_hawp_state(path), device)
