"""
File: modules/ai_backend/inpaint/flux2_klein/components.py

Purpose:
Everything about the five pipeline components AS FILES ON DISK: where they are
searched for, how the two components the user does not supply (tokenizer,
scheduler) are discovered next to the three they do, how a transformer
checkpoint is inspected and rejected, how large a component is, and how all of
that is shaped into the `components` map `status` returns.

Main responsibilities:
- search roots and probe order (`component_search_roots`, `component_probe_order`,
  `discover_component_dir`, `_require_component_dir`);
- the fp8-scaled refusal (`is_fp8_scaled_checkpoint`,
  `_reject_fp8_scaled_directory`) over the safetensors header parser, which is
  owned by `runtime.safetensors_stream` and re-bound here
  (`read_safetensors_header_and_data_start`, `read_safetensors_header`,
  `_MAX_SAFETENSORS_HEADER_BYTES`) so the package's callers keep their imports;
- the transformer config contract (`find_transformer_config_dir`,
  `validate_transformer_config_dir`, `_missing_transformer_config_message`);
- text-encoder availability (`text_encoder_available`, `require_text_encoder`);
- the config of a GGUF component (`find_text_encoder_config_dir`,
  `text_encoder_config_dir`, the GGUF branch of `find_transformer_config_dir`):
  probed beside the file, then in every installed klein package
  (`installed_klein_package_roots`, `KLEIN_PACKAGE_DIR_NAMES`), each candidate
  checked against the file's header (`_search_gguf_config`; a package only
  under the strict match, which is what tells a 9B file from a 4B one); the
  package roots also join the tokenizer / scheduler search for a GGUF component;
- the encoder<->transformer width contract (`TEXT_ENCODER_OUT_LAYER_INDICES`,
  `TEXT_ENCODER_OUT_LAYERS`, `transformer_config_dir`,
  `require_encoder_transformer_compatible`) — the one check that tells a 9B
  component pair from a 4B one before any weight is read;
- what the checkpoint's own `model_index.json` declares about guidance
  distillation (`model_index_search_roots`, `checkpoint_is_distilled`) — a
  tri-state, because a hand-assembled component folder declares nothing;
- the text encoder's config kwargs (`text_encoder_config_kwargs`, the one
  entry every encoder config load goes through): the truncation to the layers
  the pipeline actually reads (`ENCODER_KEEP_LAYERS`,
  `text_encoder_truncation_kwargs`) and the RoPE normalization of a
  transformers-v5 config (`text_encoder_rope_kwargs`, also the prompt-cache
  fingerprint's salt);
- the VAE's own tiling threshold (`vae_tile_threshold_pixels`,
  `VAE_TILE_THRESHOLD_FALLBACK_PIXELS`) — the pixel side above which diffusers
  actually decodes tiled, which is what the memory forecast must know before it
  credits `vae_tiling` with a saving;
- on-disk size and per-path/per-component state for `status`
  (`_weight_bytes`, `_path_state`, `_component_states`, `_first_unavailable_reason`).

Notes:
- A single-file transformer REQUIRES its own `config.json` on disk. diffusers
  0.39 recognizes every FLUX.2 checkpoint as `flux-2-dev` and, given no
  `config`, resolves the gated `black-forest-labs/FLUX.2-dev` repo over the
  network: the config of a DIFFERENT model. The search order is
  `<checkpoint dir>/transformer`, `<checkpoint dir>`, `<parent>/transformer`,
  `<parent>` (shared with the error message through `component_probe_order`);
  none found refuses the run naming the file to provide. Two things must not
  be "fixed": do not reconstruct the config from the checkpoint (`rope_theta`
  — 2000 for klein —, `eps` and `patch_size` do not follow from tensor shapes,
  and a wrong `rope_theta` loads with EXACTLY the same shapes and quietly wrong
  images), and do not let the Hub fallback back in. A found `config.json`
  whose `_class_name` is not `Flux2Transformer2DModel` is refused, because the
  search also probes the checkpoint's own directory.
- Encoder <-> transformer variant check: the pipeline concatenates the
  encoder's hidden states at layers `(9, 18, 27)` and hands them to
  `context_embedder = nn.Linear(joint_attention_dim, ...)`, so the contract is
  `TEXT_ENCODER_OUT_LAYERS * hidden_size == joint_attention_dim` (3*4096 =
  12288 for klein 9B, 3*2560 = 7680 for 4B). The indices are a diffusers
  default we do not own (`Flux2Pipeline` uses `(10, 20, 30)`), so they are
  passed explicitly and `TEXT_ENCODER_OUT_LAYERS` is derived from the tuple.
  Without this guard a 4B transformer beside a 9B encoder passes every other
  check and dies as a bare matmul error ~34 GB into the read. It reads the two
  `config.json` files only, fires from `inpaint_image_bytes` and the
  transformer/VAE `load` action before any admission, and stays SILENT when it
  cannot PROVE a mismatch (empty path, component not on disk, field absent):
  each of those has a better diagnosis further down. `transformer_config_dir`
  must resolve to the SAME directory `large_model.transformer_config_dir`
  builds the skeleton from.
- A weights FILE stands in for its component folder (`component_dir_for_path`)
  when the folder holds a `config.json`: a path normalization, not a fallback
  (the folder IS the component). The transformer is exempt: the manager reads
  a single file directly.
- `checkpoint_is_distilled` reads only the transformer's and the VAE's roots
  (`model_index_search_roots`), the two paths the pipeline handle's key
  carries, so the flag needs no key field; the encoder's path is deliberately
  not a root.
- `_weight_bytes` is the DISK size (`status.components[*].size_bytes`); what a
  component occupies once loaded is the manager's inventory (the truncated
  encoder's resident bytes included), never this figure.
- `_weight_bytes` and `is_torch_available` are replaced by the test suite
  through this module object, so every consumer outside this file must reach
  them as `components._weight_bytes(...)` / through this module rather than by
  importing the name - one patch must reach every caller.
- No torch import: this module answers questions about the filesystem only
  (GGUF headers through the torch-free `runtime.tensor_container`; the `gguf`
  package's key and tensor names are imported lazily).
- `installed_klein_package_roots` is replaced by the test suite through this
  module object (no test may see the machine's real `side_models/`).
"""

from __future__ import annotations

import functools
import json
import logging
import math
import re
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from ...runtime.encoder_truncation import keep_layers_for_hidden_states
from ...runtime.paths import side_models_root
from ...runtime.safetensors_stream import (  # noqa: F401 - re-bound for the package's callers
    MAX_SAFETENSORS_HEADER_BYTES,
    read_safetensors_header,
    read_safetensors_header_and_data_start,
)
from ...runtime.tensor_container import ContainerLayout, container_kind, read_container_layout
from ...runtime.torch_support import is_torch_available
from .params import MAX_REGION_PIXELS

log = logging.getLogger(__name__)

#: Directories under `side_models/` that hold the installed FLUX.2 klein
#: packages, 4B first (the Rust catalog downloads them there: every
#: `ms_config::Flux2Variant::dir_name`; a Rust test reads this file and requires
#: each name, so the two cannot drift). A GGUF component kept OUTSIDE a package
#: borrows its config, tokenizer and scheduler from them
#: (`installed_klein_package_roots`): the config only from the package whose
#: config strictly matches the file's header, the tokenizer and scheduler from
#: the first one (the two packages pin byte-identical tokenizer and scheduler
#: files).
KLEIN_PACKAGE_DIR_NAMES = ("FLUX.2-klein-4B", "FLUX.2-klein-9B")

#: Subdirectory of a klein package holding the text encoder's `config.json`.
_TEXT_ENCODER_SUBDIR = "text_encoder"

#: `architectures` a text-encoder `config.json` found for a GGUF encoder must declare.
_TEXT_ENCODER_ARCHITECTURES = ["Qwen3ForCausalLM"]

#: `general.architecture` of a llama.cpp GGUF of the Qwen3 text encoder.
GGUF_ENCODER_ARCHITECTURE = "qwen3"


#: Subdirectory names searched for the two components the user does not supply.
_TOKENIZER_SUBDIR = "tokenizer"
_SCHEDULER_SUBDIR = "scheduler"

#: Subdirectory searched for the transformer's own `config.json` when the user
#: supplied the transformer as a single `.safetensors` file.
_TRANSFORMER_SUBDIR = "transformer"

