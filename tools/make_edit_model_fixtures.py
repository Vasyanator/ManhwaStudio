"""Record the conformance fixtures of the Fibo 2.0 Edit and Qwen-Image 2.1 ports.

File: tools/make_edit_model_fixtures.py

Why this script exists
----------------------
`modules/ai_backend/inpaint/fibo2_edit/` and `inpaint/qwen_image21/` are ports of the
diffusers 0.42.1 / transformers 5.x model code, while the project venv pins older releases
that do not contain those models. This script runs the REFERENCE classes on tiny seeded random
models and writes what they answer, so the ports are conformance-tested against recorded floats
instead of hand-written expectations. No weight of any real model is read or stored.

How to run
----------
Only in an isolated scratch venv, never the project venv (the version gate refuses it)::

    uv venv --python 3.11 <venv>
    VIRTUAL_ENV=<venv> uv pip install torch diffusers==0.42.1 'transformers>=5.17,<6' \
        accelerate safetensors numpy pillow
    <venv>/bin/python -I tools/make_edit_model_fixtures.py --out modules/ai_backend/inpaint

`--out` is the directory that holds the two packages. The script imports no project code, reads
nothing from the repository, makes no network call and writes only the JSON files listed in
`FIXTURES`. A re-run with the same versions on the same machine gives byte-equal files.

Output schema (one JSON per model, each under `MAX_FIXTURE_BYTES`)
------------------------------------------------------------------
`{config, state, inputs, outputs, versions}`:

- `config`: everything needed to rebuild the tiny model. The reference constructor's arguments,
  plus the values that constructor hard-codes where the fixture differs (see below).
- `state`: `{key: {shape, b64_f32le}}`, the reference `state_dict()`, keys unchanged (diffusers /
  transformers names).
- `inputs`, `outputs`: `{case: {name: value}}`. A float tensor is `{shape, b64_f32le}`
  (base64 of little-endian float32, C order), an integer or bool tensor is `{shape, ints}`, and a
  scalar is a plain JSON number.
- `versions`: the packages that produced the file, and the seed.

What a consumer must know
-------------------------
- Tiny models differ from the real configs in two places a port tends to hard-code: the RoPE axes
  are (4, 6, 6) (head dim 16), and the Fibo `t_embedder` hidden width is 16, not 1024 (at 1024 that
  one module would take 1.6 MB of the 2 MB budget). Same class, same maths. Fibo keeps the real
  gist parameters, RoPE theta, planes and scale, so `gist_count` and the plane ids are the real ones.
- Fibo: `state` keeps diffusers' separate `to_q` / `to_k` / `to_v` and `w1` / `w2` / `w3`. The port
  uses Comfy's fused keys, so its test maps them, by module:
  `*.attention` (main and refiner blocks): `to_q`, `to_k`, `to_v` -> `qkv` (rows q, k, v),
  `to_out.0` -> `out`, `norm_q` -> `q_norm`, `norm_k` -> `k_norm`;
  `*.cross_attention` and `perceiver.layers.*.self_attention`: `to_k`, `to_v` -> `to_kv` (rows k, v),
  `to_out.0` -> `to_out`, `to_q` and the norms keep their names;
  `feed_forward` and `ffn`: `w1`, `w3` -> `w13` (rows w1, w3), `w2` zero padded on the columns to the
  port's hidden width. `config.ffn_hidden_dim` is the diffusers width (64 here).
- Qwen DiT: `img_mlp.gate_layer` + `img_mlp.proj` form Comfy's `gate_up`, gate first.
- Every state tensor gets seeded noise on top of the constructor's init: the constructors leave
  `cross_attn_gate` and `text_norm.weight` at zero, which would make the fixture blind to those
  paths.
- Qwen3-VL: `state` is `Qwen3VLModel`'s (`visual.*`, `language_model.*`, no `lm_head`). `config` is
  in the official config.json form (`rope_scaling`), which both transformers 4.57 and 5.x read.
  `hidden_states` are as transformers 5.x returns them: entry 0 is the embeddings, entry k is the
  output of decoder layer k - 1 BEFORE that layer's deepstack addition, and the last entry is the
  NORMED output, so it is not the raw last layer. Under transformers 4.57 entry k is the input of
  layer k, so entries 1..deepstack count there carry the addition and differ from these at the image
  tokens by exactly the deepstack feature. The other entries, `raw_last_layer` and `position_ids`
  agree across the two, within float32 rounding (seen: 2e-6), so a test running a model on another
  release needs that tolerance.

Coverage (file -> cases)
------------------------
- `fibo2_edit/fixtures/fibo2_dit_conformance.json`: 2 refiner, 2 Perceiver and 4 main blocks,
  injection at 1 and 3. `with_reference` (per-token modulation, 320 gist tokens from a 300 token
  text, reference of a different size than the image) and `no_reference` (global modulation).
- `fibo2_edit/fixtures/fibo2_encoder_conformance.json`: the tiny Qwen3-VL below plus the Fibo
  bundle math (`outputs.vision.bundles`) over a tiny layer tap, `config.bundle_layers`.
- `qwen_image21/fixtures/qwen_dit_conformance.json`: 3 blocks, one reference. `kv_cache_on`
  (extract pass, cached pass, the stored K / V per block) and `kv_cache_off` (the same two
  passes, the same inputs, no cache).
- `qwen_image21/fixtures/qwen_vae_conformance.json`: one frame, 4 channels, encode (mode,
  normalized latents) and decode (first chunk, clamped).
- `qwen_image21/fixtures/qwen3vl_encoder_conformance.json`: 4 text layers + 2 vision blocks (2
  deepstack levels, so the tap entries 3 and up lie past them, as all real taps do), one image: rope
  index, merged and deepstack image features, `hidden_states`, the raw last layer and
  the normed one.
"""

