"""
File: modules/ai_backend/runtime/qwen3vl_mmproj.py

Purpose:
The bridge from an mmproj GGUF (llama.cpp's vision tower of Qwen3-VL, GGUF
architecture `clip`) to the `visual.*` state keys of `Qwen3VLModel`, and the VL
meta build whose text half comes from a `qwen3vl` GGUF and whose tower comes
from an mmproj: one encoder over two files, GGUF + GGUF.

Main responsibilities:
- `is_mmproj_name`, `mmproj_state_key`: the tower's name table;
- `vl_gguf_state_key`: one file key of either file -> its `Qwen3VLModel` state key;
- `mmproj_mismatches`, `require_mmproj`: the header refusals before any read;
- `build_vl_gguf_meta`: the checked meta build.

Key declarations:
- `MMPROJ_ARCHITECTURE`, `MMPROJ_PROJECTOR`

Notes:
- A hand table, unlike `qwen3_gguf`'s derived one: `gguf`'s `MODEL_ARCH.MMPROJ` map
  names neither the qkv, merger and deepstack tensors nor the position embedding.
  The table is pinned against `Qwen3VLVisionModel`'s real key set by
  `test_qwen3vl_mmproj.py` over the recorded 4B and 8B headers.
- Only plain tensors are accepted (the BF16 file: BF16 rows, F32 biases, norms,
  patch convolution and position embedding). The F32 rows are widened bf16, so
  the encoder component's bf16 cast restores them exactly. A block-quantized
  mmproj is refused: the tower would need `gguf_layers` modules it does not have.
- Every state key comes from exactly one file tensor (`large_models/inventory.py`
  refuses N:1): the patch convolution stays two tensors in two parameters,
  `qwen3vl_patch_conv.SplitPatchConv`. `.weight` is temporal index 0, `.weight.1`
  index 1, proven on the real files.
- The deepstack blocks are per model (4B: 5, 11, 17; 8B: 8, 16, 24): the
  table holds both sets and `mmproj_mismatches` refuses a config that puts one
  in another slot.
- `clip.vision.is_deepstack_layers` is an array, and `gguf_stream` keeps no arrays.
  The deepstack layers are checked by the `v.deepstack.N.*` tensor names instead,
  which are what the weights fill; the recorded headers pin that the two agree.
- Torch-free at import (a large-model spec maps names without torch): torch,
  `gguf_layers` and `qwen3vl_patch_conv` are imported inside `build_vl_gguf_meta`.
- `config.json`, tokenizer and processor stay the export's: an mmproj has no config,
  its metadata is only compared with `vision_config`.
- Wording and logging belong to the caller (`owner`, `service`, `field`, `logger`),
  as in `qwen3vl_encoder.py`.
"""

from __future__ import annotations

import logging
import re
from collections.abc import Iterable, Mapping
from pathlib import Path
from typing import Any

from . import qwen3_gguf
from .gguf_stream import ggml_type_name
from .qwen3vl_encoder import (
    EncoderBuild,
    build_meta,
    require_gguf_text_half,
    text_config_json,
    vision_config_json,
)
from .tensor_container import read_container_layout

#: `general.architecture` of llama.cpp's mmproj files.
MMPROJ_ARCHITECTURE = "clip"

#: `clip.projector_type` of the Qwen3-VL tower.
MMPROJ_PROJECTOR = "qwen3vl_merger"

_ARCHITECTURE_KEY = "general.architecture"
_PROJECTOR_KEY = "clip.projector_type"
_MMPROJ_PREFIXES = ("v.", "mm.")
_LANGUAGE_PREFIX = "language_model."
_VISUAL_PREFIX = "visual."
_PATCH_PROJ = f"{_VISUAL_PREFIX}patch_embed.proj"

#: The tower has two temporal patch slices, one tensor each.
_TEMPORAL_SLICES = 2

#: How many names a refusal lists before it says "and N more".
_NAMES_IN_MESSAGE = 5

_BLOCK_RE = re.compile(r"^v\.blk\.(\d+)\.([a-z_0-9]+)\.(weight|bias)$")
_DEEPSTACK_RE = re.compile(r"^v\.deepstack\.(\d+)\.(fc1|fc2|norm)\.(weight|bias)$")
_MERGER_RE = re.compile(r"^mm\.(0|2)\.(weight|bias)$")
_POST_NORM_RE = re.compile(r"^v\.post_ln\.(weight|bias)$")

