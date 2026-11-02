"""
File: modules/ai_backend/watermark/service.py

Purpose:
`WatermarkRemovalService` — visible-watermark detection and removal for the
Python AI backend (`watermark.detect` / `.remove` / `.unload`).
Three upstream networks are supported: SLBR (default), WDNet and SplitNet.

Main responsibilities:
- refuse a request whose model is not on disk: this backend never downloads, the
  Rust model catalog owns the checkpoints and the network code, and every request
  names the model's absolute directory (`model_dir`, holding the checkpoint and the
  `src/` code checkout);
- lazily build one resident network at a time under an `RLock`, leased from the
  shared `SmallModelManager` with key `watermark:<model>:<device>`;
- `detect_mask_bytes`: a single whole-image pass on a downscaled square copy,
  producing an L8 mask at the SOURCE resolution — the primary product, meant to
  be fed to one of the project's existing inpainters;
- `remove_watermark_bytes`: the experimental direct pass, tiled with a
  cosine-feathered blend and the upstream per-tile composition.

Key structures:
- `WatermarkRemovalService`
- `WEIGHTS` — per-model checkpoint file name; `checkpoint_size()` — its exact
  size, read from `checkpoint_sizes.json`, which the Rust catalog embeds too.

Key functions:
- `normalize_detect_params()`, `normalize_remove_params()`
- `require_model_dir()`, `require_weights()`

Notes:
- The network code itself is NOT vendored (no upstream repository has a
  LICENSE); it is verified and imported by `code_fetch.py`.
- Torch is imported lazily, inside the methods that need it.
- A checkpoint counts as present only at its exact size; the SHA-256 is checked by
  the Rust download. The magic-byte gate additionally runs on every load, so an
  HTML page never reaches torch.
- Weight moves go through `runtime.rocm_mmap_transfer.move_module_to` (Form 1).
"""

from __future__ import annotations

import functools
import io
import json
import logging
import threading
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Callable

if TYPE_CHECKING:
    import numpy as np

from ..runtime.health_snapshot import HealthSnapshot
from ..runtime.model_manager import SmallModelManager
from ..runtime.residency.footprint import hint_from_files
from ..runtime.residency.holdings import FootprintHint
from ..runtime.rocm_mmap_transfer import move_module_to
from ..runtime.torch_device import clear_torch_cache, resolve_selected_backend_device
from . import code_fetch

log = logging.getLogger(__name__)

#: Owner name of this service's leases in the residency arbiter (owner rule).
_LEASE_OWNER = "watermark"

#: Progress callback: `(phase, step, total, label)`; the only phase is "generate".
ProgressCb = Callable[[str, int, int, str], None]

#: Catalog order; `MODEL_IDS[0]` is the default.
MODEL_IDS: tuple[str, ...] = code_fetch.MODEL_IDS
DEFAULT_MODEL = "slbr"

#: Allowed values of the `downscale_to` detect parameter.
DOWNSCALE_OPTIONS: tuple[int, ...] = (256, 512, 768)
DEFAULT_DOWNSCALE = 512

# Tiles must be square and divisible by 16 (SLBR/SplitNet), so `tile` is snapped
# onto that grid; `overlap` can never eat a whole tile.
MIN_TILE = 128
MAX_TILE = 2048
DEFAULT_TILE = 512
DEFAULT_OVERLAP = 64


@dataclass(frozen=True)
class _WeightSpec:
    """Checkpoint of one model: its on-disk name."""

    file_name: str


#: Per-model checkpoints; the download pins (source, SHA-256) are the Rust catalog's.
WEIGHTS: dict[str, _WeightSpec] = {
    "slbr": _WeightSpec("model_best.pth.tar"),
    "wdnet": _WeightSpec("WDNet_G.pkl"),
    "splitnet": _WeightSpec("27kpng_model_best.pth.tar"),
}

#: Exact checkpoint sizes in `MODEL_IDS` order, the one table both sides read: Rust
#: embeds this file. A list, because that is what is both JSON and a Rust expression.
_SIZES_PATH = Path(__file__).resolve().with_name("checkpoint_sizes.json")

# Accepted first bytes of a Torch checkpoint: the modern zip container, or a
# protocol>=2 pickle stream (all three of these files are legacy non-zip saves).
_ZIP_MAGIC = b"PK\x03\x04"
_PICKLE_PROTO_OPCODE = b"\x80"


# =====================================================================
#  Parameter normalization
# =====================================================================
def normalize_detect_params(params: dict[str, Any] | None) -> dict[str, Any]:
    """Validate and clamp the `watermark.detect` parameters.

    Returns `{model, downscale_to, threshold, dilate_px}`. `downscale_to` is
    snapped to one of `DOWNSCALE_OPTIONS`, `threshold` to `[0, 1]` and
    `dilate_px` to `[0, 64]`.

    # Errors
    Raises `ValueError` when `model` is present but is not a known model id. An
    absent or empty `model` means `DEFAULT_MODEL`; an unknown one is never
    silently replaced.
    """
    merged: dict[str, Any] = dict(params) if isinstance(params, dict) else {}
    downscale = _to_int(merged.get("downscale_to"), DEFAULT_DOWNSCALE)
    return {
        "model": _normalize_model(merged.get("model")),
        "downscale_to": downscale if downscale in DOWNSCALE_OPTIONS else DEFAULT_DOWNSCALE,
        "threshold": _clamp_float(merged.get("threshold"), default=0.5, low=0.0, high=1.0),
        "dilate_px": _clamp_int(merged.get("dilate_px"), default=4, low=0, high=64),
    }