from __future__ import annotations

import argparse
import base64
import json
import logging
import platform
from collections.abc import Sequence
from pathlib import Path
from typing import Any

import accelerate
import diffusers
import numpy as np
import safetensors
import torch
import transformers
from diffusers import AutoencoderKLQwenImage21, BriaFibo2Transformer2DModel, QwenImage21Transformer2DModel
from diffusers.models.transformers.transformer_bria_fibo2 import TimestepEmbedder, compute_gist_count
from diffusers.models.transformers.transformer_qwenimage21 import QwenImage21KVCache
from transformers import Qwen3VLConfig, Qwen3VLModel

log = logging.getLogger(__name__)

EXPECTED_DIFFUSERS = "0.42.1"
MIN_TRANSFORMERS = (5, 17)
MAX_FIXTURE_BYTES = 2_000_000

# One seed per model: a change to one recorder never moves another model's bytes.
SEED_FIBO_DIT = 20261101
SEED_QWEN_DIT = 20261102
SEED_QWEN_VAE = 20261103
SEED_QWEN3VL = 20261104

# Added to every state tensor, see the file header. Large enough that a port that drops a gated path
# misses by far more than float32 rounding, small enough that the decoder stays below its clamp.
STATE_NOISE_STD = 0.1

# First two steps of the Turbo schedule, `pipeline_qwenimage21.py` via the Turbo `model_index.json`.
QWEN_PASS_SIGMAS = (1.0, 0.978453)
# Any sigma above 0 tells noisy from clean tokens; this is the second of four Turbo steps.
FIBO_SIGMA = 0.75

FIBO_TEXT_LENGTH = 300
FIBO_EXPECTED_GIST = 320
# Layers tapped for the tiny bundle math: three bundles of three. Entries 0 and 3 only: entries 1 and 2 sit
# inside the deepstack layers, where transformers 4.57 and 5.x disagree (file header), and entry 4 is the
# normed output. Every real Fibo tap (5 and up, with 3 deepstack layers) is clear of both, as these are.
FIBO_BUNDLE_LAYERS = ((0, 3, 0), (3, 0, 3), (0, 3, 3))

# Largest allowed distance between a cached and an uncached pass. A larger one means the fixture was
# recorded with a wrong layout, not that float32 rounded differently.
KV_AGREEMENT_TOLERANCE = 1e-4


class FixtureError(RuntimeError):
    """A recording cannot be trusted or written; the message names the model and the check."""


def encode_float_tensor(tensor: torch.Tensor) -> dict[str, Any]:
    """Serialize a float tensor as `{shape, b64_f32le}`.

    Raises FixtureError for a non-float32 or non-finite tensor: casting would not record what the
    reference computed, and NaN would pass every later comparison silently.
    """
    data = tensor.detach().cpu()
    if data.dtype != torch.float32:
        raise FixtureError(f"expected float32, got {data.dtype}")
    if not bool(torch.isfinite(data).all()):
        raise FixtureError(f"non-finite values in a tensor of shape {list(data.shape)}")
    raw = data.contiguous().numpy().astype("<f4").tobytes()
    return {"shape": list(data.shape), "b64_f32le": base64.b64encode(raw).decode("ascii")}


