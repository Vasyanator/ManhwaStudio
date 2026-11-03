"""
File: tools/large_model_calibration/qwen_image21.py

Purpose:
The `qwen_image21` subcommand: Qwen Image 2.1 Turbo region edits measured through
the real `Qwen21EditService`. The matrix and the run are `vl_edit.py`'s; this file is
the model's `VlDriver`.

Key declarations:
- `DRIVER`, `add_parser()`, `run()`

Notes:
- A run edits the region alone (`references` empty): every size-dependent cost grows
  with the region, and an extra reference adds tokens the forecast already counts.
  3 sizes x 2 format pairs x GPU / CPU encoder is 12 combos.
- Region sizes larger than the largest measured one (the rule takes 4 MP) are
  extrapolated by the fitted lines.
"""

from __future__ import annotations

import argparse
from pathlib import Path

from modules.ai_backend.inpaint.qwen_image21.large_model import MODEL
from modules.ai_backend.inpaint.qwen_image21.params import Qwen21Options, Qwen21Request
from modules.ai_backend.inpaint.qwen_image21.wire import REGION_RULE

from . import vl_edit

DRIVER = vl_edit.VlDriver(
    name="qwen_image21",
    title="Qwen Image 2.1 Turbo",
    model=MODEL,
    options_type=Qwen21Options,
    request_type=Qwen21Request,
    service_module="modules.ai_backend.inpaint.qwen_image21.service",
    service_class="Qwen21EditService",
    dit_files={
        "bf16": "diffusion_models/qwen_image_2.1_turbo_bf16.safetensors",
        "q8_0": "transformer_gguf/qwen-image-2.1-turbo-Q8_0.gguf",
        "q6_k": "transformer_gguf/qwen-image-2.1-turbo-Q6_K.gguf",
        "q5_k_m": "transformer_gguf/qwen-image-2.1-turbo-Q5_K_M.gguf",
        "q4_k_m": "transformer_gguf/qwen-image-2.1-turbo-Q4_K_M.gguf",
    },
    encoder_files={
        "q8_0": "text_encoder_gguf/Qwen3VL-8B-Instruct-Q8_0.gguf",
        "q4_k_m": "text_encoder_gguf/Qwen3VL-8B-Instruct-Q4_K_M.gguf",
    },
    mmproj="text_encoder_gguf/mmproj-BF16.gguf",
    region_rule=REGION_RULE,
    default_sizes="512x512,1024x1024,1536x1024",
    root_env="MS_QWEN_IMAGE21_DIR",
    out_prefix="lmc_qwen_image21_",
)


def add_parser(subparsers: argparse._SubParsersAction) -> argparse.ArgumentParser:
    """Register the `qwen_image21` subcommand."""
    return vl_edit.add_parser(subparsers, DRIVER)


def run(parser: argparse.ArgumentParser, args: argparse.Namespace, *, repo_root: Path) -> int:
    """Run the subcommand; see `vl_edit.run`."""
    return vl_edit.run(DRIVER, parser, args, repo_root=repo_root)