#: `_class_name` a discovered transformer `config.json` must carry, when it
#: carries one at all. A config of another component (a VAE, a text encoder)
#: found next to the checkpoint would otherwise build a different architecture.
_TRANSFORMER_CONFIG_CLASS_NAME = "Flux2Transformer2DModel"

#: A directory is a tokenizer when it carries one of these files.
_TOKENIZER_MARKERS = ("tokenizer.json", "tokenizer_config.json")

#: A directory is a scheduler when it carries this file.
_SCHEDULER_MARKER = "scheduler_config.json"

#: A directory is a diffusers/transformers model when it carries this file.
_MODEL_CONFIG_MARKER = "config.json"

#: Upper bound on the JSON header of a safetensors file we are willing to parse
#: (owner: `runtime.safetensors_stream`; the parser itself is re-bound above).
_MAX_SAFETENSORS_HEADER_BYTES = MAX_SAFETENSORS_HEADER_BYTES

#: Suffixes of the per-tensor scale entries an fp8-scaled checkpoint carries.
#: diffusers 0.39 has no converter for them, so such a file must be rejected with
#: a readable message instead of failing deep inside the loader.
_FP8_SCALE_SUFFIXES = (".weight_scale", ".input_scale", ".scale_weight", ".scale_input")

#: safetensors dtype tokens for the two 8-bit float formats.
_FP8_DTYPES = ("F8_E4M3", "F8_E5M2")

#: Hidden-state INDICES of the text encoder the klein inpaint pipeline
#: concatenates. This must equal the default of
#: `Flux2KleinInpaintPipeline.encode_prompt`
#: (`diffusers/pipelines/flux2/pipeline_flux2_klein_inpaint.py`,
#: `text_encoder_out_layers: tuple[int] = (9, 18, 27)`), which is a diffusers
#: default we do NOT own — the sibling `pipeline_flux2.py` uses `(10, 20, 30)`
#: for the non-klein FLUX.2 pipeline, so the two are genuinely different models'
#: conventions and an upstream edit could move ours. `_encode_prompt_phase`
#: therefore passes this tuple EXPLICITLY rather than inheriting the default:
#: `ENCODER_KEEP_LAYERS` below is computed from it, and a silent upstream change
#: would otherwise truncate away a layer the pipeline still reads.
TEXT_ENCODER_OUT_LAYER_INDICES = (9, 18, 27)

#: How many hidden states the klein pipeline concatenates. Derived, never a
#: second literal: the prompt embedding is this many times the encoder's
#: `hidden_size` wide, which is what must equal the transformer's
#: `joint_attention_dim` — see `require_encoder_transformer_compatible`.
TEXT_ENCODER_OUT_LAYERS = len(TEXT_ENCODER_OUT_LAYER_INDICES)

#: Decoder layers the text encoder must keep for the run, i.e. how far
#: the encoder spec (`large_model.encoder_spec`) truncates it. Everything above this index is dead weight:
#: the pipeline reads `output.hidden_states` and nothing else, so layers past the
#: last requested index are computed, stored and thrown away. The rule — and why
#: its `+ 1` is exact (`hidden_states[num_hidden_layers]` is the NORMED last
#: state) — is owned by `runtime.encoder_truncation.keep_layers_for_hidden_states`.
#: With 36 layers the states at `(9, 18, 27)` are bit-identical to a 28-layer
#: model's, which is why embeddings saved before the truncation stay valid.
ENCODER_KEEP_LAYERS = keep_layers_for_hidden_states(TEXT_ENCODER_OUT_LAYER_INDICES)

#: Prefix of the tied output projection of a causal Qwen3. `Qwen3Model` (the
#: class this service loads) has no such layer at all, so its tensors are never
#: materialized (`large_model._encoder_state_key` maps them to nothing).
_ENCODER_LM_HEAD_PREFIX = "lm_head."

#: File suffixes `_weight_bytes` counts as component weights.
_WEIGHT_SUFFIXES = (".safetensors", ".bin", ".pt", ".pth")

#: Tiling threshold `vae_tile_threshold_pixels` reports when the VAE's own config
#: cannot answer. It is `params.MAX_REGION_PIXELS` used as a SIDE, which no region
#: can ever reach: that constant caps the region's AREA, so a side is at most
#: `sqrt(MAX_REGION_PIXELS * MAX_REGION_ASPECT_RATIO)` — under 3000 px. An
#: unreadable config therefore means "tiling will not engage", which is the
#: EXPENSIVE answer, and that direction is deliberate: the forecast feeds a guard
#: whose failure mode is the kernel OOM killer.
VAE_TILE_THRESHOLD_FALLBACK_PIXELS = MAX_REGION_PIXELS


# =====================================================================
#  Component discovery (tokenizer / scheduler / transformer config)
# =====================================================================
def component_search_roots(normalized_or_paths: Mapping[str, Any], *, package_fallback: bool = True) -> list[Path]:
    """Directories searched for the components the user does not supply.

    Order (first match wins): the text-encoder directory and its parent, then the
    transformer directory and its parent, then the VAE directory and its parent.
    A klein checkout keeps `text_encoder/`, `tokenizer/`, `scheduler/`, `vae/` and
    `transformer/` side by side, so the parent of any supplied path is usually
    the repository root.

    When `package_fallback` and the text encoder or the transformer is a GGUF
    file (kept anywhere, e.g. a user's own model folder), every installed klein
    package root (`installed_klein_package_roots`, 4B then 9B) is appended
    LAST: a GGUF file carries no tokenizer or scheduler, and both packages pin
    the same tokenizer and scheduler files, so whichever is found first is the
    right one for either variant. Safetensors / folder paths never get them,
    so bf16 discovery is unchanged.
    """
    roots: list[Path] = []
    for key in ("text_encoder_path", "transformer_path", "vae_path"):
        raw = str(normalized_or_paths.get(key) or "").strip()
        if not raw:
            continue
        candidate = Path(raw)
        base = candidate.parent if candidate.is_file() else candidate
        for root in (base, base.parent):
            if root not in roots:
                roots.append(root)
    if package_fallback and _has_gguf_component(normalized_or_paths):
        for package in installed_klein_package_roots():
            if package not in roots:
                log.debug("FLUX.2 klein: GGUF-компонент — в поиск токенизатора и планировщика добавлен пакет %s", package)
                roots.append(package)
    return roots


def _has_gguf_component(paths: Mapping[str, Any]) -> bool:
    """Whether the text encoder or the transformer path names a GGUF file."""
    return any(is_gguf_file(Path(raw)) for raw in (str(paths.get(key) or "").strip() for key in ("text_encoder_path", "transformer_path")) if raw)


def installed_klein_package_roots() -> list[Path]:
    """The installed klein packages under `<side_models>`, in `KLEIN_PACKAGE_DIR_NAMES` order (existing ones only).

    Replaced by the test suite through this module object, so every caller
    looks it up here at call time.
    """
    return existing_klein_package_roots(side_models_root())


def existing_klein_package_roots(parent: Path) -> list[Path]:
    """`parent / <name>` for every `KLEIN_PACKAGE_DIR_NAMES` entry that is a directory, in that order.

    An unreadable entry counts as absent (logged at DEBUG): the fallback is a
    convenience search, and the refusal that follows names what was probed.
    """
    roots: list[Path] = []
    for name in KLEIN_PACKAGE_DIR_NAMES:
        candidate = parent / name
        try:
            present = candidate.is_dir()
        except OSError as exc:
            log.debug("FLUX.2 klein: не удалось проверить пакет %s (%s)", candidate, exc)
            continue
        if present:
            roots.append(candidate)
    return roots


def is_gguf_file(path: Path) -> bool:
    """Whether `path` is an existing file with the GGUF magic.

    Discovery helpers ask this and must not fail on a path they merely
    inspect: an unreadable file is logged and answered `False`, and the loader
    that later opens it gives the real diagnosis.
    """
    try:
        return path.is_file() and container_kind(path) == "gguf"
    except (OSError, ValueError) as exc:
        log.debug("FLUX.2 klein: не удалось проверить контейнер %s (%s)", path, exc)
        return False


@functools.lru_cache(maxsize=8)
def _cached_layout(path: str, size: int, mtime_ns: int) -> ContainerLayout:
    """`read_container_layout`, cached per path, size and mtime (the config probes re-read a header several times per run)."""
    return read_container_layout(path)


