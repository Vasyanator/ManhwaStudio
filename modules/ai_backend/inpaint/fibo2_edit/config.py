"""
File: modules/ai_backend/inpaint/fibo2_edit/config.py

Purpose:
The Fibo 2.0 Edit Turbo model as data: the reference constants, the DiT's
dimensions (`Fibo2DitConfig`), their derivation from a checkpoint header, the
gist count and the residency block table.

Main responsibilities:
- reference constants of the transformer (gist, rope, norm, time embedding),
  the text encoder tap and the Turbo schedule, one owner each;
- `Fibo2DitConfig`: dimensions a header proves, plus the rope and time facts
  with their real values as defaults;
- `logical_shapes` (spans -> torch shapes) and `dit_config_from_keys` (shapes ->
  config, refused by name);
- `gist_count`, `dit_block_of`, `dit_block_order`.

Notes:
- Torch-free: the large-model spec sizes the model from here. `gguf` is imported
  inside `logical_shapes`, `runtime.gguf_layers` never.
- Neither allowed weight repository ships a config, so a header is the only
  source of the dimensions, as in ComfyUI (`comfy/model_detection.py`). A GGUF of
  this model says `general.architecture = flux` (a converter label), so nothing
  here reads the architecture: the key set and the shapes decide.
- The constants mirror ComfyUI 0.43.0 `comfy/ldm/fibo2/model.py` (GPL-3.0) and
  diffusers 0.42.1 `transformer_bria_fibo2.py` / `pipeline_bria_fibo2.py`
  (Apache-2.0). `MODULE_README.md` "Attribution".
"""

from __future__ import annotations

import logging
import math
import re
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path

from ...runtime.encoder_truncation import keep_layers_for_hidden_states
from ...runtime.safetensors_stream import TensorSpan
from ..edit_engine.gguf_dit import dit_refusal

log = logging.getLogger(__name__)

#: The model's name in a refusal.
MODEL_NAME = "Fibo 2.0 Edit"

#: Owner string of every DiT refusal.
DIT_OWNER = f"{MODEL_NAME} DiT"

#: Gist tokens: fewest, most, the step of the count, and the text lengths the
#: count rises between (`transformer_bria_fibo2.py` constructor defaults).
MIN_GIST_TOKENS = 256
MAX_GIST_TOKENS = 512
GIST_STEP = 64
GIST_MIN_TEXT_LENGTH = 256
GIST_MAX_TEXT_LENGTH = 2048

#: Rope axes (plane, row, column) and theta. A header cannot prove them.
ROPE_AXES: tuple[int, ...] = (32, 48, 48)
ROPE_THETA = 256.0

#: Epsilon of every RMS norm of the DiT, the query and key norms included.
NORM_EPS = 1e-5

#: Sinusoidal timestep width (`dit_math.TIMESTEP_DIM`, pinned by `test_dit.py`).
TIME_FREQUENCY_DIM = 256

#: The conditioning vector's width ceiling: `min(dim, ADALN_DIM)` (`ADALN_EMBED_DIM` of the reference).
ADALN_DIM = 256

#: Hidden width of the time embedder of the real model.
TIME_HIDDEN_DIM = 1024

#: Encoder hidden states of one bundle each, the Perceiver's first, then one per
#: injection block in order (`pipeline_bria_fibo2.py` `TEXT_ENCODER_OUT_LAYERS`).
TEXT_ENCODER_OUT_LAYERS: tuple[tuple[int, ...], ...] = ((9, 20, 31), (5, 16, 27), (7, 18, 29), (9, 20, 31), (11, 22, 33), (13, 24, 35))

#: Decoder layers the encoder keeps: all 36, so `hidden_states[35]` stays raw.
ENCODER_KEEP_LAYERS = keep_layers_for_hidden_states([layer for bundle in TEXT_ENCODER_OUT_LAYERS for layer in bundle])

#: Steps of the Turbo schedule (no CFG).
TURBO_STEPS = 4

#: The Turbo schedule's exponential time shift. ComfyUI's fixed value; diffusers
#: computes one from the token count, and the two agree only at about 1 MP.
#: Stage 0 measured it on real comic regions: the dynamic mu of 512² to 768² (0.63 to 0.847)
#: showed no visible gain and slightly more drift outside the mask (t512 12.1 fixed vs 13.0,
#: b512 7.5 vs 8.9), and upscaling to 1 MP and back cost 3x (13 s vs 4.2 s) with the same
#: inventions inside the mask. So one value, native frame, no resample.
SCHEDULE_MU = 1.15

#: The flat value (each RGB channel) a masked pixel becomes before both encoders.
MASK_GREY = 128

#: Plain tensor types of a DiT file. The reader casts each of them to the run dtype.
DIT_PLAIN_TOKENS = frozenset({"F32", "F16", "BF16"})

_DIT_BLOCK = re.compile(r"^(noise_refiner\.(\d+)|perceiver\.layers\.(\d+)|layers\.(\d+))\.")
_REFINER_BLOCK = re.compile(r"^noise_refiner\.(\d+)\.")
_PERCEIVER_BLOCK = re.compile(r"^perceiver\.layers\.(\d+)\.")
_MAIN_BLOCK = re.compile(r"^layers\.(\d+)\.")

