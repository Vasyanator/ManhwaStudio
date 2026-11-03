"""
File: modules/ai_backend/inpaint/qwen_image21/test_dit.py

Purpose:
`dit.py` against recorded diffusers outputs and the real residency hooks:
- conformance with `fixtures/qwen_dit_conformance.json` (diffusers 0.42.1, tiny
  seeded model, rope axes (4, 6, 6)): `kv_cache_on` (2 passes, the stored K/V)
  and `kv_cache_off`;
- a cached pass equals a recomputation of the prefix;
- the block-causal rule, against a dense mask, with two references;
- a reference without slots (`TokenLayout.with_slotless`) equals the same reference
  slotted at that position;
- a run under the real `apply_block_residency`, HOST and DISK: one hook pair per
  block per pass, K/V touched inside that pair, the output of a resident model;
- the GGUF twin: a tiny file with `model.diffusion_model.` names through
  `swap_gguf_modules`, equal to its bf16 twin, resident and hooked;
- the header checks over the recorded real headers (`fixtures/qwen_headers.json`).

Notes:
CPU only, float32 in the conformance cases as the fixture was recorded. Files go
to a temporary directory the test removes. The fixture stores diffusers keys:
`gate_layer` + `proj` become `gate_up` (gate rows first) here, and only here.
An absent conformance fixture skips its class.
"""

from __future__ import annotations

import base64
import json
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

import numpy as np
import torch
import torch.nn.functional as F
from gguf import GGMLQuantizationType, quants
from safetensors.torch import save_file

from ...runtime._gguf_test_fixtures import FixtureTensor, write_gguf
from ...runtime.gguf_layers import GgufLinear, dequantize
from ...runtime.large_models import _mechanics_test_fixtures as fx
from ...runtime.large_models.hooks import apply_block_residency
from ...runtime.large_models.inventory import build_inventory
from ...runtime.large_models.ledger import Ledger
from ...runtime.large_models.loader import load_component
from ...runtime.large_models.spec import ComponentSpec, ExecDevice, Role
from ...runtime.large_models.tiers import ComponentPlan, Tier
from ...runtime.safetensors_stream import TensorSpan
from ..edit_engine import gguf_dit
from .config import DIT_CONFIG, DIT_KEY_PREFIX, DitConfig, TokenLayout, dit_block_of, dit_device_itemsize, dit_state_keys_of
from .dit import Modulation, QwenImage21Dit, _prefix_mask, _token_modulation, build_dit_meta, convert_dit_tensor, dit_expected_shapes, model_timestep, require_dit_file, require_dit_spans, rope_positions
from .kv_cache import KvStore

Q = GGMLQuantizationType

FIXTURES = Path(__file__).resolve().parent / "fixtures"
CONFORMANCE_FILE = FIXTURES / "qwen_dit_conformance.json"
HEADERS_FILE = FIXTURES / "qwen_headers.json"

#: Largest absolute difference from the recorded floats (float32, |velocity| up to 2.5). Not 0: the
#: fixture was recorded on another torch build and the sinusoidal embedding amplifies CPU-path
#: rounding (measured here: 4e-6 on AVX2 / AVX-512, 2e-6 with `ATEN_CPU_CAPABILITY=default`, the
#: stored K/V 1e-6). A wrong `eps` of 1e-5 on one norm misses by 5e-5.
CONFORMANCE_TOLERANCE = 1e-5

#: Tiny model of the mechanics tests: every linear row is whole 32-blocks, so all can be quantized.
TINY = DitConfig(in_channels=32, out_channels=32, num_layers=3, attention_head_dim=16, num_attention_heads=2, context_in_dim=32, axes_dims_rope=(4, 6, 6))

#: One reference of 4x6 tokens at 3 + 5 text tokens around its slots, target of the same grid.
LAYOUT = TokenLayout.from_slots([False] * 3 + [True] * 6 + [False] * 5, ref_grids=[(4, 6)], target_grid=(4, 6))

