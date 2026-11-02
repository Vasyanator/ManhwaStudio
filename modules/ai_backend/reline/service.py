"""
File: modules/ai_backend/reline/service.py

Purpose:
Reline service adapter for the Python AI backend.

Main responsibilities:
- check the local checkpoint the request names (`upscale.model_path`);
- build and run a Reline pipeline for one image file.

Notes:
The Python `reline` package does not own model downloads, and neither does this
adapter: the catalog, the download and the archive extraction are the application's
(Rust: `ms_sysprobe::ai_models::reline`). The request carries the checkpoint's
absolute path, which goes into the standard Reline `upscale` node as is.
"""

from __future__ import annotations

import logging
import tempfile
from pathlib import Path
from typing import Any

log = logging.getLogger(__name__)

MODEL_SUFFIXES = (".pt", ".pth", ".ckpt", ".safetensors")

READER_MODES = {"rgb", "gray", "dynamic"}
TILERS = {"exact", "max", "no_tiling"}
DTYPES = {"F32", "F16", "BF16"}
RESIZE_FILTERS = {
    "nearest",
    "box",
    "sbox4",
    "sbox8",
    "ibox",
    "linear",
    "slinear4",
    "slinear8",
    "ilinear",
    "hamming",
    "shamming4",
    "shamming8",
    "ihamming",
    "catmullrom",
    "scatmullrom4",
    "scatmullrom8",
    "icatmullrom",
    "mitchell",
    "smitchell4",
    "smitchell8",
    "imitchell",
    "lanczos",
    "slanczos4",
    "slanczos8",
    "ilanczos",
    "gauss",
    "sgauss4",
    "sgauss8",
    "igauss",
    "dpid_0.25",
    "dpid_0.5",
    "dpid_0.75",
    "dpid_1",
}
HALFTONE_FILTERS = {
    "nearest",
    "box",
    "sbox4",
    "sbox8",
    "linear",
    "slinear4",
    "slinear8",
    "hamming",
    "shamming4",
    "shamming8",
    "catmullrom",
    "scatmullrom4",
    "scatmullrom8",
    "mitchell",
    "smitchell4",
    "smitchell8",
    "lanczos",
    "slanczos4",
    "slanczos8",
    "gauss",
    "sgauss4",
    "sgauss8",
}
DOT_TYPES = {"line", "cross", "ellipse", "invline", "circle"}
HALFTONE_MODES = {"gray", "rgb", "hsv", "cmyk"}
CANNY_TYPES = {"invert", "normal", "unsharp"}
CVT_TYPES = {"RGB2Gray2020", "RGB2Gray709", "RGB2Gray", "Gray2RGB"}


