"""
File: modules/ai_backend/inpaint/fibo2_edit/test_dit.py

Purpose:
Unit tests for `fibo2_edit/dit.py`: conformance of the port with the recorded diffusers 0.42.1
model, the rope ids, the input refusals, the meta build over the recorded real headers, the
block order against the real forward order, and a tiny GGUF twin through the header checks and
`swap_gguf_modules`.

Conformance:
`fixtures/fibo2_dit_conformance.json` holds diffusers' separate keys; `fused_state` maps them
onto the Comfy layout and zero pads `w13` / `w2` to the port's hidden width, here only.
The answer must agree within `CONFORMANCE_TOLERANCE`, float32 on the CPU. The tolerance is the torch
build, not the math. Run in the recording build (torch 2.12.0+cpu, without diffusers) the port
misses by 6e-7, about 2 ulp at |v| = 2; in the project's 2.13.0+rocm by 1.4e-5, while its own float32 and
float64 answers there differ by 1e-6. The bound is twice that distance, so another CPU
stays green. A port error costs more: a wrong post-norm epsilon misses by 4e-4, and a swapped bundle
by over 100 tolerances (`test_a_swapped_bundle_misses`).

Key helpers: `load_fixture`, `fused_state`, `tiny_config`.

Notes:
Real torch on the CPU, no weights, no GPU. Skips with one log line while a fixture is absent.
"""

from __future__ import annotations

import base64
import json
import logging
import tempfile
import unittest
from pathlib import Path
from typing import Any

import numpy as np
import torch
from gguf import GGMLQuantizationType, quants
from gguf.constants import GGML_QUANT_SIZES
from torch import nn

from ...runtime._gguf_test_fixtures import FixtureTensor, write_gguf
from ...runtime.gguf_layers import GgufLinear, dequantize
from ...runtime.safetensors_stream import TensorSpan
from ...runtime.tensor_container import read_container_layout
from ..edit_engine.dit_math import TIMESTEP_DIM
from ..edit_engine.gguf_dit import gguf_dit_quant_types
from . import config, dit
from .config import Fibo2DitConfig, dit_block_of, dit_block_order
from .dit import Block, Fibo2Dit, TokenModulation, build_dit_meta, plane_ids

log = logging.getLogger(__name__)

Q = GGMLQuantizationType
FIXTURES = Path(__file__).resolve().parent / "fixtures"
CONFORMANCE_FILE = FIXTURES / "fibo2_dit_conformance.json"
HEADERS_FILE = FIXTURES / "fibo2_headers.json"

#: See the file header.
CONFORMANCE_TOLERANCE = 3e-5

#: Rope axes of the tiny model, a real file's take the default.
TINY_AXES = (4, 6, 6)

#: Plain ggml types of the recorded headers: `(token, torch dtype name, bytes per element)`.
_PLAIN = {0: ("F32", "float32", 4), 30: ("BF16", "bfloat16", 2)}


def load_fixture() -> dict[str, Any] | None:
    """The recorded model, or `None` (logged) while the recorder has not run."""
    if not CONFORMANCE_FILE.is_file():
        log.info("%s is absent: Fibo conformance pending", CONFORMANCE_FILE)
        return None
    return json.loads(CONFORMANCE_FILE.read_text(encoding="utf-8"))


def _floats(entry: dict[str, Any]) -> torch.Tensor:
    """A recorded float tensor."""
    values = np.frombuffer(base64.b64decode(entry["b64_f32le"]), dtype="<f4").copy()
    return torch.from_numpy(values).reshape(entry["shape"])


def _ints(entry: dict[str, Any]) -> torch.Tensor:
    """A recorded integer tensor."""
    return torch.tensor(entry["ints"]).reshape(entry["shape"])