def normalize_remove_params(params: dict[str, Any] | None) -> dict[str, Any]:
    """Validate and clamp the `watermark.remove` parameters.

    Returns `{model, tile, overlap, threshold, dilate_px}`. `tile` is clamped to
    `[MIN_TILE, MAX_TILE]` and snapped DOWN to a multiple of 16 (SLBR and
    SplitNet reject anything else); `overlap` is clamped to `[0, tile // 2]` so
    a tile can never be fully consumed by its own feather.

    `threshold` and `dilate_px` shape only the mask returned alongside the
    cleaned image — the per-tile composition uses the raw soft mask, exactly as
    upstream does.

    # Errors
    Raises `ValueError` for an unknown `model`.
    """
    merged: dict[str, Any] = dict(params) if isinstance(params, dict) else {}
    tile = _clamp_int(merged.get("tile"), default=DEFAULT_TILE, low=MIN_TILE, high=MAX_TILE)
    tile = max(MIN_TILE, (tile // 16) * 16)
    overlap = _clamp_int(merged.get("overlap"), default=DEFAULT_OVERLAP, low=0, high=tile // 2)
    return {
        "model": _normalize_model(merged.get("model")),
        "tile": tile,
        "overlap": overlap,
        "threshold": _clamp_float(merged.get("threshold"), default=0.5, low=0.0, high=1.0),
        "dilate_px": _clamp_int(merged.get("dilate_px"), default=4, low=0, high=64),
    }


def _normalize_model(value: Any) -> str:
    """`DEFAULT_MODEL` for an absent/empty value; raise for an unknown id."""
    name = str(value or "").strip().lower()
    if not name:
        return DEFAULT_MODEL
    if name not in MODEL_IDS:
        raise ValueError(
            f"Неизвестная модель удаления водяных знаков: {name!r}. "
            f"Доступны: {', '.join(MODEL_IDS)}"
        )
    return name


# =====================================================================
#  Paths
# =====================================================================
def require_model_dir(model_dir: str) -> Path:
    """Return `model_dir` as a `Path` when it is an existing absolute directory.

    # Raises
    `ValueError` for an empty or relative path; `FileNotFoundError` for a missing
    directory. The user-facing "download it" text and its button are Rust's: it
    refuses the run before sending the request.
    """
    normalized = str(model_dir or "").strip()
    if not normalized:
        raise ValueError("Watermark model directory is required.")
    path = Path(normalized)
    if not path.is_absolute():
        raise ValueError(f"Watermark model directory must be absolute: {normalized}")
    if not path.is_dir():
        raise FileNotFoundError(f"Watermark model is not downloaded: directory does not exist: {normalized}")
    return path


def weights_path(model_id: str, model_dir: Path) -> Path:
    """On-disk location of `model_id`'s checkpoint under `model_dir`."""
    if model_id not in WEIGHTS:
        raise ValueError(f"Неизвестная модель удаления водяных знаков: {model_id!r}")
    return model_dir / WEIGHTS[model_id].file_name


@functools.lru_cache(maxsize=1)
def _checkpoint_sizes() -> dict[str, int]:
    """The validated size table, read once per process.

    Read on first use, not at import: a damaged file must refuse the watermark
    runs, not the backend's start.

    # Raises
    `RuntimeError` for an unreadable file or one that is not a size per model.
    """
    try:
        sizes = json.loads(_SIZES_PATH.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise RuntimeError(f"Watermark checkpoint sizes are unreadable: {_SIZES_PATH}: {exc}") from exc
    # `bool` is an `int` subclass, and `true` is no size.
    valid = isinstance(sizes, list) and len(sizes) == len(MODEL_IDS) and all(isinstance(size, int) and not isinstance(size, bool) and size > 0 for size in sizes)
    if not valid:
        raise RuntimeError(f"Watermark checkpoint sizes are malformed: {_SIZES_PATH}: {sizes!r}")
    return dict(zip(MODEL_IDS, sizes))


def checkpoint_size(model_id: str) -> int:
    """Exact size in bytes of `model_id`'s checkpoint.

    A file at another size is not "present": it is a partial or foreign file.

    # Raises
    `KeyError` for an unknown model; `RuntimeError` as `_checkpoint_sizes`.
    """
    return _checkpoint_sizes()[model_id]


def require_weights(model_id: str, model_dir: Path) -> None:
    """Refuse a run unless `model_id`'s checkpoint is on disk at exactly its size.

    The digest is not hashed here: this runs on every request, and the Rust
    download verified the file before publishing it.

    # Raises
    `ValueError` for an unknown model; `FileNotFoundError` naming the file;
    `RuntimeError` when the size table itself is damaged.
    """
    path = weights_path(model_id, model_dir)
    expected = checkpoint_size(model_id)
    try:
        actual = path.stat().st_size if path.is_file() else None
    except OSError as exc:
        raise FileNotFoundError(f"Watermark checkpoint is unreadable: {path}: {exc}") from exc
    if actual != expected:
        raise FileNotFoundError(
            f"Watermark checkpoint of {model_id!r} is not downloaded: {path} "
            f"(expected {expected} bytes, found {'no file' if actual is None else actual})"
        )


# =====================================================================
#  Service
# =====================================================================
class WatermarkRemovalService:
    """Lazy-loading visible-watermark detector/remover for the `watermark.*` methods.

    One network is resident at a time, guarded by `self._lock` and leased from
    the shared `SmallModelManager` under the key `watermark:<model>:<device>`.
    Construction is cheap and imports nothing heavy.
    """

    def __init__(self, model_manager: SmallModelManager) -> None:
        self._lock = threading.RLock()
        self._model_manager = model_manager
        self._net: Any = None
        self._active_key: str | None = None
        self._active_model: str | None = None
        self._active_device: str = "cpu"
        self._last_error: str | None = None
        # Published copy of the health fields; `health()` never takes `_lock`,
        # which a load and a run hold (S-014).
        self._health = HealthSnapshot()
        self._publish_health_locked()

    # ---- health ----
    def health(self) -> dict[str, Any]:
        """Current residency snapshot for the `health` IPC method.

        Reads only the published snapshot, so it answers while a load or a run
        holds the instance lock.
        """
        return self._health.read()

    def _publish_health_locked(self) -> None:
        """Republish the health fields from the guarded state; caller holds `self._lock` (or is `__init__`)."""
        self._health.publish(
            ready=self._net is not None,
            model=self._active_model or DEFAULT_MODEL,
            device=self._active_device,
            active_key=self._active_key,
            last_error=self._last_error,
        )

    def unload(self) -> bool:
        """Drop the resident network; `False` when nothing was loaded."""
        with self._lock:
            if self._net is None:
                return False
            key = self._active_key
            self._net = None
            self._active_key = None
            self._active_model = None
            self._publish_health_locked()
            _clear_torch_cache()
            if key is not None:
                self._model_manager.mark_unloaded(key)
            return True

    # ---- main entries ----
    def detect_mask_bytes(
        self,
        image_png: bytes,
        model_dir: str,
        params: dict[str, Any] | None = None,
        progress_callback: ProgressCb | None = None,
    ) -> dict[str, Any]:
        """Predict the watermark mask of `image_png` at its SOURCE resolution.

        The image is downscaled so its long side is `downscale_to`, reflect-padded
        to a square multiple of 16 and run through the network ONCE — never
        tiled: the mask branch has to see the whole watermark, and a tile of a
        webtoon page usually cannot. The prediction is cropped, upscaled back
        bilinearly, thresholded and dilated.

        Returns `{mask_png (L8), model, device, source_size [w, h], mask_coverage}`
        where `mask_coverage` is the fraction of source pixels inside the mask.
        `model_dir` is the model's absolute directory (checkpoint and `src/`).

        # Errors
        Raises `ValueError` for bad parameters, a relative `model_dir` or an
        undecodable image, `FileNotFoundError` when the checkpoint or the network
        code is not on disk, and `RuntimeError` for a failed load.
        """
        import numpy as np

        normalized = normalize_detect_params(params)
        model_id = normalized["model"]
        model_path = self.require_model_assets(model_id, model_dir)
        image_rgb = _decode_image_rgb(image_png)
        source_h, source_w = image_rgb.shape[:2]

        work_rgb = _downscale_long_side(image_rgb, normalized["downscale_to"])
        padded, (crop_h, crop_w) = _pad_square_multiple(
            work_rgb, code_fetch.input_size_multiple(model_id)
        )

        _emit(progress_callback, "generate", 0, 1, "Поиск водяного знака")
        _clean, soft_mask = self._lease_and_run(
            model_id, model_path, lambda net: _forward_numpy(net, model_id, padded)
        )
        _emit(progress_callback, "generate", 1, 1, "Поиск водяного знака")

        soft_mask = soft_mask[:crop_h, :crop_w]
        upscaled = _resize_mask_float(soft_mask, source_w, source_h)
        binary = _binarize_and_dilate(upscaled, normalized["threshold"], normalized["dilate_px"])
        coverage = float(np.count_nonzero(binary)) / float(max(source_h * source_w, 1))

        return {
            "mask_png": _encode_png_bytes_l8(binary),
            "model": model_id,
            "device": self._active_device,
            "source_size": [int(source_w), int(source_h)],
            "mask_coverage": coverage,
        }

    def remove_watermark_bytes(
        self,
        image_png: bytes,
        model_dir: str,
        params: dict[str, Any] | None = None,
        progress_callback: ProgressCb | None = None,
    ) -> dict[str, Any]:
        """Run the direct (experimental) network cleaning pass over `image_png`.

        The image is covered by square tiles of `tile` px (a multiple of 16)
        overlapping by `overlap` px, blended with a cosine feather normalized by
        the accumulated weight, and each tile is composed as
        `out = pred * mask + input * (1 - mask)`. Skipping that composition is a
        known upstream defect: the loss never constrains the region outside the
        mask, so the raw prediction carries colored artifacts there.

        Emits one `generate` progress frame per tile.

        Returns `{image_png (RGB), mask_png (L8), model, device, source_size [w, h]}`.

        # Errors
        Same as `detect_mask_bytes`.
        """
        normalized = normalize_remove_params(params)
        model_id = normalized["model"]
        model_path = self.require_model_assets(model_id, model_dir)
        image_rgb = _decode_image_rgb(image_png)
        source_h, source_w = image_rgb.shape[:2]

        clean_rgb, soft_mask = self._run_tiled(
            model_id,
            model_path,
            image_rgb,
            tile=normalized["tile"],
            overlap=normalized["overlap"],
            progress_callback=progress_callback,
        )

        binary = _binarize_and_dilate(soft_mask, normalized["threshold"], normalized["dilate_px"])
        return {
            "image_png": _encode_png_bytes_rgb(clean_rgb),
            "mask_png": _encode_png_bytes_l8(binary),
            "model": model_id,
            "device": self._active_device,
            "source_size": [int(source_w), int(source_h)],
        }

    # ---- assets ----
    @staticmethod
    def require_model_assets(model_id: str, model_dir: str) -> Path:
        """Return `model_dir` as a `Path` once the code and the checkpoint are proven there.

        # Errors
        Raises `ValueError` for an unknown model or a relative directory,
        `FileNotFoundError` naming what is missing and `RuntimeError` for a refused
        code manifest.
        """
        path = require_model_dir(model_dir)
        model_id = _normalize_model(model_id)
        code_fetch.require_model_code(model_id, path)
        require_weights(model_id, path)
        return path

    # ---- model residency ----
    def _ensure_model_locked(self, model_id: str, model_dir: Path, device: str, model_key: str) -> Any:
        """Return the resident network for `model_key`, loading it if needed.

        Caller must hold `self._lock`. A network loaded under another key is
        dropped and reported to the model manager first. The weight move uses
        `move_module_to` (Form 1) — a strict no-op off ROCm.

        # Errors
        Raises `FileNotFoundError` when the checkpoint is missing and
        `RuntimeError` when the checkpoint cannot be read into the network.
        """
        if self._net is not None and self._active_key == model_key:
            return self._net

        previous = self._active_key
        self._net = None
        self._active_key = None
        self._active_model = None
        self._publish_health_locked()
        _clear_torch_cache()
        if previous is not None:
            self._model_manager.mark_unloaded(previous)

        path = weights_path(model_id, model_dir)
        if not (path.is_file() and path.stat().st_size > 0):
            raise FileNotFoundError(
                f"Не найден checkpoint модели «{model_id}»: {path}. Скачайте веса модели."
            )
        _validate_checkpoint_magic(path, model_id)

        net = code_fetch.build_network(model_id, model_dir)
        state_dict = _load_state_dict(path, model_id)
        _load_into_network(net, state_dict, model_id)
        net.eval()
        move_module_to(net, device)

        self._net = net
        self._active_key = model_key
        self._active_model = model_id
        self._active_device = device
        self._publish_health_locked()
        log.info("watermark: model %r ready on %s (key %s)", model_id, device, model_key)
        return net

    def _unload_key(self, model_key: str) -> bool:
        """Unload only if `model_key` is the currently resident key."""
        with self._lock:
            if self._net is None or self._active_key != model_key:
                return False
            return self.unload()

    def _lease_and_run(self, model_id: str, model_dir: Path, run: Callable[[Any], Any]) -> Any:
        """Lease `model_id` from the model manager, load it, and call `run(net)`.

        The caller must NOT hold `self._lock`: `begin_model_use` may block while
        another thread's eviction callback waits for this service's lock, so the
        lease is taken first and `self._lock` only afterwards — the same order
        every other inpaint service uses.

        Implements the full four-call protocol (`begin_model_use` ->
        `mark_loaded` / `mark_load_failed` -> `release`), so an idle model stays
        evictable by another service. `mark_load_failed` is reserved for a
        failure of the LOAD itself: once `_ensure_model_locked` has returned, the
        network is resident and is registered as such before `run` is called, so
        a failure inside `run` leaves it counted and evictable instead of
        occupying VRAM off the manager's books.
        """
        device = _resolve_selected_backend_device(self._active_device)
        model_key = f"watermark:{model_id}:{device}"
        # Pre-load size: the checkpoint `_ensure_model_locked` reads. An unknown
        # `model_id` gets an unknown-size hint here, so its `ValueError` is still
        # raised (and recorded) by the load scope below, as before.
        if model_id in WEIGHTS:
            hint = hint_from_files([weights_path(model_id, model_dir)], device)
        else:
            hint = FootprintHint(device=device)
        lease = self._model_manager.begin_model_use(
            model_key,
            unload_callback=lambda: self._unload_key(model_key),
            owner=_LEASE_OWNER,
            hint=hint,
        )
        with self._lock:
            try:
                try:
                    net = self._ensure_model_locked(model_id, model_dir, device, model_key)
                except Exception:
                    if lease.needs_load:
                        lease.mark_load_failed()
                    raise
                lease.mark_loaded(unload_callback=lambda: self._unload_key(model_key))
                result = run(net)
                self._last_error = None
                self._publish_health_locked()
                return result
            except Exception as exc:
                self._last_error = str(exc)
                self._publish_health_locked()
                log.exception("watermark: %r failed on %s", model_id, device)
                raise
            finally:
                lease.release()

    def _run_tiled(
        self,
        model_id: str,
        model_dir: Path,
        image_rgb: np.ndarray,
        *,
        tile: int,
        overlap: int,
        progress_callback: ProgressCb | None,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Tiled cleaning pass. Returns `(clean RGB uint8, soft mask float32)`.

        The image is reflect-padded to at least one full tile, every tile is
        composed over its own input, and the results are accumulated with a
        cosine feather and divided by the accumulated weight so the blend is an
        exact partition of unity — including at the borders, where a tile has no
        neighbour.
        """
        import numpy as np

        source_h, source_w = image_rgb.shape[:2]
        padded, _ = _pad_reflect(image_rgb, max(source_h, tile), max(source_w, tile))
        pad_h, pad_w = padded.shape[:2]

        positions = _plan_tiles(pad_h, pad_w, tile, overlap)
        window = _feather_window(tile, overlap)
        weight_2d = np.outer(window, window).astype(np.float32)

        acc_rgb = np.zeros((pad_h, pad_w, 3), dtype=np.float32)
        acc_mask = np.zeros((pad_h, pad_w), dtype=np.float32)
        acc_weight = np.zeros((pad_h, pad_w), dtype=np.float32)
        total = len(positions)

        def run(net: Any) -> None:
            for index, (top, left) in enumerate(positions):
                patch = padded[top : top + tile, left : left + tile]
                clean, mask = _forward_numpy(net, model_id, patch)
                # Upstream post-step, applied per tile: the training loss never
                # constrains the area outside the mask, so the raw prediction is
                # only trustworthy inside it.
                soft = mask[..., None]
                composed = clean.astype(np.float32) * soft + patch.astype(np.float32) * (1.0 - soft)
                acc_rgb[top : top + tile, left : left + tile] += composed * weight_2d[..., None]
                acc_mask[top : top + tile, left : left + tile] += mask * weight_2d
                acc_weight[top : top + tile, left : left + tile] += weight_2d
                _emit(
                    progress_callback,
                    "generate",
                    index + 1,
                    total,
                    f"Плитка {index + 1}/{total}",
                )

        _emit(progress_callback, "generate", 0, total, f"Плитка 0/{total}")
        self._lease_and_run(model_id, model_dir, run)

        safe_weight = np.maximum(acc_weight, 1e-6)
        blended = acc_rgb / safe_weight[..., None]
        blended_mask = acc_mask / safe_weight
        clean_rgb = np.clip(blended[:source_h, :source_w], 0.0, 255.0).astype(np.uint8)
        soft_mask = np.clip(blended_mask[:source_h, :source_w], 0.0, 1.0).astype(np.float32)
        return np.ascontiguousarray(clean_rgb), np.ascontiguousarray(soft_mask)


# =====================================================================
#  Inference helpers
# =====================================================================
def _forward_numpy(net: Any, model_id: str, rgb: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Run `net` on one RGB uint8 array. Returns `(clean uint8, soft mask float32)`.

    Inputs are fed as `[0, 1]` RGB with no mean/std normalization — that is what
    all three upstream inference paths do, and what their `clamp(0, 1)` and
    long-skip additions assume.
    """
    import numpy as np
    import torch

    device = next(net.parameters()).device
    tensor = torch.from_numpy(np.ascontiguousarray(rgb.astype(np.float32) / 255.0))
    tensor = tensor.permute(2, 0, 1).unsqueeze(0).to(device)

    with torch.no_grad():
        outputs = net(tensor)
    clean_t, mask_t = _select_outputs(model_id, outputs)

    clean = clean_t.detach().float().clamp(0.0, 1.0).cpu().squeeze(0).permute(1, 2, 0).numpy()
    mask = mask_t.detach().float().clamp(0.0, 1.0).cpu().squeeze(0).squeeze(0).numpy()
    clean_u8 = np.clip(np.round(clean * 255.0), 0, 255).astype(np.uint8)
    return np.ascontiguousarray(clean_u8), np.ascontiguousarray(mask.astype(np.float32))


def _select_outputs(model_id: str, outputs: Any) -> tuple[Any, Any]:
    """Pick `(clean image, mask)` out of a model's differently shaped output tuple.

    - SLBR returns `([refined_bg, coarse_bg], [mask, ...aux], [watermark])`;
    - SplitNet returns `([refined, coarse], mask, watermark)`;
    - WDNet returns `(image, mask, alpha, watermark, intermediate)`.

    # Errors
    Raises `RuntimeError` when the output does not have the expected shape,
    which is how a silently changed upstream file surfaces.
    """
    try:
        if model_id == "slbr":
            images, masks, _watermark = outputs
            return images[0], masks[0]
        if model_id == "splitnet":
            images, mask, _watermark = outputs
            return images[0], mask
        if model_id == "wdnet":
            image, mask = outputs[0], outputs[1]
            return image, mask
    except (TypeError, ValueError, IndexError) as exc:
        raise RuntimeError(
            f"Сеть «{model_id}» вернула неожиданный набор выходов. "
            "Возможно, изменился загруженный код модели."
        ) from exc
    raise ValueError(f"Неизвестная модель удаления водяных знаков: {model_id!r}")


def _load_state_dict(path: Path, model_id: str) -> dict[str, Any]:
    """Read `path` as a Torch checkpoint and return its parameter dictionary.

    Loads with `map_location="cpu"` (the tensors are tagged `cuda:0` upstream)
    and an explicit `weights_only=True`, unwraps a `state_dict` entry when
    present and strips a `module.` prefix left by `DataParallel`.

    # Errors
    Raises `RuntimeError` with an actionable message when torch's restricted
    unpickler (`weights_only=True`, the default since torch 2.6) refuses the
    file, and when the payload is not a mapping. The restriction is never
    bypassed with a blanket `weights_only=False`.
    """
    import torch

    try:
        # `weights_only=True` is passed explicitly, not inherited from the
        # installed torch's default: it only became the default in torch 2.6,
        # and these are third-party files whose pickle stream must never be
        # executed just because an older runtime is in use.
        checkpoint = torch.load(path, map_location="cpu", weights_only=True)
    except Exception as exc:
        if _is_restricted_unpickler_error(exc):
            raise RuntimeError(
                f"Checkpoint модели «{model_id}» не может быть загружен безопасным "
                "загрузчиком torch: файл содержит объекты, выходящие за пределы "
                "разрешённых типов (weights_only=True).\n"
                f"Файл: {path}\nОшибка: {exc}\n"
                "Файл получен из стороннего источника и не будет загружен в "
                "небезопасном режиме."
            ) from exc
        raise RuntimeError(
            f"Не удалось прочитать checkpoint модели «{model_id}».\n"
            f"Файл: {path}\nОшибка: {exc}"
        ) from exc

    if not isinstance(checkpoint, dict):
        raise RuntimeError(
            f"Checkpoint модели «{model_id}» имеет неожиданный формат "
            f"({type(checkpoint).__name__}). Файл: {path}"
        )
    payload = checkpoint.get("state_dict", checkpoint)
    if not isinstance(payload, dict):
        raise RuntimeError(
            f"В checkpoint модели «{model_id}» поле 'state_dict' имеет неожиданный тип "
            f"({type(payload).__name__}). Файл: {path}"
        )
    return {_strip_module_prefix(key): value for key, value in payload.items()}


def _strip_module_prefix(key: str) -> str:
    """Drop a leading `module.` left behind by `nn.DataParallel`."""
    return key[len("module.") :] if key.startswith("module.") else key


def _load_into_network(net: Any, state_dict: dict[str, Any], model_id: str) -> None:
    """Strictly load `state_dict` into `net`.

    Strict on purpose: a missing or unexpected key means the constructor
    arguments no longer match the checkpoint (SLBR's `k_center` alone shifts the
    parameter count by 43 459), and a partially loaded network silently produces
    garbage.

    # Errors
    Raises `RuntimeError` with the mismatch reported by Torch.
    """
    try:
        net.load_state_dict(state_dict)
    except Exception as exc:
        raise RuntimeError(
            f"Веса модели «{model_id}» не соответствуют её архитектуре.\nОшибка: {exc}"
        ) from exc


def _is_restricted_unpickler_error(exc: BaseException) -> bool:
    """Whether `exc` is torch's `weights_only=True` refusal rather than a real I/O error."""
    text = str(exc)
    return "weights_only" in text or "WeightsUnpickler" in text or "Unsupported global" in text


# =====================================================================
#  Checkpoint gate
# =====================================================================
def _validate_checkpoint_magic(path: Path, model_id: str) -> None:
    """Reject anything that is not a Torch checkpoint by its first bytes.

    This is the guard that catches a Google Drive HTML interstitial saved as a
    `.pth.tar`. Accepted:
    the modern zip container (`PK\\x03\\x04`) and a protocol>=2 pickle stream
    (`\\x80`), which is what all three legacy checkpoints are.

    # Errors
    Raises `RuntimeError` naming the offending file.
    """
    try:
        with path.open("rb") as handle:
            head = handle.read(8)
    except OSError as exc:
        raise RuntimeError(f"Не удалось прочитать файл весов: {path}\nОшибка: {exc}") from exc

    if head.startswith(_ZIP_MAGIC) or head.startswith(_PICKLE_PROTO_OPCODE):
        return

    lowered = head.lstrip().lower()
    hint = (
        "Скорее всего скачана HTML-страница Google Drive, а не файл весов."
        if lowered.startswith(b"<!doct") or lowered.startswith(b"<html")
        else "Файл повреждён или скачан не полностью."
    )
    raise RuntimeError(
        f"Файл весов модели «{model_id}» не является checkpoint'ом torch. {hint}\n"
        f"Файл: {path}\nПервые байты: {head!r}"
    )


# =====================================================================
#  Geometry / image helpers
# =====================================================================
def _plan_tiles(height: int, width: int, tile: int, overlap: int) -> list[tuple[int, int]]:
    """Top-left offsets of the square tiles covering a `height` x `width` area.

    `height` and `width` must already be at least `tile`. The last row/column is
    flushed against the far edge, so the final overlap may exceed `overlap` but
    no pixel is ever left uncovered.
    """
    return [(top, left) for top in _axis_offsets(height, tile, overlap)
            for left in _axis_offsets(width, tile, overlap)]


def _axis_offsets(extent: int, tile: int, overlap: int) -> list[int]:
    """Window start offsets covering `[0, extent)` along one axis."""
    if extent <= tile:
        return [0]
    stride = max(1, tile - overlap)
    offsets = list(range(0, extent - tile + 1, stride))
    if offsets[-1] != extent - tile:
        offsets.append(extent - tile)
    return offsets


def _feather_window(tile: int, overlap: int) -> np.ndarray:
    """1-D raised-cosine blend window of length `tile` with `overlap`-px ramps.

    The ramp is `0.5 - 0.5*cos(pi * (i + 0.5) / overlap)`, whose head and
    reversed tail sum to exactly 1 — so two tiles spaced `tile - overlap` apart
    form a partition of unity across their shared band. Border tiles have no
    partner, which is why the caller still normalizes by the accumulated weight.
    """
    import numpy as np

    window = np.ones(tile, dtype=np.float32)
    if overlap > 0:
        ramp = 0.5 - 0.5 * np.cos(np.pi * (np.arange(overlap, dtype=np.float32) + 0.5) / overlap)
        window[:overlap] = ramp
        window[tile - overlap :] = ramp[::-1]
    return window


def _downscale_long_side(rgb: np.ndarray, long_side: int) -> np.ndarray:
    """Scale `rgb` down so its longer side is `long_side`. Never upscales."""
    import numpy as np
    from PIL import Image

    height, width = rgb.shape[:2]
    longest = max(height, width)
    if longest <= long_side or longest == 0:
        return rgb
    scale = long_side / float(longest)
    new_w = max(1, int(round(width * scale)))
    new_h = max(1, int(round(height * scale)))
    resized = Image.fromarray(rgb, "RGB").resize((new_w, new_h), Image.LANCZOS)
    return np.ascontiguousarray(np.asarray(resized, dtype=np.uint8))


def _pad_square_multiple(rgb: np.ndarray, multiple: int) -> tuple[np.ndarray, tuple[int, int]]:
    """Reflect-pad `rgb` to a square whose side is a multiple of `multiple`.

    Returns `(padded, (original_h, original_w))`. One policy for all three
    models: SLBR needs square AND `% 16 == 0`, SplitNet needs `% 16 == 0`, WDNet
    needs nothing — padding all of them costs a little wasted compute and removes
    every special case.
    """
    height, width = rgb.shape[:2]
    side = max(height, width, multiple)
    if multiple > 1:
        side = ((side + multiple - 1) // multiple) * multiple
    padded, original = _pad_reflect(rgb, side, side)
    return padded, original


def _pad_reflect(rgb: np.ndarray, target_h: int, target_w: int) -> tuple[np.ndarray, tuple[int, int]]:
    """Reflect-pad `rgb` at the bottom/right up to `(target_h, target_w)`.

    Returns `(padded, (original_h, original_w))`. A target smaller than the
    input is treated as "no padding on that axis" rather than a crop.
    """
    import numpy as np

    height, width = rgb.shape[:2]
    pad_h = max(0, target_h - height)
    pad_w = max(0, target_w - width)
    if pad_h == 0 and pad_w == 0:
        return rgb, (height, width)
    pad_width = [(0, pad_h), (0, pad_w)] + [(0, 0)] * (rgb.ndim - 2)
    return np.ascontiguousarray(np.pad(rgb, pad_width, mode="reflect")), (height, width)


def _resize_mask_float(mask: np.ndarray, width: int, height: int) -> np.ndarray:
    """Bilinearly resize a float32 `[0, 1]` mask to `width` x `height`."""
    import numpy as np
    from PIL import Image

    if mask.shape[0] == height and mask.shape[1] == width:
        return np.ascontiguousarray(mask.astype(np.float32))
    as_u8 = np.clip(np.round(mask * 255.0), 0, 255).astype(np.uint8)
    resized = Image.fromarray(as_u8, "L").resize((width, height), Image.BILINEAR)
    return np.ascontiguousarray(np.asarray(resized, dtype=np.float32) / 255.0)


def _binarize_and_dilate(mask: np.ndarray, threshold: float, dilate_px: int) -> np.ndarray:
    """Threshold a float `[0, 1]` mask into L8 `{0, 255}` and dilate it by `dilate_px`."""
    import numpy as np

    binary = np.where(mask >= float(threshold), 255, 0).astype(np.uint8)
    if dilate_px <= 0:
        return np.ascontiguousarray(binary)
    return np.ascontiguousarray(_dilate_mask(binary, int(dilate_px)))


def _dilate_mask(mask: np.ndarray, dilate: int) -> np.ndarray:
    """Dilate an L8 binary mask by `dilate` px, via cv2 when available."""
    import numpy as np

    try:
        import cv2

        size = 2 * dilate + 1
        kernel = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (size, size))
        return cv2.dilate(mask, kernel, iterations=1)
    except Exception:
        from PIL import Image, ImageFilter

        # PIL's MaxFilter caps at 31 px, so a larger radius is applied in passes.
        image = Image.fromarray(mask, "L")
        remaining = dilate
        while remaining > 0:
            step = min(remaining, 15)
            image = image.filter(ImageFilter.MaxFilter(2 * step + 1))
            remaining -= step
        return np.asarray(image, dtype=np.uint8)


def _decode_image_rgb(image_bytes: bytes) -> np.ndarray:
    """Decode PNG/JPEG bytes into a contiguous RGB uint8 array.

    # Errors
    Raises `ValueError` when the payload is not a decodable image.
    """
    import numpy as np
    from PIL import Image, UnidentifiedImageError

    try:
        with Image.open(io.BytesIO(image_bytes)) as image:
            return np.ascontiguousarray(np.array(image.convert("RGB"), dtype=np.uint8))
    except (UnidentifiedImageError, OSError, ValueError) as exc:
        raise ValueError(f"Не удалось декодировать изображение: {exc}") from exc


def _encode_png_bytes_rgb(image_rgb: np.ndarray) -> bytes:
    """Encode an RGB uint8 array as PNG bytes."""
    import numpy as np
    from PIL import Image

    array = np.ascontiguousarray(image_rgb.astype(np.uint8))
    with io.BytesIO() as buffer:
        Image.fromarray(array, "RGB").save(buffer, format="PNG")
        return buffer.getvalue()


def _encode_png_bytes_l8(mask: np.ndarray) -> bytes:
    """Encode a single-channel uint8 mask as an L8 PNG."""
    import numpy as np
    from PIL import Image

    array = np.ascontiguousarray(mask.astype(np.uint8))
    with io.BytesIO() as buffer:
        Image.fromarray(array, "L").save(buffer, format="PNG")
        return buffer.getvalue()


def _emit(callback: ProgressCb | None, phase: str, step: int, total: int, label: str) -> None:
    """Call `callback` defensively — a broken progress sink must not abort the job."""
    if callback is None:
        return
    try:
        callback(phase, int(step), int(max(total, 1)), label)
    except Exception:
        log.debug("watermark: progress callback raised", exc_info=True)


#: `General.ai_device` resolution with this service's device policy (owner:
#: `runtime.torch_device`); patched by name in the test suite. Unlike
#: `flux_fill.py` this service does NOT pin itself to a discrete GPU: the three
#: networks are small (1.9-4.8 GB at 1024²) and must remain usable on CPU.
_resolve_selected_backend_device = functools.partial(resolve_selected_backend_device, mps_last_resort=True)

#: Allocator-cache release with this service's policy (owner: `runtime.torch_device`);
#: patched by name in the test suite.
_clear_torch_cache = functools.partial(clear_torch_cache, owner="watermark", include_mps=False)


# =====================================================================
#  Coercion helpers
# =====================================================================
def _to_int(value: Any, default: int) -> int:
    """Best-effort int coercion; `bool` and unparsable values yield `default`."""
    if isinstance(value, bool):
        return default
    try:
        return int(value)
    except (TypeError, ValueError):
        return default


def _clamp_int(value: Any, *, default: int, low: int, high: int) -> int:
    """`_to_int` clamped to `[low, high]`."""
    return max(low, min(high, _to_int(value, default)))


def _clamp_float(value: Any, *, default: float, low: float, high: float) -> float:
    """Best-effort float coercion clamped to `[low, high]`."""
    if isinstance(value, bool):
        out = default
    else:
        try:
            out = float(value)
        except (TypeError, ValueError):
            out = default
    if out != out:  # NaN: no sane clamp, fall back to the documented default.
        out = default
    return max(low, min(high, out))