#: `v.blk.N.<leaf>` -> the module below `blocks.N`.
_BLOCK_LEAVES = {
    "attn_qkv": "attn.qkv",
    "attn_out": "attn.proj",
    "ffn_up": "mlp.linear_fc1",
    "ffn_down": "mlp.linear_fc2",
    "ln1": "norm1",
    "ln2": "norm2",
}

#: `v.deepstack.N.<leaf>` -> the module below `deepstack_merger_list.<slot>`.
_DEEPSTACK_LEAVES = {"fc1": "linear_fc1", "fc2": "linear_fc2", "norm": "norm"}

#: `mm.N` -> the linear of the final merger.
_MERGER_LINEARS = {"0": "linear_fc1", "2": "linear_fc2"}

#: Vision block N -> its slot in `deepstack_merger_list`, for both towers that
#: ship (4B: 5, 11, 17; 8B: 8, 16, 24). The sets are disjoint, so the name alone
#: decides; a config that puts a block in another slot is refused by
#: `mmproj_mismatches`.
_DEEPSTACK_SLOTS: Mapping[int, int] = {5: 0, 11: 1, 17: 2, 8: 0, 16: 1, 24: 2}

#: The plain tensors outside the block, deepstack and merger patterns.
_FIXED_KEYS = {
    "v.position_embd.weight": f"{_VISUAL_PREFIX}pos_embed.weight",
    "v.patch_embd.bias": f"{_PATCH_PROJ}.bias",
    "v.patch_embd.weight": f"{_PATCH_PROJ}.weight_0",
    "v.patch_embd.weight.1": f"{_PATCH_PROJ}.weight_1",
}


def is_mmproj_name(name: str) -> bool:
    """Whether `name` is in the mmproj name space (`v.*`, `mm.*`).

    Disjoint from `qwen3_gguf.is_gguf_encoder_name` and from the shards' `model.*`,
    so one encoder spec can dispatch on the name.
    """
    return name.startswith(_MMPROJ_PREFIXES)


def mmproj_state_key(name: str) -> str | None:
    """The `Qwen3VLModel` state key (`visual.*`) of the mmproj tensor `name`, `None` for an unknown name.

    `v.patch_embd.weight` / `.weight.1` are `SplitPatchConv`'s `weight_0` /
    `weight_1`, so the result fits a model after `swap_patch_conv`.
    """
    fixed = _FIXED_KEYS.get(name)
    if fixed is not None:
        return fixed
    if match := _BLOCK_RE.match(name):
        index, leaf, parameter = match.groups()
        module = _BLOCK_LEAVES.get(leaf)
        return None if module is None else f"{_VISUAL_PREFIX}blocks.{index}.{module}.{parameter}"
    if match := _DEEPSTACK_RE.match(name):
        index, leaf, parameter = match.groups()
        slot = _DEEPSTACK_SLOTS.get(int(index))
        return None if slot is None else f"{_VISUAL_PREFIX}deepstack_merger_list.{slot}.{_DEEPSTACK_LEAVES[leaf]}.{parameter}"
    if match := _MERGER_RE.match(name):
        return f"{_VISUAL_PREFIX}merger.{_MERGER_LINEARS[match.group(1)]}.{match.group(2)}"
    if match := _POST_NORM_RE.match(name):
        return f"{_VISUAL_PREFIX}merger.norm.{match.group(1)}"
    return None


def vl_gguf_state_key(file_key: str, keep_layers: int) -> str | None:
    """The state key of one tensor of the text GGUF or the mmproj, `None` = never read.

    Text half: `language_model.` + `qwen3_gguf.encoder_state_key_of_gguf`
    (`None` for `blk.N` with `N >= keep_layers` and the tied head). Tower:
    `mmproj_state_key`. Every state key has exactly one source tensor.

    # Raises
    `ValueError` for a name neither table knows (a `None` here would silently
    leave a weight unfilled).
    """
    if is_mmproj_name(file_key):
        state_key = mmproj_state_key(file_key)
        if state_key is None:
            raise ValueError(f"тензор «{file_key}» не соответствует ни одному весу башни зрения Qwen3-VL")
        return state_key
    text_key = qwen3_gguf.encoder_state_key_of_gguf(file_key, keep_layers)
    return None if text_key is None else f"{_LANGUAGE_PREFIX}{text_key}"