def tiny_config(recorded: dict[str, Any], *, ffn_dim: int | None = None) -> Fibo2DitConfig:
    """The `Fibo2DitConfig` of the recorded reference, the hidden width padded to `ffn_dim`."""
    arguments = recorded["config"]
    patch = arguments["patch_size"]
    return Fibo2DitConfig(
        dim=arguments["dim"],
        heads=arguments["n_heads"],
        in_channels=arguments["in_channels"] * patch * patch,
        refiner_layers=arguments["n_refiner_layers"],
        perceiver_layers=arguments["perceiver_num_layers"],
        layers=arguments["n_layers"],
        injection_layers=tuple(arguments["injection_layer_ids"]),
        max_gist=arguments["max_num_gist_tokens"],
        ffn_dim=arguments["ffn_hidden_dim"] if ffn_dim is None else ffn_dim,
        text_dim=arguments["cap_feat_dim"],
        axes_dim=tuple(arguments["axes_dims"]),
        theta=arguments["rope_theta"],
        eps=arguments["norm_eps"],
        time_hidden=arguments["t_embedder_mid_size"],
    )


def _pad_rows(weight: torch.Tensor, rows: int) -> torch.Tensor:
    """`weight` with zero rows appended up to `rows`."""
    return torch.cat([weight, weight.new_zeros(rows - weight.shape[0], weight.shape[1])])


def fused_state(reference: dict[str, torch.Tensor], ffn_dim: int) -> dict[str, torch.Tensor]:
    """diffusers' state dict in the Comfy layout, `w13` and `w2` zero padded to `ffn_dim`.

    `*.attention`: `to_q`, `to_k`, `to_v` -> `qkv` (rows q, k, v), `to_out.0` -> `out`, `norm_q` ->
    `q_norm`, `norm_k` -> `k_norm`. The other attentions keep `to_q` and the norms, and `to_k`,
    `to_v` -> `to_kv`, `to_out.0` -> `to_out`. Every other key is unchanged.
    """
    state: dict[str, torch.Tensor] = {}
    for key, value in reference.items():
        prefix, _, leaf = key.rpartition(".")
        if ".to_out" in prefix or prefix.endswith((".to_q", ".to_k", ".to_v", ".norm_q", ".norm_k")):
            continue
        if prefix.endswith((".feed_forward.w1", ".ffn.w1", ".feed_forward.w3", ".ffn.w3")):
            continue
        if prefix.endswith((".feed_forward.w2", ".ffn.w2")):
            state[key] = torch.cat([value, value.new_zeros(value.shape[0], ffn_dim - value.shape[1])], dim=1)
            module = prefix.rpartition(".")[0]
            first, second = reference[f"{module}.w1.{leaf}"], reference[f"{module}.w3.{leaf}"]
            state[f"{module}.w13.{leaf}"] = torch.cat([_pad_rows(first, ffn_dim), _pad_rows(second, ffn_dim)])
            continue
        state[key] = value
    for key in reference:
        if not key.endswith(".to_q.weight"):
            continue
        base = key[: -len(".to_q.weight")]
        q, k, v, out = reference[key], reference[f"{base}.to_k.weight"], reference[f"{base}.to_v.weight"], reference[f"{base}.to_out.0.weight"]
        q_norm, k_norm = reference[f"{base}.norm_q.weight"], reference[f"{base}.norm_k.weight"]
        if base.rpartition(".")[2] == "attention":
            state.update({f"{base}.qkv.weight": torch.cat([q, k, v]), f"{base}.out.weight": out, f"{base}.q_norm.weight": q_norm, f"{base}.k_norm.weight": k_norm})
        else:
            state.update({f"{base}.to_q.weight": q, f"{base}.to_kv.weight": torch.cat([k, v]), f"{base}.to_out.weight": out, f"{base}.norm_q.weight": q_norm, f"{base}.norm_k.weight": k_norm})
    return state


def _built(recorded: dict[str, Any], *, ffn_dim: int | None = None, dtype: torch.dtype = torch.float32) -> Fibo2Dit:
    """The tiny model holding the recorded weights."""
    tiny = tiny_config(recorded, ffn_dim=ffn_dim)
    reference = {key: _floats(entry) for key, entry in recorded["state"].items()}
    model = Fibo2Dit(tiny).eval().to(dtype)
    model.load_state_dict({key: value.to(dtype) for key, value in fused_state(reference, tiny.ffn_dim).items()})
    return model