#: Quantized types of the tiny GGUF, cycled.
_CYCLE = (Q.Q8_0, Q.Q4_0, Q.Q5_0)

#: DiT passes in the mechanics tests: the writing one and two cached ones.
_PASSES = 3


def _tensor(value: Mapping[str, Any]) -> torch.Tensor:
    """A fixture float tensor."""
    raw = np.frombuffer(base64.b64decode(value["b64_f32le"]), dtype="<f4").copy()
    return torch.from_numpy(raw).reshape(value["shape"])


def _fixture_config(config: Mapping[str, Any]) -> DitConfig:
    return DitConfig(
        in_channels=config["in_channels"],
        out_channels=config["out_channels"],
        num_layers=config["num_layers"],
        attention_head_dim=config["attention_head_dim"],
        num_attention_heads=config["num_attention_heads"],
        context_in_dim=config["context_in_dim"],
        mlp_ratio=config["mlp_ratio"],
        axes_dims_rope=tuple(config["axes_dims_rope"]),
        eps=config["eps"],
    )


def _comfy_state(state: Mapping[str, torch.Tensor]) -> dict[str, torch.Tensor]:
    """Diffusers keys -> the port's: `gate_layer` + `proj` become one `gate_up`, gate rows first."""
    converted: dict[str, torch.Tensor] = {}
    for key, value in state.items():
        if key.endswith(".img_mlp.gate_layer.weight"):
            converted[key.replace(".gate_layer.", ".gate_up.")] = torch.cat([value, state[key.replace(".gate_layer.", ".proj.")]], dim=0)
        elif not key.endswith(".img_mlp.proj.weight"):
            converted[key] = value
    return converted


def _tiny_state(config: DitConfig, seed: int) -> dict[str, torch.Tensor]:
    """A seeded state of the DiT of `config` (float32); zero-centred and gated paths get noise too."""
    generator = torch.Generator().manual_seed(seed)
    shapes, _ = dit_expected_shapes(config)
    return {key: torch.randn(shape, generator=generator) * 0.2 + (1.0 if key.endswith(("norm_q.weight", "norm_k.weight")) else 0.0) for key, shape in shapes.items()}


def _inputs(config: DitConfig, dtype: torch.dtype, seed: int = 3) -> dict[str, torch.Tensor]:
    generator = torch.Generator().manual_seed(seed)
    tokens = LAYOUT.target_tokens
    return {
        "target": torch.randn(1, tokens, config.in_channels, generator=generator).to(dtype),
        "ref": torch.randn(1, tokens, config.in_channels, generator=generator).to(dtype),
        "text": torch.randn(1, LAYOUT.encoder_tokens, config.context_in_dim, generator=generator).to(dtype),
    }


def _pass(model: QwenImage21Dit, inputs: Mapping[str, torch.Tensor], *, sigma: float, kv: KvStore | None, writing: bool, target: torch.Tensor | None = None) -> torch.Tensor:
    latents = inputs["target"] if target is None else target
    with torch.no_grad():
        return model(latents, text=inputs["text"], refs=[inputs["ref"]], layout=LAYOUT, sigma=model_timestep(sigma, dtype=latents.dtype, device="cpu"), kv=kv, writing=writing)


