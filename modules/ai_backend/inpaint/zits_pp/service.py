"""
File: modules/ai_backend/inpaint/zits_pp/service.py

Purpose:
`ZitsPpInpaintService` - ZITS++ mask inpainting for the backend method
`inpaint.zits_pp`: image + mask PNG in, the final image PNG out (the result is
composited inside the mask here, so every pixel outside it is the source's).

Main responsibilities:
- validate the request's `model_files` roles (`model`, `lsm_hawp`) before any
  decode or load;
- hold one loaded model set (the three ZITS++ networks + the LSM-HAWP
  detector) under the small-model lease protocol, keyed by device and files;
- fit the image to `inpaint_size`, pad to the working square (image and mask
  mirrored alike), run the model on the square's per-axis extent,
  bring the result back and composite (`inpaint.mask_region`);
- `health()` from the published snapshot, `unload()`.

Key declarations:
- `ZitsPpInpaintService`, `MODEL_ROLES`, `resolve_model_files`,
  `normalize_inpaint_size`.

Notes:
- Same shape as `inpaint/aot.py` (`inpaint/MODULE_README.md` "Architecture"):
  torch / numpy / cv2 are imported lazily, an `RLock` spans load and
  inference, the lease is taken BEFORE that lock and load / inference are two
  separate `try` scopes.
- The service downloads nothing and searches nothing: Rust sends the absolute
  paths of the two pinned catalog files.
- float32 only; no object-removal mode (gyre's `obj_removal=False`).
"""

from __future__ import annotations

import functools
import logging
import threading
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.health_snapshot import HealthSnapshot
from ...runtime.model_manager import SmallModelManager
from ...runtime.residency.footprint import hint_from_files
from ...runtime.torch_device import clear_torch_cache, resolve_selected_backend_device
from . import config as cfg

if TYPE_CHECKING:
    import numpy as np

    from ..lsm_hawp.detector import WireframeDetector
    from .weights import ZitsPpNetworks

log = logging.getLogger(__name__)

_LEASE_OWNER = "inpaint.zits_pp"

#: The `model_files` roles a request must name, each an absolute path to an existing file:
#: `model` = `last.safetensors` (SSU + TSR + FTR), `lsm_hawp` = `best_lsm_hawp.safetensors`.
ROLE_MODEL = "model"
ROLE_LSM_HAWP = "lsm_hawp"
MODEL_ROLES = (ROLE_MODEL, ROLE_LSM_HAWP)


@dataclass(frozen=True)
class ZitsPpFiles:
    """The two checkpoint files of one ZITS++ model set (absolute paths of existing files)."""

    model: Path
    lsm_hawp: Path


def resolve_model_files(model_files: Mapping[str, Any] | None) -> ZitsPpFiles:
    """Validate the request's role -> path map and answer the two files.

    Raises `ValueError` naming the role when the map is not a mapping, a role
    is missing or unknown, a value is not a non-empty string or is not an
    absolute path, and `FileNotFoundError` naming the role and path when the
    file does not exist.
    """
    if not isinstance(model_files, Mapping):
        raise ValueError(f"ZITS++: model_files must be an object of roles {list(MODEL_ROLES)}, got {type(model_files).__name__}")
    missing = [role for role in MODEL_ROLES if role not in model_files]
    if missing:
        raise ValueError(f"ZITS++: model_files lacks the role(s) {missing} (expected exactly {list(MODEL_ROLES)})")
    extra = sorted(str(role) for role in model_files if role not in MODEL_ROLES)
    if extra:
        raise ValueError(f"ZITS++: model_files has unknown role(s) {extra} (expected exactly {list(MODEL_ROLES)})")
    paths: dict[str, Path] = {}
    for role in MODEL_ROLES:
        raw = model_files[role]
        if not isinstance(raw, str) or not raw:
            raise ValueError(f"ZITS++: model_files[{role!r}] must be a non-empty path string, got {raw!r}")
        path = Path(raw)
        if not path.is_absolute():
            raise ValueError(f"ZITS++: model_files[{role!r}] must be an absolute path, got {raw!r}")
        if not path.is_file():
            raise FileNotFoundError(f"ZITS++: model_files[{role!r}] file not found: {path}")
        paths[role] = path
    return ZitsPpFiles(model=paths[ROLE_MODEL], lsm_hawp=paths[ROLE_LSM_HAWP])


