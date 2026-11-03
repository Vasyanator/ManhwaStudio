"""
File: modules/ai_backend/inpaint/flux2_klein/lora.py

Purpose:
The optional transformer LoRA of FLUX.2 klein as a RUNTIME SIDE PATH: the
LoRA file is an extra checkpoint file of the `transformer` component (its
tensors are ordinary ledger units of their blocks, so the large-model manager
loads, parks, streams and forecasts them like any weight), and every targeted
linear gets two child linears `lora_A` / `lora_B` plus a forward hook that adds
`scale * lora_B(lora_A(x))` to the layer's output. Nothing is merged into the
base weights, so the same code serves a bf16 `nn.Linear` and a GGUF
`runtime.gguf_layers.GgufLinear`.

Main responsibilities:
- `is_lora_key` / `lora_state_keys` / `convert_lora_tensor` - the per-key rule
  of a LoRA file tensor: diffusers' own FLUX.2 LoRA converter
  (`_convert_non_diffusers_flux2_lora_to_diffusers`) on ONE tensor, so the
  manager's loader converts the LoRA tensor by tensor like the base checkpoint;
- `lora_layout` - the header-only view of a LoRA file (targeted modules, rank,
  in / out features), cached per file identity; every refusal of a file whose
  keys this package cannot apply;
- `attach_lora` - the children and hooks on the transformer built on `meta`
  (`large_model._build_transformer_meta`), refusing a key that names no
  linear of the model or whose shape does not match it;
- `set_lora_scale` / `lora_attachment_of` - the per-run multiplier;
- `side_path_device_bytes` - the side path's transient device bytes of one
  forward (`large_model._denoise_work` declares them).

Notes:
- The file must carry no `.alpha` tensors (the supported LoRA, fal's FLUX.2
  klein 4B object-removal LoRA, has none): the multiplier is the request's
  `lora_scale` alone. A file WITH alpha keys is refused by name, never applied
  at a guessed alpha / rank ratio.
- Accepted key prefixes: `diffusion_model.` (ComfyUI / BFL-native) and
  `base_model.model.` (PEFT), which diffusers' own `lora_state_dict` rewrites
  to `diffusion_model.` before converting; anything else is refused.
- Dtype: the loader stores the LoRA weights in the transformer's compute dtype
  (`large_model._make_transformer_convert` casts every float tensor, and
  `_two_byte_float` sizes them so), and the side path computes in that dtype:
  the same choice diffusers makes when it loads a LoRA into a bf16 pipeline.
- The hook adds the delta IN PLACE to the base output (a fresh tensor of
  `F.linear`), so its transient device cost is one `[tokens, out]` delta plus
  one `[tokens, rank]` bottleneck (`side_path_device_bytes`).
- The mechanism is model-agnostic; only the key converter is FLUX.2's.
- torch / diffusers are imported lazily.
"""

from __future__ import annotations

import functools
import logging
import math
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from ...runtime.tensor_container import read_container_layout

log = logging.getLogger(__name__)

#: The prefix diffusers' FLUX.2 LoRA converter strips from every key.
_COMFY_PREFIX = "diffusion_model."
#: The PEFT prefix diffusers' `Flux2LoraLoaderMixin.lora_state_dict` rewrites to `_COMFY_PREFIX`.
_PEFT_PREFIX = "base_model.model."
#: What diffusers' converter prepends to every converted key.
_CONVERTED_PREFIX = "transformer."
#: The name parts that make a checkpoint key a LoRA key.
_LORA_PARTS = (".lora_A.", ".lora_B.", ".lora_down.", ".lora_up.")
_DOWN_PARTS = (".lora_A.", ".lora_down.")
#: The attribute of the transformer that holds its `LoraAttachment`.
_ATTACHMENT_ATTR = "ms_lora_attachment"


def is_lora_key(file_key: str) -> bool:
    """Whether a checkpoint key belongs to a LoRA file (a `lora_A` / `lora_B` / `lora_down` / `lora_up` weight or an `.alpha`)."""
    return any(part in file_key for part in _LORA_PARTS) or file_key.endswith(".alpha")


def _is_down_key(file_key: str) -> bool:
    return any(part in file_key for part in _DOWN_PARTS)