def gguf_layout(path: Path) -> ContainerLayout:
    """The parsed header of the GGUF file `path` (no tensor byte read), cached while the file is unchanged.

    # Raises
    `OSError` when the file cannot be stat'ed; `ValueError` for a malformed
    header (`runtime.tensor_container`).
    """
    stat = path.stat()
    return _cached_layout(str(path), int(stat.st_size), int(stat.st_mtime_ns))


def component_probe_order(roots: list[Path], subdir: str) -> list[Path]:
    """Directories `discover_component_dir` probes for `subdir`, in search order.

    Pure path arithmetic — nothing is touched on disk. It exists so that an error
    message listing "we looked here" cannot drift away from where the search
    actually looked; both go through this function.
    """
    order: list[Path] = []
    for root in roots:
        for candidate in (root / subdir, root):
            if candidate not in order:
                order.append(candidate)
    return order


def discover_component_dir(roots: list[Path], subdir: str, markers: tuple[str, ...]) -> Path | None:
    """First directory under `roots` that holds one of `markers`.

    Both `<root>/<subdir>` and `<root>` itself are probed, because a
    transformers-style text-encoder folder carries its tokenizer files directly
    while a diffusers checkout keeps them in a sibling subfolder.
    """
    for candidate in component_probe_order(roots, subdir):
        try:
            if candidate.is_dir() and any((candidate / m).is_file() for m in markers):
                return candidate
        except OSError:
            continue
    return None


def _require_component_dir(
    roots: list[Path], subdir: str, markers: tuple[str, ...], human_name: str
) -> Path:
    """`discover_component_dir` or an explicit error naming where to put it."""
    found = discover_component_dir(roots, subdir, markers)
    if found is not None:
        return found
    searched = ", ".join(str(root) for root in roots) or "(пути не заданы)"
    raise FileNotFoundError(
        f"Не найден {human_name} для FLUX.2 klein. Ожидается каталог с файлом "
        f"{markers[0]} — положите его как «{subdir}» рядом с текстовым энкодером или "
        f"трансформером. Просмотрены каталоги: {searched}"
    )


# =====================================================================
#  Checkpoint inspection
# =====================================================================
def is_fp8_scaled_checkpoint(header: dict[str, Any]) -> bool:
    """Whether a safetensors header describes an fp8_scaled checkpoint.

    Such files carry per-tensor `weight_scale`/`input_scale` entries and/or
    8-bit float tensors. diffusers 0.39 has no converter for that layout, so the
    caller must reject the file with a readable message instead of letting the
    single-file loader fail on unknown keys.
    """
    for key, entry in header.items():
        if key == "__metadata__":
            continue
        if key.endswith(_FP8_SCALE_SUFFIXES):
            return True
        if isinstance(entry, dict) and str(entry.get("dtype", "")).upper() in _FP8_DTYPES:
            return True
    return False


def _fp8_scaled_message(source: Path) -> str:
    """The single wording used to refuse an fp8_scaled file or shard."""
    return (
        f"Чекпоинт {source.name} сохранён в формате fp8_scaled (тензоры *_scale). "
        "diffusers 0.39 не умеет его конвертировать — используйте bf16/fp16 "
        "safetensors или каталог в формате diffusers."
    )


def component_safetensors_shards(source: Path) -> list[Path]:
    """Every safetensors shard belonging to the diffusers folder `source`.

    A sharded checkout names its parts in a `*.index.json` weight map, which may
    point at names the directory glob would order differently, so the index is
    consulted first and the plain `*.safetensors` glob fills in the rest. An
    unreadable or malformed index is skipped rather than raised on: it is only a
    hint here, and the real loader gives a better message for a broken checkout.
    """
    shards: list[Path] = []
    seen: set[Path] = set()
    for index_path in sorted(source.glob("*.index.json")):
        try:
            data = json.loads(index_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError):
            continue
        weight_map = data.get("weight_map") if isinstance(data, dict) else None
        if not isinstance(weight_map, dict):
            continue
        for name in weight_map.values():
            candidate = source / str(name)
            if candidate.is_file() and candidate not in seen:
                seen.add(candidate)
                shards.append(candidate)
    for candidate in sorted(source.glob("*.safetensors")):
        if candidate not in seen:
            seen.add(candidate)
            shards.append(candidate)
    return shards


def transformer_config_roots(source: Path) -> list[Path]:
    """Roots searched for the transformer `config.json` next to a single file.

    The checkpoint's own directory first, then its parent: a klein checkout keeps
    `transformer/config.json` beside the checkpoint, while a user who dropped the
    file inside `transformer/` is one level deeper. Deduplicated, because at the
    filesystem root a directory is its own parent.
    """
    roots: list[Path] = []
    for root in (source.parent, source.parent.parent):
        if root not in roots:
            roots.append(root)
    return roots


def find_transformer_config_dir(source: Path) -> Path | None:
    """Directory holding the transformer `config.json` for checkpoint `source`.

    `None` when there is none: the caller must refuse the load, because the
    parameters that config carries cannot be recovered from the weights (see
    `_missing_transformer_config_message`).

    A GGUF `source` goes through `_search_gguf_config` instead: the same probes
    plus every installed klein package's `transformer/`, each candidate checked
    against the file's header (`_gguf_transformer_mismatch`).
    """
    if is_gguf_file(source):
        return _search_gguf_config(source, _TRANSFORMER_SUBDIR, _gguf_transformer_mismatch).found
    return discover_component_dir(
        transformer_config_roots(source), _TRANSFORMER_SUBDIR, (_MODEL_CONFIG_MARKER,)
    )


# =====================================================================
#  Config discovery for a GGUF component
# =====================================================================
@dataclass(frozen=True)
class GgufConfigSearch:
    """The outcome of a config probe for a GGUF file.

    `found` is the accepted config directory (`None`: none fits); `probed` every
    directory looked at, in order; `rejected` the `(directory, reason)` of each
    `config.json` that exists but contradicts the file (or is unreadable).
    """

    found: Path | None
    probed: tuple[Path, ...]
    rejected: tuple[tuple[Path, str], ...]


#: `mismatch(config, layout, strict) -> reason | None` of one component kind.
_Mismatch = Callable[[Mapping[str, Any], ContainerLayout, bool], "str | None"]


def gguf_config_candidates(source: Path, subdir: str) -> list[tuple[Path, bool]]:
    """`(directory, is_package_fallback)` probed for the config of the GGUF file `source`, in order.

    The file's directory and its parent (`<root>/<subdir>`, then `<root>`,
    as `component_probe_order`), then every installed klein package's
    `<subdir>` (`installed_klein_package_roots`, 4B then 9B), unless already
    probed. A package candidate is matched strictly, so a 9B file skips the 4B
    package's config (block counts and widths differ) and lands on the 9B one.
    Path arithmetic plus the package directories' existence.
    """
    order = [(candidate, False) for candidate in component_probe_order(transformer_config_roots(source), subdir)]
    for package in installed_klein_package_roots():
        fallback = package / subdir
        if all(candidate != fallback for candidate, _ in order):
            order.append((fallback, True))
    return order


def _compare_declared(pairs: Sequence[tuple[str, int | None, int | None, bool]], strict: bool) -> str | None:
    """First contradiction among `(what, file value, config value, required)` pairs, or `None`.

    A pair with an undeclared side is skipped, except a `required` pair under
    `strict` (the package fallback must PROVE it is the file's model).
    """
    for what, in_file, in_config, required in pairs:
        if in_file is None or in_config is None:
            if strict and required:
                side = "в файле" if in_file is None else "в config.json"
                return f"{what}: не объявлено {side}"
            continue
        if in_file != in_config:
            return f"{what}: в файле {in_file}, в config.json {in_config}"
    return None