def normalize_inpaint_size(params: Mapping[str, Any] | None) -> int:
    """The request's `inpaint_size`, or `INPAINT_SIZE_DEFAULT` when `params` has none.

    Raises `ValueError` when `params` is not a mapping, or the value is not an
    integer within `INPAINT_SIZE_MIN..=INPAINT_SIZE_MAX` (the Rust descriptor
    sends only that range, so anything else is a client bug, not clamped).
    """
    if params is None:
        return cfg.INPAINT_SIZE_DEFAULT
    if not isinstance(params, Mapping):
        raise ValueError(f"ZITS++: params must be an object, got {type(params).__name__}")
    value = params.get("inpaint_size")
    if value is None:
        return cfg.INPAINT_SIZE_DEFAULT
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"ZITS++: inpaint_size must be an integer, got {value!r}")
    if not cfg.INPAINT_SIZE_MIN <= value <= cfg.INPAINT_SIZE_MAX:
        raise ValueError(f"ZITS++: inpaint_size must be within {cfg.INPAINT_SIZE_MIN}..{cfg.INPAINT_SIZE_MAX}, got {value}")
    return value


@dataclass
class _LoadedModel:
    """The resident model set: networks, detector, and the key they were loaded under."""

    key: str
    networks: ZitsPpNetworks
    detector: WireframeDetector


class ZitsPpInpaintService:
    """ZITS++ mask inpainting (`inpaint.zits_pp`); one resident model set at a time.

    Thread-safe: every public method may be called from any handler thread.
    """

    def __init__(self, model_manager: SmallModelManager) -> None:
        self._lock = threading.RLock()
        self._model_manager = model_manager
        self._loaded: _LoadedModel | None = None
        self._active_device = "cpu"
        self._last_error: str | None = None
        self._last_files: ZitsPpFiles | None = None
        # Published copy of the state-derived health fields; `health()` never takes `_lock`.
        self._health = HealthSnapshot(ready=False, device="cpu", last_error=None, model_files=None)

    def health(self) -> dict[str, Any]:
        """The `zits_pp` health entry: readiness, device, the files of the last request, last error.

        Reads only the published snapshot, so it answers while a load or an
        inference holds the service lock. The service has no fixed model path
        (Rust sends the files per request), so `model_files` is `None` until
        the first request.
        """
        fields = self._health.read()
        return {
            "ready": fields["ready"],
            "model": "zits_pp",
            "device": fields["device"],
            "model_files": fields["model_files"],
            "last_error": fields["last_error"],
        }

    def _publish_health_locked(self) -> None:
        """Republish the state-derived health fields; caller holds `self._lock`."""
        files = self._last_files
        self._health.publish(
            ready=self._loaded is not None,
            device=self._active_device,
            last_error=self._last_error,
            model_files=None if files is None else {ROLE_MODEL: str(files.model), ROLE_LSM_HAWP: str(files.lsm_hawp)},
        )

    def inpaint_image_bytes(
        self,
        image_png: bytes,
        mask_png: bytes,
        *,
        params: Mapping[str, Any] | None,
        model_files: Mapping[str, Any] | None,
    ) -> dict[str, Any]:
        """Inpaint `image_png` inside `mask_png` (L8, same size; non-zero = inpaint).

        Answers `{"image_png", "source_size": [w, h], "device", "inpaint_size"}`;
        the image has the source size and every pixel outside the mask equal
        to the source. An empty mask answers the source image without loading
        the model. Raises `ValueError` / `FileNotFoundError` for a bad request
        (roles, params, image, mask) before any load; load and inference errors
        propagate after being recorded as `last_error`.
        """
        import numpy as np

        from ..region_imaging import decode_image_rgb, decode_mask, encode_png_rgb

        files = resolve_model_files(model_files)
        inpaint_size = normalize_inpaint_size(params)
        image_rgb = decode_image_rgb(image_png)
        mask_u8 = decode_mask(mask_png, expected_hw=(int(image_rgb.shape[0]), int(image_rgb.shape[1])))
        source_size = [int(image_rgb.shape[1]), int(image_rgb.shape[0])]

        if not np.any(mask_u8):
            log.info("ZITS++: empty mask, answering the source image unchanged (%dx%d)", *source_size)
            return {
                "image_png": encode_png_rgb(image_rgb),
                "source_size": source_size,
                "device": self._active_device,
                "inpaint_size": inpaint_size,
            }

        device = _resolve_selected_backend_device(self._active_device)
        model_key = self._model_key_for(device, files)
        # Pre-load size: the two files the load reads (an over-estimate: about 58 % of
        # `last.safetensors` is training-only and never read; the first measured load replaces it).
        hint = hint_from_files([files.model, files.lsm_hawp], device)
        lease = self._model_manager.begin_model_use(
            model_key,
            unload_callback=lambda: self._unload_key(model_key),
            owner=_LEASE_OWNER,
            hint=hint,
        )

        with self._lock:
            try:
                # Load scope: only a failure in here is a failed LOAD.
                try:
                    loaded = self._ensure_model_locked(device, files, model_key)
                except Exception:
                    if lease.needs_load:
                        lease.mark_load_failed()
                    raise
                # Registered unconditionally before inference (lease protocol, S-058).
                lease.mark_loaded(unload_callback=lambda: self._unload_key(model_key))
                out_rgb = _inpaint(loaded, image_rgb, mask_u8, inpaint_size, device)
                self._last_error = None
                self._publish_health_locked()
            except Exception as exc:
                log.error("ZITS++ inpaint failed on %s (%dx%d, inpaint_size %d): %s", device, *source_size, inpaint_size, exc)
                self._last_error = str(exc)
                self._publish_health_locked()
                raise
            finally:
                lease.release()

        return {
            "image_png": encode_png_rgb(out_rgb),
            "source_size": source_size,
            "device": device,
            "inpaint_size": inpaint_size,
        }

    def unload(self) -> bool:
        """Drop the resident model set; answers whether one was loaded. Reports the key to the manager."""
        with self._lock:
            if self._loaded is None:
                return False
            key = self._loaded.key
            self._loaded = None
            self._publish_health_locked()
            _clear_torch_cache()
            self._model_manager.mark_unloaded(key)
            log.info("ZITS++ unloaded (%s)", key)
            return True

    def _ensure_model_locked(self, device: str, files: ZitsPpFiles, model_key: str) -> _LoadedModel:
        """Answer the resident model set for `model_key`, loading it (and dropping another) when needed."""
        if self._loaded is not None and self._loaded.key == model_key:
            return self._loaded

        if self._loaded is not None:
            previous = self._loaded.key
            self._loaded = None
            self._publish_health_locked()
            _clear_torch_cache()
            self._model_manager.mark_unloaded(previous)

        from .weights import build_networks, load_line_detector, read_inference_state

        self._last_files = files
        log.info("ZITS++ loading on %s: model %s, LSM-HAWP %s", device, files.model, files.lsm_hawp)
        state = read_inference_state(files.model)
        networks = build_networks(state, device, source=files.model)
        del state
        detector = load_line_detector(files.lsm_hawp, device)
        self._loaded = _LoadedModel(key=model_key, networks=networks, detector=detector)
        self._active_device = device
        self._publish_health_locked()
        return self._loaded

    def _unload_key(self, model_key: str) -> bool:
        """Eviction callback: unload only when `model_key` is the resident one."""
        with self._lock:
            if self._loaded is None or self._loaded.key != model_key:
                return False
            return self.unload()

    @staticmethod
    def _model_key_for(device: str, files: ZitsPpFiles) -> str:
        """`zits_pp:<device>:<model path>|<lsm_hawp path>`: another device or file set is another model."""
        return f"zits_pp:{device}:{files.model}|{files.lsm_hawp}"