def _expected_names(vision_config: Mapping[str, Any]) -> set[str]:
    """Every tensor name of the mmproj of `vision_config`; empty parts for absent or malformed fields."""
    depth = vision_config.get("depth")
    indexes = vision_config.get("deepstack_visual_indexes")
    blocks = range(depth) if isinstance(depth, int) and not isinstance(depth, bool) else range(0)
    deepstack = [index for index in indexes if isinstance(index, int)] if isinstance(indexes, list) else []
    expected = set(_FIXED_KEYS)
    expected.update(f"v.blk.{index}.{leaf}.{parameter}" for index in blocks for leaf in _BLOCK_LEAVES for parameter in ("weight", "bias"))
    expected.update(f"v.deepstack.{index}.{leaf}.{parameter}" for index in deepstack for leaf in _DEEPSTACK_LEAVES for parameter in ("weight", "bias"))
    expected.update(f"mm.{index}.{parameter}" for index in _MERGER_LINEARS for parameter in ("weight", "bias"))
    expected.update(f"v.post_ln.{parameter}" for parameter in ("weight", "bias"))
    return expected


def _listed(names: list[str]) -> str:
    shown = ", ".join(names[:_NAMES_IN_MESSAGE])
    rest = len(names) - _NAMES_IN_MESSAGE
    return f"{shown} и ещё {rest}" if rest > 0 else shown


def mmproj_mismatches(metadata: Mapping[str, Any], names: Iterable[str], text_config: Mapping[str, Any], vision_config: Mapping[str, Any]) -> list[str]:
    """Why an mmproj header does not fit the Qwen3-VL config; empty = it fits.

    `metadata` is the file's GGUF metadata, `names` its tensor names,
    `text_config` / `vision_config` the objects of `config.json`. Compared:
    `clip.projector_type`; `clip.vision.{block_count, embedding_length,
    projection_dim, patch_size, spatial_merge_size}` (required; the projection
    must also be the text width); `feed_forward_length`,
    `attention.head_count` (when the file states them); temporal patch size 2;
    the deepstack layers in the slots the name table assumes; the full tensor
    name set, which also decides the deepstack layers of the file.
    """

    def clip(key: str) -> int | None:
        value = metadata.get(f"clip.vision.{key}")
        return value if isinstance(value, int) and not isinstance(value, bool) else None

    found: list[str] = []
    projector = metadata.get(_PROJECTOR_KEY)
    if projector != MMPROJ_PROJECTOR:
        found.append(f"проектор «{projector}», а нужен «{MMPROJ_PROJECTOR}»")
    pairs = (
        ("блоков", clip("block_count"), vision_config.get("depth"), True),
        ("ширина", clip("embedding_length"), vision_config.get("hidden_size"), True),
        ("выход", clip("projection_dim"), vision_config.get("out_hidden_size"), True),
        ("ширина текста", clip("projection_dim"), text_config.get("hidden_size"), True),
        ("размер патча", clip("patch_size"), vision_config.get("patch_size"), True),
        ("слияние", clip("spatial_merge_size"), vision_config.get("spatial_merge_size"), True),
        ("ширина MLP", clip("feed_forward_length"), vision_config.get("intermediate_size"), False),
        ("голов внимания", clip("attention.head_count"), vision_config.get("num_heads"), False),
    )
    for label, declared, expected, required in pairs:
        if declared is None and not required:
            continue
        if declared != expected:
            found.append(f"{label}: в файле {declared}, в config.json {expected}")
    if vision_config.get("temporal_patch_size") != _TEMPORAL_SLICES:
        found.append(f"временной размер патча в config.json {vision_config.get('temporal_patch_size')}, а файл хранит {_TEMPORAL_SLICES}")
    indexes = vision_config.get("deepstack_visual_indexes")
    if not isinstance(indexes, list) or [_DEEPSTACK_SLOTS.get(index) if isinstance(index, int) else None for index in indexes] != list(range(len(indexes))):
        found.append(f"слои deepstack {indexes} в config.json не поддерживаются")
    present = set(names)
    expected_names = _expected_names(vision_config)
    missing = sorted(expected_names - present)
    extra = sorted(present - expected_names)
    if missing:
        found.append(f"в файле нет тензоров {_listed(missing)}")
    if extra:
        found.append(f"лишние тензоры {_listed(extra)}")
    return found


