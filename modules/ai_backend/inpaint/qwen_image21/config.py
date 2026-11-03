"""
File: modules/ai_backend/inpaint/qwen_image21/config.py

Purpose:
The facts of Qwen Image 2.1 Turbo that need no tensor: the fixed sigma table,
the DiT structure, the joint token layout and the checkpoint key rules, so the
torch-free modules of the package (and the forecast) can read them.

Key declarations:
- `SAMPLE_SIGMAS`, `PASSES`, `SLOT_TOKENS`
- `DitConfig` (real values are the defaults), `DIT_CONFIG`
- `TokenLayout` (`from_slots`, `with_slotless`, `ref_slots`, `prefix_tokens`,
  `target_tokens`, `encoder_tokens`, `prefix_segments`)
- `dit_state_key`, `dit_state_keys_of`, `dit_block_of`, `dit_device_itemsize`

Notes:
- Turbo only: the sigmas are a constant, there is no base-model rule.
- The checkpoints carry no config file (the Comfy single file and the GGUFs),
  so `DitConfig` is a constant here and the file header is CHECKED against it
  (`dit.require_dit_file`). The check reads names and shapes, never
  `general.architecture`, which differs between exports.
- Values from `Qwen/Qwen-Image-2.1-Turbo` `transformer/config.json` and
  `model_index.json`; `transformer_qwenimage21.py` of diffusers 0.42.1 for the
  sequence rules.
- An image the encoder did not see (`references_to_encoder` / `region_to_encoder`
  off) has no slots in the encoder sequence. It still joins the prefix, inserted
  into the encoder's text at a token position with no text run of its own
  (`with_slotless`). WHERE matters (measured on the real weights): appended after
  the whole turn (ComfyUI's mechanical fallback, after `<|im_start|>assistant\n`)
  the Turbo checkpoint answers a blurry blob; inside the user's turn, where the
  trained vision blocks stand, it answers a sharp image. The caller picks the
  position (`service._layout`).
"""

from __future__ import annotations

import re
from collections.abc import Sequence
from dataclasses import dataclass

from ..edit_engine.spec_parts import FLOAT_TOKENS

#: The Turbo schedule: 8 DiT passes, the last sigma is the clean end. The
#: scheduler has shift 1.0 and no dynamic shift, so the values reach Euler as they are.
SAMPLE_SIGMAS = (1.0, 0.978453, 0.95418, 0.926626, 0.89508, 0.845148, 0.704534, 0.414568, 0.0)

#: DiT passes of one run.
PASSES = len(SAMPLE_SIGMAS) - 1

#: Latent tokens one vision slot of the encoder stands for (a 2x2 group).
SLOT_TOKENS = 4

#: The prefix a GGUF export puts before every DiT tensor name.
DIT_KEY_PREFIX = "model.diffusion_model."

#: A state key of a residency block.
_DIT_BLOCK = re.compile(r"^(transformer_blocks\.\d+)\.")

#: `(rows, columns)` of one image in latent tokens.
Grid = tuple[int, int]


@dataclass(frozen=True)
class DitConfig:
    """The DiT structure; the defaults are the real model, a test passes a tiny one.

    `axes_dims_rope` are the rope widths of the frame, height and width axes and
    sum to the head width.

    # Raises
    `ValueError` for a non-positive size or rope axes that do not fit a head.
    """

    in_channels: int = 64
    out_channels: int = 64
    num_layers: int = 32
    attention_head_dim: int = 128
    num_attention_heads: int = 32
    context_in_dim: int = 4096
    mlp_ratio: int = 3
    axes_dims_rope: tuple[int, int, int] = (16, 56, 56)
    eps: float = 1e-6

    def __post_init__(self) -> None:
        sizes = (self.in_channels, self.out_channels, self.num_layers, self.attention_head_dim, self.num_attention_heads, self.context_in_dim, self.mlp_ratio)
        if min(sizes) < 1:
            raise ValueError(f"Qwen Image 2.1 DiT: неположительный размер в конфигурации {self!r}")
        if sum(self.axes_dims_rope) != self.attention_head_dim or any(axis % 2 for axis in self.axes_dims_rope):
            raise ValueError(f"Qwen Image 2.1 DiT: оси rope {self.axes_dims_rope} не складываются в голову {self.attention_head_dim}")

    @property
    def hidden_size(self) -> int:
        """Token width."""
        return self.num_attention_heads * self.attention_head_dim


