"""
File: modules/ai_backend/inpaint/edit_engine/_service_test_fixtures.py

Purpose:
What the model harnesses of the VL services share, so a model's rig holds only its
stand-ins and its package: the budget probes, the observer recorder and the
safetensors writer.

Key declarations:
- `FakeProbes`, `Recorder`, `save_tensors`, `HUGE`

Notes:
Test-only. FLUX.3's harness keeps its own copies, which its goldens pin.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

import torch
from safetensors.torch import save_file

from ...runtime.memory_budget import DeviceBudget, HostBudget
from .phases import Phase

#: A budget nothing reaches.
HUGE = 1 << 44


class FakeProbes:
    """Budget probes with settable figures (bytes)."""

    def __init__(self) -> None:
        self.device_total = HUGE
        self.host_available = HUGE

    def host(self) -> HostBudget:
        return HostBudget(total=HUGE, available=self.host_available, cgroup_limit=None, cgroup_used=None, rss_anon=1 << 20, rss_shmem=0, reserve=0)

    def device(self, device: str) -> DeviceBudget:
        return DeviceBudget(device=device, total=self.device_total, free=self.device_total, torch_allocated=0, torch_reserved=0, non_torch=0, reserve=0, cap=None)


class Recorder:
    """A `PhaseObserver` that records `(phase, event, info)`."""

    def __init__(self) -> None:
        self.events: list[tuple[Phase, str, dict[str, Any]]] = []

    def __call__(self, phase: Phase, event: str, info: Mapping[str, Any]) -> None:
        self.events.append((phase, event, dict(info)))

    def begins(self) -> list[Phase]:
        """The phases in begin order."""
        return [phase for phase, event, _info in self.events if event == "begin"]

    def begin(self, phase: Phase) -> dict[str, Any]:
        """The `begin` info of `phase`."""
        return next(info for p, e, info in self.events if p is phase and e == "begin")


def save_tensors(path: Path, tensors: Mapping[str, torch.Tensor]) -> None:
    """Write `tensors` as a safetensors file at `path`, parents created."""
    path.parent.mkdir(parents=True, exist_ok=True)
    save_file({key: value.contiguous() for key, value in tensors.items()}, str(path))
