"""
File: modules/ai_backend/runtime/qwen3vl_encoder.py

Purpose:
The one owner of building a truncated Qwen3-VL text encoder: the config cut to
the decoder layers a pipeline reads, the model on `meta` (text half alone or
with the vision tower), the checkpoint layout of a `model.safetensors.index.json`
export, the header checks of a `qwen3vl` GGUF of the text half and its meta
build, and the forward that yields the hidden states. Service-agnostic: which
layers a model keeps, how it tokenizes and what it does with the hidden states
stay in that model's package (FLUX.3 klein: `inpaint/flux3_klein/text_encoder.py`).

Main responsibilities:
- `truncated_config`, `build_meta` (`EncoderBuild` TEXT / VL);
- `text_key_map`, `vl_key_map`, `shard_files`: the export's checkpoint layout;
- `text_config_json`, `vision_config_json`: the two objects of `config.json`;
- `gguf_text_mismatches`, `require_gguf_text_half`, `swap_gguf_text_layers`,
  `build_gguf_text_meta`: the GGUF of the text half;
- `forward_hidden_states`: one forward with the hidden-state count contract;
- `RawLastLayer`: the last decoder layer's output, before the final norm, of
  either build (`language_model_of`).

Key declarations:
- `EncoderBuild`, `GGUF_ARCHITECTURE`, `RawLastLayer`, `forward_raw_last_layer`,
  `language_model_of`

Notes:
- Torch-free at import (a large-model spec sizes the encoder from the key maps
  and the shard list without torch): torch, transformers, accelerate and
  `runtime.gguf_layers` are imported inside the functions that need them.
- Wording and logging belong to the caller: `owner` prefixes every refusal,
  `service` is the name `runtime.qwen3_gguf` prints, `field` the wire field a
  GGUF refusal names, and `logger` receives the records, so a caller keeps its
  own texts and logger tree.
- Why the GGUF config, tokenizer and processor stay the export's: the GGUF
  metadata is only checked against `<directory>/config.json`. The file holds no
  vision tower; the VL build over a GGUF takes it from an mmproj,
  `qwen3vl_mmproj.py`, which builds on this module.
- `forward_raw_last_layer` runs the one layer and collects nothing (pixels
  optional); `RawLastLayer` is the input of the language model's final
  `norm`, because `hidden_states[-1]` is already normed.
- Why every `init_empty_weights` passes `include_buffers=False`: see `build_meta`.
"""

from __future__ import annotations

import json
import logging
import re
from collections.abc import Callable, Mapping, Sequence
from enum import Enum
from pathlib import Path
from types import TracebackType
from typing import TYPE_CHECKING, Any, Self, assert_never

from . import qwen3_gguf
from .tensor_container import read_container_layout

if TYPE_CHECKING:
    from .safetensors_stream import TensorSpan

#: `general.architecture` of Qwen's llama.cpp export of the Qwen3-VL text half.
GGUF_ARCHITECTURE = "qwen3vl"

_INDEX_FILE = "model.safetensors.index.json"
_CHECKPOINT_ROOT = "model."
_LANGUAGE_PREFIX = "language_model."
_VISUAL_PREFIX = "visual."
_LAYER_KEY = re.compile(r"^layers\.(\d+)\.")


class EncoderBuild(Enum):
    """Which half of Qwen3-VL a meta build holds: the language model alone
    (`Qwen3VLTextModel`, no vision tower, no `lm_head`) or both (`Qwen3VLModel`)."""

    TEXT = "text"
    VL = "vl"


# =====================================================================
#  Config and meta build
# =====================================================================
def truncated_config(directory: Path, keep_layers: int, *, owner: str) -> Any:
    """`Qwen3VLConfig` of `directory` with SDPA attention and the language model cut to `keep_layers`.

    # Raises
    `ValueError` when the checkpoint has fewer decoder layers than `keep_layers`
    (the consumer would read states the encoder cannot produce); whatever
    transformers raises for a broken `config.json`.
    """
    from transformers import Qwen3VLConfig

    config = Qwen3VLConfig.from_pretrained(directory, attn_implementation="sdpa")
    text_config = config.text_config
    available = int(text_config.num_hidden_layers)
    if available < keep_layers:
        raise ValueError(
            f"{owner}: в модели {available} слоёв декодера, а нужно не меньше {keep_layers}. "
            "Похоже, в папке text_encoder лежит другая модель."
        )
    text_config.num_hidden_layers = keep_layers
    layer_types = getattr(text_config, "layer_types", None)
    if layer_types is not None:
        text_config.layer_types = list(layer_types)[:keep_layers]
    return config