#: The real model.
DIT_CONFIG = DitConfig()


def _tokens(grid: Grid) -> int:
    return grid[0] * grid[1]


@dataclass(frozen=True)
class TokenLayout:
    """The joint sequence of one prompt: text runs and references in encoder order, the target last.

    `text_runs[i]` text tokens come before `ref_grids[i]`, and the last entry
    after the last reference, so `len(text_runs) == len(ref_grids) + 1`. The
    prefix (everything but the target) is what a KV cache holds. `slotless`
    lists, ascending, the references with no vision slots in the encoder
    sequence (the encoder did not see them, module notes).

    # Raises
    `ValueError` for a mismatched length, a negative run, an empty prefix, a
    grid that is not whole vision slots, or a `slotless` entry that is not an
    ascending, distinct reference index.
    """

    text_runs: tuple[int, ...]
    ref_grids: tuple[Grid, ...]
    target_grid: Grid
    slotless: tuple[int, ...] = ()

    def __post_init__(self) -> None:
        if len(self.text_runs) != len(self.ref_grids) + 1 or min(self.text_runs) < 0:
            raise ValueError(f"Qwen Image 2.1 DiT: неверная раскладка токенов {self!r}")
        for grid in (*self.ref_grids, self.target_grid):
            if min(grid) < 1 or _tokens(grid) % SLOT_TOKENS:
                raise ValueError(f"Qwen Image 2.1 DiT: сетка {grid} не делится на слоты по {SLOT_TOKENS} токена")
        indices = list(self.slotless)
        if any(isinstance(index, bool) or not isinstance(index, int) or not 0 <= index < len(self.ref_grids) for index in indices) or indices != sorted(set(indices)):
            raise ValueError(f"Qwen Image 2.1 DiT: референсы без слотов {self.slotless!r} не возрастающие номера из 0..{len(self.ref_grids) - 1}")
        if self.prefix_tokens == 0:
            raise ValueError("Qwen Image 2.1 DiT: пустой префикс (нет ни текста, ни референсов)")

    @classmethod
    def from_slots(cls, slot_mask: Sequence[bool], *, ref_grids: Sequence[Grid], target_grid: Grid) -> TokenLayout:
        """The layout of an encoder sequence; `slot_mask` is true at its vision slots (the target has none there).

        Reference boundaries come from `ref_grids`, not from runs of true: two
        references without text between them are one run of slots and must
        stay two blocks.

        # Raises
        `ValueError` when the slots do not match `ref_grids`, or from the constructor.
        """
        runs: list[int] = []
        cursor = 0
        for grid in ref_grids:
            start = cursor
            while cursor < len(slot_mask) and not slot_mask[cursor]:
                cursor += 1
            runs.append(cursor - start)
            slots = _tokens(grid) // SLOT_TOKENS
            if not all(slot_mask[cursor:cursor + slots]) or cursor + slots > len(slot_mask):
                raise ValueError(f"Qwen Image 2.1 DiT: слотов зрения в позиции {cursor} меньше, чем {slots} для сетки {grid}")
            cursor += slots
        tail = slot_mask[cursor:]
        if any(tail):
            raise ValueError(f"Qwen Image 2.1 DiT: слотов зрения больше, чем референсов {len(ref_grids)}")
        return cls((*runs, len(tail)), tuple(ref_grids), target_grid)

    def with_slotless(self, grids: Sequence[Grid], *, at: int) -> TokenLayout:
        """This layout with `grids` inserted as references without slots, consecutive and in the given order, before encoder token `at` (module notes).

        `at` counts encoder tokens (text and vision slots, `0..encoder_tokens`) and
        must fall on text or a run boundary, never inside an image's slots. At a
        boundary the grids go before any image already standing there.

        # Raises
        `ValueError` for an `at` out of range or inside an image's slots, or from
        the constructor.
        """
        if not grids:
            return self
        if isinstance(at, bool) or not isinstance(at, int) or not 0 <= at <= self.encoder_tokens:
            raise ValueError(f"Qwen Image 2.1 DiT: позиция вставки {at!r} вне 0..{self.encoder_tokens}")
        cursor = 0
        for index, run in enumerate(self.text_runs):
            # The last run ends the sequence, so `at == encoder_tokens` lands in it.
            if cursor + run >= at or index == len(self.ref_grids):
                before, after = at - cursor, cursor + run - at
                if before < 0 or after < 0:
                    raise ValueError(f"Qwen Image 2.1 DiT: позиция вставки {at} внутри слотов изображения")
                runs = (*self.text_runs[:index], before, *(0 for _ in grids[1:]), after, *self.text_runs[index + 1 :])
                inserted = range(index, index + len(grids))
                moved = tuple(slot if slot < index else slot + len(grids) for slot in self.slotless)
                slotless = tuple(sorted((*moved, *inserted)))
                return TokenLayout(runs, (*self.ref_grids[:index], *grids, *self.ref_grids[index:]), self.target_grid, slotless)
            cursor += run + self.ref_slots(index)
        raise AssertionError("unreachable: the last text run always takes the position")

    def ref_slots(self, index: int) -> int:
        """Vision slots of reference `index` in the encoder sequence: one per `SLOT_TOKENS` latent tokens, 0 for a slotless reference."""
        if index in self.slotless:
            return 0
        return _tokens(self.ref_grids[index]) // SLOT_TOKENS

    @property
    def prefix_tokens(self) -> int:
        """Joint tokens before the target."""
        return sum(self.text_runs) + sum(_tokens(grid) for grid in self.ref_grids)

    @property
    def target_tokens(self) -> int:
        """Target tokens."""
        return _tokens(self.target_grid)

    @property
    def encoder_tokens(self) -> int:
        """Length of the encoder sequence, vision slots included (`ref_slots`)."""
        return sum(self.text_runs) + sum(self.ref_slots(index) for index in range(len(self.ref_grids)))

    def prefix_segments(self) -> tuple[tuple[int, int, bool], ...]:
        """`(start, end, is_text)` of every non-empty run of the prefix: the block-causal structure of attention."""
        segments: list[tuple[int, int, bool]] = []
        position = 0
        for index, run in enumerate(self.text_runs):
            if run:
                segments.append((position, position + run, True))
                position += run
            if index < len(self.ref_grids):
                segments.append((position, position + _tokens(self.ref_grids[index]), False))
                position += _tokens(self.ref_grids[index])
        return tuple(segments)


def dit_state_key(file_key: str) -> str:
    """The state key of a DiT file tensor: `DIT_KEY_PREFIX` removed where the export carries it."""
    return file_key.removeprefix(DIT_KEY_PREFIX)


def dit_state_keys_of(file_key: str) -> tuple[str, ...]:
    """`ComponentSpec.state_keys_of` of the DiT: every file tensor is one state entry."""
    return (dit_state_key(file_key),)


def dit_block_of(state_key: str) -> str | None:
    """The residency block of a DiT state key (`None` = the embedders, the shared modulation, the final layer)."""
    match = _DIT_BLOCK.match(state_key)
    return match.group(1) if match else None


def dit_device_itemsize(file_key: str, dtype_token: str) -> int | None:
    """`ComponentSpec.device_itemsize` of the DiT: plain floats run bf16 (2), quantized rows stay as stored."""
    return 2 if dtype_token in FLOAT_TOKENS else None
