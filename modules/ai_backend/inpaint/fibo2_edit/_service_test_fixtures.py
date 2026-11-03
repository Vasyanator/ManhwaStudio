"""
File: modules/ai_backend/inpaint/fibo2_edit/_service_test_fixtures.py

Purpose:
Shared harness of the `Fibo2EditService` tests: a tiny package on disk whose weight
files are REAL safetensors of tiny stand-in modules, the real residency arbiter and
the real `LargeModelManager` over fake budget probes, and stubs at the model seams,
so the real service, manager mechanics and flow-match loop run on tiny CPU tensors.

Key declarations:
- `ServiceRig`: package, manager, service, stub registry, failure switches;
- `StubDit`, `StubAe`, `StubVlEncoder`, `StubTextEncoder`: the stand-ins, with
  state keys shaped like the real checkpoints of each build, so the spec's block
  rules and key maps apply;
- `Recorder`, `FakeProbes`: `edit_engine/_service_test_fixtures.py`.

Notes:
Test-only. No weights, no GPU: the run device is `cpu`. Every file goes to a
temporary directory the rig removes. Stubs are installed on the DEFINING modules
(`dit.build_dit_meta`, `large_model.require_dit`, `large_model._dit_layout`,
`flux2_autoencoder.build_autoencoder_meta`,
`qwen3vl_encoder.build_meta`, `text_encoder.load_processor`, `prepare_batch`,
`encode`) and on the service's patch points.
"""

from __future__ import annotations

import json
import tempfile
import unittest
from contextlib import ExitStack
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

import torch
from PIL import Image
from torch import nn

from ...runtime import qwen3vl_encoder
from ...runtime.large_models.cost_tables import load_tables
from ...runtime.large_models.manager import LargeModelManager, MemoryLimitsStore
from ...runtime.residency.arbiter import ResidencyArbiter
from ..edit_engine import flux2_autoencoder as autoencoder
from ..edit_engine._service_test_fixtures import FakeProbes, Recorder as Recorder
from ..edit_engine._service_test_fixtures import save_tensors as _save
from ..edit_engine.formats import DitFile
from . import dit, large_model, service, text_encoder
from .params import Fibo2Options, Fibo2Request

#: Width of a stand-in latent token.
CHANNELS = 8

#: Length the stub encoder reports, image tokens included.
TEXT_LEN = 12

#: Frame of a default request: the smallest the region rule takes.
SIZE = 128


class StubDit(nn.Module):
    """Zero velocity, every call recorded on `rig.dit_calls`; `rig.dit_failures` raise one per forward. One non-block linear + two main blocks."""

    def __init__(self, rig: ServiceRig) -> None:
        super().__init__()
        self.rig = rig
        self.x_embedder = nn.Linear(4, 4, bias=False)
        self.layers = nn.ModuleList([nn.Linear(4, 4, bias=False) for _ in range(2)])
        self.config = SimpleNamespace(in_channels=CHANNELS, image_plane=513, reference_plane=lambda index: 514 + index)

    def forward(self, x: torch.Tensor, *, refs: torch.Tensor, bundles: Any, image_ids: torch.Tensor, ref_ids: torch.Tensor, sigma: torch.Tensor) -> torch.Tensor:
        if self.x_embedder.weight.device.type == "meta":
            raise AssertionError("the DiT ran without its weights")
        self.rig.dit_calls.append({"x": x, "refs": refs, "bundles": bundles, "image_ids": image_ids, "ref_ids": ref_ids, "sigma": float(sigma)})
        if self.rig.dit_failures:
            raise self.rig.dit_failures.pop()
        return torch.zeros_like(x).to(torch.bfloat16)


