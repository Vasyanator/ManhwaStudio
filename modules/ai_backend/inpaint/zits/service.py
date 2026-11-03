"""
File: modules/ai_backend/inpaint/zits/service.py

Purpose:
`ZitsInpaintService`, the backend service behind `inpaint.zits`: mask
inpainting with ZITS (incremental transformer structure enhanced inpainting)
from the four checkpoint files Rust downloaded and names per request. Answers
FINAL pixels: the result is composited inside the mask here.

Main responsibilities:
- validate the request's `model_files` (roles `ftr`, `tsr`,
  `structure_upsample`, `lsm_hawp`: absolute paths of existing files) before
  any decode, lease or load;
- load the four networks with `torch.load(..., weights_only=True)` and strict
  key checks, one resident set at a time, leased from the small-model pool;
- run one request: fit to `inpaint_size`, pad to the working square (image
  and mask mirrored alike), ZITS forward on the square's per-axis
  extent (`vendor.single_image.inpaint_working`), crop, resize back,
  composite;
- `health()` from a published snapshot (never the work lock), `unload()`.

Key declarations:
- `ZitsInpaintService`, `MODEL_ROLES`, `require_model_files`,
  `normalize_params`.

Notes:
- The service shape (lazy imports, one `RLock`, lease taken before the lock,
  separate load and run scopes, `HealthSnapshot`) is the inpaint package's
  (`inpaint/MODULE_README.md` "Architecture" and the lease protocol).
- Nothing is downloaded here; the paths come from Rust (`PROJECT_RULES.md`
  "Network downloads").
- A checkpoint that `weights_only=True` refuses is an error naming the file,
  never a retry with `weights_only=False`.
- Every network is built and strictly loaded on the CPU, then placed as one
  complete module through `runtime.rocm_mmap_transfer.move_module_to` (the
  mandatory ROCm weight-transfer seam, `PROJECT_RULES.md`); never a bare
  `Module.to(device)`.
"""

from __future__ import annotations

import functools
import logging
import pickle
import threading
import time
from collections.abc import Mapping
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.health_snapshot import HealthSnapshot
from ...runtime.model_manager import SmallModelManager
from ...runtime.residency.footprint import hint_from_files
from ...runtime.rocm_mmap_transfer import move_module_to
from ...runtime.torch_device import clear_torch_cache, resolve_selected_backend_device
from . import config as cfg

if TYPE_CHECKING:
    import numpy as np
    import torch

    from .vendor.single_image import ZitsNetworks

log = logging.getLogger(__name__)

#: Owner name of this service's leases in the residency arbiter (owner rule).
_LEASE_OWNER = "inpaint.zits"

#: The `model_files` roles of a request, each an absolute path of one checkpoint:
#: the FTR generator + structure encoder (`InpaintingModel_best_gen.pth`), the TSR
#: transformer (`best_transformer_places2.pth`), the structure upsampler
#: (`StructureUpsampling.pth`) and the LSM-HAWP line detector (`best_lsm_hawp.pth`).
MODEL_ROLES: tuple[str, ...] = ("ftr", "tsr", "structure_upsample", "lsm_hawp")

# How many keys of a mismatch an error message names.
_KEYS_IN_MESSAGE = 8