def build_meta(directory: Path, *, build: EncoderBuild, keep_layers: int, owner: str) -> Any:
    """The `build` encoder model of `directory`, truncated to `keep_layers`, on `meta`.

    Weights are on `meta`; the non-persistent rotary buffers are real (on the
    CPU), as every filler requires.

    # Raises
    `ValueError` from `truncated_config`; whatever transformers raises for a
    broken `config.json`.
    """
    from accelerate import init_empty_weights
    from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel, Qwen3VLTextModel

    config = truncated_config(directory, keep_layers, owner=owner)
    # `include_buffers=False` explicitly: accelerate's default follows the
    # ACCELERATE_INIT_INCLUDE_BUFFERS env var, and the fill requires the
    # non-persistent rotary `inv_freq` buffers to be real already.
    with init_empty_weights(include_buffers=False):
        match build:
            case EncoderBuild.TEXT:
                return Qwen3VLTextModel(config.text_config)
            case EncoderBuild.VL:
                return Qwen3VLModel(config)
            case _:
                assert_never(build)


# =====================================================================
#  Checkpoint layout
# =====================================================================
def _language_key(rest: str, keep_layers: int) -> str | None:
    """`rest` (a key below `model.language_model.`) unchanged, or `None` for a
    decoder layer at or above `keep_layers`."""
    match = _LAYER_KEY.match(rest)
    if match is not None and int(match.group(1)) >= keep_layers:
        return None
    return rest


def text_key_map(keep_layers: int) -> Callable[[str], str | None]:
    """Checkpoint key -> `Qwen3VLTextModel` state key (`EncoderBuild.TEXT`).

    Strips `model.language_model.`; skips `model.visual.*` and decoder layers
    `>= keep_layers` (never read). Any other key is returned unchanged, so the
    fill refuses it as unexpected (e.g. an `lm_head` this export never had).
    """

    def key_map(key: str) -> str | None:
        if not key.startswith(_CHECKPOINT_ROOT):
            return key
        rest = key[len(_CHECKPOINT_ROOT) :]
        if rest.startswith(_VISUAL_PREFIX):
            return None
        if rest.startswith(_LANGUAGE_PREFIX):
            return _language_key(rest[len(_LANGUAGE_PREFIX) :], keep_layers)
        return key

    return key_map


def vl_key_map(keep_layers: int) -> Callable[[str], str | None]:
    """Checkpoint key -> `Qwen3VLModel` state key (`EncoderBuild.VL`).

    Strips `model.`; skips language decoder layers `>= keep_layers`. The vision
    tower is loaded whole. Keys outside `model.` are returned unchanged (and so
    refused as unexpected).
    """

    def key_map(key: str) -> str | None:
        if not key.startswith(_CHECKPOINT_ROOT):
            return key
        rest = key[len(_CHECKPOINT_ROOT) :]
        if rest.startswith(_LANGUAGE_PREFIX):
            kept = _language_key(rest[len(_LANGUAGE_PREFIX) :], keep_layers)
            return None if kept is None else _LANGUAGE_PREFIX + kept
        return rest

    return key_map


def shard_files(directory: Path, *, owner: str) -> list[Path]:
    """The distinct shard files named by `<directory>/model.safetensors.index.json`, in name order.

    # Raises
    `FileNotFoundError` for a missing index or shard; `ValueError` for an index
    that is not JSON or has no `weight_map` object.
    """
    index_path = directory / _INDEX_FILE
    try:
        index = json.loads(index_path.read_text(encoding="utf-8"))
    except FileNotFoundError as exc:
        raise FileNotFoundError(f"{owner}: не найден {index_path}") from exc
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"{owner}: не удалось прочитать {index_path}: {exc}") from exc
    weight_map = index.get("weight_map") if isinstance(index, dict) else None
    if not isinstance(weight_map, dict) or not weight_map:
        raise ValueError(f"{owner}: в {index_path} нет непустого объекта weight_map")
    names = sorted({str(name) for name in weight_map.values()})
    files = [directory / name for name in names]
    missing = [str(path) for path in files if not path.is_file()]
    if missing:
        raise FileNotFoundError(f"{owner}: не найдены файлы весов: {', '.join(missing)}")
    return files