def _comfy_key(file_key: str) -> str:
    """`file_key` with the prefix diffusers' converter expects.

    # Raises
    `ValueError` for an `.alpha` key or a key with any other prefix.
    """
    if file_key.endswith(".alpha"):
        raise ValueError(
            f"LoRA: тензор «{file_key}» задаёт alpha. LoRA с ключами alpha не поддерживается — "
            "множитель задаётся только масштабом запроса; возьмите файл без alpha."
        )
    if file_key.startswith(_COMFY_PREFIX):
        return file_key
    if file_key.startswith(_PEFT_PREFIX):
        return _COMFY_PREFIX + file_key[len(_PEFT_PREFIX):]
    raise ValueError(
        f"LoRA: ключ «{file_key}» не в формате FLUX.2 (ожидается приставка «{_COMFY_PREFIX}» "
        f"или «{_PEFT_PREFIX}» и имена модулей BFL или diffusers)."
    )


def convert_lora_tensor(file_key: str, tensor: Any) -> dict[str, Any]:
    """The `{diffusers state key: tensor}` one LoRA file tensor becomes (three entries for a fused qkv).

    diffusers' own converter on a one-key dict (it pops what it maps). A fused
    qkv `lora_A` is COPIED to the three projections (diffusers `torch.cat`), a
    fused `lora_B` split into three row slices. Device-agnostic (runs on
    `meta`). The state keys name the `lora_A` / `lora_B` children
    `attach_lora` adds: `<module path>.lora_{A,B}.weight`.

    # Raises
    `ValueError` for an alpha key, an unknown prefix, or a key the converter
    cannot map (named).
    """
    from diffusers.loaders.lora_conversion_utils import _convert_non_diffusers_flux2_lora_to_diffusers

    source = _comfy_key(file_key)
    try:
        converted = _convert_non_diffusers_flux2_lora_to_diffusers({source: tensor})
    except ValueError as exc:
        raise ValueError(f"LoRA: ключ «{file_key}» не соответствует ни одному слою трансформера FLUX.2 ({exc})") from exc
    out: dict[str, Any] = {}
    for key, value in converted.items():
        if not key.startswith(_CONVERTED_PREFIX):
            raise ValueError(f"LoRA: конвертер diffusers вернул неожиданный ключ «{key}» для «{file_key}»")
        out[key[len(_CONVERTED_PREFIX):]] = value
    if not out:
        raise ValueError(f"LoRA: ключ «{file_key}» не соответствует ни одному слою трансформера FLUX.2")
    return out


@functools.lru_cache(maxsize=4096)
def lora_state_keys(file_key: str) -> tuple[str, ...]:
    """The diffusers state keys one LoRA file tensor becomes (names only: run on a `meta` 6x6 placeholder).

    # Raises
    As `convert_lora_tensor`.
    """
    import torch

    return tuple(convert_lora_tensor(file_key, torch.empty(6, 6, device="meta")))


def lora_device_copies(file_key: str) -> int:
    """How many full copies of a LoRA file tensor the conversion produces (3 for a fused qkv `lora_A`, else 1).

    A fused qkv `lora_B` is split into row slices (one tensor's worth in all);
    its `lora_A` is duplicated to each projection, so it costs three times its
    size on the device. The inventory's device size multiplies by this.
    """
    return len(lora_state_keys(file_key)) if _is_down_key(file_key) else 1


@dataclass(frozen=True)
class LoraModule:
    """One targeted linear of a LoRA file: `rank`, `in_features`, `out_features` (diffusers module path is the key)."""

    rank: int
    in_features: int
    out_features: int


@dataclass(frozen=True)
class LoraLayout:
    """The header-only view of a LoRA file: `{module path: LoraModule}` and the rank / widest output over all of them."""

    path: str
    modules: Mapping[str, LoraModule]
    max_rank: int
    max_out_features: int


def lora_layout(path: str) -> LoraLayout:
    """The layout of the LoRA file at `path` (header only), cached per file identity (path, size, mtime).

    # Raises
    `FileNotFoundError` for a missing file; `ValueError` for an unreadable or
    truncated header, an alpha key, an unknown prefix or module, a module with
    only one of `lora_A` / `lora_B`, or inconsistent shapes (each named).
    """
    source = Path(path)
    try:
        stat = source.stat()
    except FileNotFoundError as exc:
        raise FileNotFoundError(f"Файл LoRA не найден: {path}") from exc
    return _cached_layout(str(source), stat.st_size, stat.st_mtime_ns)


