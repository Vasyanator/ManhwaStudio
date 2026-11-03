"""
File: modules/ai_backend/inpaint/qwen_image21/kv_cache.py

Purpose:
The prefix KV cache of the DiT: the K and V of every text and reference token,
per block, written on the first pass of a run and read by the later ones,
which then recompute the target tokens only.

Key declarations:
- `kv_host_bytes(prefix_tokens, *, blocks, dim)`: the size of a full store
- `KvStore`: host tensors, one block's K/V reach the device inside its own forward

Notes:
- The cache is valid because text and references modulate from `t = 0` and
  never attend to the target, so their activations do not depend on the step.
- It lives on the host, never on the device: K/V are needed only during their
  own block, so `read` moves one pair at a time, between that block's residency
  hooks. A store belongs to one run of the denoise phase (the phase function
  builds it, so a degrade retry rebuilds it). The forecast sees it as
  `PhaseWork.extra_host_bytes = kv_host_bytes(...)` of that phase only.
- Torch-free at import: `kv_host_bytes` serves the forecast, and the store uses
  tensor methods alone.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from torch import Tensor

#: K and V.
_TENSORS_PER_TOKEN = 2

#: Bytes per element of the run's bf16 tensors.
_ITEM_BYTES = 2


def kv_host_bytes(prefix_tokens: int, *, blocks: int, dim: int) -> int:
    """Bytes of a full `KvStore` in the run dtype: `dim` is the token width (heads x head width).

    # Raises
    `ValueError` for a negative token count.
    """
    if prefix_tokens < 0:
        raise ValueError(f"Qwen Image 2.1 KV: отрицательное число токенов ({prefix_tokens})")
    return _TENSORS_PER_TOKEN * blocks * prefix_tokens * dim * _ITEM_BYTES


class KvStore:
    """The K and V of `blocks` blocks, `(B, heads, prefix tokens, head width)` each, on the host.

    `write` and `read` run on the DiT's thread, one block at a time.
    """

    def __init__(self, blocks: int) -> None:
        self._pairs: list[tuple[Tensor, Tensor] | None] = [None] * blocks

    def write(self, block: int, k: Tensor, v: Tensor) -> None:
        """Keep a host copy of `block`'s K and V (detached, same dtype); a later write replaces it.

        # Raises
        `IndexError` for a block out of range, `ValueError` for different shapes.
        """
        if k.shape != v.shape:
            raise ValueError(f"Qwen Image 2.1 KV: блок {block}: формы K {tuple(k.shape)} и V {tuple(v.shape)} различаются")
        self._pairs[block] = (k.detach().to("cpu"), v.detach().to("cpu"))

    def read(self, block: int, device: Any) -> tuple[Tensor, Tensor]:
        """`block`'s K and V on `device`; the stored pair stays on the host.

        # Raises
        `IndexError` for a block out of range, `RuntimeError` for a block never written.
        """
        pair = self._pairs[block]
        if pair is None:
            raise RuntimeError(f"Qwen Image 2.1 KV: блок {block} не записан (кэш читается только после первого прохода)")
        k, v = pair
        return k.to(device), v.to(device)