def require_mmproj(path: Path, text_config: Mapping[str, Any], vision_config: Mapping[str, Any], *, format_id: str, owner: str, field: str, logger: logging.Logger) -> None:
    """Refuse an mmproj file the tower cannot be filled from (header reads only).

    Checks: a GGUF container; `general.architecture` `clip`; `mmproj_mismatches`;
    no block-quantized tensor. Each refusal names `format_id` and the wire
    `field`, and is logged to `logger`.

    # Raises
    `ValueError` as above; `FileNotFoundError` for a missing file.
    """

    def refuse(reason: str) -> ValueError:
        logger.error("%s: mmproj %s (формат «%s») отклонён: %s", owner, path, format_id, reason)
        return ValueError(f"{owner}: формат «{format_id}» (поле «{field}», {path.name}): {reason}")

    if not path.is_file():
        raise FileNotFoundError(f"{owner}: формат «{format_id}» (поле «{field}»): не найден файл {path}")
    try:
        layout = read_container_layout(path)
    except (ValueError, RuntimeError) as exc:
        raise refuse(f"заголовок не прочитан: {exc}") from exc
    if layout.kind != "gguf" or layout.gguf is None:
        raise refuse("это не файл GGUF")
    metadata = layout.gguf.metadata
    architecture = metadata.get(_ARCHITECTURE_KEY)
    if architecture != MMPROJ_ARCHITECTURE:
        raise refuse(f"это GGUF модели «{architecture}», а нужна башня зрения ({_ARCHITECTURE_KEY} = «{MMPROJ_ARCHITECTURE}»)")
    mismatches = mmproj_mismatches(metadata, [span.name for span in layout.spans], text_config, vision_config)
    if mismatches:
        raise refuse(f"файл не совпадает с text_encoder/config.json пакета: {'; '.join(mismatches)}")
    quantized = sorted({ggml_type_name(int(span.quant_type)) for span in layout.spans if span.quant_type is not None})
    if quantized:
        raise refuse(f"квантованные типы {', '.join(quantized)} не поддерживаются: нужен файл mmproj-BF16")


def build_vl_gguf_meta(directory: Path, gguf_file: Path, vision_file: Path, *, format_id: str, keep_layers: int, owner: str, service: str, field: str, logger: logging.Logger) -> Any:
    """`EncoderBuild.VL` of `directory`'s config on `meta`, shaped for `gguf_file` + `vision_file`.

    The text half gets a `runtime.gguf_layers` module (compute bf16) for every
    weight `gguf_file` stores block-quantized; the tower keeps ordinary modules,
    with `SplitPatchConv` as its patch convolution. State keys are
    `vl_gguf_state_key`'s. `field` names the wire field of both files; the
    mmproj refusals print `vision_file`'s name. Float rows must be cast to bf16
    by the fill (the encoder component does), as for any encoder format.

    # Raises
    `ValueError` / `FileNotFoundError` from `require_gguf_text_half`,
    `require_mmproj`, `text_config_json`, `vision_config_json` and
    `truncated_config`; `ValueError` when a quantized tensor names no linear /
    embedding (`gguf_layers.swap_gguf_modules`) or the patch convolution is not
    the expected one (`swap_patch_conv`).
    """
    import torch

    from .gguf_layers import swap_gguf_modules
    from .qwen3vl_patch_conv import swap_patch_conv

    require_gguf_text_half(gguf_file, directory, format_id=format_id, keep_layers=keep_layers, owner=owner, service=service, field=field, logger=logger)
    require_mmproj(vision_file, text_config_json(directory, owner=owner), vision_config_json(directory, owner=owner), format_id=format_id, owner=owner, field=field, logger=logger)
    model = build_meta(directory, build=EncoderBuild.VL, keep_layers=keep_layers, owner=owner)
    quant_types = qwen3_gguf.gguf_encoder_quant_types(read_container_layout(gguf_file).spans, keep_layers, prefix=_LANGUAGE_PREFIX)
    swapped = swap_gguf_modules(model, quant_types, compute_dtype=torch.bfloat16)
    swap_patch_conv(model)
    logger.info("%s: GGUF %s + %s — %d слоёв GGUF, распаковка в bfloat16 при каждом проходе", owner, gguf_file.name, vision_file.name, swapped)
    return model