def _search_gguf_config(source: Path, subdir: str, mismatch: _Mismatch) -> GgufConfigSearch:
    """Probe `gguf_config_candidates` for the first `config.json` consistent with the GGUF header of `source`.

    A candidate beside the file is accepted when nothing it declares
    contradicts the header; the package fallback only when every required
    field is declared on both sides and equal (`strict`). The accepted
    directory is logged at DEBUG (the module builds log it at INFO); a
    rejected one at INFO with its reason.

    # Raises
    `OSError` / `ValueError` when the GGUF header itself cannot be read.
    """
    layout = gguf_layout(source)
    probed: list[Path] = []
    rejected: list[tuple[Path, str]] = []
    for candidate, strict in gguf_config_candidates(source, subdir):
        probed.append(candidate)
        config_path = candidate / _MODEL_CONFIG_MARKER
        try:
            present = config_path.is_file()
        except OSError as exc:
            log.debug("FLUX.2 klein: не удалось проверить %s (%s)", config_path, exc)
            continue
        if not present:
            continue
        data = _read_json_object(config_path)
        reason = "config.json не читается как JSON-объект" if data is None else mismatch(data, layout, strict)
        if reason is not None:
            log.info("FLUX.2 klein: конфиг %s не подходит к GGUF %s: %s", config_path, source.name, reason)
            rejected.append((candidate, reason))
            continue
        origin = f" (из установленного пакета {candidate.parent.name})" if strict else ""
        # DEBUG: the probe runs several times per request (guards, refusals,
        # identity); the module build logs the config it really uses at INFO.
        log.debug("FLUX.2 klein: для GGUF %s взят конфиг %s%s", source.name, config_path, origin)
        return GgufConfigSearch(candidate, tuple(probed), tuple(rejected))
    return GgufConfigSearch(None, tuple(probed), tuple(rejected))


def _missing_gguf_config_message(source: Path, component: str, search: GgufConfigSearch, expected_subdir: str) -> str:
    """The refusal for a GGUF file no `config.json` fits: what was probed, what was rejected and why, the way out."""
    rejected = "".join(f"\n  {directory}: {reason}" for directory, reason in search.rejected)
    rejected_text = f"\nОтклонены (не совпадают с заголовком файла):{rejected}" if search.rejected else ""
    return (
        f"Не найден config.json {component} для GGUF-файла {source.name}: GGUF не содержит "
        "конфигурации модели, а подобрать её по весам нельзя.\n"
        "Что сделать: установите пакет FLUX.2 klein (4B или 9B) той же модели («Установка модели»), либо положите "
        f"config.json {component} ОТ ЭТОЙ ЖЕ модели как «{source.parent / expected_subdir / _MODEL_CONFIG_MARKER}».\n"
        f"Просмотрены каталоги: {', '.join(str(path) for path in search.probed)}"
        f"{rejected_text}"
    )


_DOUBLE_BLOCK_RE = re.compile(r"^(?:double_blocks|transformer_blocks)\.(\d+)\.")
_SINGLE_BLOCK_RE = re.compile(r"^(?:single_blocks|single_transformer_blocks)\.(\d+)\.")
#: The image / text embedders in the BFL and the diffusers layout (`(out = inner width, in)`).
_IMAGE_EMBEDDERS = ("img_in.weight", "x_embedder.weight")
_TEXT_EMBEDDERS = ("txt_in.weight", "context_embedder.weight")


def _block_count(names: Sequence[str], pattern: re.Pattern[str]) -> int | None:
    indices = {int(match.group(1)) for name in names if (match := pattern.match(name)) is not None}
    return max(indices) + 1 if indices else None


def _gguf_transformer_mismatch(config: Mapping[str, Any], layout: ContainerLayout, strict: bool) -> str | None:
    """Why a transformer `config.json` does not describe the GGUF `layout` (`None`: it does).

    Compared: the class name, the double / single block counts and the inner
    width (required under `strict`), and the latent / text input widths when
    the embedder is a plain tensor (a quantized row hides its input width).
    """
    class_name = config.get("_class_name")
    if isinstance(class_name, str) and class_name != _TRANSFORMER_CONFIG_CLASS_NAME:
        return f"конфиг класса «{class_name}», а не «{_TRANSFORMER_CONFIG_CLASS_NAME}»"
    names = [span.name for span in layout.spans]
    spans = {span.name: span for span in layout.spans}
    image = next((spans[name] for name in _IMAGE_EMBEDDERS if name in spans), None)
    text = next((spans[name] for name in _TEXT_EMBEDDERS if name in spans), None)
    heads = _config_int(config, "num_attention_heads")
    head_dim = _config_int(config, "attention_head_dim")
    width = heads * head_dim if heads is not None and head_dim is not None else None
    pairs = (
        ("двойных блоков", _block_count(names, _DOUBLE_BLOCK_RE), _config_int(config, "num_layers"), True),
        ("одиночных блоков", _block_count(names, _SINGLE_BLOCK_RE), _config_int(config, "num_single_layers"), True),
        ("ширина модели", image.shape[0] if image is not None else None, width, True),
        ("входные каналы", image.shape[1] if image is not None and image.quant_type is None and len(image.shape) == 2 else None, _config_int(config, "in_channels"), False),
        ("ширина текста", text.shape[1] if text is not None and text.quant_type is None and len(text.shape) == 2 else None, _config_int(config, "joint_attention_dim"), False),
    )
    return _compare_declared(pairs, strict)


def _gguf_encoder_mismatch(config: Mapping[str, Any], layout: ContainerLayout, strict: bool) -> str | None:
    """Why a text-encoder `config.json` does not describe the Qwen3 GGUF `layout` (`None`: it does).

    The config must declare `architectures == ["Qwen3ForCausalLM"]`; the
    file's `general.architecture` must be `qwen3`; then the GGUF hyper
    parameters (`qwen3.block_count`, `.embedding_length`, the head counts:
    required under `strict`; `.feed_forward_length`, `.attention.key_length`,
    the embedding rows) are compared with the config's.
    """
    architectures = config.get("architectures")
    if architectures != _TEXT_ENCODER_ARCHITECTURES:
        return f"architectures = {architectures!r}, нужен {_TEXT_ENCODER_ARCHITECTURES!r}"
    # The key and tensor names are the `gguf` package's own (the header was
    # parsed with it already, so the import costs nothing new).
    import gguf

    metadata = layout.gguf.metadata if layout.gguf is not None else {}
    arch = metadata.get(gguf.Keys.General.ARCHITECTURE)
    if arch != GGUF_ENCODER_ARCHITECTURE:
        return f"файл объявляет архитектуру {arch!r}, а не {GGUF_ENCODER_ARCHITECTURE!r}"

    def key(template: str) -> str:
        return template.format(arch=GGUF_ENCODER_ARCHITECTURE)

    embedding_name = f"{gguf.TENSOR_NAMES[gguf.MODEL_TENSOR.TOKEN_EMBD]}.weight"
    embedding = next((span for span in layout.spans if span.name == embedding_name), None)
    pairs = (
        ("слоёв", _config_int(metadata, key(gguf.Keys.LLM.BLOCK_COUNT)), _config_int(config, "num_hidden_layers"), True),
        ("ширина", _config_int(metadata, key(gguf.Keys.LLM.EMBEDDING_LENGTH)), _config_int(config, "hidden_size"), True),
        ("голов внимания", _config_int(metadata, key(gguf.Keys.Attention.HEAD_COUNT)), _config_int(config, "num_attention_heads"), True),
        ("голов ключей", _config_int(metadata, key(gguf.Keys.Attention.HEAD_COUNT_KV)), _config_int(config, "num_key_value_heads"), True),
        ("ширина MLP", _config_int(metadata, key(gguf.Keys.LLM.FEED_FORWARD_LENGTH)), _config_int(config, "intermediate_size"), False),
        ("размер головы", _config_int(metadata, key(gguf.Keys.Attention.KEY_LENGTH)), _config_int(config, "head_dim"), False),
        ("размер словаря", embedding.shape[0] if embedding is not None else None, _config_int(config, "vocab_size"), False),
    )
    return _compare_declared(pairs, strict)


def find_text_encoder_config_dir(gguf_file: Path) -> Path:
    """The directory of the Qwen3 `config.json` that describes the GGUF text encoder `gguf_file`.

    Probes `<dir>/text_encoder`, `<dir>`, `<parent>/text_encoder`, `<parent>`
    of the file, then every installed klein package's `text_encoder/`, accepting the
    first config consistent with the file's header (`_gguf_encoder_mismatch`).

    # Raises
    `FileNotFoundError` naming every probed and rejected directory and the way
    out when none fits; `OSError` / `ValueError` when the header is unreadable.
    """
    search = _search_gguf_config(gguf_file, _TEXT_ENCODER_SUBDIR, _gguf_encoder_mismatch)
    if search.found is None:
        raise FileNotFoundError(_missing_gguf_config_message(gguf_file, "текстового энкодера", search, _TEXT_ENCODER_SUBDIR))
    return search.found