# =====================================================================
#  GGUF of the text half
# =====================================================================
def _config_object(directory: Path, key: str, *, owner: str) -> Mapping[str, Any]:
    """The `key` object of `<directory>/config.json` (raises as `text_config_json`)."""
    path = directory / "config.json"
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        # Kept as is (not folded into the OSError branch): a missing config is a missing file.
        raise
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"{owner}: не удалось прочитать {path}: {exc}") from exc
    found = data.get(key) if isinstance(data, dict) else None
    if not isinstance(found, dict):
        raise ValueError(f"{owner}: в {path} нет объекта {key} (нужен config.json Qwen3-VL)")
    return found


def text_config_json(directory: Path, *, owner: str) -> Mapping[str, Any]:
    """The `text_config` object of `<directory>/config.json`.

    # Raises
    `FileNotFoundError` when the file is missing; `ValueError` when it is not
    JSON or has no `text_config` object.
    """
    return _config_object(directory, "text_config", owner=owner)


def vision_config_json(directory: Path, *, owner: str) -> Mapping[str, Any]:
    """The `vision_config` object of `<directory>/config.json`; raises as `text_config_json`."""
    return _config_object(directory, "vision_config", owner=owner)


def _metadata_int(metadata: Mapping[str, Any], key: str) -> int | None:
    """A positive integer GGUF metadata value, or `None` when absent / not a positive int."""
    value = metadata.get(key)
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return None
    return value


def gguf_text_mismatches(metadata: Mapping[str, Any], spans: Sequence[TensorSpan], text_config: Mapping[str, Any], *, keep_layers: int) -> list[str]:
    """Why a `qwen3vl` GGUF header does not fit the Qwen3-VL `text_config` (`text_config_json`); empty = it fits.

    Compared (a GGUF value that is absent is a mismatch for the REQUIRED
    ones): `block_count` >= `keep_layers`; `embedding_length` = `hidden_size`,
    `attention.head_count` / `head_count_kv` = the head counts (required);
    `feed_forward_length` = `intermediate_size`, `attention.key_length` =
    `head_dim`, the embedding rows = `vocab_size` (when the file states them).
    The architecture itself is `qwen3_gguf.require_architecture`'s.
    """

    def gguf(key: str) -> int | None:
        return _metadata_int(metadata, f"{GGUF_ARCHITECTURE}.{key}")

    def config(key: str) -> int | None:
        value = text_config.get(key)
        return value if isinstance(value, int) and not isinstance(value, bool) else None

    found: list[str] = []
    blocks = gguf("block_count")
    if blocks is None or blocks < keep_layers:
        found.append(f"слоёв {blocks}, а нужно не меньше {keep_layers}")
    embedding = next((span for span in spans if span.name == "token_embd.weight"), None)
    pairs = (
        ("ширина", gguf("embedding_length"), config("hidden_size"), True),
        ("голов внимания", gguf("attention.head_count"), config("num_attention_heads"), True),
        ("голов ключей", gguf("attention.head_count_kv"), config("num_key_value_heads"), True),
        ("ширина MLP", gguf("feed_forward_length"), config("intermediate_size"), False),
        ("размер головы", gguf("attention.key_length"), config("head_dim"), False),
        ("размер словаря", embedding.shape[0] if embedding is not None else None, config("vocab_size"), False),
    )
    for label, declared, expected, required in pairs:
        if declared is None and not required:
            continue
        if declared != expected:
            found.append(f"{label}: в файле {declared}, в config.json {expected}")
    return found