class RelineService:
    """`reline.process` adapter. Construction has no side effect."""

    def health(self) -> dict[str, Any]:
        return {"ready": True}

    def process_image_file(
        self,
        *,
        image_path: str,
        output_path: str | None,
        params: dict[str, Any],
    ) -> dict[str, Any]:
        """Run the Reline pipeline `params` describes on `image_path`.

        The pipeline is not interruptible.

        # Errors
        `FileNotFoundError` for a missing input or model, `ValueError` for an invalid option
        (an enabled upscale without `upscale.model_path` among them), `RuntimeError` when the
        pipeline fails.
        """
        input_path = Path(image_path).expanduser()
        if not input_path.is_file():
            raise FileNotFoundError(f"Reline input image not found: {input_path}")

        if output_path:
            result_path = Path(output_path).expanduser()
            result_path.parent.mkdir(parents=True, exist_ok=True)
            cleanup_dir: tempfile.TemporaryDirectory[str] | None = None
        else:
            cleanup_dir = tempfile.TemporaryDirectory(prefix="mf_reline_output_")
            result_path = Path(cleanup_dir.name) / "output.png"

        try:
            pipeline_json = self._build_pipeline_json(input_path, result_path, params)
            log.info(
                "reline: process start input=%s output=%s nodes=%d",
                input_path,
                result_path,
                len(pipeline_json),
            )
            # Absolute import of the THIRD-PARTY top-level `reline` package, not
            # this sub-package (`modules.ai_backend.reline`): Python 3 imports are
            # absolute, so the identical names never collide. Imported lazily so
            # the Torch-backed pipeline loads only when a job actually runs.
            from reline import Pipeline

            Pipeline.from_json(pipeline_json).process_linear(with_tqdm=False)
            if not result_path.is_file():
                raise RuntimeError(f"Reline did not create output file: {result_path}")

            return {
                "ok": True,
                "engine": "reline",
                "output_path": str(result_path),
                "pipeline": pipeline_json,
            }
        except Exception:
            log.exception("reline: processing failed for input=%s", input_path)
            raise
        finally:
            if cleanup_dir is not None:
                cleanup_dir.cleanup()

    def _build_pipeline_json(
        self,
        input_path: Path,
        result_path: Path,
        params: dict[str, Any],
    ) -> list[dict[str, Any]]:
        reader_mode = _choice(params.get("reader_mode", "rgb"), READER_MODES, "reader_mode")
        nodes: list[dict[str, Any]] = [
            {
                "type": "file_reader",
                "options": {
                    "path": str(input_path),
                    "mode": reader_mode,
                },
            }
        ]

        upscale = _object(params.get("upscale"))
        if _bool(upscale.get("enabled"), False):
            model_path = _require_model_path(upscale)
            nodes.append(
                {
                    "type": "upscale",
                    "options": {
                        "model": str(model_path),
                        "tiler": _choice(upscale.get("tiler", "exact"), TILERS, "upscale.tiler"),
                        "target_scale": _optional_positive_int(
                            upscale.get("target_scale"), "upscale.target_scale"
                        ),
                        "dtype": _choice(upscale.get("dtype", "F32"), DTYPES, "upscale.dtype"),
                        "exact_tiler_size": _positive_int(
                            upscale.get("exact_tiler_size", 800), "upscale.exact_tiler_size"
                        ),
                        "allow_cpu_upscale": _bool(
                            upscale.get("allow_cpu_upscale"), False
                        ),
                    },
                }
            )

        sharp = _object(params.get("sharp"))
        if _bool(sharp.get("enabled"), False):
            nodes.append(
                {
                    "type": "sharp",
                    "options": {
                        "low_input": _int(sharp.get("low_input", 0), "sharp.low_input"),
                        "high_input": _int(sharp.get("high_input", 255), "sharp.high_input"),
                        "gamma": _float(sharp.get("gamma", 1.0), "sharp.gamma"),
                        "diapason_white": _int(
                            sharp.get("diapason_white", -1), "sharp.diapason_white"
                        ),
                        "diapason_black": _int(
                            sharp.get("diapason_black", -1), "sharp.diapason_black"
                        ),
                        "canny": _bool(sharp.get("canny"), False),
                        "canny_type": _choice(
                            sharp.get("canny_type", "normal"), CANNY_TYPES, "sharp.canny_type"
                        ),
                    },
                }
            )

        halftone = _object(params.get("halftone"))
        if _bool(halftone.get("enabled"), False):
            nodes.append(
                {
                    "type": "halftone",
                    "options": {
                        "dot_size": _int_or_int_list(halftone.get("dot_size", 7), "halftone.dot_size"),
                        "angle": _int_or_int_list(halftone.get("angle", 0), "halftone.angle"),
                        "dot_type": _choice_or_choice_list(
                            halftone.get("dot_type", "circle"),
                            DOT_TYPES,
                            "halftone.dot_type",
                        ),
                        "halftone_mode": _choice(
                            halftone.get("halftone_mode", "gray"),
                            HALFTONE_MODES,
                            "halftone.halftone_mode",
                        ),
                        "ssaa_scale": _optional_float(
                            halftone.get("ssaa_scale"), "halftone.ssaa_scale"
                        ),
                        "ssaa_filter": _choice(
                            halftone.get("ssaa_filter", "shamming4"),
                            HALFTONE_FILTERS,
                            "halftone.ssaa_filter",
                        ),
                        "disable_auto_dot": _bool(
                            halftone.get("disable_auto_dot"), False
                        ),
                    },
                }
            )

        resize = _object(params.get("resize"))
        if _bool(resize.get("enabled"), False):
            resize_options = {
                "height": _optional_positive_int(resize.get("height"), "resize.height"),
                "width": _optional_positive_int(resize.get("width"), "resize.width"),
                "percent": _optional_positive_float(resize.get("percent"), "resize.percent"),
                "filter": _choice(resize.get("filter", "catmullrom"), RESIZE_FILTERS, "resize.filter"),
                "gamma_correction": _bool(resize.get("gamma_correction"), False),
                "spread": _bool(resize.get("spread"), False),
                "spread_size": _positive_int(resize.get("spread_size", 2800), "resize.spread_size"),
            }
            if (
                resize_options["height"] is None
                and resize_options["width"] is None
                and resize_options["percent"] is None
            ):
                raise ValueError("Reline resize requires height, width, or percent.")
            nodes.append({"type": "resize", "options": resize_options})

        level = _object(params.get("level"))
        if _bool(level.get("enabled"), False):
            nodes.append(
                {
                    "type": "level",
                    "options": {
                        "low_input": _int(level.get("low_input", 0), "level.low_input"),
                        "high_input": _int(level.get("high_input", 255), "level.high_input"),
                        "low_output": _int(level.get("low_output", 0), "level.low_output"),
                        "high_output": _int(level.get("high_output", 255), "level.high_output"),
                        "gamma": _float(level.get("gamma", 1.0), "level.gamma"),
                    },
                }
            )

        cvt_color = _object(params.get("cvt_color"))
        if _bool(cvt_color.get("enabled"), False):
            nodes.append(
                {
                    "type": "cvt_color",
                    "options": {
                        "cvt_type": _choice(
                            cvt_color.get("cvt_type", "RGB2Gray2020"),
                            CVT_TYPES,
                            "cvt_color.cvt_type",
                        ),
                    },
                }
            )

        nodes.append(
            {
                "type": "file_writer",
                "options": {
                    "path": str(result_path),
                },
            }
        )
        return nodes