def require_model_files(model_files: object) -> dict[str, Path]:
    """Validate a request's `model_files` and return it as role -> `Path`.

    It must be a mapping with exactly the `MODEL_ROLES` keys, each value a
    non-empty string holding an absolute path of an existing file.

    Raises `ValueError` naming the role for a non-mapping, a missing or extra
    role, a value that is not a non-empty string or a relative path, and
    `FileNotFoundError` naming the role and path when the file does not exist.
    """
    if not isinstance(model_files, Mapping):
        raise ValueError(f"ZITS: model_files must be an object of {list(MODEL_ROLES)}, got {type(model_files).__name__}")
    given = {str(key) for key in model_files}
    missing = [role for role in MODEL_ROLES if role not in given]
    if missing:
        raise ValueError(f"ZITS: model_files is missing the role(s) {missing}")
    extra = sorted(given - set(MODEL_ROLES))
    if extra:
        raise ValueError(f"ZITS: model_files has unknown role(s) {extra}; expected exactly {list(MODEL_ROLES)}")

    files: dict[str, Path] = {}
    for role in MODEL_ROLES:
        raw = model_files[role]
        if not isinstance(raw, str) or not raw:
            raise ValueError(f"ZITS: model_files.{role} must be a non-empty path string, got {raw!r}")
        path = Path(raw)
        if not path.is_absolute():
            raise ValueError(f"ZITS: model_files.{role} must be an absolute path, got {raw!r}")
        if not path.is_file():
            raise FileNotFoundError(f"ZITS: model_files.{role} does not exist: {path}")
        files[role] = path
    return files


def normalize_params(params: object) -> dict[str, int]:
    """Return the request parameters with defaults applied: `{"inpaint_size": int}`.

    `params` is None or a mapping; a missing `inpaint_size` takes
    `INPAINT_SIZE_DEFAULT`, an integer is clamped to `INPAINT_SIZE_MIN ..
    INPAINT_SIZE_MAX`. Unknown keys are ignored.

    Raises `ValueError` when `params` is neither None nor a mapping, or when
    `inpaint_size` is not an integer (a bool is not one).
    """
    if params is None:
        params = {}
    if not isinstance(params, Mapping):
        raise ValueError(f"ZITS: params must be an object, got {type(params).__name__}")
    raw = params.get("inpaint_size", cfg.INPAINT_SIZE_DEFAULT)
    if isinstance(raw, bool) or not isinstance(raw, int):
        raise ValueError(f"ZITS: params.inpaint_size must be an integer, got {raw!r}")
    return {"inpaint_size": max(cfg.INPAINT_SIZE_MIN, min(cfg.INPAINT_SIZE_MAX, raw))}