def require_gguf_text_half(gguf_file: Path, directory: Path, *, format_id: str, keep_layers: int, owner: str, service: str, field: str, logger: logging.Logger) -> None:
    """Refuse a GGUF encoder file the text half cannot be built from (header + config reads only).

    `directory` holds the export's `config.json`, which describes the model the
    GGUF must be. Checks: a GGUF container; `general.architecture` `qwen3vl`
    (`qwen3_gguf.require_architecture`); `gguf_text_mismatches`; every
    block-quantized type dequantizable by `runtime.gguf_layers`; every tensor
    name a Qwen3 weight and every kept weight present
    (`qwen3_gguf.require_known_encoder_names`). Each refusal names `format_id`
    and the wire `field`, and is logged to `logger`.

    # Raises
    `ValueError` as above; `FileNotFoundError` for a missing file or config.
    """
    from .gguf_layers import dequantizable_types, quant_type_name

    def refuse(reason: str, *, logged: bool = False) -> ValueError:
        # `logged`: the shared check already wrote the error record (`qwen3_gguf`).
        if not logged:
            logger.error("%s: GGUF %s (формат «%s») отклонён: %s", owner, gguf_file, format_id, reason)
        return ValueError(f"{owner}: формат «{format_id}» (поле «{field}», {gguf_file.name}): {reason}")

    if not gguf_file.is_file():
        raise FileNotFoundError(f"{owner}: формат «{format_id}» (поле «{field}»): не найден файл {gguf_file}")
    try:
        layout = read_container_layout(gguf_file)
    except (ValueError, RuntimeError) as exc:
        raise refuse(f"заголовок не прочитан: {exc}") from exc
    if layout.kind != "gguf" or layout.gguf is None:
        raise refuse("это не файл GGUF")
    metadata = layout.gguf.metadata
    try:
        qwen3_gguf.require_architecture(metadata, frozenset({GGUF_ARCHITECTURE}), source=gguf_file, owner=service)
    except ValueError as exc:
        raise refuse(str(exc)) from exc
    mismatches = gguf_text_mismatches(metadata, layout.spans, text_config_json(directory, owner=owner), keep_layers=keep_layers)
    if mismatches:
        raise refuse(f"файл не совпадает с text_encoder/config.json пакета: {'; '.join(mismatches)}")
    unsupported = sorted({quant_type_name(int(span.quant_type)) for span in layout.spans if span.quant_type is not None and int(span.quant_type) not in dequantizable_types()})
    if unsupported:
        raise refuse(f"типы квантования GGUF {', '.join(unsupported)} не поддерживаются")
    try:
        qwen3_gguf.require_known_encoder_names([span.name for span in layout.spans], keep_layers, source=gguf_file, owner=service, logger=logger)
    except ValueError as exc:
        raise refuse(str(exc), logged=True) from exc


def build_gguf_text_meta(directory: Path, gguf_file: Path, *, format_id: str, keep_layers: int, owner: str, service: str, field: str, logger: logging.Logger) -> Any:
    """The text half (`EncoderBuild.TEXT` of `directory`'s config, truncated to `keep_layers`) on `meta`,
    with a `runtime.gguf_layers` module (compute bf16) for every weight `gguf_file` stores block-quantized
    (the linears and `embed_tokens`); the F32 norms stay ordinary parameters. `format_id` is the
    client's id of the file (refusal texts only).

    # Raises
    `ValueError` / `FileNotFoundError` from `require_gguf_text_half` and
    `truncated_config`; `ValueError` from `swap_gguf_text_layers`.
    """
    require_gguf_text_half(gguf_file, directory, format_id=format_id, keep_layers=keep_layers, owner=owner, service=service, field=field, logger=logger)
    model = build_meta(directory, build=EncoderBuild.TEXT, keep_layers=keep_layers, owner=owner)
    return swap_gguf_text_layers(model, gguf_file, keep_layers=keep_layers, owner=owner, logger=logger)


def swap_gguf_text_layers(model: Any, gguf_file: Path, *, keep_layers: int, owner: str, logger: logging.Logger) -> Any:
    """Replace, in the meta text half `model`, every module whose weight `gguf_file` stores block-quantized
    with its `runtime.gguf_layers` form (compute bf16); returns `model`.

    The step after the header check and the meta build, separate so that a service whose tests patch
    those two can compose them through its own module.

    # Raises
    `ValueError` when a quantized tensor names no linear / embedding (`gguf_layers.swap_gguf_modules`).
    """
    import torch

    from .gguf_layers import swap_gguf_modules

    quant_types = qwen3_gguf.gguf_encoder_quant_types(read_container_layout(gguf_file).spans, keep_layers)
    swapped = swap_gguf_modules(model, quant_types, compute_dtype=torch.bfloat16)
    logger.info("%s: GGUF %s — %d слоёв GGUF, распаковка в bfloat16 при каждом проходе", owner, gguf_file.name, swapped)
    return model