def _require_model_path(options: dict[str, Any]) -> Path:
    """The local checkpoint the enabled `upscale` options name.

    This backend never fetches a model: Rust downloads it before processing and sends its
    absolute path. A missing file is therefore a refused run, never a download.

    # Errors
    `ValueError` for an absent or relative `model_path` or an unsupported suffix;
    `FileNotFoundError` when the file is not on disk.
    """
    model_path_raw = str(options.get("model_path", "") or "").strip()
    if not model_path_raw:
        raise ValueError("Reline upscale requires upscale.model_path.")
    path = Path(model_path_raw)
    if not path.is_absolute():
        raise ValueError(f"Reline upscale.model_path must be absolute: {path}")
    if path.suffix.lower() not in MODEL_SUFFIXES:
        raise ValueError(f"Reline model has unsupported suffix: {path}")
    if not path.is_file():
        raise FileNotFoundError(f"Reline model is not downloaded: {path}")
    return path


def _object(value: Any) -> dict[str, Any]:
    return value if isinstance(value, dict) else {}


def _bool(value: Any, default: bool) -> bool:
    if value is None:
        return default
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        return value.strip().lower() in {"1", "true", "yes", "on"}
    return bool(value)


def _choice(value: Any, allowed: set[str], field_name: str) -> str:
    text = str(value or "").strip()
    if text not in allowed:
        raise ValueError(f"Invalid {field_name}: {text!r}")
    return text


def _choice_or_choice_list(value: Any, allowed: set[str], field_name: str) -> str | list[str]:
    if isinstance(value, list):
        return [_choice(item, allowed, field_name) for item in value]
    return _choice(value, allowed, field_name)


def _int(value: Any, field_name: str) -> int:
    if isinstance(value, bool):
        raise ValueError(f"{field_name} must be an integer.")
    try:
        return int(value)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{field_name} must be an integer.") from exc


def _positive_int(value: Any, field_name: str) -> int:
    normalized = _int(value, field_name)
    if normalized <= 0:
        raise ValueError(f"{field_name} must be positive.")
    return normalized


def _optional_positive_int(value: Any, field_name: str) -> int | None:
    if value is None or value == "":
        return None
    return _positive_int(value, field_name)


def _int_or_int_list(value: Any, field_name: str) -> int | list[int]:
    if isinstance(value, list):
        return [_int(item, field_name) for item in value]
    return _int(value, field_name)


def _float(value: Any, field_name: str) -> float:
    if isinstance(value, bool):
        raise ValueError(f"{field_name} must be a number.")
    try:
        return float(value)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{field_name} must be a number.") from exc


def _optional_float(value: Any, field_name: str) -> float | None:
    if value is None or value == "":
        return None
    return _float(value, field_name)


def _optional_positive_float(value: Any, field_name: str) -> float | None:
    normalized = _optional_float(value, field_name)
    if normalized is not None and normalized <= 0:
        raise ValueError(f"{field_name} must be positive.")
    return normalized