def _inpaint(loaded: _LoadedModel, image_rgb: np.ndarray, mask_u8: np.ndarray, inpaint_size: int, device: str) -> np.ndarray:
    """Fit, pad, run and composite; answers the (H, W, 3) uint8 result at the source size.

    The line prior, MPE and TSR see the padded square; the SSU and the FTR
    only its top-left per-axis extent (`mask_region.extent_mod`, at least 512
    per side), which is the whole square for a square working image.
    """
    from ..mask_region import Padding, extent_mod, fit_working, pad_square_mod, restore_and_composite
    from .pipeline import run_working

    fitted = fit_working(image_rgb, mask_u8, inpaint_size)
    work_h, work_w = int(fitted.image.shape[0]), int(fitted.image.shape[1])
    image_sq, padding = pad_square_mod(fitted.image, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
    # The mask mirrors like the image: a padded pixel is known exactly when its mirrored
    # source is, so masked content never becomes known context (`mask_region` notes).
    mask_sq, mask_padding = pad_square_mod(fitted.mask, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
    if mask_padding != padding:
        raise RuntimeError(f"ZITS++: image and mask padding differ ({padding} vs {mask_padding})")
    extent_hw = extent_mod(work_h, work_w, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
    log.info(
        "ZITS++ run on %s: source %dx%d, working %dx%d, square %d, FTR extent %dx%d",
        device, image_rgb.shape[1], image_rgb.shape[0], work_w, work_h, image_sq.shape[0], extent_hw[1], extent_hw[0],
    )
    result_extent = run_working(loaded.networks, loaded.detector, image_sq, mask_sq, extent_hw, device)
    result = Padding(bottom=extent_hw[0] - work_h, right=extent_hw[1] - work_w).crop(result_extent)
    return restore_and_composite(result, image_rgb, mask_u8)


#: `General.ai_device` resolution with this service's device policy (owner:
#: `runtime.torch_device`); patched by name in the tests.
_resolve_selected_backend_device = functools.partial(resolve_selected_backend_device, mps_last_resort=True)

#: Allocator-cache release with this service's policy (owner: `runtime.torch_device`).
_clear_torch_cache = functools.partial(clear_torch_cache, owner="ZITS++")