# =====================================================================
#  Forward
# =====================================================================
def forward_hidden_states(
    model: Any,
    *,
    input_ids: Any,
    attention_mask: Any,
    position_ids: Any = None,
    pixel_values: Any = None,
    image_grid_thw: Any = None,
    expected_layers: int,
    owner: str,
) -> tuple[Any, ...]:
    """One no-grad forward of a truncated encoder; returns `hidden_states`: the embedding output plus one state per kept layer.

    An optional input left `None` is not passed at all: a VL model given no
    `position_ids` computes its own mRoPE ids over the image tokens.

    # Raises
    `ValueError` when the model does not return `expected_layers + 1` states
    (the recording contract of transformers changed under us).
    """
    import torch

    optional = {"position_ids": position_ids, "pixel_values": pixel_values, "image_grid_thw": image_grid_thw}
    with torch.inference_mode():
        output = model(
            input_ids=input_ids,
            attention_mask=attention_mask,
            **{name: value for name, value in optional.items() if value is not None},
            output_hidden_states=True,
            use_cache=False,
        )
    hidden_states = output.hidden_states
    if len(hidden_states) != expected_layers + 1:
        raise ValueError(
            f"{owner}: энкодер вернул {len(hidden_states)} скрытых состояний, ожидалось {expected_layers + 1}"
        )
    return tuple(hidden_states)


def language_model_of(model: Any) -> Any:
    """The language model of an encoder of either build: `model.language_model` of a
    `Qwen3VLModel` (`EncoderBuild.VL`), `model` itself for a `Qwen3VLTextModel` (`EncoderBuild.TEXT`)."""
    return getattr(model, "language_model", model)


class RawLastLayer:
    """Context manager that records the input of the language model's final `norm` during one forward.

    That input is the raw output of the last decoder layer, which a checkpoint
    trained on it needs. `hidden_states[-1]` is not it: transformers 4.57 replaces
    the last collected state of `Qwen3VLTextModel` with the normed output. The hook
    only reads, so the forward's own answer is unchanged. `model` is an encoder of
    either build (`language_model_of`); `owner` prefixes the refusal of `output`.
    """

    def __init__(self, model: Any, *, owner: str) -> None:
        self._norm = language_model_of(model).norm
        self._owner = owner
        self._seen: list[Any] = []
        self._handle: Any = None

    def _capture(self, _module: Any, args: tuple[Any, ...], _output: Any) -> None:
        self._seen.append(args[0])

    def __enter__(self) -> Self:
        self._seen.clear()
        self._handle = self._norm.register_forward_hook(self._capture)
        return self

    def __exit__(self, _kind: type[BaseException] | None, _error: BaseException | None, _traceback: TracebackType | None) -> None:
        self._handle.remove()

    def output(self) -> Any:
        """The recorded tensor, valid during and after the `with` block.

        # Raises
        `ValueError` unless exactly one forward ran inside the block: none means
        the model never reached its norm, two would hide which pass is meant.
        """
        if len(self._seen) != 1:
            raise ValueError(f"{self._owner}: финальная норма языковой модели вызвана {len(self._seen)} раз, ожидался один проход")
        return self._seen[0]


def forward_raw_last_layer(model: Any, *, input_ids: Any, attention_mask: Any, pixel_values: Any = None, image_grid_thw: Any = None, expected_layers: int, owner: str) -> Any:
    """One no-grad forward of an encoder of either build; returns the raw output of its last decoder layer (`RawLastLayer`).

    For a model that reads only that layer: no hidden state is collected, so the
    other layers' activations are freed as the forward goes, where
    `forward_hidden_states` would hold all of them to its end. The depth is read
    from the model, not counted in an answer. A pixel input left `None` is not
    passed (a text-only prompt; the TEXT build takes none).

    # Raises
    `ValueError` when the model does not have `expected_layers` decoder layers, or
    from `RawLastLayer.output`.
    """
    import torch

    layers = len(language_model_of(model).layers)
    if layers != expected_layers:
        raise ValueError(f"{owner}: в энкодере {layers} слоёв, ожидалось {expected_layers}")
    optional = {"pixel_values": pixel_values, "image_grid_thw": image_grid_thw}
    with torch.inference_mode(), RawLastLayer(model, owner=owner) as raw:
        model(input_ids=input_ids, attention_mask=attention_mask, **{name: value for name, value in optional.items() if value is not None}, output_hidden_states=False, use_cache=False)
    return raw.output()