def text_encoder_config_dir(text_encoder_path: str) -> Path:
    """The directory holding the text encoder's `config.json`: a GGUF file's found config (`find_text_encoder_config_dir`), else the folder (`component_dir_for_path`).

    # Raises
    As `find_text_encoder_config_dir` for a GGUF file; never for a folder (the
    folder is returned unchanged and its caller diagnoses it).
    """
    source = Path(text_encoder_path)
    if is_gguf_file(source):
        return find_text_encoder_config_dir(source)
    return component_dir_for_path(source)


def validate_transformer_config_dir(config_dir: Path) -> None:
    """Refuse a discovered `config.json` that belongs to a different model class.

    The search also probes the checkpoint's own directory, so a file sitting in a
    VAE or text-encoder folder would otherwise hand `from_single_file` that
    component's config and build the wrong architecture. A config without a
    `_class_name` (a hand-written one) is accepted, since there is nothing to
    contradict.

    # Raises
    `ValueError` when the file is unreadable, is not a JSON object, or names a
    class other than `Flux2Transformer2DModel`.
    """
    path = config_dir / _MODEL_CONFIG_MARKER
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"Не удалось прочитать конфиг трансформера {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise ValueError(f"Конфиг трансформера не является JSON-объектом: {path}")
    class_name = data.get("_class_name")
    if isinstance(class_name, str) and class_name != _TRANSFORMER_CONFIG_CLASS_NAME:
        raise ValueError(
            f"Файл {path} — конфиг «{class_name}», а не «{_TRANSFORMER_CONFIG_CLASS_NAME}». "
            "Рядом с чекпоинтом трансформера должен лежать каталог «transformer» с его "
            "собственным config.json."
        )
    if class_name is None:
        log.debug("FLUX.2 klein: конфиг трансформера %s без _class_name, принят как есть", path)


def _missing_transformer_config_message(source: Path) -> str:
    """The refusal shown when a single-file transformer has no config beside it.

    States the remedy (which file, from which model, in which directory) and the
    reason there is no fallback: `rope_theta`, `eps` and `patch_size` are not
    derivable from the weights, and a wrong value for any of them produces a
    model whose tensor shapes are IDENTICAL — nothing would catch it before the
    user got quietly wrong images.

    A GGUF `source` gets `_missing_gguf_config_message` (the package fallback
    and every rejected config are part of the story).
    """
    if is_gguf_file(source):
        search = _search_gguf_config(source, _TRANSFORMER_SUBDIR, _gguf_transformer_mismatch)
        return _missing_gguf_config_message(source, "трансформера", search, _TRANSFORMER_SUBDIR)
    searched = ", ".join(
        str(candidate)
        for candidate in component_probe_order(transformer_config_roots(source), _TRANSFORMER_SUBDIR)
    )
    expected = source.parent / _TRANSFORMER_SUBDIR / _MODEL_CONFIG_MARKER
    return (
        f"Не найден config.json трансформера для FLUX.2 klein: одиночный файл {source.name} "
        "не содержит конфигурации.\n"
        f"Что сделать: положите config.json трансформера ОТ ЭТОЙ ЖЕ модели как «{expected}».\n"
        "Почему без него нельзя: diffusers 0.39 распознаёт любой чекпоинт FLUX.2 как "
        "flux-2-dev и взял бы конфиг закрытого репозитория black-forest-labs/FLUX.2-dev — "
        "конфиг ДРУГОЙ модели; этот путь заблокирован намеренно. Подобрать параметры самим "
        "тоже нельзя: rope_theta, eps и patch_size не выводятся из весов, а модель с неверным "
        "rope_theta имеет те же формы тензоров и молча выдаёт неправильные изображения.\n"
        f"Просмотрены каталоги: {searched}"
    )


def _reject_fp8_scaled_directory(source: Path) -> None:
    """Refuse a diffusers transformer folder whose shards are fp8_scaled.

    The single-file path reads the header and refuses before loading anything;
    a folder must get the same treatment, otherwise `from_pretrained` starts a
    multi-GiB load and fails deep inside the loader with an unrelated message
    after the RAM and I/O have already been spent.

    # Raises
    `ValueError` naming the first fp8_scaled shard found.
    """
    for shard in component_safetensors_shards(source):
        try:
            header = read_safetensors_header(shard)
        except ValueError:
            # Not a readable safetensors container: it says nothing about the
            # layout, and the real loader reports it better than we could.
            continue
        if is_fp8_scaled_checkpoint(header):
            raise ValueError(_fp8_scaled_message(shard))


# =====================================================================
#  Text-encoder availability
# =====================================================================
def text_encoder_available(paths: dict[str, Any]) -> bool:
    """Whether a text encoder is present ON THIS MACHINE for `paths`.

    `paths` may be a normalized parameter dict or the lenient `_lenient_paths`
    map; only `text_encoder_path` is read. The answer is `False` both for an
    empty path and for one that does not exist, because those are the same
    situation from the run's point of view: nothing here can encode a prompt.
    A prompt-library entry for the exact text (`runtime.prompt_library`) is what
    makes a run possible anyway — see `normalize_flux2_klein_params`.

    It says nothing about whether the directory is a USABLE encoder; that is
    `text_encoder_fingerprint`'s job, and it is asked only when this returns
    `True`.
    """
    raw = str(paths.get("text_encoder_path") or "").strip()
    return bool(raw) and Path(raw).exists()


def require_text_encoder(normalized: dict[str, Any], *, what: str) -> None:
    """Refuse an operation that genuinely needs the encoder when there is none.

    THE single point where a missing encoder becomes an error for anything that
    must ENCODE — called both early (before a run reads 18 GB of transformer it
    would have to throw away) and at the encode itself
    (`_encode_prompts_locked`, which cannot be reached any other way). `what`
    names the operation in the message. A library BUILD needs the encoder for the
    entry's provenance even when the text is already cached, and refuses through
    this same function.

    The message states BOTH ways out on purpose: the user either points the
    settings at an encoder, or picks (or imports) a prompt-library preset with
    this exact text.
    Naming only the first would tell a user who cannot download 16 GB that the
    feature is closed to them, when it is not.

    # Raises
    `ValueError` when no local encoder is available.
    """
    if text_encoder_available(normalized):
        return
    configured = str(normalized.get("text_encoder_path") or "").strip()
    where = f" (путь не найден: {configured})" if configured else ""
    raise ValueError(
        f"Текстовый энкодер недоступен{where}, а {what} требует кодирования промпта. "
        "Либо укажите текстовый энкодер в настройках, либо выберите в библиотеке промптов закэшированный "
        "пресет с этим текстом (или импортируйте файл .msprompt) — с ним генерация "
        "энкодер не читает."
    )


def component_dir_for_path(path: Path) -> Path:
    """Directory of a diffusers component, given a folder OR a file inside it.

    `AutoencoderKLFlux2` and the Qwen3 encoder have no single-file loader, so a
    weights file is only usable through the folder that carries its
    `config.json`. Users pick the `.safetensors` file far more often than its
    folder, and the folder holding a file IS the component, so the file is
    normalized to its parent instead of being refused. Anything else (a folder,
    or a file with no sibling config) is returned unchanged, leaving the caller
    to produce its own diagnosis.
    """
    if path.is_file() and (path.parent / _MODEL_CONFIG_MARKER).is_file():
        return path.parent
    return path


# =====================================================================
#  Encoder <-> transformer compatibility
# =====================================================================
def _read_json_object(path: Path) -> dict[str, Any] | None:
    """Parse `path` as a JSON object, or `None` when it cannot be read as one.

    Deliberately silent about failure: the only caller is a guard that speaks up
    when it can PROVE an incompatibility, and a missing or malformed config is a
    different fault with a much better diagnosis of its own further down
    (`_missing_transformer_config_message`, the loaders themselves).
    """
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        log.debug("FLUX.2 klein: не удалось прочитать %s (%s)", path, exc)
        return None
    return data if isinstance(data, dict) else None


def _config_int(data: Mapping[str, Any] | None, key: str) -> int | None:
    """A positive integer field of a model config, or `None` when it is absent.

    `bool` is rejected explicitly because it is a subclass of `int` and a `true`
    in a hand-edited config would otherwise read as the dimension `1`.
    """
    if data is None:
        return None
    value = data.get(key)
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return None
    return value