@unittest.skipUnless(CONFORMANCE_FILE.is_file(), "qwen_dit_conformance.json is absent")
class ConformanceTests(unittest.TestCase):
    """The port against recorded diffusers 0.42.1 outputs, float32 on the CPU."""

    @classmethod
    def setUpClass(cls) -> None:
        recorded = json.loads(CONFORMANCE_FILE.read_text(encoding="utf-8"))
        cls.config = _fixture_config(recorded["config"])
        cls.inputs = recorded["inputs"]
        cls.outputs = recorded["outputs"]
        cls.model = QwenImage21Dit(cls.config).eval()
        cls.model.load_state_dict(_comfy_state({key: _tensor(value) for key, value in recorded["state"].items()}))

    def _layout(self, case: str) -> TokenLayout:
        case_inputs = self.inputs[case]
        text_length = case_inputs["encoder_hidden_states"]["shape"][1]
        mask = [bool(flag) for flag in case_inputs["img_mask"]["ints"]]
        ref_shape, target_shape = case_inputs["img_shapes"][0]
        return TokenLayout.from_slots(mask[:text_length], ref_grids=[tuple(ref_shape[1:])], target_grid=tuple(target_shape[1:]))

    def _run(self, case: str, kv: KvStore | None) -> list[torch.Tensor]:
        case_inputs = self.inputs[case]
        text = _tensor(case_inputs["encoder_hidden_states"])
        reference = _tensor(case_inputs["reference_latents"])
        layout = self._layout(case)
        velocities = []
        for index, (sigma, target) in enumerate(zip(case_inputs["sigmas"], case_inputs["target_latents"], strict=True)):
            # The fixture feeds the schedule value itself, not the pipeline's rounded timestep.
            timestep = torch.tensor([sigma], dtype=torch.float32)
            with torch.no_grad():
                velocities.append(self.model(_tensor(target), text=text, refs=[reference], layout=layout, sigma=timestep, kv=kv, writing=kv is not None and index == 0))
        return velocities

    def assert_close(self, actual: torch.Tensor, expected: torch.Tensor, name: str) -> None:
        self.assertEqual(actual.shape, expected.shape, name)
        distance = float((actual - expected).abs().max())
        self.assertLessEqual(distance, CONFORMANCE_TOLERANCE, name)

    def test_the_fixture_exercises_the_model(self) -> None:
        velocity = _tensor(self.outputs["kv_cache_on"]["target_velocity"][0])
        self.assertGreater(float(velocity.abs().max()), 0.01)

    def test_kv_cache_on(self) -> None:
        kv = KvStore(self.config.num_layers)
        for index, (actual, expected) in enumerate(zip(self._run("kv_cache_on", kv), self.outputs["kv_cache_on"]["target_velocity"], strict=True)):
            self.assert_close(actual, _tensor(expected), f"pass {index}")

    def test_kv_cache_on_stores_the_reference_kv(self) -> None:
        kv = KvStore(self.config.num_layers)
        self._run("kv_cache_on", kv)
        for block in range(self.config.num_layers):
            k, v = kv.read(block, "cpu")
            self.assert_close(k.transpose(1, 2), _tensor(self.outputs["kv_cache_on"]["prefix_k"][block]), f"K {block}")
            self.assert_close(v.transpose(1, 2), _tensor(self.outputs["kv_cache_on"]["prefix_v"][block]), f"V {block}")

    def test_kv_cache_off(self) -> None:
        for index, (actual, expected) in enumerate(zip(self._run("kv_cache_off", None), self.outputs["kv_cache_off"]["target_velocity"], strict=True)):
            self.assert_close(actual, _tensor(expected), f"pass {index}")


