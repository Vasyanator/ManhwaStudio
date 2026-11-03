"""
File: modules/ai_backend/inpaint/edit_engine/spec_parts.py

Purpose:
What the `LargeModelSpec`s of every two-handle region-edit model share: the
component and phase names (the run's steps and the health keys read them) and
the text-encoder component and format rows. Torch-free at import.

Key declarations:
- `COMPONENT_DIT`, `COMPONENT_AE`, `COMPONENT_ENCODER`
- `PHASE_ENCODE`, `PHASE_REF_ENCODE`, `PHASE_DENOISE`, `PHASE_DECODE`
- `FLOAT_TOKENS`
- `encoder_component`, `ae_component`, `encoder_format_rows`

Notes:
A model supplies its key map, files and meta build as callables. `state_key` is
called on every tensor, so a model that must keep a patch point there closes
over its own module-level name.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator, Sequence
from pathlib import Path
from typing import Any

from ...runtime.large_models.spec import ComponentSpec, ExecDevice, FormatInfo, Role
from .formats import EncoderSource

COMPONENT_DIT = "dit"
COMPONENT_ENCODER = "encoder"
COMPONENT_AE = "ae"

PHASE_ENCODE = "encode"
PHASE_REF_ENCODE = "ref_encode"
PHASE_DENOISE = "denoise"
PHASE_DECODE = "decode"

#: Header dtype tokens of plain floating tensors.
FLOAT_TOKENS = frozenset({"F16", "BF16", "F32", "F64"})


def encoder_component(
    *,
    state_key: Callable[[str], str | None],
    files: Callable[[Any, str], list[Path]],
    block_of: Callable[[str], str | None],
    build_meta: Callable[[Any, str], Any],
) -> ComponentSpec:
    """The `COMPONENT_ENCODER` spec (role ENCODER, run device or CPU): floats run bf16, quantized `uint8` rows stay as stored.

    `state_key` maps one file key (a shard key or a GGUF name) to its state key
    or `None` = never read; `files(options, format)` lists the planned format's
    files; `block_of` maps a state key to its residency block; `build_meta`
    builds the meta module of the planned format.
    """

    def state_keys_of(file_key: str) -> tuple[str, ...]:
        found = state_key(file_key)
        return () if found is None else (found,)

    def device_itemsize(file_key: str, dtype_token: str) -> int | None:
        return 2 if dtype_token in FLOAT_TOKENS else None

    def convert(file_key: str, tensor: Any) -> Iterator[tuple[str, Any]]:
        import torch

        # Floats (the shards' bf16, a GGUF's F32 norms) become bf16; a GGUF's
        # block-quantized `uint8` rows stay as stored for `gguf_layers`.
        found = state_key(file_key)
        if found is not None:
            yield found, tensor.to(torch.bfloat16) if tensor.is_floating_point() else tensor

    return ComponentSpec(
        COMPONENT_ENCODER,
        Role.ENCODER,
        files,
        block_of,
        state_keys_of=state_keys_of,
        device_itemsize=device_itemsize,
        exec_devices_allowed=frozenset({ExecDevice.RUN_DEVICE, ExecDevice.CPU}),
        build_meta=build_meta,
        convert=convert,
    )


def ae_component(
    *,
    files: Callable[[Any, str], list[Path]],
    build_meta: Callable[[Any, str], Any],
    cast: Callable[[], Callable[[str, Any], Any]],
    uncast_prefix: str = "",
) -> ComponentSpec:
    """The `COMPONENT_AE` spec of a monolithic autoencoder that runs float32 on the run device only.

    `cast()` answers the `(file_key, tensor) -> tensor` run-dtype cast (a call, so
    the torch side stays lazy); `files` and `build_meta` as in `encoder_component`;
    a key under `uncast_prefix` keeps its file dtype on the device, which the
    cast must agree with.
    """

    def device_itemsize(file_key: str, dtype_token: str) -> int | None:
        kept = bool(uncast_prefix) and file_key.startswith(uncast_prefix)
        return 4 if dtype_token in FLOAT_TOKENS and not kept else None

    def convert(file_key: str, tensor: Any) -> Iterator[tuple[str, Any]]:
        yield file_key, cast()(file_key, tensor)

    return ComponentSpec(COMPONENT_AE, Role.AE, files, lambda state_key: None, device_itemsize=device_itemsize, build_meta=build_meta, convert=convert)


def encoder_format_rows(
    offered: Sequence[EncoderSource],
    *,
    availability: Callable[[EncoderSource], tuple[str | None, int]],
    compute_path: Callable[[EncoderSource], str],
) -> dict[str, FormatInfo]:
    """One row per offered encoder, in offer order (file checks only, in `availability`).

    `availability(source)` answers `(reason, bytes)`, `reason` `None` = usable;
    `compute_path(source)` names how it runs; `quality_rank` = count - index
    (the client offers the best first).
    """
    count = len(offered)
    rows: dict[str, FormatInfo] = {}
    for index, source in enumerate(offered):
        reason, size = availability(source)
        rows[source.id] = FormatInfo(available=reason is None, reason=reason, dit_bytes=size, compute_path=compute_path(source), quality_rank=count - index)
    return rows