class StubAe(nn.Module):
    """Encodes to zero tokens and records the image, decodes to a grey image; one real parameter."""

    def __init__(self) -> None:
        super().__init__()
        self.config = autoencoder.AeConfig()
        self.proj = nn.Linear(2, 2, bias=False)
        self.encoded: list[torch.Tensor] = []

    def encode(self, image: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        if self.proj.weight.device.type == "meta":
            raise AssertionError("the AE ran without its weights")
        self.encoded.append(image)
        h, w = image.shape[1] // 16, image.shape[2] // 16
        return torch.zeros(h * w, CHANNELS), autoencoder.latent_ids(h, w)

    def decode(self, tokens: torch.Tensor, ids: torch.Tensor) -> torch.Tensor:
        h, w = int(ids[:, 1].max()) + 1, int(ids[:, 2].max()) + 1
        return torch.zeros(3, 16 * h, 16 * w)


class _Language(nn.Module):
    def __init__(self) -> None:
        super().__init__()
        self.embed_tokens = nn.Linear(4, 4, bias=False)
        self.layers = nn.ModuleList([nn.Linear(4, 4, bias=False) for _ in range(2)])


class StubVlEncoder(nn.Module):
    """`Qwen3VLModel` key layout: `language_model.*`, `visual.*`."""

    def __init__(self) -> None:
        super().__init__()
        self.language_model = _Language()
        self.visual = nn.Linear(4, 4, bias=False)


class StubTextEncoder(_Language):
    """`Qwen3VLTextModel` key layout (`EncoderBuild.TEXT`): `embed_tokens`, `layers.*`, no tower."""


def write_package(root: Path, *, dit_ids: tuple[str, ...]) -> dict[str, Path]:
    """A tiny package under `root`; returns the DiT file of each id. Every id is safetensors: the header check is stubbed."""
    tensors = {"x_embedder.weight": torch.ones(4, 4), "layers.0.weight": torch.ones(4, 4), "layers.1.weight": torch.ones(4, 4)}
    files = {format_id: root / "diffusion_models" / f"{format_id}.safetensors" for format_id in dit_ids}
    for path in files.values():
        _save(path, tensors)
    _save(root / "vae" / "flux2-vae.safetensors", {"proj.weight": torch.ones(2, 2)})
    encoder = {
        "model.language_model.embed_tokens.weight": torch.ones(4, 4),
        "model.language_model.layers.0.weight": torch.ones(4, 4),
        "model.language_model.layers.1.weight": torch.ones(4, 4),
        "model.visual.weight": torch.ones(4, 4),
    }
    directory = root / "text_encoder"
    shard = "model-00001-of-00001.safetensors"
    _save(directory / shard, encoder)
    (directory / "model.safetensors.index.json").write_text(json.dumps({"weight_map": {key: shard for key in encoder}}), encoding="utf-8")
    return files


class ServiceRig:
    """A `Fibo2EditService` over the real arbiter + `LargeModelManager` (fake probes, CPU transport) and stubbed models.

    `dits` / `aes` / `encoders` list every stand-in a meta build created; `fail_ae_build`
    makes the AE build raise (a failed LOAD), `bad_dit_header` the header check;
    `dit_calls` records every forward, `dit_failures` is raised from the next ones;
    `batches` records `prepare_batch`'s `(instruction, image)` (`image` `None` with
    the region off the tower), `encodes` every encoder run, `encoder_builds` the
    `EncoderBuild` of every encoder meta build. The DiT header check and layout are stubbed: `test_large_model` tests them.
    """

    def __init__(self, test: unittest.TestCase, *, dit_ids: tuple[str, ...] = ("bf16", "q4_k_m")) -> None:
        stack = ExitStack()
        test.addCleanup(stack.close)
        self.root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="fibo2_service_")))
        self.dit_files = write_package(self.root, dit_ids=dit_ids)
        self.dits: list[StubDit] = []
        self.aes: list[StubAe] = []
        self.encoders: list[nn.Module] = []
        self.fail_ae_build = False
        self.bad_dit_header = False
        self.dit_calls: list[dict[str, Any]] = []
        self.dit_failures: list[BaseException] = []
        self.batches: list[tuple[str, Image.Image | None]] = []
        self.encodes: list[Any] = []
        self.encoder_builds: list[qwen3vl_encoder.EncoderBuild] = []
        self.probes = FakeProbes()
        self.arbiter = ResidencyArbiter(self.probes, admission_wait_s=0.0)
        self.manager = LargeModelManager(self.arbiter, limits_store=MemoryLimitsStore(), tables=load_tables("generic"), probes=self.probes, device_class=lambda device: "test_class", host_device=lambda device: False)
        self.service = service.Fibo2EditService(self.manager)
        rig = self

        def require_dit(source: DitFile) -> None:
            if rig.bad_dit_header:
                raise ValueError(f"формат «{source.id}» (поле «format»): не та модель")

        def build_dit_meta(spans: Any, *, source: Path, format_id: str) -> StubDit:
            with torch.device("meta"):
                model = StubDit(rig)
            rig.dits.append(model)
            return model

        def build_autoencoder_meta(config: Any = None) -> StubAe:
            if rig.fail_ae_build:
                raise ValueError("bad autoencoder")
            with torch.device("meta"):
                ae = StubAe()
            rig.aes.append(ae)
            return ae

        def build_meta(directory: Path, *, build: qwen3vl_encoder.EncoderBuild, keep_layers: int, owner: str) -> nn.Module:
            rig.encoder_builds.append(build)
            with torch.device("meta"):
                model: nn.Module = StubTextEncoder() if build is qwen3vl_encoder.EncoderBuild.TEXT else StubVlEncoder()
            rig.encoders.append(model)
            return model

        def prepare_batch(processor: Any, instruction: str, image: Image.Image | None) -> Any:
            rig.batches.append((instruction, image))
            return "batch"

        def encode(model: Any, batch: Any, device: Any) -> text_encoder.EncodedBundles:
            rig.encodes.append(device)
            return text_encoder.EncodedBundles(tuple(torch.zeros(TEXT_LEN, 6, dtype=torch.bfloat16) for _ in range(6)), TEXT_LEN)

        for owner, name, stub in (
            (dit, "build_dit_meta", build_dit_meta),
            (large_model, "require_dit", require_dit),
            (large_model, "_dit_layout", lambda source: SimpleNamespace(spans=())),
            (autoencoder, "build_autoencoder_meta", build_autoencoder_meta),
            (qwen3vl_encoder, "build_meta", build_meta),
            (text_encoder, "load_processor", lambda directory: object()),
            (text_encoder, "prepare_batch", prepare_batch),
            (text_encoder, "encode", encode),
            (service, "_clear_torch_cache", lambda: None),
            (service, "_resolve_selected_backend_device", lambda _fallback: "cpu"),
        ):
            stack.enter_context(patch.object(owner, name, stub))

    def options(self, format_id: str = "bf16", **overrides: Any) -> Fibo2Options:
        """Options over the rig's package, `format_id` selected, every DiT file offered."""
        formats = tuple(DitFile(name, path) for name, path in self.dit_files.items())
        variant = next(source for source in formats if source.id == format_id)
        return replace(Fibo2Options(model_root=self.root, variant=variant, dit_formats=formats), **overrides)

    def params(self, **overrides: Any) -> dict[str, Any]:
        """Wire `params` over the rig's package."""
        return {
            "source_root": str(self.root),
            "dit_formats": [{"id": name, "path": str(path)} for name, path in self.dit_files.items()],
            "format": "bf16",
            "prompt": "a red door",
            **overrides,
        }

    def holdings(self) -> tuple[int, int, int]:
        """(resident, in use, loading) counts of the large pool's holdings."""
        from ...runtime.residency.holdings import Pool

        counters = self.arbiter.pool_counters(Pool.LARGE)
        return counters["resident"], counters["in_use"], counters["loading"]


def request(*, seed: int = 7, value: int = 120, instruction: str = "a red door", size: int = SIZE) -> Fibo2Request:
    """A flat request; `value` changes the pixels, so the encode key."""
    return Fibo2Request(instruction=instruction, image=Image.new("RGB", (size, size), (value, value, value)), seed=seed)
