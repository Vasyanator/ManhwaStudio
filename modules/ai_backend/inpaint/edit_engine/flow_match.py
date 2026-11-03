"""
File: modules/ai_backend/inpaint/edit_engine/flow_match.py

Purpose:
Plain Euler flow matching for the models that sample `x += (next - s) * v`
over a list of sigmas (Fibo, Qwen). A model supplies its forward and its
schedule data; the loop holds no per-model math. FLUX.3 klein is a flow map and
keeps its own sampler (`flux3_klein/sampling.py`).

Key declarations:
- `StepCallback` - `(done_steps, total_steps) -> None`
- `time_shift_sigmas()` - `linspace(1, 1/N, N)` under the exponential shift, then 0
- `euler_flow_match()` - the loop

Notes:
Importing this file does not import torch; `euler_flow_match` imports it when
called. `time_shift_sigmas` needs no torch at all.
"""

from __future__ import annotations

import logging
import math
from collections.abc import Callable, Sequence
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from torch import Tensor

log = logging.getLogger(__name__)

#: `step_callback(done_steps, total_steps)`, called after every Euler step.
#: An exception it raises propagates and stops the loop (cancellation).
StepCallback = Callable[[int, int], None]


def time_shift_sigmas(steps: int, mu: float) -> tuple[float, ...]:
    """The `steps + 1` sigmas `t -> e^mu / (e^mu + (1/t - 1))` of `linspace(1, 1/steps, steps)`, then exactly 0.

    This is diffusers' exponential `time_shift` at exponent 1, the form Fibo's
    scheduler config selects. Choosing `mu` stays with the model. The first
    sigma is exactly 1.

    # Raises
    `ValueError` for `steps < 1` or a non-finite `mu`.
    """
    if isinstance(steps, bool) or not isinstance(steps, int) or steps < 1:
        raise ValueError(f"time_shift_sigmas: steps={steps!r} должно быть целым >= 1")
    if not math.isfinite(mu):
        raise ValueError(f"time_shift_sigmas: mu={mu!r} должно быть конечным числом")
    shift = math.exp(mu)
    # `steps / remaining - 1` is `1/t - 1` for `t = remaining / steps`; it is exactly 0 at the first step.
    sigmas = [shift / (shift + (steps / remaining - 1.0)) for remaining in range(steps, 0, -1)]
    return (*sigmas, 0.0)


def _require_sigmas(sigmas: Sequence[float]) -> None:
    """Refuse a list that cannot drive the loop: fewer than two points, not strictly decreasing, or not ending at 0.

    # Raises
    `ValueError` naming `sigmas`. The comparison form also refuses a NaN.
    """
    if len(sigmas) < 2:
        raise ValueError(f"euler_flow_match: sigmas должны содержать >= 2 точек, получено {list(sigmas)!r}")
    if sigmas[-1] != 0:
        raise ValueError(f"euler_flow_match: sigmas должны заканчиваться нулём, получено {list(sigmas)!r}")
    if not all(current > following for current, following in zip(sigmas, sigmas[1:])):
        raise ValueError(f"euler_flow_match: sigmas должны строго убывать, получено {list(sigmas)!r}")


def euler_flow_match(model_step: Callable[[Tensor, float, int], Tensor], x: Tensor, sigmas: Sequence[float], *, step_callback: StepCallback | None) -> Tensor:
    """Integrate `x += (next - s) * v` over `sigmas` and return the result; `x` itself is left unchanged.

    `model_step(x, sigma, index)` answers the velocity of `x` at `sigmas[index]`
    (sigma in `[0, 1]`, the model scales it itself), with `x`'s shape. It owns
    the forward's dtype, autocast included: the latents stay float32 between
    steps and it casts them on the way in. The velocity is widened to float32
    before the step is scaled, so a bf16 model loses nothing to `dt * v`.
    The loop runs under `torch.inference_mode()`. `step_callback` follows every
    step.

    # Raises
    `ValueError` for `x` that is not float32, for `sigmas` that are not strictly
    decreasing to 0 with at least two points, and for a velocity of another
    shape; whatever `model_step` or `step_callback` raises.
    """
    import torch

    if x.dtype != torch.float32:
        raise ValueError(f"euler_flow_match: x должен быть float32, а не {x.dtype}")
    _require_sigmas(sigmas)
    total = len(sigmas) - 1
    log.debug("Flow matching Euler: %d шагов, форма %s", total, tuple(x.shape))
    with torch.inference_mode():
        for index in range(total):
            sigma = float(sigmas[index])
            velocity = model_step(x, sigma, index)
            if velocity.shape != x.shape:
                raise ValueError(f"euler_flow_match: шаг {index}: скорость формы {tuple(velocity.shape)} вместо {tuple(x.shape)}")
            x = x + (float(sigmas[index + 1]) - sigma) * velocity.to(dtype=torch.float32)
            if step_callback is not None:
                step_callback(index + 1, total)
    return x
