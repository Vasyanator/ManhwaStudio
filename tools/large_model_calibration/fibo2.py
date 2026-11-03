"""
File: tools/large_model_calibration/fibo2.py

Purpose:
The `fibo2` subcommand: Fibo 2.0 Edit Turbo region edits measured through the real
`Fibo2EditService`. The matrix and the run are `vl_edit.py`'s; this file is the
model's `VlDriver`.

Key declarations:
- `DRIVER`, `add_parser()`, `run()`

Notes:
- 512x512 and 1024x1024 span the encoder's whole range: the tower's thumbnail stops
  growing at `text_encoder.VISION_MAX_SIDE`, so a larger region costs the encoder
  nothing more, and 2 sizes x 2 format pairs x GPU / CPU encoder is 8 combos.
"""

from __future__ import annotations

import argparse
from pathlib import Path

from modules.ai_backend.inpaint.fibo2_edit.large_model import MODEL
from modules.ai_backend.inpaint.fibo2_edit.params import Fibo2Options, Fibo2Request
from modules.ai_backend.inpaint.fibo2_edit.wire import REGION_RULE

from . import vl_edit

DRIVER = vl_edit.VlDriver(
    name="fibo2",
    title="Fibo 2.0 Edit Turbo",
    model=MODEL,
    options_type=Fibo2Options,
    request_type=Fibo2Request,
    service_module="modules.ai_backend.inpaint.fibo2_edit.service",
    service_class="Fibo2EditService",
    dit_files={
        "bf16": "diffusion_models/fibo2_edit_turbo_bf16.safetensors",
        "q8_0": "transformer_gguf/turbo/fibo2_edit_turbo-Q8_0.gguf",
        "q6_k": "transformer_gguf/turbo/fibo2_edit_turbo-Q6_K.gguf",
        "q5_k_m": "transformer_gguf/turbo/fibo2_edit_turbo-Q5_K_M.gguf",
        "q4_k_m": "transformer_gguf/turbo/fibo2_edit_turbo-Q4_K_M.gguf",
    },
    encoder_files={
        "q8_0": "text_encoder_gguf/Qwen3VL-4B-Instruct-Q8_0.gguf",
        "q4_k_m": "text_encoder_gguf/Qwen3VL-4B-Instruct-Q4_K_M.gguf",
    },
    mmproj="text_encoder_gguf/mmproj-BF16.gguf",
    region_rule=REGION_RULE,
    default_sizes="512x512,1024x1024",
    root_env="MS_FIBO2_DIR",
    out_prefix="lmc_fibo2_",
)


def add_parser(subparsers: argparse._SubParsersAction) -> argparse.ArgumentParser:
    """Register the `fibo2` subcommand."""
    return vl_edit.add_parser(subparsers, DRIVER)


def run(parser: argparse.ArgumentParser, args: argparse.Namespace, *, repo_root: Path) -> int:
    """Run the subcommand; see `vl_edit.run`."""
    return vl_edit.run(DRIVER, parser, args, repo_root=repo_root)
