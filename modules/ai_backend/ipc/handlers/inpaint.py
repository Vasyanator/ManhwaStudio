"""
File: modules/ai_backend/ipc/handlers/inpaint.py

Methods hosted here:
    inpaint.lama_v2        — LaMa-v2 inpainting (METHOD_INPAINT_LAMA_V2)
    inpaint.lama_v2.unload — unload LaMa-v2 model (METHOD_INPAINT_LAMA_V2_UNLOAD)
    inpaint.lama_mpe       — LaMa-MPE inpainting (METHOD_INPAINT_LAMA_MPE)
    inpaint.lama_mpe.unload— unload LaMa-MPE model (METHOD_INPAINT_LAMA_MPE_UNLOAD)
    inpaint.aot            — AOT-GAN inpainting (METHOD_INPAINT_AOT)
    inpaint.aot.unload     — unload AOT model (METHOD_INPAINT_AOT_UNLOAD)
    inpaint.zits           — ZITS inpainting (METHOD_INPAINT_ZITS)
    inpaint.zits.unload    — unload ZITS networks (METHOD_INPAINT_ZITS_UNLOAD)
    inpaint.zits_pp        — ZITS++ inpainting (METHOD_INPAINT_ZITS_PP)
    inpaint.zits_pp.unload — unload ZITS++ model (METHOD_INPAINT_ZITS_PP_UNLOAD)

Two-image blob convention (shared by all inpaint methods):
    request blob = image_png ++ mask_png
    header carries ``image_len: int`` and ``mask_len: int`` to split the blob.
The result image PNG goes in the response blob (raw bytes, NOT base64).

The underlying ``AppState`` inpaint services return the result PNG as raw bytes
in the ``image_png`` result key (see e.g.
``inpaint/lama.py``'s ``LamaInpaintService.inpaint_image_bytes``);
these handlers put those bytes straight into the response blob.

ZITS and ZITS++ also read ``model_files`` (``HEADER_MODEL_FILES``: role ->
absolute path) from the header and hand it to the service unchanged; the
service owns the role set and refuses a missing / extra / relative role or a
missing file with ``ValueError`` / ``FileNotFoundError``, which propagates to
the dispatcher's error response like every other request failure.
"""

from __future__ import annotations

import threading
from typing import Any

from ..protocol import (
    HEADER_MODEL_FILES,
    METHOD_INPAINT_AOT,
    METHOD_INPAINT_AOT_UNLOAD,
    METHOD_INPAINT_LAMA_MPE,
    METHOD_INPAINT_LAMA_MPE_UNLOAD,
    METHOD_INPAINT_LAMA_V2,
    METHOD_INPAINT_LAMA_V2_UNLOAD,
    METHOD_INPAINT_ZITS,
    METHOD_INPAINT_ZITS_PP,
    METHOD_INPAINT_ZITS_PP_UNLOAD,
    METHOD_INPAINT_ZITS_UNLOAD,
)
from ..registry import HandlerContext, Interrupted, register


def _read_int_field(header: dict[str, Any], name: str) -> int:
    """Read a required non-negative integer header field, or raise ValueError."""
    if name not in header:
        raise ValueError(f"Missing required header field {name!r}.")
    value = header[name]
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"Header field {name!r} must be an integer.")
    if value < 0:
        raise ValueError(f"Header field {name!r} must be non-negative.")
    return value


def _read_params(header: dict[str, Any]) -> dict[str, Any]:
    """Read the optional ``params`` object header field (defaults to ``{}``)."""
    params_raw = header.get("params", {})
    if params_raw is None:
        params_raw = {}
    if not isinstance(params_raw, dict):
        raise ValueError("Field 'params' must be an object.")
    return params_raw


def _split_image_mask(
    header: dict[str, Any], blob: bytes
) -> tuple[bytes, bytes]:
    """Split the concatenated request blob into ``(image_png, mask_png)``.

    The blob is ``image_png ++ mask_png``; ``image_len`` and ``mask_len`` header
    ints name the two segment lengths.  Their sum must equal ``len(blob)``.
    """
    image_len = _read_int_field(header, "image_len")
    mask_len = _read_int_field(header, "mask_len")
    expected = image_len + mask_len
    if expected != len(blob):
        raise ValueError(
            "Inpaint blob length mismatch: image_len "
            f"({image_len}) + mask_len ({mask_len}) = {expected} "
            f"!= blob length ({len(blob)})."
        )
    image_bytes = blob[:image_len]
    mask_bytes = blob[image_len : image_len + mask_len]
    return image_bytes, mask_bytes


