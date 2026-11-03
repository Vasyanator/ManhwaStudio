"""
File: modules/ai_backend/inpaint/qwen_image21/_service_test_fixtures.py

Purpose:
Shared harness of the `Qwen21EditService` tests: a tiny package on disk whose weight
files are REAL safetensors of tiny stand-in modules, the real residency arbiter and
the real `LargeModelManager` over fake budget probes, and stubs at the model seams,
so the real service, manager mechanics and flow-match loop run on tiny CPU tensors.

Key declarations:
- `ServiceRig`: package, manager, service, stub registry, failure switches;
- `StubDit`, `StubVae`, `StubVlEncoder`: the stand-ins, with state keys shaped like
  the real checkpoints, so the spec's block rules and key maps apply.

Notes:
Test-only. No weights, no GPU: the run device is `cpu`. Every file goes to a
temporary directory the rig removes. Stubs are installed on the DEFINING modules
(`dit.build_dit_meta`, `large_model.require_dit`, `vae.build_vae_meta`,
`vae.read_vae_config`, `qwen3vl_encoder.build_meta`, `text_encoder.load_processor`,
`prepare_batch`, `encode`) and on the service's patch points.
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
from ..edit_engine._service_test_fixtures import FakeProbes, Recorder as Recorder
from ..edit_engine._service_test_fixtures import save_tensors as _save
from ..edit_engine.formats import DitFile
from . import dit, large_model, service, text_encoder, vae
from .config import SLOT_TOKENS, TokenLayout
from .params import Qwen21Options, Qwen21Request

#: Width of a stand-in latent token.
CHANNELS = 8

#: Text tokens the stub encoder reports before the first image's slots.
TEXT_RUN = 3

#: Where the stub encoder's `user_span` starts: inside its leading text run.
USER_START = 1

#: Width of a stand-in encoder token.
TEXT_WIDTH = 6

#: Frame of a default request: the smallest the region rule takes.
SIZE = 128


class StubDit(nn.Module):
    """Zero velocity, every call recorded on `rig.dit_calls`; `rig.dit_failures` raise one per forward. Writes to and reads from a real `KvStore`, so a read before a write fails as it would."""

    def __init__(self, rig: ServiceRig) -> None:
        super().__init__()
        self.rig = rig
        self.img_in = nn.Linear(4, 4, bias=False)
        self.transformer_blocks = nn.ModuleList([nn.Linear(4, 4, bias=False) for _ in range(2)])
        self.config = SimpleNamespace(num_layers=2, in_channels=CHANNELS)

    def forward(self, target: torch.Tensor, *, text: torch.Tensor, refs: list[torch.Tensor], layout: TokenLayout, sigma: torch.Tensor, kv: Any, writing: bool) -> torch.Tensor:
        if self.img_in.weight.device.type == "meta":
            raise AssertionError("the DiT ran without its weights")
        self.rig.dit_calls.append({"x": target, "text": text, "refs": refs, "layout": layout, "sigma": sigma, "kv": kv, "writing": writing})
        if self.rig.dit_failures:
            raise self.rig.dit_failures.pop()
        if kv is not None:
            for block in range(self.config.num_layers):
                if writing:
                    kv.write(block, torch.zeros(1), torch.zeros(1))
                else:
                    kv.read(block, target.device)
        return torch.zeros_like(target).to(torch.bfloat16)


class StubVae(nn.Module):
    """Encodes each image to zero latents and records it, decodes to a grey image; one real parameter."""

    def __init__(self) -> None:
        super().__init__()
        self.proj = nn.Linear(2, 2, bias=False)
        self.encoded: list[torch.Tensor] = []
        self.decoded: list[torch.Tensor] = []

    def encode(self, image: torch.Tensor) -> torch.Tensor:
        if self.proj.weight.device.type == "meta":
            raise AssertionError("the VAE ran without its weights")
        self.encoded.append(image)
        return torch.zeros(CHANNELS, image.shape[1] // 16, image.shape[2] // 16)

    def decode(self, latents: torch.Tensor) -> torch.Tensor:
        self.decoded.append(latents)
        return torch.zeros(3, 16 * latents.shape[1], 16 * latents.shape[2])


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
    tensors = {"img_in.weight": torch.ones(4, 4), "transformer_blocks.0.weight": torch.ones(4, 4), "transformer_blocks.1.weight": torch.ones(4, 4)}
    files = {format_id: root / "diffusion_models" / f"{format_id}.safetensors" for format_id in dit_ids}
    for path in files.values():
        _save(path, tensors)
    _save(root / "vae" / "diffusion_pytorch_model.safetensors", {"proj.weight": torch.ones(2, 2)})
    (root / "vae" / "config.json").write_text("{}", encoding="utf-8")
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
    """A `Qwen21EditService` over the real arbiter + `LargeModelManager` (fake probes, CPU transport) and stubbed models.

    `dits` / `vaes` / `encoders` list every stand-in a meta build created; `fail_ae_build`
    makes the VAE build raise (a failed LOAD), `bad_dit_header` the header check;
    `dit_calls` records every forward, `dit_failures` is raised from the next ones;
    `batches` records `prepare_batch`'s `(instruction, images)` (the images the encoder
    sees), `encodes` every encoder run, `encoder_builds` the `EncoderBuild` of every
    encoder meta build. The DiT header check is stubbed: `test_large_model` tests it.
    """

    def __init__(self, test: unittest.TestCase, *, dit_ids: tuple[str, ...] = ("bf16", "q4_k_m")) -> None:
        stack = ExitStack()
        test.addCleanup(stack.close)
        self.root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="qwen21_service_")))
        self.dit_files = write_package(self.root, dit_ids=dit_ids)
        self.dits: list[StubDit] = []
        self.vaes: list[StubVae] = []
        self.encoders: list[nn.Module] = []
        self.fail_ae_build = False
        self.bad_dit_header = False
        self.dit_calls: list[dict[str, Any]] = []
        self.dit_failures: list[BaseException] = []
        self.batches: list[tuple[str, tuple[Image.Image, ...]]] = []
        self.encodes: list[Any] = []
        self.encoder_builds: list[qwen3vl_encoder.EncoderBuild] = []
        self.probes = FakeProbes()
        self.arbiter = ResidencyArbiter(self.probes, admission_wait_s=0.0)
        self.manager = LargeModelManager(self.arbiter, limits_store=MemoryLimitsStore(), tables=load_tables("generic"), probes=self.probes, device_class=lambda device: "test_class", host_device=lambda device: False)
        self.service = service.Qwen21EditService(self.manager)
        rig = self

        def require_dit(source: DitFile) -> None:
            if rig.bad_dit_header:
                raise ValueError(f"формат «{source.id}» (поле «format»): не та модель")

        def build_dit_meta(path: Path, *, format_id: str, config: Any = None) -> StubDit:
            with torch.device("meta"):
                model = StubDit(rig)
            rig.dits.append(model)
            return model

        def build_vae_meta(config: Any) -> StubVae:
            if rig.fail_ae_build:
                raise ValueError("bad autoencoder")
            with torch.device("meta"):
                ae = StubVae()
            rig.vaes.append(ae)
            return ae

        def build_meta(directory: Path, *, build: qwen3vl_encoder.EncoderBuild, keep_layers: int, owner: str) -> nn.Module:
            rig.encoder_builds.append(build)
            with torch.device("meta"):
                model: nn.Module = StubTextEncoder() if build is qwen3vl_encoder.EncoderBuild.TEXT else StubVlEncoder()
            rig.encoders.append(model)
            return model

        def prepare_batch(processor: Any, instruction: str, images: Any) -> Any:
            rig.batches.append((instruction, tuple(images)))
            return tuple(images)

        def encode(model: Any, batch: Any, device: Any) -> text_encoder.EncodedPrompt:
            rig.encodes.append(device)
            mask = [False] * TEXT_RUN
            for image in batch:
                mask += [True] * ((image.width // 16) * (image.height // 16) // SLOT_TOKENS)
            # The user's content starts after one head token and runs to the end, slots included.
            return text_encoder.EncodedPrompt(torch.zeros(1, len(mask), TEXT_WIDTH, dtype=torch.bfloat16), tuple(mask), (USER_START, len(mask)))

        for owner, name, stub in (
            (dit, "build_dit_meta", build_dit_meta),
            (large_model, "require_dit", require_dit),
            (vae, "build_vae_meta", build_vae_meta),
            (vae, "read_vae_config", lambda path: object()),
            (qwen3vl_encoder, "build_meta", build_meta),
            (text_encoder, "load_processor", lambda directory: object()),
            (text_encoder, "prepare_batch", prepare_batch),
            (text_encoder, "encode", encode),
            (service, "_clear_torch_cache", lambda: None),
            (service, "_resolve_selected_backend_device", lambda _fallback: "cpu"),
        ):
            stack.enter_context(patch.object(owner, name, stub))

    def options(self, format_id: str = "bf16", **overrides: Any) -> Qwen21Options:
        """Options over the rig's package, `format_id` selected, every DiT file offered."""
        formats = tuple(DitFile(name, path) for name, path in self.dit_files.items())
        variant = next(source for source in formats if source.id == format_id)
        return replace(Qwen21Options(model_root=self.root, variant=variant, dit_formats=formats), **overrides)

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


def request(*, seed: int = 7, value: int = 120, instruction: str = "a red door", size: int = SIZE, references: tuple[Image.Image, ...] = ()) -> Qwen21Request:
    """A flat request; `value` changes the pixels, so the encode key."""
    return Qwen21Request(instruction=instruction, image=Image.new("RGB", (size, size), (value, value, value)), seed=seed, references=references)