@functools.lru_cache(maxsize=8)
def _cached_layout(path: str, size: int, mtime_ns: int) -> LoraLayout:
    """`lora_layout` of one file identity (`size` / `mtime_ns` only key the cache)."""
    import torch

    name = Path(path).name
    try:
        layout = read_container_layout(path)
    except (OSError, ValueError) as exc:
        raise ValueError(f"Файл LoRA {name} не читается как safetensors: {exc}") from exc
    if layout.kind != "safetensors":
        raise ValueError(f"Файл LoRA {name}: ожидается safetensors, а это {layout.kind}")
    end = max((span.end for span in layout.spans), default=0)
    if layout.data_start + end > layout.file_size:
        raise ValueError(
            f"Файл LoRA {name} обрезан: заголовок описывает {layout.data_start + end} байт, а в файле "
            f"{layout.file_size}. Скачайте файл заново."
        )
    shapes: dict[str, tuple[int, ...]] = {}
    for span in layout.spans:
        if not is_lora_key(span.name):
            raise ValueError(f"Файл LoRA {name}: тензор «{span.name}» не является весом LoRA (lora_A / lora_B)")
        if len(span.shape) != 2:
            raise ValueError(f"Файл LoRA {name}: тензор «{span.name}» формы {list(span.shape)}, а вес LoRA двумерный")
        placeholder = torch.empty(span.shape, device="meta")
        for state_key, value in convert_lora_tensor(span.name, placeholder).items():
            shapes[state_key] = tuple(value.shape)
    if not shapes:
        raise ValueError(f"Файл LoRA {name}: в файле нет ни одного веса LoRA")
    modules: dict[str, LoraModule] = {}
    for state_key in sorted(shapes):
        module_path, _, leaf = state_key.removesuffix(".weight").rpartition(".")
        if leaf not in ("lora_A", "lora_B") or module_path in modules:
            continue
        down = shapes.get(f"{module_path}.lora_A.weight")
        up = shapes.get(f"{module_path}.lora_B.weight")
        if down is None or up is None:
            raise ValueError(f"Файл LoRA {name}: у слоя «{module_path}» есть только одна из матриц lora_A / lora_B")
        if down[0] != up[1]:
            raise ValueError(f"Файл LoRA {name}: у слоя «{module_path}» ранг lora_A {down[0]} не совпадает с рангом lora_B {up[1]}")
        modules[module_path] = LoraModule(rank=int(down[0]), in_features=int(down[1]), out_features=int(up[0]))
    return LoraLayout(
        path=path,
        modules=modules,
        max_rank=max(module.rank for module in modules.values()),
        max_out_features=max(module.out_features for module in modules.values()),
    )


def side_path_device_bytes(layout: LoraLayout, tokens: int, itemsize: int) -> int:
    """Transient device bytes of the side path at one forward: one `[tokens, out]` delta plus one `[tokens, rank]` bottleneck.

    `tokens` is the joint sequence of the denoise (every targeted linear sees
    at most that many rows; the single-stream fused projection, the widest
    output, sees all of them), `itemsize` the compute dtype's bytes per
    element. The delta is added in place, so nothing else is allocated.
    """
    return int(tokens) * (layout.max_out_features + layout.max_rank) * int(itemsize)


class LoraAttachment:
    """The LoRA attached to one built transformer: its file, layout and the per-run `scale`.

    `scale` is `None` until a run sets it (`set_lora_scale`); a forward with
    no scale raises instead of running with a guessed multiplier.
    """

    def __init__(self, layout: LoraLayout) -> None:
        self.layout = layout
        self.scale: float | None = None


def _make_hook(attachment: LoraAttachment, module_path: str) -> Any:
    def hook(module: Any, args: tuple[Any, ...], output: Any) -> Any:
        """`output + scale * lora_B(lora_A(x))`, the delta added in place to the base layer's fresh output."""
        scale = attachment.scale
        if scale is None:
            raise RuntimeError(f"LoRA {Path(attachment.layout.path).name}: масштаб не задан перед проходом трансформера (слой {module_path})")
        lora_a = module.lora_A
        delta = module.lora_B(lora_a(args[0].to(lora_a.weight.dtype)))
        return output.add_(delta.to(output.dtype), alpha=scale)

    return hook