def encode_int_tensor(tensor: torch.Tensor) -> dict[str, Any]:
    """Serialize an integer or bool tensor as `{shape, ints}` (flat, C order)."""
    data = tensor.detach().cpu().to(torch.int64)
    return {"shape": list(data.shape), "ints": data.flatten().tolist()}


def encode_state(model: torch.nn.Module) -> dict[str, dict[str, Any]]:
    """`state_dict()` of `model` in the fixture form, keys unchanged."""
    return {key: encode_float_tensor(value) for key, value in model.state_dict().items()}


def add_state_noise(model: torch.nn.Module, seed: int) -> None:
    """Add seeded normal noise to every state tensor, in sorted key order.

    Raises FixtureError for a non-float state tensor, which `encode_state` could not record anyway.
    """
    generator = torch.Generator().manual_seed(seed)
    state = model.state_dict()
    with torch.no_grad():
        for key in sorted(state):
            tensor = state[key]
            if not tensor.is_floating_point():
                raise FixtureError(f"non-float state tensor {key}: {tensor.dtype}")
            noise = torch.randn(tensor.shape, generator=generator, dtype=tensor.dtype)
            tensor.add_(noise * STATE_NOISE_STD)


def randn(generator: torch.Generator, *shape: int) -> torch.Tensor:
    """Standard normal float32 tensor of `shape` from `generator`."""
    return torch.randn(shape, generator=generator, dtype=torch.float32)


def tiny_fibo_config() -> dict[str, Any]:
    """Constructor arguments of the tiny Fibo transformer.

    Gist parameters, RoPE theta, `axes_lens` and `t_scale` stay at their real values; `axes_dims` sums
    to the tiny head dim 16. Dim 32 is the tiny end: `(dim * 8 // 3) // 64 * 64` is zero below dim 24.
    """
    return {
        "in_channels": 4,
        "patch_size": 2,
        "dim": 32,
        "n_layers": 4,
        "n_refiner_layers": 2,
        "n_heads": 2,
        "norm_eps": 1e-5,
        "cap_feat_dim": 12,
        "injection_layer_ids": [1, 3],
        "perceiver_num_layers": 2,
        "min_num_gist_tokens": 256,
        "max_num_gist_tokens": 512,
        "gist_step": 64,
        "gist_min_text_len": 256,
        "gist_max_text_len": 2048,
        "rope_theta": 256.0,
        "t_scale": 1000.0,
        "axes_dims": [4, 6, 6],
        "axes_lens": [2048, 512, 512],
    }