def transformer_config_dir(transformer_path: str) -> Path | None:
    """Directory holding the transformer `config.json` for a folder OR a single file.

    A diffusers folder carries its own `config.json`; a single `.safetensors`
    checkpoint has one found beside it by `find_transformer_config_dir`, which
    is the SAME search `large_model.transformer_config_dir` performs, so the guard
    below and the loader always read the same file. `None` when there is none to read.
    """
    source = Path(transformer_path)
    try:
        if source.is_dir():
            return source if (source / _MODEL_CONFIG_MARKER).is_file() else None
        if not source.is_file():
            return None
    except OSError:
        return None
    return find_transformer_config_dir(source)


def require_encoder_transformer_compatible(paths: dict[str, Any]) -> None:
    """Refuse a text encoder whose width does not match the transformer's.

    **The contract.** `Flux2KleinInpaintPipeline._get_qwen_prompt_embeds`
    (diffusers 0.39, `pipeline_flux2_klein.py`) stacks the text encoder's hidden
    states at layers `(9, 18, 27)` and reshapes them to
    `(batch, seq, TEXT_ENCODER_OUT_LAYERS * hidden_size)`; the transformer feeds
    that straight into `context_embedder = nn.Linear(joint_attention_dim, ...)`
    (`transformer_flux2.py`). So the two components fit if and only if
    `TEXT_ENCODER_OUT_LAYERS * text_encoder.hidden_size == joint_attention_dim`
    — 3 * 4096 == 12288 for the 9B variant, 3 * 2560 == 7680 for the 4B one.

    **Why it is checked here rather than left to torch.** Nothing else compares
    the two. A 4B transformer beside a 9B encoder passes every existing check,
    passes the memory guard, and dies as a bare matmul shape error inside the
    denoise — after ~34 GB has been read from disk. This reads two `config.json`
    files, never a weight, so it costs nothing and it fires first.

    `paths` is a normalized parameter dict or the lenient `_lenient_paths` map;
    only `text_encoder_path` and `transformer_path` are read. The guard is
    SILENT whenever it cannot prove a mismatch — an empty path, a component that
    is not on disk, a config without the field — because absence is a different
    fault and every one of those has a better diagnosis of its own downstream.

    # Raises
    `ValueError` naming both config files, both numbers and the remedy.
    """
    encoder_raw = str(paths.get("text_encoder_path") or "").strip()
    transformer_raw = str(paths.get("transformer_path") or "").strip()
    if not encoder_raw or not transformer_raw:
        return

    config_dir = transformer_config_dir(transformer_raw)
    if config_dir is None:
        return
    transformer_config = config_dir / _MODEL_CONFIG_MARKER
    try:
        encoder_config = text_encoder_config_dir(encoder_raw) / _MODEL_CONFIG_MARKER
    except (OSError, ValueError) as exc:
        # A GGUF encoder whose config cannot be found or whose header cannot be
        # read: a different fault, refused with its own wording by
        # `large_model.require_loadable_encoder`.
        log.debug("FLUX.2 klein: совместимость энкодера и трансформера не проверена — конфиг энкодера %s не найден (%s)", encoder_raw, exc)
        return

    joint = _config_int(_read_json_object(transformer_config), "joint_attention_dim")
    hidden = _config_int(_read_json_object(encoder_config), "hidden_size")
    if joint is None or hidden is None:
        log.debug(
            "FLUX.2 klein: совместимость энкодера и трансформера не проверена — "
            "joint_attention_dim=%s (%s), hidden_size=%s (%s)",
            joint,
            transformer_config,
            hidden,
            encoder_config,
        )
        return

    produced = hidden * TEXT_ENCODER_OUT_LAYERS
    if produced == joint:
        return

    log.error(
        "FLUX.2 klein: несовместимые компоненты — трансформер ждёт %d каналов текста, "
        "энкодер даёт %d.\n"
        "Конфиг трансформера: %s (joint_attention_dim=%d)\n"
        "Конфиг энкодера: %s (hidden_size=%d, слоёв склейки: %d)\n"
        "Вероятная причина: трансформер и энкодер взяты из разных вариантов модели "
        "(FLUX.2-klein-9B и FLUX.2-klein-4B).",
        joint,
        produced,
        transformer_config,
        joint,
        encoder_config,
        hidden,
        TEXT_ENCODER_OUT_LAYERS,
    )
    # The hint is only true when the width really divides: naming
    # `joint // 3` for a `joint_attention_dim` that is not a multiple of three
    # would send the user looking for an encoder that cannot exist.
    expected = ""
    if joint % TEXT_ENCODER_OUT_LAYERS == 0:
        expected = f" — нужен энкодер с hidden_size {joint // TEXT_ENCODER_OUT_LAYERS}"
    raise ValueError(
        "Текстовый энкодер не подходит к трансформеру FLUX.2 klein: это компоненты разных "
        "вариантов модели.\n"
        f"Трансформер: {transformer_config}\n"
        f"  joint_attention_dim = {joint}{expected}.\n"
        f"Текстовый энкодер: {encoder_config}\n"
        f"  hidden_size = {hidden}; пайплайн склеивает {TEXT_ENCODER_OUT_LAYERS} слоя энкодера "
        f"и даёт {produced}.\n"
        "Что сделать: возьмите трансформер и текстовый энкодер из ОДНОГО каталога модели — "
        "FLUX.2-klein-9B и FLUX.2-klein-4B между собой несовместимы."
    )


# =====================================================================
#  Checkpoint metadata: guidance distillation
# =====================================================================
#: The diffusers pipeline manifest at a checkpoint root. It is not one of the
#: three paths the user supplies, so it is DISCOVERED beside them, exactly as the
#: tokenizer and the scheduler are.
_MODEL_INDEX_MARKER = "model_index.json"


def model_index_search_roots(paths: dict[str, Any]) -> list[Path]:
    """Directories probed for `model_index.json`, in search order.

    Deliberately NARROWER than `component_search_roots`: only the transformer and
    the VAE contribute a root. `model_index.json` describes the diffusion
    pipeline, and the `is_distilled` read from it becomes part of what the
    resident pipeline IS — so it must be a function of the paths the
    pipeline handle's residency key carries (`large_model.pipeline_spec`: the
    transformer and the VAE). The text encoder is another handle with its own
    key, so letting the encoder's root decide would let two requests that share
    a pipeline key disagree about `is_distilled`. Nothing is lost in the shipped layout: a
    klein checkout keeps `model_index.json` in the root that is the parent of
    both `transformer/` and `vae/`. The installed-package fallback of a GGUF
    file is excluded for the same reason: klein 4B and klein base 4B share every
    shape, so a borrowed manifest could declare a distillation the file does
    not have.
    """
    return component_search_roots({key: paths.get(key) for key in ("transformer_path", "vae_path")}, package_fallback=False)


def checkpoint_is_distilled(paths: dict[str, Any]) -> bool | None:
    """What the checkpoint declares about guidance distillation, as a TRI-STATE.

    `paths` is a normalized request or any mapping carrying `transformer_path`
    and `vae_path`. Returns the declared boolean, or `None` for "the checkpoint
    says nothing": no `model_index.json` beside the transformer or the VAE, one
    that cannot be read as a JSON object, or one carrying no boolean
    `is_distilled`. The first manifest that exists answers — a second one further
    up the search order is not consulted, exactly as in `discover_component_dir`.

    `None` is the normal answer for a hand-assembled component folder and must
    never be read as a refusal or as `False` in disguise; the caller decides what
    an unknown checkpoint gets and is expected to say so in the log.

    Never raises: an unreadable or malformed manifest is logged and answered
    `None`, because the only thing the flag can do is make a run CHEAPER, and
    failing a generation over a missing metadata file would be absurd.
    """
    for root in model_index_search_roots(paths):
        candidate = root / _MODEL_INDEX_MARKER
        try:
            if not candidate.is_file():
                continue
        except OSError as exc:
            log.info("FLUX.2 klein: не удалось проверить %s (%s)", candidate, exc)
            continue
        data = _read_json_object(candidate)
        if data is None:
            log.info(
                "FLUX.2 klein: %s не читается как JSON-объект; is_distilled считается "
                "необъявленным.",
                candidate,
            )
            return None
        value = data.get("is_distilled")
        if isinstance(value, bool):
            return value
        if value is not None:
            log.info(
                "FLUX.2 klein: %s объявляет is_distilled значением %r, а не булевым; флаг "
                "считается необъявленным.",
                candidate,
                value,
            )
        return None
    return None


