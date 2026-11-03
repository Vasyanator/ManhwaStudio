"""
File: modules/ai_backend/inpaint/qwen_image21/test_real_headers_dit.py

Purpose:
Opt-in check of the real Qwen Image 2.1 Turbo DiT files against this port: every
`transformer_gguf/*.gguf` and `diffusion_models/*.safetensors` header passes
`dit.require_dit_file`, and a GGUF's quantized layers swap into a meta DiT.

Notes:
Skipped unless `MS_FIBO_QWEN_DIR` names the `side_models` directory. Reads
headers only: no tensor is loaded, no GPU is used.
"""

from __future__ import annotations

import logging
import os
import unittest
from pathlib import Path

import torch

from ...runtime.gguf_layers import swap_gguf_modules
from .dit import QwenImage21Dit, require_dit_file

log = logging.getLogger(__name__)

_ROOT_ENV = "MS_FIBO_QWEN_DIR"
_DIRECTORY = "Qwen-Image-2.1-Turbo"


def _files() -> list[Path]:
    """The DiT files present under `MS_FIBO_QWEN_DIR`."""
    root = os.environ.get(_ROOT_ENV)
    if not root:
        log.info("%s is not set: the real DiT headers are not checked", _ROOT_ENV)
        return []
    package = Path(root) / _DIRECTORY
    return [*sorted((package / "transformer_gguf").glob("*.gguf")), *sorted((package / "diffusion_models").glob("*.safetensors"))]


class RealHeaderTests(unittest.TestCase):
    def test_every_present_file_describes_the_model(self) -> None:
        files = _files()
        if not files:
            self.skipTest(f"{_ROOT_ENV} names no DiT file")
        for path in files:
            with self.subTest(path.name):
                quantized = require_dit_file(path, format_id=path.stem)
                if path.suffix == ".safetensors":
                    self.assertEqual(quantized, {})
                    continue
                self.assertTrue(quantized)
                with torch.device("meta"):
                    model = QwenImage21Dit()
                self.assertEqual(swap_gguf_modules(model, quantized, compute_dtype=torch.bfloat16), len(quantized))
