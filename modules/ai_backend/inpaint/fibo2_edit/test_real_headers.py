"""
File: modules/ai_backend/inpaint/fibo2_edit/test_real_headers.py

Purpose:
Opt-in check of the real Fibo 2.0 Edit Turbo DiT files against this port: for every file present
under `MS_FIBO_QWEN_DIR`, the header must build the Turbo model with its whole key set and
every shape (`dit.build_dit_meta`); the bf16 file's padding of `w13` / `w2` must be zeros, and the
Q8_0 weights must dequantize onto the bf16 ones within one quantization step.

Notes:
`MS_FIBO_QWEN_DIR` names the `side_models` directory. No GPU. Reads headers, plus two blocks' tensors of
one bf16 and one Q8_0 file by byte range (about 250 MB). A file that is absent, or shorter than its
header says, skips its test.
"""

from __future__ import annotations

import os
import unittest
from pathlib import Path

import torch

from ...runtime.gguf_layers import GgufLinear, dequantize
from ...runtime.tensor_container import open_tensor_reader, read_container_layout
from .config import Fibo2DitConfig
from .dit import build_dit_meta

_ROOT_ENV = "MS_FIBO_QWEN_DIR"
_PACKAGE = "Fibo-2.0-Edit-Turbo"

_BF16_FILE = Path("diffusion_models") / "fibo2_edit_turbo_bf16.safetensors"
_GGUF_FILES = {
    "q4_k_m": Path("transformer_gguf") / "turbo" / "fibo2_edit_turbo-Q4_K_M.gguf",
    "q8_0": Path("transformer_gguf") / "turbo" / "fibo2_edit_turbo-Q8_0.gguf",
}

#: The reference's hidden width, before the zero padding to whole 256-element blocks.
_REFERENCE_FFN = 9536

#: Steps of a Q8_0 block: its scale is the largest magnitude of the block over this.
_Q8_STEPS = 127

_TURBO = Fibo2DitConfig(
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


class RealHeaderTests(unittest.TestCase):
    def setUp(self) -> None:
        value = os.environ.get(_ROOT_ENV)
        if not value:
            self.skipTest(f"{_ROOT_ENV} is not set")
        self.root = Path(value) / _PACKAGE
        if not self.root.is_dir():
            self.skipTest(f"{self.root} is not a directory")

    def _file(self, relative: Path) -> Path:
        path = self.root / relative
        if not path.is_file():
            self.skipTest(f"{path} is absent")
        layout = read_container_layout(path)
        if max(span.end for span in layout.spans) + layout.data_start > path.stat().st_size:
            self.skipTest(f"{path} is still downloading")
        return path

    def test_the_bf16_file_builds_the_turbo_model(self) -> None:
        path = self._file(_BF16_FILE)
        model = build_dit_meta(read_container_layout(path).spans, source=path, format_id="bf16")
        self.assertEqual(model.config, _TURBO)
        self.assertFalse(any(isinstance(module, GgufLinear) for module in model.modules()))

    def test_every_gguf_file_builds_the_turbo_model(self) -> None:
        for format_id, relative in _GGUF_FILES.items():
            with self.subTest(format_id):
                path = self._file(relative)
                model = build_dit_meta(read_container_layout(path).spans, source=path, format_id=format_id)
                self.assertEqual(model.config, _TURBO)
                self.assertEqual(sum(isinstance(module, GgufLinear) for module in model.modules()), 199)

    def test_the_padding_of_the_feed_forward_is_zero(self) -> None:
        path = self._file(_BF16_FILE)
        with open_tensor_reader(path) as reader:
            spans = {span.name: span for span in read_container_layout(path).spans}
            w2 = reader.read_tensor(spans["layers.0.feed_forward.w2.weight"])
            w13 = reader.read_tensor(spans["layers.0.feed_forward.w13.weight"])
        width = _TURBO.ffn_dim
        self.assertEqual(int(w2[:, _REFERENCE_FFN:].count_nonzero()), 0)
        self.assertEqual(int(w13[_REFERENCE_FFN:width].count_nonzero()), 0)
        self.assertEqual(int(w13[width + _REFERENCE_FFN :].count_nonzero()), 0)
        self.assertGreater(int(w2[:, :_REFERENCE_FFN].count_nonzero()), 0)

    def test_q8_rows_dequantize_to_the_bf16_weights(self) -> None:
        bf16_path, gguf_path = self._file(_BF16_FILE), self._file(_GGUF_FILES["q8_0"])
        name = "layers.6.cross_attention.to_q.weight"
        with open_tensor_reader(bf16_path) as reader:
            span = next(span for span in read_container_layout(bf16_path).spans if span.name == name)
            exact = reader.read_tensor(span).float()
        with open_tensor_reader(gguf_path) as reader:
            span = next(span for span in read_container_layout(gguf_path).spans if span.name == name)
            rows = reader.read_tensor(span)
        self.assertIsNotNone(span.quant_type)
        restored = dequantize(rows, int(span.quant_type), row_elements=exact.shape[-1]).float()
        # A whole step of the largest block: half a step is the quantization error, the rest bf16 rounding.
        self.assertLess((restored - exact).abs().max().item(), exact.abs().max().item() / _Q8_STEPS)


if __name__ == "__main__":
    unittest.main()