# =====================================================================
#  VAE tiling threshold
# =====================================================================
def vae_tile_threshold_pixels(vae_path: str) -> int:
    """Output-pixel side ABOVE which the VAE's tiled decode path engages.

    Enabling tiling is not the same as tiling: `enable_tiling()` only flips
    `use_tiling`, and `AutoencoderKLFlux2._decode` takes the tiled branch only
    when a LATENT side exceeds `tile_latent_min_size`
    (`diffusers/models/autoencoders/autoencoder_kl_flux2.py`). Both thresholds
    come from the VAE's own config: `tile_sample_min_size = sample_size` and
    `tile_latent_min_size = int(sample_size / 2 ** (len(block_out_channels) - 1))`.
    Multiplying that latent threshold back by the same scale factor answers the
    question in the units every caller has — output pixels. On the shipped klein
    VAE (`sample_size: 1024`, four `block_out_channels`) the answer is 1024, so a
    region no side of which exceeds 1024 px is decoded UNTILED however the flag is
    set — which is most of them, since `params.MAX_REGION_PIXELS` caps the area at
    1 MP.

    `vae_path` is the user-supplied VAE path; a weights FILE is normalized to the
    folder holding its `config.json`, exactly as the loader does.

    Returns `VAE_TILE_THRESHOLD_FALLBACK_PIXELS` — a threshold no region this
    service accepts can reach, i.e. "assume tiling will NOT help" — when the
    config cannot be read or does not carry both fields, and logs the reason. The
    fallback deliberately rounds toward the EXPENSIVE answer: the only consumer is
    the memory forecast behind a guard whose failure mode is the OOM killer, so
    over-reserving costs a run that might have fitted while under-reserving costs
    the user's whole session.
    """
    try:
        config_dir = component_dir_for_path(Path(vae_path))
    except OSError as exc:
        log.info(
            "FLUX.2 klein: не удалось определить каталог VAE %s (%s); порог тайлинга VAE "
            "считается недостижимым (%d px).",
            vae_path,
            exc,
            VAE_TILE_THRESHOLD_FALLBACK_PIXELS,
        )
        return VAE_TILE_THRESHOLD_FALLBACK_PIXELS
    data = _read_json_object(config_dir / _MODEL_CONFIG_MARKER)
    sample_size = data.get("sample_size") if data is not None else None
    # diffusers itself accepts a sequence here and takes its first entry.
    if isinstance(sample_size, (list, tuple)) and sample_size:
        sample_size = sample_size[0]
    blocks = data.get("block_out_channels") if data is not None else None
    if (
        isinstance(sample_size, bool)
        or not isinstance(sample_size, int)
        or sample_size <= 0
        or not isinstance(blocks, (list, tuple))
        or not blocks
    ):
        log.info(
            "FLUX.2 klein: %s не объявляет sample_size и block_out_channels — порог тайлинга "
            "VAE считается недостижимым (%d px), декод прогнозируется как нетайловый.",
            config_dir / _MODEL_CONFIG_MARKER,
            VAE_TILE_THRESHOLD_FALLBACK_PIXELS,
        )
        return VAE_TILE_THRESHOLD_FALLBACK_PIXELS
    scale = 2 ** (len(blocks) - 1)
    # The truncation is diffusers': `int(sample_size / scale)`. Multiplying it
    # back is what makes this answer the PIXEL side of the very latent side the
    # gate compares, and not a second, subtly different number.
    latent_threshold = int(sample_size / scale)
    if latent_threshold <= 0:
        log.info(
            "FLUX.2 klein: sample_size %d и %d блоков VAE дают нулевой латентный порог тайлинга; "
            "порог считается недостижимым (%d px).",
            sample_size,
            len(blocks),
            VAE_TILE_THRESHOLD_FALLBACK_PIXELS,
        )
        return VAE_TILE_THRESHOLD_FALLBACK_PIXELS
    return latent_threshold * scale

# =====================================================================
#  Text-encoder truncation
# =====================================================================
def text_encoder_truncation_kwargs(
    encoder_dir: Path, keep_layers: int = ENCODER_KEEP_LAYERS
) -> dict[str, Any]:
    """Loader kwargs that cut the encoder down to `keep_layers` decoder layers.

    Reads `encoder_dir/config.json` and decides, explicitly, per branch — this is
    a documented and logged choice in every case, never a silent fallback:

    - `num_hidden_layers` absent (or the config unreadable): nothing is
      truncated, `{}` is returned and the reason is logged. A config we cannot
      read is a config we must not reason about.
    - `num_hidden_layers < keep_layers`: **refused**, naming the file, the count
      and the minimum. Clamping would hand the pipeline a `model.norm`-ed tensor
      where a raw layer output belongs (`ENCODER_KEEP_LAYERS`), i.e. a silently
      wrong embedding.
    - `num_hidden_layers == keep_layers`: `{}` — there is nothing to cut.
    - `num_hidden_layers > keep_layers`: `num_hidden_layers=keep_layers`, plus
      `layer_types` sliced to the same length WHEN the config carries a list.
      Both are required together: transformers 4.57's `layer_type_validation`
      compares the two and raises *"num_hidden_layers (28) must be equal to the
      number of layer types (36)"* if only the count is overridden. A config with
      no `layer_types` gets no such kwarg — transformers builds the list itself
      from the count.

    Nothing here hardcodes a layer count: the 9B encoder's config is not on this
    machine, so every number is taken from the config actually being loaded.

    # Raises
    `ValueError` when the encoder has fewer layers than the pipeline reads.
    """
    config_path = encoder_dir / _MODEL_CONFIG_MARKER
    data = _read_json_object(config_path)
    total = _config_int(data, "num_hidden_layers")
    if total is None:
        log.info(
            "FLUX.2 klein: %s не объявляет num_hidden_layers — текстовый энкодер грузится "
            "целиком, без отсечения неиспользуемых слоёв.",
            config_path,
        )
        return {}
    if total < keep_layers:
        raise ValueError(
            f"Текстовый энкодер слишком мелкий для FLUX.2 klein: {config_path} объявляет "
            f"num_hidden_layers = {total}, а пайплайн читает скрытые состояния слоёв "
            f"{', '.join(str(index) for index in TEXT_ENCODER_OUT_LAYER_INDICES)}, то есть "
            f"требует минимум {keep_layers}. Возьмите текстовый энкодер из каталога модели "
            "FLUX.2 klein."
        )
    if total == keep_layers:
        return {}

    kwargs: dict[str, Any] = {"num_hidden_layers": keep_layers}
    layer_types = (data or {}).get("layer_types")
    if isinstance(layer_types, list):
        # Sliced, never rebuilt: the shipped config names each layer's attention
        # kind and inventing them would change the architecture. A list shorter
        # than `keep_layers` is a config that contradicts its own
        # `num_hidden_layers`; the slice is then short too and transformers
        # raises its own error naming both numbers, which is the right diagnosis.
        kwargs["layer_types"] = list(layer_types[:keep_layers])
    log.info(
        "FLUX.2 klein: текстовый энкодер урезан с %d до %d слоёв — пайплайн читает только "
        "скрытые состояния %s, остальные слои не создаются и не читаются с диска.",
        total,
        keep_layers,
        ", ".join(str(index) for index in TEXT_ENCODER_OUT_LAYER_INDICES),
    )
    return kwargs


#: The one `rope_parameters.rope_type` the RoPE normalization accepts: plain
#: RoPE, whose only parameter is the base `rope_theta`.
_ROPE_TYPE_DEFAULT = "default"


