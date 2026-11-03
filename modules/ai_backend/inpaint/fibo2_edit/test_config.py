"""
File: modules/ai_backend/inpaint/fibo2_edit/test_config.py

Purpose:
Unit tests for `fibo2_edit/config.py`, without torch: the constants the plan fixes, the gist
table, `Fibo2DitConfig` refusals, `logical_shapes`, `dit_config_from_keys` over the recorded
real headers and its refusals by name, and the block table in execution order.
"""

from __future__ import annotations

import json
import subprocess
import sys
import unittest
from pathlib import Path

from gguf import GGMLQuantizationType

from ...runtime.safetensors_stream import TensorSpan
from ..edit_engine import gguf_dit
from . import config
from .config import Fibo2DitConfig, dit_block_of, dit_block_order, dit_config_from_keys, gist_count, logical_shapes

HEADERS_FILE = Path(__file__).resolve().parent / "fixtures" / "fibo2_headers.json"
SOURCE = Path("/models/fibo2.safetensors")
TURBO = Fibo2DitConfig(
    dim=3584,
    heads=28,
    in_channels=128,
    refiner_layers=2,
    perceiver_layers=2,
    layers=44,
    injection_layers=(6, 14, 22, 30, 38),
    max_gist=512,
    ffn_dim=9728,
    text_dim=7680,
)


def _recorded_shapes() -> dict[str, tuple[int, ...]]:
    recorded = json.loads(HEADERS_FILE.read_text(encoding="utf-8"))
    return {name: tuple(shape) for name, shape in recorded["shapes"].items()}


def _config(shapes: dict[str, tuple[int, ...]]) -> Fibo2DitConfig:
    return dit_config_from_keys(shapes, source=SOURCE, format_id="bf16")


class ConstantsTests(unittest.TestCase):
    def test_the_encoder_keeps_every_layer_for_the_raw_last_tap(self) -> None:
        self.assertEqual(config.ENCODER_KEEP_LAYERS, 36)

    def test_every_block_reads_one_bundle(self) -> None:
        self.assertEqual(len(config.TEXT_ENCODER_OUT_LAYERS), TURBO.text_bundles)

    def test_the_config_module_imports_no_torch(self) -> None:
        repo_root = Path(__file__).resolve().parents[4]
        probe = "import sys\nimport modules.ai_backend.inpaint.fibo2_edit.config\nsys.exit(1 if 'torch' in sys.modules else 0)\n"
        result = subprocess.run([sys.executable, "-c", probe], cwd=repo_root, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)


class GistCountTests(unittest.TestCase):
    def test_the_table_of_the_reference(self) -> None:
        table = {0: 256, 256: 256, 257: 320, 300: 320, 704: 320, 705: 384, 1200: 448, 2047: 512, 2048: 512, 9000: 512}
        self.assertEqual({length: gist_count(length) for length in table}, table)

    def test_a_smaller_ceiling_holds(self) -> None:
        self.assertEqual(gist_count(9000, 384), 384)


class DitConfigTests(unittest.TestCase):
    def test_turbo_planes_and_widths(self) -> None:
        self.assertEqual((TURBO.head_dim, TURBO.cond_dim, TURBO.text_bundles), (128, 256, 6))
        self.assertEqual((TURBO.image_plane, TURBO.reference_plane(0), TURBO.reference_plane(1)), (513, 514, 515))

    def test_dimensions_no_model_has_are_refused(self) -> None:
        good = dict(dim=32, heads=2, in_channels=16, refiner_layers=2, perceiver_layers=2, layers=4, injection_layers=(1, 3), max_gist=512, ffn_dim=64, text_dim=12, axes_dim=(4, 6, 6), time_hidden=16)
        Fibo2DitConfig(**good)
        cases = {
            "не делится": {"heads": 3},
            "ширину головы": {"axes_dim": (4, 6, 8)},
            "нечётной": {"axes_dim": (3, 7, 6)},
            "инъекции": {"injection_layers": (3, 1)},
            "не подходят": {"injection_layers": (1, 4)},
            "запросов Perceiver": {"max_gist": 128},
            "положительными": {"layers": 0},
        }
        for pattern, change in cases.items():
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                Fibo2DitConfig(**{**good, **change})


class LogicalShapesTests(unittest.TestCase):
    def test_a_quantized_row_reads_back_as_elements(self) -> None:
        q8_0, q4_k = int(GGMLQuantizationType.Q8_0), int(GGMLQuantizationType.Q4_K)
        spans = [
            TensorSpan("plain", "BF16", "bfloat16", (4, 8), 0, 64),
            TensorSpan("q8", "U8", "uint8", (4, 34), 64, 200, quant_type=q8_0),
            TensorSpan("q4", "U8", "uint8", (4, 144), 200, 776, quant_type=q4_k),
        ]
        self.assertEqual(logical_shapes(spans), {"plain": (4, 8), "q8": (4, 32), "q4": (4, 256)})

    def test_an_unknown_type_is_an_error(self) -> None:
        with self.assertRaises(ValueError):
            logical_shapes([TensorSpan("bad", "U8", "uint8", (1, 1), 0, 1, quant_type=4096)])