#: Builds the refusal of a header for a reason.
_Refuse = Callable[[str], ValueError]


@dataclass(frozen=True)
class Fibo2DitConfig:
    """Dimensions of a `Fibo2Dit`.

    `dim`: token width; `heads`: attention heads; `in_channels`: width of a latent
    token; `refiner_layers`, `perceiver_layers`, `layers`: block counts;
    `injection_layers`: indices of the main blocks that cross-attend, ascending;
    `max_gist`: Perceiver queries; `ffn_dim`: SwiGLU hidden width of the file
    (9728 in the real one, the reference's 9536 zero padded to whole 256-element
    blocks); `text_dim`: width of one text bundle token.

    `axes_dim`, `theta`, `eps` and `time_hidden` default to the real model's values.

    # Raises
    `ValueError` (construction) for dimensions no `Fibo2Dit` can be built from.
    """

    dim: int
    heads: int
    in_channels: int
    refiner_layers: int
    perceiver_layers: int
    layers: int
    injection_layers: tuple[int, ...]
    max_gist: int
    ffn_dim: int
    text_dim: int
    axes_dim: tuple[int, ...] = ROPE_AXES
    theta: float = ROPE_THETA
    eps: float = NORM_EPS
    time_hidden: int = TIME_HIDDEN_DIM

    def __post_init__(self) -> None:
        widths = (self.dim, self.heads, self.in_channels, self.layers, self.ffn_dim, self.text_dim, self.time_hidden)
        if min(widths) <= 0 or self.refiner_layers < 0 or self.perceiver_layers <= 0:
            raise ValueError(f"размеры должны быть положительными: {self}")
        if self.dim % self.heads:
            raise ValueError(f"ширина {self.dim} не делится на {self.heads} голов")
        if sum(self.axes_dim) != self.head_dim:
            raise ValueError(f"оси rope {list(self.axes_dim)} не дают ширину головы {self.head_dim}")
        if any(axis % 2 for axis in self.axes_dim):
            raise ValueError(f"ось rope нечётной ширины: {list(self.axes_dim)}")
        ascending = all(a < b for a, b in zip(self.injection_layers, self.injection_layers[1:], strict=False))
        if not ascending or (self.injection_layers and not 0 <= self.injection_layers[0] <= self.injection_layers[-1] < self.layers):
            raise ValueError(f"блоки инъекции {list(self.injection_layers)} не подходят к {self.layers} блокам")
        if self.max_gist < MIN_GIST_TOKENS:
            raise ValueError(f"{self.max_gist} запросов Perceiver, нужно не меньше {MIN_GIST_TOKENS}")

    @property
    def head_dim(self) -> int:
        """Width of one attention head."""
        return self.dim // self.heads

    @property
    def cond_dim(self) -> int:
        """Width of the conditioning vector the time embedder gives every adaLN."""
        return min(self.dim, ADALN_DIM)

    @property
    def text_bundles(self) -> int:
        """Text bundles one forward takes: the Perceiver's, then one per injection block."""
        return 1 + len(self.injection_layers)

    @property
    def image_plane(self) -> int:
        """Rope plane of the image tokens, the same whatever the gist count."""
        return self.max_gist + 1

    def reference_plane(self, index: int) -> int:
        """Rope plane of the reference number `index` (from 0)."""
        return self.image_plane + 1 + index


def gist_count(length: int, max_gist: int = MAX_GIST_TOKENS) -> int:
    """Gist tokens for a text of `length` tokens, image tokens included.

    Rises linearly over `GIST_MIN_TEXT_LENGTH`..`GIST_MAX_TEXT_LENGTH`, rounded up
    to a multiple of `GIST_STEP`, within `MIN_GIST_TOKENS`..`max_gist`.
    """
    span = GIST_MAX_TEXT_LENGTH - GIST_MIN_TEXT_LENGTH
    ratio = min(1.0, max(0.0, (length - GIST_MIN_TEXT_LENGTH) / span))
    raw = MIN_GIST_TOKENS + ratio * (max_gist - MIN_GIST_TOKENS)
    return max(MIN_GIST_TOKENS, min(max_gist, math.ceil(raw / GIST_STEP) * GIST_STEP))