class CachedPassTests(unittest.TestCase):
    def setUp(self) -> None:
        self.model = QwenImage21Dit(TINY).eval()
        self.model.load_state_dict(_tiny_state(TINY, 1))
        self.inputs = _inputs(TINY, torch.float32)

    def test_a_cached_pass_equals_recomputing_the_prefix(self) -> None:
        kv = KvStore(TINY.num_layers)
        _pass(self.model, self.inputs, sigma=1.0, kv=kv, writing=True)
        moved = self.inputs["target"] * 0.9
        cached = _pass(self.model, self.inputs, sigma=0.5, kv=kv, writing=False, target=moved)
        recomputed = _pass(self.model, self.inputs, sigma=0.5, kv=None, writing=False, target=moved)
        self.assertTrue(torch.equal(cached, recomputed))

    def test_a_cached_pass_reads_neither_text_nor_references(self) -> None:
        kv = KvStore(TINY.num_layers)
        expected_first = _pass(self.model, self.inputs, sigma=1.0, kv=kv, writing=True)
        sigma = model_timestep(1.0, dtype=torch.float32, device="cpu")
        with torch.no_grad():
            cached = self.model(self.inputs["target"], text=torch.empty(0), refs=[torch.empty(0)], layout=LAYOUT, sigma=sigma, kv=kv, writing=False)
        self.assertTrue(torch.equal(cached, expected_first))

    def test_the_prefix_does_not_depend_on_the_step_or_the_target(self) -> None:
        first, second = KvStore(TINY.num_layers), KvStore(TINY.num_layers)
        _pass(self.model, self.inputs, sigma=1.0, kv=first, writing=True)
        _pass(self.model, self.inputs, sigma=0.3, kv=second, writing=True, target=self.inputs["target"] * 2)
        for block in range(TINY.num_layers):
            self.assertTrue(torch.equal(first.read(block, "cpu")[0], second.read(block, "cpu")[0]))

    def test_refusals(self) -> None:
        sigma = model_timestep(1.0, dtype=torch.float32, device="cpu")
        target, text, ref = self.inputs["target"], self.inputs["text"], self.inputs["ref"]
        with self.assertRaisesRegex(ValueError, "без хранилища"):
            self.model(target, text=text, refs=[ref], layout=LAYOUT, sigma=sigma, kv=None, writing=True)
        with self.assertRaisesRegex(ValueError, "референсов"):
            self.model(target, text=text, refs=[], layout=LAYOUT, sigma=sigma, kv=None, writing=False)
        with self.assertRaisesRegex(ValueError, "цель"):
            self.model(target[:, :2], text=text, refs=[ref], layout=LAYOUT, sigma=sigma, kv=None, writing=False)
        with self.assertRaisesRegex(ValueError, "текст"):
            self.model(target, text=text[:, :2], refs=[ref], layout=LAYOUT, sigma=sigma, kv=None, writing=False)
        with self.assertRaisesRegex(ValueError, "размеры референсов"):
            self.model(target, text=text, refs=[ref[:, :2]], layout=LAYOUT, sigma=sigma, kv=None, writing=False)
        with self.assertRaisesRegex(RuntimeError, "не записан"):
            self.model(target, text=text, refs=[ref], layout=LAYOUT, sigma=sigma, kv=KvStore(TINY.num_layers), writing=False)


class SlotlessReferenceTests(unittest.TestCase):
    """A reference the encoder did not see (`TokenLayout.with_slotless`) joins the prefix at its position, with no slots to drop."""

    def setUp(self) -> None:
        self.model = QwenImage21Dit(TINY).eval()
        self.model.load_state_dict(_tiny_state(TINY, 1))
        self.inputs = _inputs(TINY, torch.float32)

    def test_it_equals_the_same_reference_slotted_at_that_position(self) -> None:
        # Text-only encoder output: the 8 text tokens of `LAYOUT`, the reference where its 6 slots stood.
        text = torch.cat([self.inputs["text"][:, :3], self.inputs["text"][:, 9:]], dim=1)
        slotless = TokenLayout.from_slots([False] * 8, ref_grids=[], target_grid=(4, 6)).with_slotless([(4, 6)], at=3)
        self.assertEqual((slotless.text_runs, LAYOUT.text_runs), ((3, 5), (3, 5)))
        sigma = model_timestep(1.0, dtype=torch.float32, device="cpu")
        with torch.no_grad():
            ours = self.model(self.inputs["target"], text=text, refs=[self.inputs["ref"]], layout=slotless, sigma=sigma, kv=None, writing=False)
            # The slots are dropped, so `LAYOUT`'s own text gives the same prefix.
            theirs = self.model(self.inputs["target"], text=self.inputs["text"], refs=[self.inputs["ref"]], layout=LAYOUT, sigma=sigma, kv=None, writing=False)
        self.assertTrue(torch.equal(ours, theirs))

    def test_the_text_must_be_the_encoder_tokens_without_the_slotless_ones(self) -> None:
        layout = LAYOUT.with_slotless([(4, 6)], at=LAYOUT.encoder_tokens)
        sigma = model_timestep(1.0, dtype=torch.float32, device="cpu")
        with torch.no_grad():
            answer = self.model(self.inputs["target"], text=self.inputs["text"], refs=[self.inputs["ref"], self.inputs["ref"]], layout=layout, sigma=sigma, kv=None, writing=False)
            self.assertEqual(tuple(answer.shape), (1, LAYOUT.target_tokens, TINY.out_channels))
            with self.assertRaisesRegex(ValueError, "текст"):
                self.model(self.inputs["target"], text=torch.cat([self.inputs["text"], self.inputs["text"][:, :6]], dim=1), refs=[self.inputs["ref"], self.inputs["ref"]], layout=layout, sigma=sigma, kv=None, writing=False)