class DitConfigFromKeysTests(unittest.TestCase):
    def setUp(self) -> None:
        self.shapes = _recorded_shapes()

    def test_the_recorded_file_proves_the_turbo_model(self) -> None:
        self.assertEqual(_config(self.shapes), TURBO)

    def test_refusals_name_the_owner_the_format_and_the_tensor(self) -> None:
        missing = {
            "x_embedder.weight": "x_embedder.weight",
            "noise_refiner.0.attention.q_norm.weight": "q_norm",
            "perceiver.latent_queries": "latent_queries",
            "layers.0.feed_forward.w2.weight": "w2",
        }
        for name, needle in missing.items():
            shapes = {key: value for key, value in self.shapes.items() if key != name}
            with self.subTest(name), self.assertLogs(gguf_dit.log, "ERROR"), self.assertRaisesRegex(
                ValueError, rf"^Fibo 2\.0 Edit DiT: формат «bf16» \(поле «format», fibo2\.safetensors\): в файле нет .*{needle}"
            ):
                _config(shapes)

    def test_shapes_that_do_not_agree_are_refused(self) -> None:
        cases: dict[str, dict[str, tuple[int, ...]]] = {
            "ожидается матрица": {"x_embedder.weight": (3584,)},
            "ожидается вектор": {"noise_refiner.0.attention.q_norm.weight": (128, 1)},
            "не делит": {"noise_refiner.0.attention.q_norm.weight": (100,)},
            "запросы Perceiver шириной": {"perceiver.latent_queries": (512, 3000)},
            "вход эмбеддера времени": {"t_embedder.mlp.0.weight": (1024, 128)},
            "оси rope": {"noise_refiner.0.attention.q_norm.weight": (64,)},
        }
        for pattern, change in cases.items():
            with self.subTest(pattern), self.assertLogs(level="ERROR"), self.assertRaisesRegex(ValueError, pattern):
                _config({**self.shapes, **change})

    def test_a_gap_in_the_blocks_is_refused(self) -> None:
        shapes = {key: value for key, value in self.shapes.items() if not key.startswith("layers.7.")}
        with self.assertLogs(level="ERROR"), self.assertRaisesRegex(ValueError, "layers: блоки .* идут с пропуском"):
            _config(shapes)

    def test_a_file_without_injection_blocks_is_refused(self) -> None:
        shapes = {key: value for key, value in self.shapes.items() if not (key.startswith("layers.") and ".cross_attention." in key)}
        with self.assertLogs(level="ERROR"), self.assertRaisesRegex(ValueError, "нет блоков инъекции"):
            _config(shapes)

    def test_rope_axes_are_the_callers_when_the_file_is_tiny(self) -> None:
        shapes = {**self.shapes, "noise_refiner.0.attention.q_norm.weight": (64,)}
        derived = dit_config_from_keys(shapes, source=SOURCE, format_id="bf16", axes_dim=(16, 24, 24))
        self.assertEqual((derived.heads, derived.axes_dim), (56, (16, 24, 24)))


class BlockTableTests(unittest.TestCase):
    def test_blocks_of_the_recorded_file(self) -> None:
        blocks = {dit_block_of(name) for name in _recorded_shapes()} - {None}
        self.assertEqual(len(blocks), 48)
        order = dit_block_order(sorted(blocks))
        expected = ["noise_refiner.0", "noise_refiner.1", "perceiver.layers.0", "perceiver.layers.1", *(f"layers.{index}" for index in range(44))]
        self.assertEqual(order, expected)

    def test_the_tensors_outside_every_block(self) -> None:
        outside = {name.partition(".")[0] for name in _recorded_shapes() if dit_block_of(name) is None}
        self.assertEqual(outside, {"x_embedder", "t_embedder", "perceiver", "final_layer"})
        self.assertEqual(sorted(name for name in _recorded_shapes() if dit_block_of(name) is None and name.startswith("perceiver")), ["perceiver.latent_queries", "perceiver.norm_out.weight"])

    def test_an_unknown_block_is_refused_by_name(self) -> None:
        with self.assertRaisesRegex(ValueError, "неизвестный блок «single_blocks.0»"):
            dit_block_order(["layers.0", "single_blocks.0"])


if __name__ == "__main__":
    unittest.main()