def attach_lora(model: Any, path: str, *, compute_dtype: Any) -> LoraAttachment:
    """Add `lora_A` / `lora_B` children and the side-path hook to every linear the LoRA at `path` targets.

    `model` is the transformer built on `meta` (before the loader fills it);
    the children are `nn.Linear(bias=False)` on the target's device in
    `compute_dtype`, so the loader fills them from the LoRA file like any
    weight. Every key is validated before any module is changed, so a refusal
    leaves `model` untouched. Logs the attach once (file, rank, module count).

    # Raises
    As `lora_layout`, and `ValueError` when a targeted module is absent from
    the model, is not a linear (`nn.Linear` or `GgufLinear`), or its
    in / out features differ from the LoRA's (named, with both shapes): a LoRA
    of another FLUX.2 variant is refused here.
    """
    from torch import nn

    layout = lora_layout(path)
    name = Path(path).name
    targets: list[tuple[str, Any, LoraModule]] = []
    for module_path, entry in layout.modules.items():
        try:
            target = model.get_submodule(module_path)
        except AttributeError as exc:
            raise ValueError(f"LoRA {name}: слоя «{module_path}» нет в этом трансформере — LoRA сделана для другой модели") from exc
        if not _is_linear(target):
            raise ValueError(f"LoRA {name}: слой «{module_path}» ({type(target).__name__}) не линейный, LoRA к нему не применить")
        if (int(target.in_features), int(target.out_features)) != (entry.in_features, entry.out_features):
            raise ValueError(
                f"LoRA {name}: размеры слоя «{module_path}» не совпадают — в модели {target.in_features}->{target.out_features}, "
                f"в LoRA {entry.in_features}->{entry.out_features}. LoRA сделана для другой модели (например, для другого "
                "варианта FLUX.2 klein)."
            )
        if hasattr(target, "lora_A") or hasattr(target, "lora_B"):
            raise ValueError(f"LoRA {name}: к слою «{module_path}» LoRA уже подключена")
        targets.append((module_path, target, entry))
    attachment = LoraAttachment(layout)
    for module_path, target, entry in targets:
        device = target.weight.device
        target.lora_A = nn.Linear(entry.in_features, entry.rank, bias=False, device=device, dtype=compute_dtype)
        target.lora_B = nn.Linear(entry.rank, entry.out_features, bias=False, device=device, dtype=compute_dtype)
        target.register_forward_hook(_make_hook(attachment, module_path))
    setattr(model, _ATTACHMENT_ATTR, attachment)
    log.info("FLUX.2 klein: LoRA %s подключена — ранг %d, слоёв %d, вычисление в %s.", name, layout.max_rank, len(targets), compute_dtype)
    return attachment


def _is_linear(module: Any) -> bool:
    """`nn.Linear` or `runtime.gguf_layers.GgufLinear` (imported only when the module is not a plain linear)."""
    from torch import nn

    if isinstance(module, nn.Linear):
        return True
    from ...runtime.gguf_layers import GgufLinear

    return isinstance(module, GgufLinear)


def lora_attachment_of(model: Any) -> LoraAttachment | None:
    """The `LoraAttachment` of a transformer built by `attach_lora`, `None` for a plain one."""
    attachment = getattr(model, _ATTACHMENT_ATTR, None)
    return attachment if isinstance(attachment, LoraAttachment) else None


def set_lora_scale(model: Any, scale: float | None) -> None:
    """Set the run's LoRA multiplier on `model`, and check the model matches the request.

    `scale` is the request's `lora_scale` (`None`: the request carries no
    LoRA). The residency key names the LoRA file, so a mismatch is an
    invariant break, never a choice.

    # Raises
    `RuntimeError` when a LoRA is requested and the model has none, or the
    model has one and the request does not; `ValueError` for a scale that is
    not finite and positive.
    """
    attachment = lora_attachment_of(model)
    if scale is None:
        if attachment is not None:
            raise RuntimeError(f"FLUX.2 klein: трансформер собран с LoRA {Path(attachment.layout.path).name}, а запрос её не просит")
        return
    if attachment is None:
        raise RuntimeError("FLUX.2 klein: запрос просит LoRA, а трансформер собран без неё")
    if not math.isfinite(scale) or scale <= 0:
        raise ValueError(f"FLUX.2 klein: масштаб LoRA должен быть конечным и больше нуля, получено {scale!r}")
    attachment.scale = float(scale)