def logical_shapes(spans: Sequence[TensorSpan]) -> dict[str, tuple[int, ...]]:
    """`{name: torch shape}` of a checkpoint's tensors.

    A block-quantized span stores `(*rows, bytes_per_row)`, so its last dimension
    is read back as elements of its ggml type.

    # Raises
    `ValueError` for a `quant_type` `gguf` does not know.
    """
    from gguf.constants import GGML_QUANT_SIZES, GGMLQuantizationType

    shapes: dict[str, tuple[int, ...]] = {}
    for span in spans:
        if span.quant_type is None:
            shapes[span.name] = span.shape
            continue
        block_size, type_size = GGML_QUANT_SIZES[GGMLQuantizationType(span.quant_type)]
        shapes[span.name] = (*span.shape[:-1], span.shape[-1] // type_size * block_size)
    return shapes


def _block_count(names: Sequence[str], pattern: re.Pattern[str], *, what: str, refuse: _Refuse) -> int:
    """How many blocks `pattern` finds in `names`, refusing a gap in their numbering."""
    indices = {int(match.group(1)) for name in names if (match := pattern.match(name))}
    if indices != set(range(len(indices))):
        raise refuse(f"{what}: блоки {sorted(indices)[:5]} идут с пропуском")
    return len(indices)


def dit_config_from_keys(
    shapes: Mapping[str, tuple[int, ...]],
    *,
    source: Path,
    format_id: str,
    axes_dim: tuple[int, ...] = ROPE_AXES,
) -> Fibo2DitConfig:
    """The `Fibo2DitConfig` a checkpoint's torch shapes (`logical_shapes`) prove.

    Reads the tensors that carry each dimension and refuses a foreign file before
    any tensor byte is read. `source` and `format_id` name the file in the refusal.
    `axes_dim` is the one fact no shape proves, and it must add up to the head
    width: a real file takes the default. The full key set and every other shape
    are `dit.build_dit_meta`'s check against the built model.

    # Raises
    `ValueError` (`edit_engine.gguf_dit.dit_refusal`) for a missing tensor, a
    wrong rank, a gap in the block numbers, or dimensions that do not agree.
    """

    def refuse(reason: str) -> ValueError:
        return dit_refusal(reason, source=source, format_id=format_id, owner=DIT_OWNER)

    def matrix(name: str) -> tuple[int, int]:
        shape = shapes.get(name)
        if shape is None:
            raise refuse(f"в файле нет «{name}» — файл неполный или это не {MODEL_NAME}")
        if len(shape) != 2:
            raise refuse(f"«{name}» формы {list(shape)}, ожидается матрица")
        return shape[0], shape[1]

    def vector(name: str) -> int:
        shape = shapes.get(name)
        if shape is None:
            raise refuse(f"в файле нет «{name}» — файл неполный или это не {MODEL_NAME}")
        if len(shape) != 1:
            raise refuse(f"«{name}» формы {list(shape)}, ожидается вектор")
        return shape[0]

    names = sorted(shapes)
    dim, in_channels = matrix("x_embedder.weight")
    head_dim = vector("noise_refiner.0.attention.q_norm.weight")
    if head_dim <= 0 or dim % head_dim:
        raise refuse(f"ширина головы {head_dim} не делит ширину {dim}")
    max_gist, query_width = matrix("perceiver.latent_queries")
    if query_width != dim:
        raise refuse(f"запросы Perceiver шириной {query_width} при ширине {dim}")
    _, ffn_dim = matrix("layers.0.feed_forward.w2.weight")
    _, text_dim = matrix("perceiver.layers.0.cross_attention.to_kv.weight")
    time_hidden, frequency = matrix("t_embedder.mlp.0.weight")
    if frequency != TIME_FREQUENCY_DIM:
        raise refuse(f"вход эмбеддера времени {frequency}, ожидается {TIME_FREQUENCY_DIM}")
    layers = _block_count(names, _MAIN_BLOCK, what="layers", refuse=refuse)
    injection = tuple(index for index in range(layers) if f"layers.{index}.cross_attention.to_q.weight" in shapes)
    if not injection:
        raise refuse(f"в файле нет блоков инъекции — это не {MODEL_NAME}")
    try:
        return Fibo2DitConfig(
            dim=dim,
            heads=dim // head_dim,
            in_channels=in_channels,
            refiner_layers=_block_count(names, _REFINER_BLOCK, what="noise_refiner", refuse=refuse),
            perceiver_layers=_block_count(names, _PERCEIVER_BLOCK, what="perceiver.layers", refuse=refuse),
            layers=layers,
            injection_layers=injection,
            max_gist=max_gist,
            ffn_dim=ffn_dim,
            text_dim=text_dim,
            axes_dim=axes_dim,
            time_hidden=time_hidden,
        )
    except ValueError as exc:
        raise refuse(str(exc)) from exc


def dit_block_of(state_key: str) -> str | None:
    """The residency block of a DiT state key (`None` = embedders, gist queries, Perceiver norm, final layer)."""
    match = _DIT_BLOCK.match(state_key)
    return match.group(1) if match else None


def dit_block_order(names: Sequence[str]) -> list[str]:
    """DiT blocks in execution order (`Fibo2Dit.forward`): refiner, Perceiver, main blocks.

    # Raises
    `ValueError` naming a block `dit_block_of` would not answer.
    """

    def rank(name: str) -> tuple[int, int]:
        match = _DIT_BLOCK.match(name + ".")
        if match is None:
            raise ValueError(f"{DIT_OWNER}: неизвестный блок «{name}»")
        stage = next(index for index in range(3) if match.group(index + 2) is not None)
        return stage, int(match.group(stage + 2))

    return sorted(names, key=rank)