def text_encoder_rope_kwargs(encoder_dir: Path) -> dict[str, float]:
    """`{"rope_theta": <base>}` when `encoder_dir/config.json` keeps its RoPE base only in a transformers-v5 `rope_parameters`, else `{}`.

    **Why.** transformers 5 writes the RoPE base as
    `rope_parameters = {"rope_type": "default", "rope_theta": ...}` and drops
    the top-level `rope_theta`; the pinned transformers 4.57 reads ONLY the
    top-level field and silently falls back to its default base (10 000 for
    Qwen3 instead of the model's 1 000 000), which is a silently wrong encoder
    (the uncensored 9B encoder's config is such a file). Passing the base as a
    loader kwarg restores the model's own value.

    Branches, every one explicit:
    - no readable config, no `rope_parameters` (or `null`): `{}`, nothing to
      normalize (an unreadable config is diagnosed by the loader);
    - `rope_parameters` with `rope_type == "default"` and a positive numeric
      `rope_theta`: `{"rope_theta": float(value)}` when the config has no
      top-level `rope_theta`, `{}` when it has the SAME one;
    - anything else is REFUSED naming the file: another `rope_type` (yarn,
      dynamic, ...: 4.57 would read its scaling from `rope_scaling`, not from
      here, so it would run unscaled), a `rope_parameters` that is not an
      object or carries no usable `rope_theta`, a top-level `rope_theta` that
      contradicts it.

    Pure (no logging): the prompt-cache fingerprint salts its identity with
    this answer on every request, and the loader path logs through
    `text_encoder_config_kwargs`.

    # Raises
    `ValueError` for every refused branch above.
    """
    config_path = encoder_dir / _MODEL_CONFIG_MARKER
    data = _read_json_object(config_path)
    if data is None:
        return {}
    parameters = data.get("rope_parameters")
    if parameters is None:
        return {}
    if not isinstance(parameters, dict):
        raise ValueError(f"Текстовый энкодер: в {config_path} поле rope_parameters не является объектом ({parameters!r}); такой конфиг не поддерживается.")
    rope_type = parameters.get("rope_type")
    if rope_type != _ROPE_TYPE_DEFAULT:
        raise ValueError(
            f"Текстовый энкодер: {config_path} объявляет rope_parameters.rope_type = {rope_type!r}, "
            f"а поддерживается только {_ROPE_TYPE_DEFAULT!r} — модель с другим RoPE запустилась бы "
            "без него и выдала бы неверные эмбеддинги. Возьмите текстовый энкодер из каталога модели FLUX.2 klein."
        )
    theta = parameters.get("rope_theta")
    if isinstance(theta, bool) or not isinstance(theta, (int, float)) or not math.isfinite(theta) or theta <= 0:
        raise ValueError(f"Текстовый энкодер: в {config_path} rope_parameters не содержит положительного rope_theta ({theta!r}).")
    base = float(theta)
    if "rope_theta" in data:
        declared = data.get("rope_theta")
        if isinstance(declared, bool) or not isinstance(declared, (int, float)) or float(declared) != base:
            raise ValueError(f"Текстовый энкодер: {config_path} объявляет rope_theta = {declared!r}, а rope_parameters.rope_theta = {theta!r}; конфиг противоречит сам себе.")
        return {}
    return {"rope_theta": base}


def text_encoder_config_kwargs(encoder_dir: Path, keep_layers: int = ENCODER_KEEP_LAYERS) -> dict[str, Any]:
    """Every loader kwarg of the text encoder's `config.json`: the truncation (`text_encoder_truncation_kwargs`) plus the RoPE normalization (`text_encoder_rope_kwargs`).

    The ONE entry for building or validating the encoder's config: every
    `Qwen3Config.from_pretrained` of the encoder and every pre-admission check
    goes through it, so a load can never get the truncation without the RoPE
    fix or the other way round. Logs at INFO when it normalizes the RoPE base.

    # Raises
    `ValueError` as either of the two functions.
    """
    kwargs = text_encoder_truncation_kwargs(encoder_dir, keep_layers)
    rope = text_encoder_rope_kwargs(encoder_dir)
    if rope:
        log.info(
            "FLUX.2 klein: %s хранит базу RoPE только в rope_parameters (формат transformers 5) — "
            "передаётся rope_theta = %s, иначе transformers взял бы базу по умолчанию.",
            encoder_dir / _MODEL_CONFIG_MARKER,
            rope["rope_theta"],
        )
    return {**kwargs, **rope}


def _weight_bytes(path: str) -> int:
    """On-disk size of a component: one file, or every weight file in a folder.

    A bf16/fp16 checkpoint stores two bytes per parameter, which is also what it
    occupies once loaded, so for the transformer and the VAE the file size
    doubles as the weight-memory estimate.

    **This is the DISK figure and must stay one.** It is what
    `status.components[*].size_bytes` reports and what the client renders as a
    file size. The text encoder is the one component whose resident size is
    smaller than its files — it is loaded truncated — and the memory forecast
    therefore takes the manager's inventory instead. Do not "fix" this function
    to account for that: it would make the size on screen disagree with the size
    on disk.
    """
    source = Path(path)
    try:
        if source.is_file():
            return int(source.stat().st_size)
        if not source.is_dir():
            return 0
        total = 0
        for entry in source.rglob("*"):
            if entry.is_file() and entry.suffix.lower() in _WEIGHT_SUFFIXES:
                total += int(entry.stat().st_size)
        return total
    except OSError as exc:
        log.debug("FLUX.2 klein: could not size %s (%s)", path, exc)
        return 0


def _path_state(path: str | None) -> dict[str, Any]:
    """`{path, exists, size_bytes}` for one user-supplied component path."""
    raw = str(path or "").strip()
    if not raw:
        return {"path": "", "exists": False, "size_bytes": 0}
    return {"path": raw, "exists": Path(raw).exists(), "size_bytes": _weight_bytes(raw)}


def _component_states(paths: dict[str, str]) -> dict[str, Any]:
    """The five `status.components` entries built from the paths alone.

    Disk facts only, and deliberately lock-free: the three user-supplied paths
    become `{path, exists, size_bytes}` and the two discovered directories become
    `{found, path}`. The residency of the components that are actually loaded is
    merged on top of this by `Flux2KleinInpaintService.status`, which is the part
    that needs the service lock.
    """
    roots = component_search_roots(paths)
    tokenizer_dir = discover_component_dir(roots, _TOKENIZER_SUBDIR, _TOKENIZER_MARKERS)
    scheduler_dir = discover_component_dir(roots, _SCHEDULER_SUBDIR, (_SCHEDULER_MARKER,))
    return {
        "text_encoder": _path_state(paths.get("text_encoder_path")),
        "transformer": _path_state(paths.get("transformer_path")),
        "vae": _path_state(paths.get("vae_path")),
        "tokenizer": {
            "found": tokenizer_dir is not None,
            "path": str(tokenizer_dir) if tokenizer_dir is not None else "",
        },
        "scheduler": {
            "found": scheduler_dir is not None,
            "path": str(scheduler_dir) if scheduler_dir is not None else "",
        },
    }


def _first_unavailable_reason(components: dict[str, Any], *, prompt_cached: bool) -> str | None:
    """First blocking reason for `status.available`, or `None` when all is well.

    `prompt_cached` says a READY embedding exists for the request in hand, and
    that changes what "available" means: the encode phase is then skipped
    entirely, so the text encoder is never read and must not block the run.
    Reporting `available: false` because a 16 GB encoder is absent would hide a
    run that works — which is the whole point of carrying a `.msprompt` to a
    machine that never downloaded it.

    **The Qwen tokenizer is NOT waived along with it**, even though the denoise
    never tokenizes anything: `service._pipeline_for` builds the pipeline with
    a real `Qwen2TokenizerFast` and `_require_component_dir` raises without one,
    so a run on a machine that has no `tokenizer/` fails at the load. Verified on
    the reference host — the pipeline build emits its own "Загрузка токенизатора"
    step. The transformer, the VAE and the scheduler are needed in every case
    too.
    """
    if not is_torch_available():
        return "PyTorch не установлен"
    if not prompt_cached:
        encoder = components["text_encoder"]
        # Both branches name the cache as the second way out: this is exactly the
        # state a machine is in when a `.msprompt` was copied to it but not loaded
        # yet, and the settings still carry the other machine's encoder path.
        if not encoder["path"]:
            return (
                "Не выбран текстовый энкодер (или загрузите готовый кэш промпта — "
                "с ним энкодер не нужен)"
            )
        if not encoder["exists"]:
            return (
                f"Путь текстового энкодера не найден: {encoder['path']} "
                "(или загрузите готовый кэш промпта — с ним энкодер не нужен)"
            )
    for name, human in (("transformer", "трансформер"), ("vae", "VAE")):
        entry = components[name]
        if not entry["path"]:
            return f"Не выбран {human}"
        if not entry["exists"]:
            return f"Путь не найден: {entry['path']}"
    if not components["tokenizer"]["found"]:
        return "Не найден токенизатор Qwen (каталог «tokenizer» рядом с моделью)"
    if not components["scheduler"]["found"]:
        return "Не найден планировщик (каталог «scheduler» с scheduler_config.json)"
    return None