def _forward(model: Fibo2Dit, recorded: dict[str, Any], case: str) -> torch.Tensor:
    """The port's answer to the recorded inputs of `case`, batch dimensions dropped."""
    inputs = recorded["inputs"][case]
    with torch.no_grad():
        return model(
            _floats(inputs["image_tokens"])[0],
            refs=_floats(inputs["reference_tokens"])[0] if "reference_tokens" in inputs else None,
            bundles=list(_floats(inputs["encoder_hidden_states"])[0]),
            image_ids=_ints(inputs["image_ids"]).reshape(-1, 3),
            ref_ids=_ints(inputs["reference_ids"]).reshape(-1, 3) if "reference_ids" in inputs else None,
            sigma=torch.tensor(inputs["sigma"], dtype=torch.float32),
        )


def recorded_spans(recorded: dict[str, Any], label: str) -> list[TensorSpan]:
    """Header-only spans of one recorded file (`gguf_stream` span contract, offsets back to back)."""
    spans: list[TensorSpan] = []
    offset = 0
    for (name, shape), type_id in zip(sorted(recorded["shapes"].items()), recorded["files"][label]["types"], strict=True):
        count = int(np.prod(shape[:-1]))
        if type_id in _PLAIN:
            token, dtype_name, size = _PLAIN[type_id]
            end = offset + count * shape[-1] * size
            spans.append(TensorSpan(name, token, dtype_name, tuple(shape), offset, end))
        else:
            block, type_size = GGML_QUANT_SIZES[Q(type_id)]
            row = shape[-1] // block * type_size
            end = offset + count * row
            spans.append(TensorSpan(name, "U8", "uint8", (*shape[:-1], row), offset, end, quant_type=type_id))
        offset = end
    return spans


class FixtureCase(unittest.TestCase):
    """Skips while the recorded model is absent."""

    recorded: dict[str, Any]

    @classmethod
    def setUpClass(cls) -> None:
        recorded = load_fixture()
        if recorded is None:
            raise unittest.SkipTest("conformance fixture is absent")
        cls.recorded = recorded


class ConformanceTests(FixtureCase):
    def _check(self, model: Fibo2Dit, case: str) -> None:
        expected = _floats(self.recorded["outputs"][case]["velocity_tokens"])[0]
        worst = (_forward(model, self.recorded, case) - expected).abs().max().item()
        log.info("%s: largest distance %.3g", case, worst)
        self.assertLess(worst, CONFORMANCE_TOLERANCE)

    def test_the_port_answers_what_the_reference_recorded(self) -> None:
        model = _built(self.recorded)
        for case in self.recorded["outputs"]:
            with self.subTest(case):
                self._check(model, case)

    def test_zero_padding_of_the_hidden_width_changes_nothing(self) -> None:
        padded = _built(self.recorded, ffn_dim=256)
        for case in self.recorded["outputs"]:
            with self.subTest(case):
                self._check(padded, case)

    def test_the_fixture_tells_the_two_cases_apart(self) -> None:
        outputs = self.recorded["outputs"]
        gap = (_floats(outputs["with_reference"]["velocity_tokens"]) - _floats(outputs["no_reference"]["velocity_tokens"])).abs().max().item()
        self.assertGreater(gap, 100 * CONFORMANCE_TOLERANCE)

    def test_a_swapped_bundle_misses(self) -> None:
        model = _built(self.recorded)
        inputs = self.recorded["inputs"]["no_reference"]
        bundles = list(_floats(inputs["encoder_hidden_states"])[0])
        with torch.no_grad():
            swapped = model(_floats(inputs["image_tokens"])[0], refs=None, bundles=[bundles[0], bundles[2], bundles[1]], image_ids=_ints(inputs["image_ids"]).reshape(-1, 3), ref_ids=None, sigma=torch.tensor(inputs["sigma"]))
        expected = _floats(self.recorded["outputs"]["no_reference"]["velocity_tokens"])[0]
        self.assertGreater((swapped - expected).abs().max().item(), 100 * CONFORMANCE_TOLERANCE)

    def test_the_gist_count_is_the_recorded_one(self) -> None:
        for case, outputs in self.recorded["outputs"].items():
            length = self.recorded["inputs"][case]["encoder_hidden_states"]["shape"][2]
            self.assertEqual(config.gist_count(length), outputs["gist_count"])

    def test_the_rope_ids_are_the_reference_grids(self) -> None:
        tiny = tiny_config(self.recorded)
        inputs = self.recorded["inputs"]["with_reference"]
        rows, columns = inputs["image_ids"]["shape"][1:3]
        self.assertTrue(torch.equal(plane_ids(rows, columns, tiny.image_plane), _ints(inputs["image_ids"]).reshape(-1, 3)))
        rows, columns = inputs["reference_ids"]["shape"][1:3]
        self.assertTrue(torch.equal(plane_ids(rows, columns, tiny.reference_plane(0)), _ints(inputs["reference_ids"]).reshape(-1, 3)))