class SequenceTests(unittest.TestCase):
    def test_rope_positions(self) -> None:
        layout = TokenLayout((2, 1), ((2, 4),), (2, 2))
        expected = [
            [0, 0, 0], [1, 1, 1],
            [2, -1, -2], [2, -1, -1], [2, -1, 0], [2, -1, 1], [2, 0, -2], [2, 0, -1], [2, 0, 0], [2, 0, 1],
            [6, 6, 6],
            [7, -1, -1], [7, -1, 0], [7, 0, -1], [7, 0, 0],
        ]
        self.assertEqual(rope_positions(layout, "cpu").tolist(), expected)

    def test_block_causal_rule_against_a_dense_mask(self) -> None:
        """Two adjacent references: each sees what precedes it plus itself, text is causal, the target sees all."""
        layout = TokenLayout((2, 0, 3), ((2, 2), (2, 4)), (2, 2))
        ids = [-1, -1, *[0] * 4, *[1] * 8, -1, -1, -1, *[2] * 4]
        length = len(ids)
        dense = torch.tensor([[q >= k or (ids[q] == ids[k] and ids[q] >= 0) for k in range(length)] for q in range(length)])
        model = QwenImage21Dit(TINY).eval()
        model.load_state_dict(_tiny_state(TINY, 5))
        block = model.transformer_blocks[0]
        generator = torch.Generator().manual_seed(9)
        joint = torch.randn(1, length, 32, generator=generator)
        q, k, v = (torch.randn(1, 2, length, 16, generator=generator) for _ in range(3))
        expected = F.scaled_dot_product_attention(q, k, v, attn_mask=dense[None, None])

        calls: dict[str, Any] = {}

        def fake_project(x: torch.Tensor, rope: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
            start = 0 if x.shape[1] == layout.prefix_tokens else layout.prefix_tokens
            return tuple(tensor[:, :, start:start + x.shape[1]] for tensor in (q, k, v))  # type: ignore[return-value]

        def fake_merge(attended: torch.Tensor) -> torch.Tensor:
            calls.setdefault("attended", []).append(attended)
            return attended.transpose(1, 2).flatten(2, 3)

        block.attn.project, block.attn.merge = fake_project, fake_merge  # type: ignore[method-assign]
        kv = KvStore(1)
        rows = model.modulation(model.time_text_embed(torch.zeros(2), torch.float32))
        modulation = Modulation(_token_modulation(rows[0]), _token_modulation(rows[1]))
        rope = torch.zeros(0)
        prefix, target = joint[:, :layout.prefix_tokens], joint[:, layout.prefix_tokens:]
        block(target, prefix, modulation=modulation, target_rope=rope, prefix_rope=rope, kv=kv, index=0, writing=True, prefix_mask=_prefix_mask(layout, "cpu"))
        actual = torch.cat(calls["attended"], dim=2)
        self.assertLess(float((actual - expected).abs().max()), 1e-6)


def _encode_gguf(name: str, qtype: GGMLQuantizationType, values: torch.Tensor) -> tuple[FixtureTensor, torch.Tensor]:
    """`values` stored as `qtype`, and the weight the backend computes with (bf16)."""
    array = np.ascontiguousarray(values.detach().float().numpy())
    if qtype == Q.F32:
        return FixtureTensor(name, qtype, tuple(values.shape), array.astype(np.float32)), values.detach().to(torch.bfloat16)
    raw = np.ascontiguousarray(quants.quantize(array, qtype))
    fixture = FixtureTensor(name, qtype, tuple(values.shape), raw)
    if qtype == Q.BF16:
        return fixture, torch.from_numpy(fixture.reference()).to(torch.bfloat16)
    return fixture, dequantize(torch.from_numpy(raw), int(qtype), row_elements=int(values.shape[-1])).to(torch.bfloat16)


def _gguf_twin(state: Mapping[str, torch.Tensor]) -> tuple[list[FixtureTensor], dict[str, torch.Tensor]]:
    """The state as GGUF tensors with the export's name prefix (linears quantized, norms F32, text norm BF16) and its bf16 twin."""
    tensors: list[FixtureTensor] = []
    twin: dict[str, torch.Tensor] = {}
    for index, (key, value) in enumerate(state.items()):
        qtype = Q.F32 if value.dim() == 1 else _CYCLE[index % len(_CYCLE)]
        if key == "txt_in.text_norm.weight":
            qtype = Q.BF16
        fixture, weight = _encode_gguf(DIT_KEY_PREFIX + key, qtype, value)
        tensors.append(fixture)
        twin[key] = weight.contiguous()
    return tensors, twin


def _spec(path: Path, config: DitConfig) -> ComponentSpec:
    """The DiT component as a model service declares it."""
    return ComponentSpec(
        "dit",
        Role.DIT,
        lambda options, weight_format: [path],
        dit_block_of,
        state_keys_of=dit_state_keys_of,
        device_itemsize=dit_device_itemsize,
        build_meta=lambda options, weight_format: build_dit_meta(path, format_id=weight_format, config=config),
        convert=convert_dit_tensor,
    )


class _ProbeStore(KvStore):
    """A store that records which block's weights were attached at each access."""

    def __init__(self, model: QwenImage21Dit, blocks: int) -> None:
        super().__init__(blocks)
        self.model = model
        self.accesses: list[int] = []

    def _record(self, block: int) -> None:
        attached = [index for index, candidate in enumerate(self.model.transformer_blocks) if not candidate.attn.to_q.weight.is_meta]
        self.accesses.append(block)
        if attached != [block]:
            raise AssertionError(f"K/V of block {block} touched with blocks {attached} attached")

    def write(self, block: int, k: torch.Tensor, v: torch.Tensor) -> None:
        self._record(block)
        super().write(block, k, v)

    def read(self, block: int, device: Any) -> tuple[torch.Tensor, torch.Tensor]:
        self._record(block)
        return super().read(block, device)


class ResidencyTests(unittest.TestCase):
    """The DiT under the real hooks, with a bf16 file and with its GGUF twin."""

    def setUp(self) -> None:
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        self.root = Path(self._dir.name)
        self.state = _tiny_state(TINY, 2)
        self.inputs = _inputs(TINY, torch.bfloat16)

    def _resident(self, state: Mapping[str, torch.Tensor]) -> QwenImage21Dit:
        model = QwenImage21Dit(TINY).eval().to(torch.bfloat16)
        model.load_state_dict(state)
        return model

    def _load(self, path: Path, tier: Tier, resident: int | None) -> tuple[Any, Any, Any]:
        spec = _spec(path, TINY)
        plan = ComponentPlan("dit", tier, ExecDevice.RUN_DEVICE, resident, tier)
        component = load_component(spec, build_inventory(spec, [path]), plan, options=None, weight_format="q8_0", device="cpu", ledger=Ledger(max_in_flight=2))
        transport = fx.FakeTransport()
        transport.adopt(component)
        return component, plan, transport

    def _run(self, model: QwenImage21Dit, kv: KvStore) -> list[torch.Tensor]:
        """A writing pass and two cached ones, each on a moved target."""
        out = []
        for index in range(_PASSES):
            sigma = 1.0 - 0.1 * index
            out.append(_pass(model, self.inputs, sigma=sigma, kv=kv, writing=index == 0, target=self.inputs["target"] * sigma))
        return out

    def _assert_hooked(self, path: Path, reference: Sequence[torch.Tensor]) -> None:
        for tier in (Tier.HOST, Tier.DISK):
            with self.subTest(tier=tier):
                component, plan, transport = self._load(path, tier, 0)
                store: KvStore = _ProbeStore(component.module, TINY.num_layers) if tier is Tier.DISK else KvStore(TINY.num_layers)
                with apply_block_residency(component, transport, plan=plan) as hooks:
                    actual = self._run(component.module, store)
                    stats = hooks.stats
                for got, expected in zip(actual, reference, strict=True):
                    self.assertTrue(torch.equal(got, expected))
                # One hook pair per block per pass: prefix and target share it, and the
                # order is the forward order, so the prefetch of `i + 1` was a hit.
                names = [f"transformer_blocks.{index}" for index in range(TINY.num_layers)]
                self.assertEqual(stats.visits, _PASSES * TINY.num_layers)
                self.assertEqual(stats.order, names * _PASSES)
                self.assertEqual(stats.misses, 1)
                if isinstance(store, _ProbeStore):
                    self.assertEqual(store.accesses, list(range(TINY.num_layers)) * _PASSES)

    def test_bf16_file_under_the_hooks(self) -> None:
        path = self.root / "dit.safetensors"
        state = {key: value.to(torch.bfloat16).contiguous() for key, value in self.state.items()}
        save_file(state, str(path))
        reference = self._run(self._resident(state), KvStore(TINY.num_layers))
        self._assert_hooked(path, reference)

    def test_gguf_twin_is_exact_resident_and_under_the_hooks(self) -> None:
        tensors, twin = _gguf_twin(self.state)
        path = self.root / "dit.gguf"
        write_gguf(path, tensors, architecture="qwen_image")
        reference = self._run(self._resident(twin), KvStore(TINY.num_layers))

        component, _, _ = self._load(path, Tier.DEVICE, None)
        self.assertGreater(sum(isinstance(module, GgufLinear) for module in component.module.modules()), TINY.num_layers)
        actual = self._run(component.module, KvStore(TINY.num_layers))
        for got, expected in zip(actual, reference, strict=True):
            self.assertTrue(torch.equal(got, expected))

        self._assert_hooked(path, reference)

    def test_the_architecture_name_is_not_a_gate(self) -> None:
        tensors, _ = _gguf_twin(self.state)
        path = self.root / "other.gguf"
        write_gguf(path, tensors, architecture="flux")
        self.assertTrue(require_dit_file(path, format_id="q4_k_m", config=TINY))


def _recorded_spans(entry: Mapping[str, Any]) -> list[TensorSpan]:
    """Header-only spans of a `qwen_headers.json` entry (the `gguf_stream` span contract, offsets back to back)."""
    from gguf.constants import GGML_QUANT_SIZES

    spans: list[TensorSpan] = []
    offset = 0
    plain = {0: ("F32", "float32", 4), 1: ("F16", "float16", 2), 30: ("BF16", "bfloat16", 2)}
    for name, dims, kind in entry["tensors"]:
        if entry["container"] == "safetensors":
            shape, (token, torch_name, size) = tuple(dims), next(row for row in plain.values() if row[0] == kind)
        elif kind in plain:
            shape, (token, torch_name, size) = tuple(reversed(dims)), plain[kind]
        else:
            block, type_size = GGML_QUANT_SIZES[GGMLQuantizationType(kind)]
            shape = tuple(reversed(dims))
            row = shape[-1] // block * type_size
            nbytes = int(np.prod(shape[:-1])) * row
            spans.append(TensorSpan(name, "U8", "uint8", (*shape[:-1], row), offset, offset + nbytes, quant_type=kind))
            offset += nbytes
            continue
        nbytes = int(np.prod(shape)) * size
        spans.append(TensorSpan(name, token, torch_name, shape, offset, offset + nbytes))
        offset += nbytes
    return spans


class HeaderTests(unittest.TestCase):
    """The checks over the recorded real headers, and refusals of edited copies."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.files = json.loads(HEADERS_FILE.read_text(encoding="utf-8"))["files"]

    def _check(self, spans: Sequence[TensorSpan]) -> dict[str, int]:
        return require_dit_spans(spans, DIT_CONFIG, source=Path("/models/dit.gguf"), format_id="q4_k_m")

    def test_every_recorded_header_passes_and_is_265_tensors(self) -> None:
        for name, entry in self.files.items():
            with self.subTest(name):
                spans = _recorded_spans(entry)
                self.assertEqual(len(spans), 265)
                quantized = self._check(spans)
                self.assertEqual(bool(quantized), name == "dit_Q4_K_M")

    def test_quantized_tensors_are_keyed_by_state_key_and_swap_into_the_model(self) -> None:
        from ...runtime.gguf_layers import swap_gguf_modules

        quantized = self._check(_recorded_spans(self.files["dit_Q4_K_M"]))
        self.assertIn("transformer_blocks.0.img_mlp.gate_up.weight", quantized)
        with torch.device("meta"):
            model = QwenImage21Dit()
        self.assertEqual(swap_gguf_modules(model, quantized, compute_dtype=torch.bfloat16), len(quantized))

    def test_refusals_name_the_file_the_format_and_the_field(self) -> None:
        spans = _recorded_spans(self.files["dit_bf16"])
        doubled = TensorSpan(DIT_KEY_PREFIX + spans[0].name, spans[0].dtype_token, spans[0].torch_dtype_name, spans[0].shape, 0, spans[0].end)
        wrong = TensorSpan(spans[0].name, spans[0].dtype_token, spans[0].torch_dtype_name, (1, 1), 0, 2)
        cases = {
            "не Qwen Image 2.1": spans[1:],
            "записан дважды": [*spans, doubled],
            "не совпадают с моделью": [wrong, *spans[1:]],
        }
        for pattern, case in cases.items():
            with self.subTest(pattern), self.assertLogs(gguf_dit.log, "ERROR"), self.assertRaisesRegex(ValueError, rf"^Qwen Image 2\.1 DiT: формат «q4_k_m» \(поле «format», dit\.gguf\): .*{pattern}"):
                self._check(case)

    def test_an_unreadable_file_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "broken.gguf"
            path.write_bytes(b"not a model")
            with self.assertLogs(gguf_dit.log, "ERROR"), self.assertRaisesRegex(ValueError, "заголовок не прочитан"):
                require_dit_file(path, format_id="bf16")


class TimestepTests(unittest.TestCase):
    def test_a_timestep_rounds_like_the_pipeline(self) -> None:
        sigma = 0.978453
        scheduled = torch.tensor([sigma], dtype=torch.float32) * 1000
        self.assertTrue(torch.equal(model_timestep(sigma, dtype=torch.bfloat16, device="cpu"), scheduled.to(torch.bfloat16) / 1000))
        self.assertEqual(model_timestep(sigma, dtype=torch.bfloat16, device="cpu").dtype, torch.bfloat16)

    def test_the_real_rope_axes_reach_a_head(self) -> None:
        with torch.device("meta"):
            model = QwenImage21Dit()
        self.assertEqual(sum(model.config.axes_dims_rope), model.config.attention_head_dim)
        self.assertEqual(model.transformer_blocks[0].attn.norm_q.weight.shape, (128,))
