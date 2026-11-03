"""
File: modules/ai_backend/inpaint/edit_engine/gguf_dit.py

Purpose:
The header checks of a GGUF DiT, which every region-edit model runs before an
admission: nothing here reads a tensor byte.

Key declarations:
- `gguf_dit_layout` (container check), `dit_layout` (either container, by the
  promise of a `DitFile`'s id), `gguf_dit_quant_types`
- `require_dit_keys` (key set, shapes, dequantizable types against the expected table)
- `dit_refusal` (the one refusal shape: logged, naming the file, the format id
  and the wire field `format`)

Notes:
`runtime.gguf_layers` imports torch and is imported inside the check, so this
module stays importable without it. The owner strings are the caller's.
"""

from __future__ import annotations

import logging
from collections.abc import Collection, Mapping, Sequence
from pathlib import Path

from ...runtime.safetensors_stream import TensorSpan
from ...runtime.tensor_container import ContainerLayout, read_container_layout
from .formats import DitFile

log = logging.getLogger(__name__)

#: The wire field that names a DiT format.
_GGUF_FIELD = "format"

#: How many names a refusal lists.
_NAMES_IN_MESSAGE = 5


def _listed(names: Sequence[str]) -> str:
    shown = ", ".join(names[:_NAMES_IN_MESSAGE])
    return f"{shown} и ещё {len(names) - _NAMES_IN_MESSAGE}" if len(names) > _NAMES_IN_MESSAGE else shown


def gguf_dit_layout(path: Path, *, format_id: str, owner: str) -> ContainerLayout:
    """The header layout of the GGUF DiT `path` (no tensor byte is read); `format_id` names it in a refusal.

    # Raises
    `ValueError` naming the format id and the wire field `format` for a file
    that is not GGUF, or a malformed / unreadable one.
    """
    try:
        layout = read_container_layout(path)
    except (ValueError, RuntimeError) as exc:
        log.error("%s: заголовок GGUF %s (формат «%s») не прочитан: %s", owner, path, format_id, exc)
        raise ValueError(f"{owner}: формат «{format_id}» (поле «{_GGUF_FIELD}», {path.name}): заголовок не прочитан: {exc}") from exc
    if layout.kind != "gguf":
        log.error("%s: %s (формат «%s») — не файл GGUF", owner, path, format_id)
        raise ValueError(f"{owner}: формат «{format_id}» (поле «{_GGUF_FIELD}», {path.name}): это не файл GGUF")
    return layout


def gguf_dit_quant_types(spans: Sequence[TensorSpan]) -> dict[str, int]:
    """`{tensor name: ggml type}` of every block-quantized tensor of a GGUF DiT."""
    return {span.name: int(span.quant_type) for span in spans if span.quant_type is not None}


def dit_refusal(reason: str, *, source: Path, format_id: str, owner: str) -> ValueError:
    """The refusal of the GGUF DiT `source` for `reason` (logged here; the caller raises it)."""
    log.error("%s: GGUF %s (формат «%s») отклонён: %s", owner, source, format_id, reason)
    return ValueError(f"{owner}: формат «{format_id}» (поле «{_GGUF_FIELD}», {source.name}): {reason}")


def dit_layout(source: DitFile, *, owner: str) -> ContainerLayout:
    """The header layout of `source`, in the container its id promises (no tensor byte is read).

    # Raises
    `ValueError` naming the format for an unreadable header or the wrong container.
    """
    if source.is_gguf:
        return gguf_dit_layout(source.path, format_id=source.id, owner=owner)
    try:
        layout = read_container_layout(source.path)
    except (ValueError, RuntimeError) as exc:
        raise dit_refusal(f"заголовок не прочитан: {exc}", source=source.path, format_id=source.id, owner=owner) from exc
    if layout.kind != "safetensors":
        raise dit_refusal("это не файл safetensors", source=source.path, format_id=source.id, owner=owner)
    return layout


def require_dit_keys(
    spans: Sequence[TensorSpan],
    expected: Mapping[str, tuple[int, ...]],
    *,
    linear_weights: Collection[str],
    source: Path,
    format_id: str,
    owner: str,
    model: str,
    plain_tokens: frozenset[str],
) -> dict[str, int]:
    """Refuse a GGUF DiT whose header does not describe `expected` (header facts only).

    `expected`: the file's tensor names with the model's shapes; `linear_weights`:
    the names among them that are the `weight` of an `nn.Linear`, the only
    tensors that may be block-quantized (their shape reads `(out_features,
    in_features)`). `model` names the model in the key-set refusals;
    `plain_tokens` the unquantized GGUF types the model accepts.

    Checks, in order: the key set equals `expected` (missing and foreign tensors
    named); every plain tensor has an accepted type and the model's exact shape;
    every block-quantized one is a linear weight with the model's row count and
    `bytes_per_row(type, in_features)` bytes per row, in a type
    `runtime.gguf_layers` can dequantize. Returns the quantized types
    (`gguf_dit_quant_types`).

    # Raises
    `ValueError` (`dit_refusal`) as above.
    """
    from ...runtime.gguf_layers import bytes_per_row, dequantizable_types, quant_type_name

    def refuse(reason: str) -> ValueError:
        return dit_refusal(reason, source=source, format_id=format_id, owner=owner)

    by_name = {span.name: span for span in spans}
    missing = sorted(set(expected) - set(by_name))
    if missing:
        raise refuse(f"в файле нет весов модели {_listed(missing)} — файл неполный или это не {model}")
    foreign = sorted(set(by_name) - set(expected))
    if foreign:
        raise refuse(f"тензоры {_listed(foreign)} не относятся к DiT {model}")
    wrong: list[str] = []
    undequantizable: set[int] = set()
    for name, shape in expected.items():
        span = by_name[name]
        if span.quant_type is None:
            if span.dtype_token not in plain_tokens or span.shape != shape:
                wrong.append(f"{name}: {span.dtype_token}{list(span.shape)}, модель {list(shape)}")
            continue
        if name not in linear_weights:
            wrong.append(f"{name}: квантованный тензор не является весом линейного слоя")
            continue
        if int(span.quant_type) not in dequantizable_types():
            undequantizable.add(int(span.quant_type))
            continue
        out_features, in_features = shape
        try:
            row_bytes = bytes_per_row(int(span.quant_type), in_features)
        except ValueError as exc:
            wrong.append(f"{name}: {exc}")
            continue
        if span.shape != (out_features, row_bytes):
            wrong.append(f"{name}: {quant_type_name(int(span.quant_type))}{list(span.shape)}, модель {list(shape)}")
    if undequantizable:
        named = ", ".join(sorted(quant_type_name(qt) for qt in undequantizable))
        raise refuse(f"типы квантования GGUF {named} не поддерживаются")
    if wrong:
        raise refuse(f"тензоры не совпадают с моделью config.json: {_listed(wrong)}")
    return gguf_dit_quant_types(spans)