class ModuleContractTests(FixtureCase):
    def test_the_time_width_is_the_one_config_declares(self) -> None:
        self.assertEqual(config.TIME_FREQUENCY_DIM, TIMESTEP_DIM)

    def test_the_output_is_in_the_run_dtype_and_keeps_float32_inputs(self) -> None:
        model = _built(self.recorded, dtype=torch.bfloat16)
        self.assertIs(_forward(model, self.recorded, "with_reference").dtype, torch.bfloat16)

    def test_bf16_stays_close_to_the_float32_answer(self) -> None:
        wide = _forward(_built(self.recorded), self.recorded, "with_reference")
        narrow = _forward(_built(self.recorded, dtype=torch.bfloat16), self.recorded, "with_reference").float()
        self.assertLess((wide - narrow).abs().max().item(), 0.05)

    def test_inputs_of_the_wrong_shape_are_refused(self) -> None:
        model = _built(self.recorded)
        inputs = self.recorded["inputs"]["with_reference"]
        good: dict[str, Any] = {
            "refs": _floats(inputs["reference_tokens"])[0],
            "bundles": list(_floats(inputs["encoder_hidden_states"])[0]),
            "image_ids": _ints(inputs["image_ids"]).reshape(-1, 3),
            "ref_ids": _ints(inputs["reference_ids"]).reshape(-1, 3),
            "sigma": torch.tensor(0.5),
        }
        x = _floats(inputs["image_tokens"])[0]
        cases: dict[str, tuple[torch.Tensor, dict[str, Any]]] = {
            "токены изображения": (x[None], good),
            r"id изображения": (x, {**good, "image_ids": good["image_ids"][:1]}),
            "только вместе": (x, {**good, "ref_ids": None}),
            "не согласованы": (x, {**good, "ref_ids": good["ref_ids"][:1]}),
            "пачек текста": (x, {**good, "bundles": good["bundles"][:2]}),
            "одно значение": (x, {**good, "sigma": torch.zeros(2)}),
        }
        for pattern, (tokens, arguments) in cases.items():
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                model(tokens, **arguments)

    def test_an_injection_block_without_text_is_refused(self) -> None:
        tiny = tiny_config(self.recorded)
        model = Fibo2Dit(tiny)
        with self.assertRaisesRegex(ValueError, "не передан текст"):
            model.layers[1](torch.zeros(4, tiny.dim), torch.zeros(1), TokenModulation(torch.zeros(1, tiny.cond_dim), None, (0, 4)))


class MetaBuildTests(unittest.TestCase):
    recorded: dict[str, Any]

    @classmethod
    def setUpClass(cls) -> None:
        cls.recorded = json.loads(HEADERS_FILE.read_text(encoding="utf-8"))

    def test_every_recorded_file_builds_the_model(self) -> None:
        for label, facts in self.recorded["files"].items():
            with self.subTest(label):
                spans = recorded_spans(self.recorded, label)
                model = build_dit_meta(spans, source=Path(f"/fictional/{label}.bin"), format_id=label)
                self.assertEqual(model.config.layers, 44)
                layers = [module for module in model.modules() if isinstance(module, GgufLinear)]
                self.assertEqual(len(layers), 0 if facts["kind"] == "safetensors" else 199)
                self.assertEqual({key: tuple(value.shape) for key, value in model.state_dict().items()}, {span.name: span.shape for span in spans})

    def test_the_q8_header_quantizes_the_blocks_and_nothing_else(self) -> None:
        spans = recorded_spans(self.recorded, "q8_0")
        quantized = gguf_dit_quant_types(spans)
        self.assertEqual(set(quantized.values()), {int(Q.Q8_0)})
        self.assertEqual({dit_block_of(name) for name in quantized} & {None, "perceiver.layers.0"}, set())

    def test_a_foreign_tensor_is_refused_by_name(self) -> None:
        spans = recorded_spans(self.recorded, "bf16")
        spans[0] = TensorSpan("foreign.weight", spans[0].dtype_token, spans[0].torch_dtype_name, spans[0].shape, spans[0].start, spans[0].end)
        with self.assertLogs(level="ERROR"), self.assertRaisesRegex(ValueError, r"^Fibo 2\.0 Edit DiT: формат «bf16» .*нет весов модели .*final_layer"):
            build_dit_meta(spans, source=Path("/fictional/dit.safetensors"), format_id="bf16")

    def test_the_block_order_is_the_order_blocks_run_in(self) -> None:
        recorded = load_fixture()
        if recorded is None:
            self.skipTest("conformance fixture is absent")
        model = _built(recorded)
        ran: list[str] = []
        handles = [
            module.register_forward_pre_hook(lambda _module, _inputs, block=name: ran.append(block))
            for name, module in model.named_modules()
            if isinstance(module, Block | dit.PerceiverLayer)
        ]
        _forward(model, recorded, "with_reference")
        for handle in handles:
            handle.remove()
        self.assertEqual(ran, dit_block_order(sorted({dit_block_of(key) for key in model.state_dict()} - {None})))