def _read_model_files(header: dict[str, Any]) -> dict[str, Any]:
    """Read the required ``model_files`` object header field (role -> path).

    Only its presence and shape are checked here; the roles and paths are the
    service's contract (it names the offending role).
    """
    if HEADER_MODEL_FILES not in header:
        raise ValueError(f"Missing required header field {HEADER_MODEL_FILES!r}.")
    model_files = header[HEADER_MODEL_FILES]
    if not isinstance(model_files, dict):
        raise ValueError(f"Field {HEADER_MODEL_FILES!r} must be an object of role -> absolute path.")
    return model_files


def _result_png_bytes(result: dict[str, Any]) -> bytes:
    """Return the service's raw ``image_png`` result for the response blob.

    The service produces the PNG as raw bytes; ``b""`` when absent.
    """
    return result.get("image_png", b"") or b""


# ---------------------------------------------------------------------------
# inpaint.lama_v2
# ---------------------------------------------------------------------------


def _handle_inpaint_lama_v2(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.lama_v2`: LaMa-v2 inpaint of (image, mask) from the request blob.

    Request blob = image_png ++ mask_png, split by ``image_len``/``mask_len``.
    ``params`` (refine, n_iters, max_scales, px_budget, model_name) is inline in
    the header.  The result PNG is returned as the response blob; the metadata
    (engine/source_size/device/refine/model_name) is the response header.
    """
    if cancel_event.is_set():
        raise Interrupted("inpaint.lama_v2 canceled before start.")

    image_bytes, mask_bytes = _split_image_mask(header, blob)
    params = _read_params(header)

    result = ctx.state.lama_inpaint.inpaint_image_bytes(
        image_bytes,
        mask_bytes,
        params=params,
    )

    if cancel_event.is_set():
        raise Interrupted("inpaint.lama_v2 canceled.")

    return (
        {
            "engine": "lama_v2",
            "source_size": result.get("source_size", [0, 0]),
            "device": result.get("device", "cpu"),
            "refine": bool(result.get("refine", False)),
            "model_name": result.get("model_name"),
        },
        _result_png_bytes(result),
    )


def _handle_inpaint_lama_v2_unload(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.lama_v2.unload`: unload the LaMa-v2 model; report the flag."""
    unloaded = bool(ctx.state.lama_inpaint.unload())
    return {"unloaded": unloaded}, b""


# ---------------------------------------------------------------------------
# inpaint.lama_mpe
# ---------------------------------------------------------------------------


def _handle_inpaint_lama_mpe(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.lama_mpe`: LaMa-MPE inpaint of (image, mask) from the request blob.

    Request blob = image_png ++ mask_png, split by ``image_len``/``mask_len``.
    ``params`` (inpaint_size) is inline in the header.  The result PNG is the
    response blob; engine/source_size/device/inpaint_size are the header.
    """
    if cancel_event.is_set():
        raise Interrupted("inpaint.lama_mpe canceled before start.")

    image_bytes, mask_bytes = _split_image_mask(header, blob)
    params = _read_params(header)

    result = ctx.state.lama_mpe_inpaint.inpaint_image_bytes(
        image_bytes,
        mask_bytes,
        params=params,
    )

    if cancel_event.is_set():
        raise Interrupted("inpaint.lama_mpe canceled.")

    return (
        {
            "engine": "lama_mpe",
            "source_size": result.get("source_size", [0, 0]),
            "device": result.get("device", "cpu"),
            "inpaint_size": int(result.get("inpaint_size", 2048)),
        },
        _result_png_bytes(result),
    )


def _handle_inpaint_lama_mpe_unload(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.lama_mpe.unload`: unload the LaMa-MPE model; report the flag."""
    unloaded = bool(ctx.state.lama_mpe_inpaint.unload())
    return {"unloaded": unloaded}, b""


# ---------------------------------------------------------------------------
# inpaint.aot
# ---------------------------------------------------------------------------


def _handle_inpaint_aot(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.aot`: AOT-GAN inpaint of (image, mask) from the request blob.

    Request blob = image_png ++ mask_png, split by ``image_len``/``mask_len``.
    ``params`` (inpaint_size) is inline in the header.  The result PNG is the
    response blob; engine/source_size/device/inpaint_size are the header.
    """
    if cancel_event.is_set():
        raise Interrupted("inpaint.aot canceled before start.")

    image_bytes, mask_bytes = _split_image_mask(header, blob)
    params = _read_params(header)

    result = ctx.state.aot_inpaint.inpaint_image_bytes(
        image_bytes,
        mask_bytes,
        params=params,
    )

    if cancel_event.is_set():
        raise Interrupted("inpaint.aot canceled.")

    return (
        {
            "engine": "aot",
            "source_size": result.get("source_size", [0, 0]),
            "device": result.get("device", "cpu"),
            "inpaint_size": int(result.get("inpaint_size", 2048)),
        },
        _result_png_bytes(result),
    )


def _handle_inpaint_aot_unload(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.aot.unload`: unload the AOT model; report the flag."""
    unloaded = bool(ctx.state.aot_inpaint.unload())
    return {"unloaded": unloaded}, b""


# ---------------------------------------------------------------------------
# inpaint.zits / inpaint.zits_pp
# ---------------------------------------------------------------------------


def _run_model_files_inpaint(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
    *,
    method: str,
    engine: str,
    service: Any,
) -> tuple[dict[str, Any], bytes]:
    """Shared body of the ``model_files`` inpaint methods (ZITS, ZITS++).

    Request blob = image_png ++ mask_png, split by ``image_len``/``mask_len``;
    ``params`` (inpaint_size) and ``model_files`` are inline in the header.
    The result PNG is the response blob; engine/source_size/device/inpaint_size
    are the header. Request errors (``ValueError`` / ``FileNotFoundError``)
    and model failures propagate to the dispatcher's error response.
    """
    if cancel_event.is_set():
        raise Interrupted(f"{method} canceled before start.")

    image_bytes, mask_bytes = _split_image_mask(header, blob)
    params = _read_params(header)
    model_files = _read_model_files(header)

    result = service.inpaint_image_bytes(
        image_bytes,
        mask_bytes,
        params=params,
        model_files=model_files,
    )

    if cancel_event.is_set():
        raise Interrupted(f"{method} canceled.")

    return (
        {
            "engine": engine,
            "source_size": result["source_size"],
            "device": result["device"],
            "inpaint_size": int(result["inpaint_size"]),
        },
        _result_png_bytes(result),
    )


def _handle_inpaint_zits(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.zits`: ZITS inpaint of (image, mask); roles ``ftr``, ``tsr``, ``structure_upsample``, ``lsm_hawp``."""
    return _run_model_files_inpaint(
        ctx, header, blob, cancel_event, method=METHOD_INPAINT_ZITS, engine="zits", service=ctx.state.zits_inpaint
    )


def _handle_inpaint_zits_unload(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.zits.unload`: unload the ZITS networks; report the flag."""
    unloaded = bool(ctx.state.zits_inpaint.unload())
    return {"unloaded": unloaded}, b""


def _handle_inpaint_zits_pp(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.zits_pp`: ZITS++ inpaint of (image, mask); roles ``model``, ``lsm_hawp``."""
    return _run_model_files_inpaint(
        ctx, header, blob, cancel_event, method=METHOD_INPAINT_ZITS_PP, engine="zits_pp", service=ctx.state.zits_pp_inpaint
    )


def _handle_inpaint_zits_pp_unload(
    ctx: HandlerContext,
    header: dict[str, Any],
    blob: bytes,
    cancel_event: threading.Event,
) -> tuple[dict[str, Any], bytes]:
    """`inpaint.zits_pp.unload`: unload the ZITS++ model; report the flag."""
    unloaded = bool(ctx.state.zits_pp_inpaint.unload())
    return {"unloaded": unloaded}, b""


register(METHOD_INPAINT_LAMA_V2, _handle_inpaint_lama_v2)
register(METHOD_INPAINT_LAMA_V2_UNLOAD, _handle_inpaint_lama_v2_unload)
register(METHOD_INPAINT_LAMA_MPE, _handle_inpaint_lama_mpe)
register(METHOD_INPAINT_LAMA_MPE_UNLOAD, _handle_inpaint_lama_mpe_unload)
register(METHOD_INPAINT_AOT, _handle_inpaint_aot)
register(METHOD_INPAINT_AOT_UNLOAD, _handle_inpaint_aot_unload)
register(METHOD_INPAINT_ZITS, _handle_inpaint_zits)
register(METHOD_INPAINT_ZITS_UNLOAD, _handle_inpaint_zits_unload)
register(METHOD_INPAINT_ZITS_PP, _handle_inpaint_zits_pp)
register(METHOD_INPAINT_ZITS_PP_UNLOAD, _handle_inpaint_zits_pp_unload)