class ZitsInpaintService:
    """ZITS mask inpainting with one resident set of networks (see the file header).

    Thread-safe: requests serialize on one `RLock`; `health()` never takes it.
    """

    def __init__(self, model_manager: SmallModelManager) -> None:
        self._lock = threading.RLock()
        self._model_manager = model_manager
        self._nets: ZitsNetworks | None = None
        self._active_device = "cpu"
        self._active_model_key: str | None = None
        # The files the resident networks were read from; another set reloads.
        self._loaded_files: dict[str, Path] | None = None
        self._last_error: str | None = None
        # Published copy of the state-derived health fields; `health()` never
        # takes `_lock`, which a load and inference hold.
        self._health = HealthSnapshot(ready=False, device="cpu", last_error=None)

    def health(self) -> dict[str, Any]:
        """Return the `zits` health entry for the backend snapshot (published fields only, lock-free)."""
        fields = self._health.read()
        return {
            "ready": fields["ready"],
            "model": "zits",
            "device": fields["device"],
            "last_error": fields["last_error"],
        }

    def _publish_health_locked(self) -> None:
        """Republish the state-derived health fields; caller holds `self._lock`."""
        self._health.publish(
            ready=self._nets is not None,
            device=self._active_device,
            last_error=self._last_error,
        )

    def inpaint_image_bytes(
        self,
        image_png: bytes,
        mask_png: bytes,
        *,
        params: Mapping[str, Any] | None,
        model_files: Mapping[str, Any],
    ) -> dict[str, Any]:
        """Inpaint `image_png` inside `mask_png` and answer the final image.

        `image_png` is any PIL-readable image (alpha dropped), `mask_png` a
        strictly 8-bit greyscale PNG of the same size where non-zero means
        "inpaint". `params` and `model_files`: see `normalize_params` and
        `require_model_files`. Answers `{"image_png": bytes, "source_size":
        [w, h], "device": str, "inpaint_size": int}`; every pixel outside the
        mask is the source's byte for byte. An empty mask answers the source
        image without loading anything.

        Raises `ValueError` / `FileNotFoundError` for an invalid request (before
        any load), `ValueError` for a checkpoint `weights_only` refuses or whose
        keys do not match, the manager's `RuntimeError` when memory is short,
        and propagates load and inference failures (also recorded in
        `health()["last_error"]`).
        """
        from ..region_imaging import decode_image_rgb, decode_mask, encode_png_rgb

        files = require_model_files(model_files)
        normalized = normalize_params(params)
        image_rgb = decode_image_rgb(image_png)
        mask_u8 = decode_mask(mask_png, expected_hw=(int(image_rgb.shape[0]), int(image_rgb.shape[1])))
        inpaint_size = normalized["inpaint_size"]
        source_size = [int(image_rgb.shape[1]), int(image_rgb.shape[0])]

        if not mask_u8.any():
            log.info("ZITS: empty mask on %dx%d, answering the source unchanged", source_size[0], source_size[1])
            return {
                "image_png": encode_png_rgb(image_rgb),
                "source_size": source_size,
                "device": self._health.read()["device"],
                "inpaint_size": inpaint_size,
            }

        device = _resolve_selected_backend_device(self._active_device)
        model_key = self._model_key_for(device, files)
        # Pre-load size: the four checkpoint files `_load_networks` reads.
        hint = hint_from_files([files[role] for role in MODEL_ROLES], device)
        lease = self._model_manager.begin_model_use(
            model_key,
            unload_callback=lambda: self._unload_key(model_key),
            owner=_LEASE_OWNER,
            hint=hint,
        )

        with self._lock:
            try:
                # Load scope: only a failure in here is a failed LOAD, and only
                # then may the manager drop its entry for `model_key`.
                try:
                    nets = self._ensure_networks_locked(device, files, model_key)
                except Exception:
                    if lease.needs_load:
                        lease.mark_load_failed()
                    raise
                # Registered before inference: an inference failure must leave the
                # resident networks counted and evictable.
                lease.mark_loaded(unload_callback=lambda: self._unload_key(model_key))
                out_rgb = self._inpaint_locked(nets, image_rgb=image_rgb, mask_u8=mask_u8, inpaint_size=inpaint_size, device=device)
                self._last_error = None
                self._publish_health_locked()
            except Exception as exc:
                log.error("ZITS inpaint failed on %s (%dx%d, inpaint_size %d): %s", device, source_size[0], source_size[1], inpaint_size, exc)
                self._last_error = str(exc)
                self._publish_health_locked()
                raise
            finally:
                lease.release()
            answered_device = self._active_device

        return {
            "image_png": encode_png_rgb(out_rgb),
            "source_size": source_size,
            "device": answered_device,
            "inpaint_size": inpaint_size,
        }

    def unload(self) -> bool:
        """Drop the resident networks; answer whether anything was loaded."""
        with self._lock:
            if self._nets is None:
                return False
            current_key = self._active_model_key
            self._nets = None
            self._active_model_key = None
            self._loaded_files = None
            self._publish_health_locked()
            _clear_torch_cache()
            if current_key is not None:
                self._model_manager.mark_unloaded(current_key)
            log.info("ZITS networks unloaded (%s)", current_key)
            return True

    def _unload_key(self, model_key: str) -> bool:
        """Eviction callback: unload only when `model_key` is still the resident one."""
        with self._lock:
            if self._nets is None or self._active_model_key != model_key:
                return False
            return self.unload()

    @staticmethod
    def _model_key_for(device: str, files: Mapping[str, Path]) -> str:
        """The lease key: `zits:<device>:<FTR file name>`."""
        return f"zits:{device}:{files['ftr'].name}"

    def _ensure_networks_locked(self, device: str, files: dict[str, Path], model_key: str) -> ZitsNetworks:
        """Return the resident networks for `device` and `files`, (re)loading them when needed; caller holds `_lock`."""
        if (
            self._nets is not None
            and self._active_device == device
            and self._active_model_key == model_key
            and self._loaded_files == files
        ):
            return self._nets

        previous_key = self._active_model_key
        self._nets = None
        self._active_model_key = None
        self._loaded_files = None
        self._publish_health_locked()
        _clear_torch_cache()
        if previous_key is not None:
            self._model_manager.mark_unloaded(previous_key)

        self._nets = _load_networks(files, device)
        self._active_device = device
        self._active_model_key = model_key
        self._loaded_files = dict(files)
        self._publish_health_locked()
        return self._nets

    @staticmethod
    def _inpaint_locked(nets: ZitsNetworks, *, image_rgb: np.ndarray, mask_u8: np.ndarray, inpaint_size: int, device: str) -> np.ndarray:
        """Fit, pad, run ZITS, crop, resize back and composite inside the mask; answers (H, W, 3) uint8.

        The priors and the TSR see the padded square; the SSU and the FTR only
        its top-left per-axis extent (`mask_region.extent_mod`), which is the
        whole square for a square working image.
        """
        from ..mask_region import Padding, extent_mod, fit_working, pad_square_mod, restore_and_composite
        from .vendor.single_image import inpaint_working

        started = time.perf_counter()
        fitted = fit_working(image_rgb, mask_u8, inpaint_size)
        work_h, work_w = int(fitted.image.shape[0]), int(fitted.image.shape[1])
        square_image, _ = pad_square_mod(fitted.image, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
        # The mask mirrors like the image: a padded pixel is known exactly when its mirrored
        # source is, so masked content never becomes known context (`mask_region` notes).
        square_mask, _ = pad_square_mod(fitted.mask, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
        extent_hw = extent_mod(work_h, work_w, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
        predicted = inpaint_working(nets, square_image, square_mask, extent_hw, device)
        padding = Padding(bottom=extent_hw[0] - work_h, right=extent_hw[1] - work_w)
        result = restore_and_composite(padding.crop(predicted), image_rgb, mask_u8)
        log.info(
            "ZITS inpaint done: source %dx%d, working %dx%d, square %d, FTR extent %dx%d, device %s, %.2f s",
            image_rgb.shape[1], image_rgb.shape[0], work_w, work_h, square_image.shape[0],
            extent_hw[1], extent_hw[0], device, time.perf_counter() - started,
        )
        return result


def _read_checkpoint(path: Path, role: str) -> Mapping[str, Any]:
    """Read one upstream `.pth` onto the CPU with `weights_only=True`; answers its top-level mapping.

    Raises `ValueError` naming the role and file when `torch.load` refuses it
    (objects other than weights) or when it is not a mapping.
    """
    import torch

    try:
        checkpoint = torch.load(path, map_location="cpu", weights_only=True)
    except pickle.UnpicklingError as err:
        log.error("ZITS %s checkpoint %s refused by torch.load(weights_only=True): %s", role, path, err)
        raise ValueError(f"ZITS {role} checkpoint {path} holds objects other than weights: {err}") from err
    if not isinstance(checkpoint, Mapping):
        raise ValueError(f"ZITS {role} checkpoint {path} is a {type(checkpoint).__name__}, expected a mapping")
    return checkpoint


def _state_entry(checkpoint: Mapping[str, Any], entry: str, role: str, path: Path) -> dict[str, torch.Tensor]:
    """The tensor mapping `checkpoint[entry]`; `ValueError` naming the file when it is absent or holds a non-tensor."""
    import torch

    state = checkpoint.get(entry)
    if not isinstance(state, Mapping):
        raise ValueError(
            f"ZITS {role} checkpoint {path} has no '{entry}' state dict "
            f"(top-level keys: {sorted(str(k) for k in checkpoint)[:_KEYS_IN_MESSAGE]})"
        )
    not_tensors = [str(k) for k, v in state.items() if not isinstance(v, torch.Tensor)]
    if not_tensors:
        raise ValueError(f"ZITS {role} checkpoint {path}: non-tensor entries in '{entry}': {not_tensors[:_KEYS_IN_MESSAGE]}")
    return {str(k): v for k, v in state.items()}


def _load_strict(module: torch.nn.Module, state: Mapping[str, torch.Tensor], what: str, path: Path) -> None:
    """Load `state` into `module` after an exact key-set check; `ValueError` listing the mismatch."""
    expected = set(module.state_dict().keys())
    given = set(state.keys())
    missing = sorted(expected - given)
    unexpected = sorted(given - expected)
    if missing or unexpected:
        raise ValueError(
            f"ZITS {what} weights in {path} do not match the network: {len(missing)} missing "
            f"{missing[:_KEYS_IN_MESSAGE]}, {len(unexpected)} unexpected {unexpected[:_KEYS_IN_MESSAGE]}"
        )
    module.load_state_dict(dict(state), strict=True)


def _load_networks(files: Mapping[str, Path], device: str) -> ZitsNetworks:
    """Build the four networks, load their checkpoints strictly, and move them to `device` in float32 eval mode.

    Building and loading happen on the CPU; each complete network is then
    placed through `move_module_to` (the detector inside `build_detector`).
    Raises `ValueError` for a refused or mismatching checkpoint (naming the
    file), and propagates torch errors (a shape mismatch, device memory).
    """
    import torch

    from ..lsm_hawp.loader import build_detector, read_pth_state_dict
    from .vendor.ftr_model import FtrInpainter
    from .vendor.single_image import ZitsNetworks
    from .vendor.tsr_model import EdgeLineGPT256RelBCE, EdgeLineGPTConfig
    from .vendor.upsample import StructureUpsampling

    started = time.perf_counter()
    log.info("ZITS load start on %s: %s", device, {role: str(path) for role, path in files.items()})

    ftr = FtrInpainter(use_mpe=cfg.USE_MPE, rezero_for_mpe=cfg.REZERO_FOR_MPE, rel_pos_num=cfg.REL_POS_NUM)
    ftr_checkpoint = _read_checkpoint(files["ftr"], "ftr")
    _load_strict(ftr.str_encoder, _state_entry(ftr_checkpoint, "str_encoder", "ftr", files["ftr"]), "FTR structure encoder", files["ftr"])
    _load_strict(ftr.generator, _state_entry(ftr_checkpoint, "generator", "ftr", files["ftr"]), "FTR generator", files["ftr"])
    del ftr_checkpoint

    tsr = EdgeLineGPT256RelBCE(EdgeLineGPTConfig(
        embd_pdrop=cfg.TSR_DROPOUT, resid_pdrop=cfg.TSR_DROPOUT, attn_pdrop=cfg.TSR_DROPOUT,
        n_embd=cfg.TSR_N_EMBD, block_size=cfg.TSR_BLOCK_SIZE, n_layer=cfg.TSR_N_LAYER, n_head=cfg.TSR_N_HEAD,
    ))
    _load_strict(tsr, _state_entry(_read_checkpoint(files["tsr"], "tsr"), "model", "tsr", files["tsr"]), "TSR", files["tsr"])

    upsample = StructureUpsampling()
    _load_strict(
        upsample,
        _state_entry(_read_checkpoint(files["structure_upsample"], "structure_upsample"), "model", "structure_upsample", files["structure_upsample"]),
        "structure upsampler",
        files["structure_upsample"],
    )

    wireframe = build_detector(read_pth_state_dict(files["lsm_hawp"]), device)

    nets = ZitsNetworks(
        tsr=move_module_to(tsr, device, torch.float32).eval(),
        structure_upsample=move_module_to(upsample, device, torch.float32).eval(),
        ftr=move_module_to(ftr, device, torch.float32).eval(),
        wireframe=wireframe,
    )
    log.info("ZITS load done on %s in %.2f s", device, time.perf_counter() - started)
    return nets


#: `General.ai_device` resolution with this service's device policy (owner:
#: `runtime.torch_device`); patched by name in the test suite.
_resolve_selected_backend_device = functools.partial(resolve_selected_backend_device, mps_last_resort=True)

#: Allocator-cache release with this service's policy (owner: `runtime.torch_device`).
_clear_torch_cache = functools.partial(clear_torch_cache, owner="ZITS")