def run_fibo_case(
    model: BriaFibo2Transformer2DModel,
    latents: torch.Tensor,
    bundles: torch.Tensor,
    reference: torch.Tensor | None,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Run one forward; return the recorded `(inputs, outputs)` of that case.

    `image_tokens`, `reference_tokens` and the RoPE ids are the reference's own patchify and grids, so
    a token-level port reads them instead of re-deriving the order it has to prove.
    """
    timestep = torch.tensor([FIBO_SIGMA], dtype=torch.float32)
    context = None if reference is None else [reference]
    velocity = model(latents, timestep, bundles, context_latents=context, return_dict=False)[0]

    patch = model.config.patch_size
    plane = model.config.max_num_gist_tokens + 1
    rows, columns = latents.shape[2] // patch, latents.shape[3] // patch
    inputs: dict[str, Any] = {
        "sigma": FIBO_SIGMA,
        "latents": encode_float_tensor(latents),
        "image_tokens": encode_float_tensor(model._patchify(latents)),
        "image_ids": encode_int_tensor(model.create_coordinate_grid((1, rows, columns), (plane, 0, 0))),
        "encoder_hidden_states": encode_float_tensor(bundles),
    }
    if reference is not None:
        ref_rows, ref_columns = reference.shape[2] // patch, reference.shape[3] // patch
        inputs["context_latents"] = encode_float_tensor(reference)
        inputs["reference_tokens"] = encode_float_tensor(model._patchify(reference))
        inputs["reference_ids"] = encode_int_tensor(
            model.create_coordinate_grid((1, ref_rows, ref_columns), (plane + 1, 0, 0))
        )
    outputs = {
        "velocity": encode_float_tensor(velocity),
        "velocity_tokens": encode_float_tensor(model._patchify(velocity)),
    }
    return inputs, outputs


def record_fibo_dit() -> dict[str, Any]:
    """Record the tiny BriaFibo2 transformer with and without a reference image."""
    arguments = tiny_fibo_config()
    torch.manual_seed(SEED_FIBO_DIT)
    model = BriaFibo2Transformer2DModel(**arguments)
    # The constructor hard-codes the hidden width of this one module. Rebuilding it with the same class
    # keeps the maths and frees the size budget (file header).
    mid_size = 16
    model.t_embedder = TimestepEmbedder(arguments["dim"], mid_size=mid_size)
    model = model.eval()
    add_state_noise(model, SEED_FIBO_DIT + 1)
    # The gates start at zero, so noise alone left one injection block almost closed. Fixed, distinct values
    # keep both bundles visible in the output: a port that swaps them misses by far more than rounding.
    model.layers[1].cross_attn_gate.fill_(0.5)
    model.layers[3].cross_attn_gate.fill_(-0.4)

    gist = compute_gist_count(
        [FIBO_TEXT_LENGTH],
        min_gist=arguments["min_num_gist_tokens"],
        max_gist=arguments["max_num_gist_tokens"],
        gist_step=arguments["gist_step"],
        min_text_len=arguments["gist_min_text_len"],
        max_text_len=arguments["gist_max_text_len"],
    )[0]
    if gist != FIBO_EXPECTED_GIST:
        raise FixtureError(f"fibo dit: {FIBO_TEXT_LENGTH} tokens gave {gist} gist tokens, not {FIBO_EXPECTED_GIST}")

    generator = torch.Generator().manual_seed(SEED_FIBO_DIT + 2)
    channels = arguments["in_channels"]
    latents = randn(generator, 1, channels, 4, 6)
    reference = randn(generator, 1, channels, 4, 4)
    bundle_count = 1 + len(arguments["injection_layer_ids"])
    bundles = randn(generator, 1, bundle_count, FIBO_TEXT_LENGTH, arguments["cap_feat_dim"])

    with_inputs, with_outputs = run_fibo_case(model, latents, bundles, reference)
    without_inputs, without_outputs = run_fibo_case(model, latents, bundles, None)
    with_outputs["gist_count"] = gist
    without_outputs["gist_count"] = gist
    if with_outputs["velocity"] == without_outputs["velocity"]:
        raise FixtureError("fibo dit: the reference changed nothing")

    config = {
        **arguments,
        "t_embedder_mid_size": mid_size,
        "t_embedder_frequency_size": model.t_embedder.frequency_embedding_size,
        "ffn_hidden_dim": model.layers[0].feed_forward.w1.out_features,
    }
    return {
        "config": config,
        "state": encode_state(model),
        "inputs": {"with_reference": with_inputs, "no_reference": without_inputs},
        "outputs": {"with_reference": with_outputs, "no_reference": without_outputs},
    }


def tiny_qwen_dit_config() -> dict[str, Any]:
    """Constructor arguments of the tiny QwenImage21 transformer; `axes_dims_rope` sums to the head dim."""
    return {
        "patch_size": 1,
        "in_channels": 8,
        "out_channels": 8,
        "num_layers": 3,
        "attention_head_dim": 16,
        "num_attention_heads": 2,
        "context_in_dim": 16,
        "mlp_ratio": 3,
        "axes_dims_rope": [4, 6, 6],
        "eps": 1e-6,
        "causal_condition": True,
    }


def qwen_token_layout(text_before: int, text_after: int, grid: tuple[int, int]) -> tuple[torch.Tensor, list[list[tuple[int, int, int]]]]:
    """`(img_mask, img_shapes)` of one reference and a target of the same `grid` (latent rows, columns).

    One vision slot stands for 2x2 latent tokens. The mask covers the encoder sequence (text, reference
    slots, text) and then the target's slots, as `pipeline_qwenimage21.py` appends them.
    """
    slots = grid[0] * grid[1] // 4
    flags = [False] * text_before + [True] * slots + [False] * text_after + [True] * slots
    shape = (1, grid[0], grid[1])
    return torch.tensor([flags], dtype=torch.bool), [[shape, shape]]


def run_qwen_passes(
    model: QwenImage21Transformer2DModel,
    prefix_latents: torch.Tensor,
    targets: Sequence[torch.Tensor],
    text: torch.Tensor,
    img_mask: torch.Tensor,
    img_shapes: list[list[tuple[int, int, int]]],
    cache: QwenImage21KVCache | None,
) -> list[torch.Tensor]:
    """Run one pass per entry of `targets`; return the target velocity of each.

    With `cache`, the first pass extracts and the later ones decode, as the pipeline's loop does.
    """
    velocities = []
    for index, (sigma, target) in enumerate(zip(QWEN_PASS_SIGMAS[: len(targets)], targets, strict=True)):
        mode = None if cache is None else ("extract" if index == 0 else "cached")
        output = model(
            hidden_states=torch.cat([prefix_latents, target], dim=1),
            encoder_hidden_states=text,
            timestep=torch.tensor([sigma], dtype=torch.float32),
            img_shapes=img_shapes,
            img_mask=img_mask,
            kv_cache=cache,
            kv_cache_mode=mode,
            return_dict=False,
        )[0]
        velocities.append(output[:, -target.shape[1] :])
    return velocities


def record_qwen_dit() -> dict[str, Any]:
    """Record the tiny QwenImage21 transformer over two passes, with and without the KV cache.

    The second pass's target is the Euler step of the CACHED run's first pass, and the uncached run
    takes the same targets, so the two cases differ only in the cache.
    """
    arguments = tiny_qwen_dit_config()
    torch.manual_seed(SEED_QWEN_DIT)
    model = QwenImage21Transformer2DModel(**arguments).eval()
    add_state_noise(model, SEED_QWEN_DIT + 1)

    text_before, text_after = 3, 5
    grid = (4, 6)
    tokens = grid[0] * grid[1]
    img_mask, img_shapes = qwen_token_layout(text_before, text_after, grid)
    text_length = text_before + tokens // 4 + text_after

    generator = torch.Generator().manual_seed(SEED_QWEN_DIT + 2)
    channels = arguments["in_channels"]
    reference = randn(generator, 1, tokens, channels)
    first_target = randn(generator, 1, tokens, channels)
    text = randn(generator, 1, text_length, arguments["context_in_dim"])

    cache = QwenImage21KVCache(arguments["num_layers"])
    first = run_qwen_passes(model, reference, [first_target], text, img_mask, img_shapes, cache)[0]
    second_target = first_target + (QWEN_PASS_SIGMAS[1] - QWEN_PASS_SIGMAS[0]) * first
    targets = [first_target, second_target]

    # The extract pass is repeated with a fresh cache so that one call of `run_qwen_passes` is one case.
    cache = QwenImage21KVCache(arguments["num_layers"])
    cached = run_qwen_passes(model, reference, targets, text, img_mask, img_shapes, cache)
    plain = run_qwen_passes(model, reference, targets, text, img_mask, img_shapes, None)
    distance = max(float((a - b).abs().max()) for a, b in zip(cached, plain, strict=True))
    if distance > KV_AGREEMENT_TOLERANCE:
        raise FixtureError(f"qwen dit: cached and uncached passes differ by {distance}")
    log.info("qwen dit: cached vs uncached max abs difference %.3e", distance)

    layers = [cache.get_layer(index) for index in range(arguments["num_layers"])]
    inputs = {
        "sigmas": list(QWEN_PASS_SIGMAS),
        "reference_latents": encode_float_tensor(reference),
        "target_latents": [encode_float_tensor(target) for target in targets],
        "encoder_hidden_states": encode_float_tensor(text),
        "img_mask": encode_int_tensor(img_mask),
        "img_shapes": [[list(shape) for shape in img_shapes[0]]],
    }
    return {
        "config": arguments,
        "state": encode_state(model),
        "inputs": {"kv_cache_on": inputs, "kv_cache_off": inputs},
        "outputs": {
            "kv_cache_on": {
                "target_velocity": [encode_float_tensor(velocity) for velocity in cached],
                "prefix_k": [encode_float_tensor(layer.get()[0]) for layer in layers],
                "prefix_v": [encode_float_tensor(layer.get()[1]) for layer in layers],
            },
            "kv_cache_off": {"target_velocity": [encode_float_tensor(velocity) for velocity in plain]},
        },
    }


def tiny_qwen_vae_config() -> dict[str, Any]:
    """Constructor arguments of the tiny VAE: the real topology, tiny widths, 8 latent channels.

    `latents_mean` / `latents_std` are the first 8 entries of the real config's lists.
    """
    return {
        "base_dim": 3,
        "decoder_base_dim": 4,
        "z_dim": 8,
        "dim_mult": [1, 2, 4, 8, 8],
        "num_res_blocks": 2,
        "attn_scales": [],
        "temperal_downsample": [False, True, True, True],
        "dropout": 0.0,
        "latents_mean": [0.5126, 0.7721, -0.0631, 1.3506, -0.7855, -2.1025, -0.3458, 1.3722],
        "latents_std": [3.2001, 3.2936, 3.4321, 3.0091, 3.1061, 4.0379, 4.0705, 3.791],
        "is_residual": True,
        "in_channels": 4,
        "out_channels": 4,
        "patch_size": None,
        "scale_factor_temporal": 8,
        "scale_factor_spatial": 16,
    }


def record_qwen_vae() -> dict[str, Any]:
    """Record one frame through the tiny VAE: encode mode, normalized latents and the clamped decode.

    The frame is RGB in -1..1 with opaque alpha 1, as the pipeline feeds it.
    """
    arguments = tiny_qwen_vae_config()
    torch.manual_seed(SEED_QWEN_VAE)
    model = AutoencoderKLQwenImage21(**arguments).eval()
    add_state_noise(model, SEED_QWEN_VAE + 1)

    generator = torch.Generator().manual_seed(SEED_QWEN_VAE + 2)
    colour = torch.tanh(randn(generator, 1, 3, 1, 32, 48))
    frame = torch.cat([colour, torch.ones(1, 1, 1, 32, 48)], dim=1)

    latents = model.encode(frame).latent_dist.mode()
    z_dim = arguments["z_dim"]
    mean = torch.tensor(arguments["latents_mean"], dtype=torch.float32).view(1, z_dim, 1, 1, 1)
    std = torch.tensor(arguments["latents_std"], dtype=torch.float32).view(1, z_dim, 1, 1, 1)
    normalized = (latents - mean) / std
    decoded = model.decode(latents, return_dict=False)[0]

    saturated = float((decoded.abs() >= 1.0).float().mean())
    if saturated > 0.5:
        raise FixtureError(f"qwen vae: {saturated:.0%} of the decode sits on the clamp, the output is blind")
    log.info("qwen vae: %.1f%% of the decode on the clamp", saturated * 100.0)
    return {
        "config": arguments,
        "state": encode_state(model),
        "inputs": {"one_frame": {"frame": encode_float_tensor(frame)}},
        "outputs": {
            "one_frame": {
                "latents_mode": encode_float_tensor(latents),
                "latents_normalized": encode_float_tensor(normalized),
                "decoded": encode_float_tensor(decoded),
            }
        },
    }


def tiny_qwen3vl_config() -> dict[str, Any]:
    """The tiny Qwen3-VL in the official config.json form (`rope_scaling` next to `rope_theta`).

    `mrope_section` sums to half the text head dim; `deepstack_visual_indexes` feeds text layers 0 and 1.
    Four text layers leave entries past the deepstack zone, see `FIBO_BUNDLE_LAYERS`.
    """
    return {
        "image_token_id": 61,
        "video_token_id": 62,
        "vision_start_token_id": 60,
        "vision_end_token_id": 63,
        "tie_word_embeddings": False,
        "text_config": {
            "attention_bias": False,
            "attention_dropout": 0.0,
            "head_dim": 16,
            "hidden_act": "silu",
            "hidden_size": 32,
            "intermediate_size": 64,
            "max_position_embeddings": 256,
            "num_attention_heads": 2,
            "num_hidden_layers": 4,
            "num_key_value_heads": 2,
            "rms_norm_eps": 1e-6,
            "use_cache": False,
            "vocab_size": 64,
            "rope_theta": 5000000,
            "rope_scaling": {"mrope_interleaved": True, "mrope_section": [4, 2, 2], "rope_type": "default"},
        },
        "vision_config": {
            "deepstack_visual_indexes": [0, 1],
            "depth": 2,
            "hidden_act": "gelu_pytorch_tanh",
            "hidden_size": 16,
            "in_channels": 3,
            "intermediate_size": 32,
            "num_heads": 2,
            "num_position_embeddings": 16,
            "out_hidden_size": 32,
            "patch_size": 4,
            "spatial_merge_size": 2,
            "temporal_patch_size": 2,
        },
    }


def fibo_bundles(hidden_states: Sequence[torch.Tensor]) -> torch.Tensor:
    """Fibo's bundle math over the tiny tap, `(1, bundles, length, 3 * hidden)`.

    Same expression as `pipeline_bria_fibo2.py` `_get_prompt_embeds`, which only exists there as a
    method needing a real processor and encoder.
    """
    normalized = {}
    for layer in sorted({layer for layers in FIBO_BUNDLE_LAYERS for layer in layers}):
        states = hidden_states[layer].float()
        normalized[layer] = states * torch.rsqrt(states.pow(2).mean(dim=-1, keepdim=True) + 1e-6)
    bundles = [torch.cat([normalized[layer] for layer in layers], dim=-1) for layers in FIBO_BUNDLE_LAYERS]
    return torch.stack(bundles, dim=1)


def record_qwen3vl() -> dict[str, Any]:
    """Record the tiny Qwen3-VL on one prompt with one 4 x 6 patch-group image.

    Runs the model once with a capture on the input of `language_model.norm` (the raw last layer) and
    once with diffusers' neutralizing hook, and refuses unless both give the same bytes and differ from
    the normed output. Otherwise the fixture would pin the very trap it exists to expose.
    """
    arguments = tiny_qwen3vl_config()
    torch.manual_seed(SEED_QWEN3VL)
    model = Qwen3VLModel(Qwen3VLConfig(**arguments)).eval()
    add_state_noise(model, SEED_QWEN3VL + 1)

    start, image, end = (arguments[name] for name in ("vision_start_token_id", "image_token_id", "vision_end_token_id"))
    vision = arguments["vision_config"]
    merge = vision["spatial_merge_size"]
    grid_rows, grid_columns = 4, 6
    slots = grid_rows * grid_columns // merge**2
    tokens = [1, 2, 3, start] + [image] * slots + [end, 4, 5, 6, 7]
    input_ids = torch.tensor([tokens], dtype=torch.long)
    attention_mask = torch.ones_like(input_ids)
    mm_token_type_ids = (input_ids == image).to(torch.long)
    image_grid_thw = torch.tensor([[1, grid_rows, grid_columns]], dtype=torch.long)

    generator = torch.Generator().manual_seed(SEED_QWEN3VL + 2)
    patch_values = vision["in_channels"] * vision["temporal_patch_size"] * vision["patch_size"] ** 2
    pixel_values = torch.tanh(randn(generator, grid_rows * grid_columns, patch_values))

    arguments_in = {
        "input_ids": input_ids,
        "attention_mask": attention_mask,
        "pixel_values": pixel_values,
        "image_grid_thw": image_grid_thw,
        "mm_token_type_ids": mm_token_type_ids,
        "output_hidden_states": True,
    }
    position_ids, _ = model.get_rope_index(
        input_ids, mm_token_type_ids, image_grid_thw=image_grid_thw, attention_mask=attention_mask
    )
    features = model.get_image_features(pixel_values, image_grid_thw, return_dict=True)

    captured: list[torch.Tensor] = []
    norm = model.language_model.norm
    handle = norm.register_forward_hook(lambda _module, args, _output: captured.append(args[0].clone()))
    try:
        answer = model(**arguments_in)
    finally:
        handle.remove()
    if len(captured) != 1:
        raise FixtureError(f"qwen3-vl: expected one norm call, saw {len(captured)}")
    raw_last = captured[0]

    handle = norm.register_forward_hook(lambda _module, args, _output: args[0])
    try:
        neutralized = model(**arguments_in)
    finally:
        handle.remove()
    if not torch.equal(neutralized.hidden_states[-1], raw_last):
        raise FixtureError("qwen3-vl: the diffusers hook does not give the captured raw last layer")
    if torch.equal(answer.last_hidden_state, raw_last):
        raise FixtureError("qwen3-vl: the normed output equals the raw last layer")

    inputs = {
        "input_ids": encode_int_tensor(input_ids),
        "attention_mask": encode_int_tensor(attention_mask),
        "mm_token_type_ids": encode_int_tensor(mm_token_type_ids),
        "image_grid_thw": encode_int_tensor(image_grid_thw),
        "pixel_values": encode_float_tensor(pixel_values),
    }
    outputs = {
        "position_ids": encode_int_tensor(position_ids),
        "image_embeds": encode_float_tensor(torch.cat(features.pooler_output, dim=0)),
        "deepstack_features": [encode_float_tensor(torch.cat(level, dim=0)) for level in features.deepstack_features],
        "hidden_states": [encode_float_tensor(states) for states in answer.hidden_states],
        "raw_last_layer": encode_float_tensor(raw_last),
        "normed_last_layer": encode_float_tensor(answer.last_hidden_state),
    }
    return {
        "config": arguments,
        "state": encode_state(model),
        "inputs": {"vision": inputs},
        "outputs": {"vision": outputs},
        # Not part of the document: the Fibo fixture derives its bundles from these.
        "_hidden_states": list(answer.hidden_states),
    }


def fixture_versions(seed: int) -> dict[str, Any]:
    """The packages and interpreter behind a fixture, plus its seed."""
    return {
        "accelerate": accelerate.__version__,
        "diffusers": diffusers.__version__,
        "numpy": np.__version__,
        "python": platform.python_version(),
        "safetensors": safetensors.__version__,
        "seed": seed,
        "torch": torch.__version__,
        "transformers": transformers.__version__,
    }


def write_fixture(path: Path, document: dict[str, Any]) -> None:
    """Write `document` as canonical JSON (sorted keys, one trailing newline).

    Raises FixtureError above `MAX_FIXTURE_BYTES`, before anything is written.
    """
    text = json.dumps(document, indent=1, sort_keys=True, ensure_ascii=True) + "\n"
    size = len(text.encode("ascii"))
    if size > MAX_FIXTURE_BYTES:
        raise FixtureError(f"{path.name}: {size} bytes is above the {MAX_FIXTURE_BYTES} byte limit")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="ascii")
    log.info("wrote %s, %d bytes", path, size)


def check_versions() -> None:
    """Refuse anything but the reference releases: a fixture from another release would pin other maths."""
    if diffusers.__version__ != EXPECTED_DIFFUSERS:
        raise FixtureError(f"diffusers {diffusers.__version__} installed, the reference is {EXPECTED_DIFFUSERS}")
    major, minor = (int(part) for part in transformers.__version__.split(".")[:2])
    if (major, minor) < MIN_TRANSFORMERS or major != MIN_TRANSFORMERS[0]:
        raise FixtureError(f"transformers {transformers.__version__} installed, the reference is 5.x >= 5.17")


def record_all(out: Path) -> None:
    """Record every fixture under `out` (the directory holding `fibo2_edit/` and `qwen_image21/`)."""
    fibo_dir = out / "fibo2_edit" / "fixtures"
    qwen_dir = out / "qwen_image21" / "fixtures"

    write_fixture(
        fibo_dir / "fibo2_dit_conformance.json", {**record_fibo_dit(), "versions": fixture_versions(SEED_FIBO_DIT)}
    )
    write_fixture(
        qwen_dir / "qwen_dit_conformance.json", {**record_qwen_dit(), "versions": fixture_versions(SEED_QWEN_DIT)}
    )
    write_fixture(
        qwen_dir / "qwen_vae_conformance.json", {**record_qwen_vae(), "versions": fixture_versions(SEED_QWEN_VAE)}
    )

    encoder = record_qwen3vl()
    hidden_states = encoder.pop("_hidden_states")
    versions = fixture_versions(SEED_QWEN3VL)
    write_fixture(qwen_dir / "qwen3vl_encoder_conformance.json", {**encoder, "versions": versions})
    # One tiny model, two files: a Fibo test must not read another domain's package.
    fibo_encoder = {
        **encoder,
        "config": {**encoder["config"], "bundle_layers": [list(layers) for layers in FIBO_BUNDLE_LAYERS]},
        "outputs": {"vision": {**encoder["outputs"]["vision"], "bundles": encode_float_tensor(fibo_bundles(hidden_states))}},
    }
    write_fixture(fibo_dir / "fibo2_encoder_conformance.json", {**fibo_encoder, "versions": versions})


def main() -> None:
    """Parse `--out`, pin the numeric environment and record."""
    parser = argparse.ArgumentParser(description="Record the Fibo 2.0 Edit and Qwen-Image 2.1 conformance fixtures.")
    parser.add_argument("--out", type=Path, required=True, help="directory holding fibo2_edit/ and qwen_image21/")
    arguments = parser.parse_args()
    logging.basicConfig(level=logging.INFO, format="%(levelname)s %(name)s: %(message)s")

    check_versions()
    # A single thread: the summation order of a parallel kernel depends on the thread count, and the
    # fixtures are compared byte for byte between runs.
    torch.set_num_threads(1)
    torch.set_default_dtype(torch.float32)
    with torch.no_grad():
        record_all(arguments.out)


if __name__ == "__main__":
    main()