class GgufTwinTests(FixtureCase):
    """The tiny model as a real GGUF file: header checks, `swap_gguf_modules`, then the twin's answer."""

    def _write(self, directory: Path) -> tuple[Path, dict[str, torch.Tensor], dict[str, torch.Tensor]]:
        """Write the tiny model the way the real GGUFs store it (block linears of whole 32-blocks
        Q8_0 except the Perceiver's, other matrices BF16, vectors F32); answers the file, the state
        of the GGUF model and the state of its bf16 twin."""
        tensors: list[FixtureTensor] = []
        stored: dict[str, torch.Tensor] = {}
        twin: dict[str, torch.Tensor] = {}
        for name, value in _built(self.recorded, ffn_dim=128).state_dict().items():
            values = np.ascontiguousarray(value.numpy())
            if value.dim() == 1:
                tensors.append(FixtureTensor(name, Q.F32, tuple(value.shape), values))
                stored[name] = twin[name] = value.to(torch.bfloat16)
            elif dit_block_of(name) is None or name.startswith("perceiver.") or ".adaLN_modulation." in name or value.shape[-1] % 32:
                fixture = FixtureTensor(name, Q.BF16, tuple(value.shape), np.ascontiguousarray(quants.quantize(values, Q.BF16)))
                tensors.append(fixture)
                stored[name] = twin[name] = torch.from_numpy(fixture.reference()).to(torch.bfloat16)
            else:
                rows = np.ascontiguousarray(quants.quantize(values, Q.Q8_0))
                tensors.append(FixtureTensor(name, Q.Q8_0, tuple(value.shape), rows))
                stored[name] = torch.from_numpy(rows)
                twin[name] = dequantize(stored[name], int(Q.Q8_0), row_elements=value.shape[-1]).to(torch.bfloat16)
        return write_gguf(directory / "tiny.gguf", tensors, architecture="flux"), stored, twin

    def test_a_gguf_dit_computes_what_its_twin_does(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ms_fibo2_gguf_") as directory:
            path, stored, weights = self._write(Path(directory))
            spans = read_container_layout(path).spans
        model = build_dit_meta(spans, source=path, format_id="q8_0", axes_dim=TINY_AXES)
        self.assertEqual((model.config.ffn_dim, model.config.injection_layers, model.config.time_hidden), (128, (1, 3), 16))
        self.assertIsInstance(model.layers[1].cross_attention.to_q, GgufLinear)
        self.assertIsInstance(model.layers[0].feed_forward.w13, GgufLinear)
        self.assertIsInstance(model.perceiver.layers[0].ffn.w2, nn.Linear)
        model.load_state_dict(stored, assign=True)
        model = model.eval()
        twin = Fibo2Dit(model.config).eval().to(torch.bfloat16)
        twin.load_state_dict(weights)
        for case in self.recorded["outputs"]:
            with self.subTest(case):
                self.assertTrue(torch.equal(_forward(model, self.recorded, case), _forward(twin, self.recorded, case)))


if __name__ == "__main__":
    unittest.main()
