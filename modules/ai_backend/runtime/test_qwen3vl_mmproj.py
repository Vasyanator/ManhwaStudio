"""
File: modules/ai_backend/runtime/test_qwen3vl_mmproj.py

Purpose:
Tests of `runtime/qwen3vl_mmproj.py` and `runtime/qwen3vl_patch_conv.py`: the
torch-free import, the name table, the recorded 4B and 8B headers against
`Qwen3VLVisionModel`'s real key set, the header refusals, the split convolution
against `Conv3d`, and the proof that a VL encoder built from a text GGUF plus an
mmproj answers exactly like its bf16 twin. Also the two small additions the
bridge needs from its neighbours: `qwen3_gguf`'s `prefix`, `vision_config_json`.

Notes:
- `fixtures/qwen3vl_mmproj_headers.json` holds tensor names, types, torch-order
  shapes, `clip.*` metadata and the `vision_config` fields of the 4B and 8B
  mmproj-BF16 files (recorded from their headers and `text_encoder/config.json`).
- The twin test fills both models through `fill_module_from_safetensors`, so the
  bf16 side is the ordinary VL path, and the Q8_0 text weights of the twin are
  `gguf_layers.dequantize` of what the GGUF stores (its parity with diffusers
  is `test_gguf_layers.py`'s; this test is about the wiring of the two files).
- Real files: `RealMmprojTests` runs when `MS_FIBO_QWEN_DIR` names the
  `side_models` directory, and skips otherwise. It reads every tensor of an mmproj
  (0.8 GB) and is the proof of the slice order. Nothing is written there.
- CPU only. Every file is written into a temporary directory removed by the test.
"""

from __future__ import annotations

import json
import logging
import os
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import numpy as np
import torch
from accelerate import init_empty_weights
from gguf import MODEL_ARCH, get_tensor_name_map, quants
from safetensors.torch import save_file
from torch import nn
from transformers import Qwen3VLConfig
from transformers.models.qwen3_vl.configuration_qwen3_vl import Qwen3VLVisionConfig
from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel, Qwen3VLVisionModel

from . import qwen3_gguf
from . import qwen3vl_encoder as enc
from . import qwen3vl_mmproj as mmproj
from ._gguf_test_fixtures import FixtureTensor, Q, make_tensor, write_gguf
from .gguf_layers import GgufEmbedding, GgufLinear, dequantize
from .gguf_stream import ggml_type_name
from .qwen3vl_patch_conv import SplitPatchConv, swap_patch_conv
from .safetensors_stream import fill_module_from_safetensors
from .tensor_container import open_tensor_reader, read_container_layout

_PROJECT_ROOT = Path(__file__).resolve().parents[3]
_FIXTURE = Path(__file__).resolve().parent / "fixtures" / "qwen3vl_mmproj_headers.json"
_REAL_ENV = "MS_FIBO_QWEN_DIR"

_OWNER = "Test encoder"
_SERVICE = "Test service"
_FIELD = "test_field"
_FORMAT = "q8_0"
_LOG = logging.getLogger("test.qwen3vl_mmproj")

_LAYERS = 3
_KEEP = 2
_HIDDEN = 32
_FFN = 64
_VOCAB = 64
_DEPTH = 12
_VISION_HIDDEN = 16
_VISION_FFN = 32
_DEEPSTACK = [5, 11]
_PATCH = 16
_IMAGE_TOKEN = 60
_VIDEO_TOKEN = 61
_VISION_START = 62
_VISION_END = 63


def _tiny_config() -> Qwen3VLConfig:
    """A tiny Qwen3-VL whose deepstack blocks sit in the name table's slots."""
    return Qwen3VLConfig(
        text_config={
            "hidden_size": _HIDDEN,
            "intermediate_size": _FFN,
            "num_hidden_layers": _LAYERS,
            "num_attention_heads": 2,
            "num_key_value_heads": 1,
            "head_dim": 16,
            "vocab_size": _VOCAB,
            "max_position_embeddings": 4096,
            "rope_theta": 5000000,
            "rope_scaling": {"rope_type": "default", "mrope_section": [4, 2, 2], "mrope_interleaved": True},
            "tie_word_embeddings": True,
        },
        vision_config={
            "depth": _DEPTH,
            "hidden_size": _VISION_HIDDEN,
            "intermediate_size": _VISION_FFN,
            "num_heads": 2,
            "out_hidden_size": _HIDDEN,
            "num_position_embeddings": 16,
            "deepstack_visual_indexes": _DEEPSTACK,
            "patch_size": _PATCH,
            "spatial_merge_size": 2,
            "temporal_patch_size": 2,
        },
        image_token_id=_IMAGE_TOKEN,
        video_token_id=_VIDEO_TOKEN,
        vision_start_token_id=_VISION_START,
        vision_end_token_id=_VISION_END,
        tie_word_embeddings=True,
        attn_implementation="sdpa",
    )


def _text_metadata() -> dict[str, Any]:
    return {
        "qwen3vl.block_count": _LAYERS,
        "qwen3vl.embedding_length": _HIDDEN,
        "qwen3vl.feed_forward_length": _FFN,
        "qwen3vl.attention.head_count": 2,
        "qwen3vl.attention.head_count_kv": 1,
        "qwen3vl.attention.key_length": 16,
    }


def _clip_metadata(**overrides: Any) -> dict[str, Any]:
    data: dict[str, Any] = {
        "clip.projector_type": "qwen3vl_merger",
        "clip.vision.block_count": _DEPTH,
        "clip.vision.embedding_length": _VISION_HIDDEN,
        "clip.vision.projection_dim": _HIDDEN,
        "clip.vision.patch_size": _PATCH,
        "clip.vision.spatial_merge_size": 2,
        "clip.vision.feed_forward_length": _VISION_FFN,
        "clip.vision.attention.head_count": 2,
    }
    data.update({f"clip.vision.{key.replace('__', '.')}": value for key, value in overrides.items()})
    return data


def _plain(name: str, value: torch.Tensor, qtype: Any) -> FixtureTensor:
    """`value` as a plain GGUF tensor: BF16 stored as packed rows, F32 as values."""
    values = value.detach().to(torch.float32).numpy()
    raw = values if qtype == Q.F32 else quants.quantize(values, qtype)
    return FixtureTensor(name=name, qtype=qtype, shape=tuple(value.shape), raw=np.ascontiguousarray(raw))


def _linear(prefix: str, module: nn.Linear) -> Iterator[FixtureTensor]:
    yield _plain(f"{prefix}.weight", module.weight, Q.BF16)
    yield _plain(f"{prefix}.bias", module.bias, Q.F32)


def _norm(prefix: str, module: nn.Module) -> Iterator[FixtureTensor]:
    yield _plain(f"{prefix}.weight", module.weight, Q.F32)
    yield _plain(f"{prefix}.bias", module.bias, Q.F32)


def _tower_tensors(visual: Any, *, swap_slices: bool = False) -> list[FixtureTensor]:
    """The tower as an mmproj-BF16 stores it, spelled here independently of the code under test.

    `swap_slices` writes the two patch slices the wrong way round.
    """
    weight = visual.patch_embed.proj.weight
    slices = (weight[:, :, 1], weight[:, :, 0]) if swap_slices else (weight[:, :, 0], weight[:, :, 1])
    tensors = [
        _plain("v.position_embd.weight", visual.pos_embed.weight, Q.F32),
        _plain("v.patch_embd.weight", slices[0], Q.F32),
        _plain("v.patch_embd.weight.1", slices[1], Q.F32),
        _plain("v.patch_embd.bias", visual.patch_embed.proj.bias, Q.F32),
    ]
    for index, block in enumerate(visual.blocks):
        prefix = f"v.blk.{index}"
        tensors += [*_linear(f"{prefix}.attn_qkv", block.attn.qkv), *_linear(f"{prefix}.attn_out", block.attn.proj)]
        tensors += [*_linear(f"{prefix}.ffn_up", block.mlp.linear_fc1), *_linear(f"{prefix}.ffn_down", block.mlp.linear_fc2)]
        tensors += [*_norm(f"{prefix}.ln1", block.norm1), *_norm(f"{prefix}.ln2", block.norm2)]
    for index, merger in zip(_DEEPSTACK, visual.deepstack_merger_list, strict=True):
        prefix = f"v.deepstack.{index}"
        tensors += [*_linear(f"{prefix}.fc1", merger.linear_fc1), *_linear(f"{prefix}.fc2", merger.linear_fc2), *_norm(f"{prefix}.norm", merger.norm)]
    tensors += [*_linear("mm.0", visual.merger.linear_fc1), *_linear("mm.2", visual.merger.linear_fc2), *_norm("v.post_ln", visual.merger.norm)]
    return tensors


def _text_tensors(text_model: nn.Module) -> dict[str, FixtureTensor]:
    """`{state key below language_model: tensor}`: 2-D weights Q8_0, 1-D norms F32, as llama.cpp stores them."""
    name_map = get_tensor_name_map(MODEL_ARCH.QWEN3, _LAYERS)
    found: dict[str, FixtureTensor] = {}
    for seed, (key, value) in enumerate(text_model.state_dict().items()):
        name = name_map.get_name(f"model.{key}", try_suffixes=(".weight", ".bias"))
        assert name is not None, key
        found[key] = make_tensor(name, Q.F32 if value.dim() == 1 else Q.Q8_0, tuple(value.shape), seed=seed)
    return found


def _to_bf16(state_key: str, tensor: torch.Tensor) -> torch.Tensor:
    """What the encoder component does to a tensor: floats run bf16, GGUF rows stay as stored."""
    return tensor.to(torch.bfloat16) if tensor.is_floating_point() else tensor


def _dequantized(tensor: FixtureTensor) -> torch.Tensor:
    """The bf16 weight `gguf_layers` computes for `tensor`: `dequantize` answers float16 for Q8_0,
    and float16 -> bf16 rounds differently from float32 -> bf16 by one bf16 step."""
    if tensor.qtype == Q.F32:
        return torch.from_numpy(tensor.raw.copy()).to(torch.bfloat16)
    rows = torch.from_numpy(tensor.raw.copy())
    return dequantize(rows, int(tensor.qtype), row_elements=tensor.shape[-1]).reshape(tensor.shape).to(torch.bfloat16)


def _inputs() -> dict[str, torch.Tensor]:
    """A two-word prompt around one 32x32 px image: four merged image tokens."""
    grid = torch.tensor([[1, 4, 4]])
    pixels = torch.randn(16, 3 * 2 * _PATCH * _PATCH, generator=torch.Generator().manual_seed(5))
    ids = torch.tensor([[1, 2, _VISION_START, *([_IMAGE_TOKEN] * 4), _VISION_END, 3, 4]])
    return {"input_ids": ids, "attention_mask": torch.ones_like(ids), "pixel_values": pixels, "image_grid_thw": grid}


class _Directory(unittest.TestCase):
    """A scratch directory per test."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="qwen3vl_mmproj_")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)


class ImportTests(unittest.TestCase):
    def test_importing_the_module_never_imports_the_ai_stack(self) -> None:
        code = (
            "import sys\n"
            f"sys.path.insert(0, {str(_PROJECT_ROOT)!r})\n"
            "import modules.ai_backend.runtime.qwen3vl_mmproj as mmproj\n"
            "assert mmproj.mmproj_state_key('v.post_ln.weight') == 'visual.merger.norm.weight'\n"
            "assert mmproj.is_mmproj_name('mm.0.weight')\n"
            "assert not {'torch', 'transformers', 'accelerate'} & set(sys.modules)\n"
        )
        result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=120, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)


class NameTests(unittest.TestCase):
    def test_the_name_spaces_are_disjoint(self) -> None:
        for name in ("v.blk.0.ln1.weight", "v.patch_embd.weight", "mm.0.bias"):
            self.assertTrue(mmproj.is_mmproj_name(name), name)
            self.assertFalse(qwen3_gguf.is_gguf_encoder_name(name), name)
        for name in ("blk.0.attn_q.weight", "token_embd.weight", "output_norm.weight", "model.visual.pos_embed.weight", "vocab.weight", "mmx.weight"):
            self.assertFalse(mmproj.is_mmproj_name(name), name)

    def test_the_table(self) -> None:
        table = {
            "v.blk.3.attn_qkv.weight": "visual.blocks.3.attn.qkv.weight",
            "v.blk.3.attn_out.bias": "visual.blocks.3.attn.proj.bias",
            "v.blk.3.ffn_up.weight": "visual.blocks.3.mlp.linear_fc1.weight",
            "v.blk.3.ffn_down.weight": "visual.blocks.3.mlp.linear_fc2.weight",
            "v.blk.3.ln1.weight": "visual.blocks.3.norm1.weight",
            "v.blk.3.ln2.bias": "visual.blocks.3.norm2.bias",
            "v.deepstack.5.fc1.weight": "visual.deepstack_merger_list.0.linear_fc1.weight",
            "v.deepstack.11.fc2.bias": "visual.deepstack_merger_list.1.linear_fc2.bias",
            "v.deepstack.17.norm.weight": "visual.deepstack_merger_list.2.norm.weight",
            "v.deepstack.8.fc1.weight": "visual.deepstack_merger_list.0.linear_fc1.weight",
            "v.deepstack.16.norm.bias": "visual.deepstack_merger_list.1.norm.bias",
            "v.deepstack.24.fc2.weight": "visual.deepstack_merger_list.2.linear_fc2.weight",
            "mm.0.weight": "visual.merger.linear_fc1.weight",
            "mm.2.bias": "visual.merger.linear_fc2.bias",
            "v.post_ln.weight": "visual.merger.norm.weight",
            "v.position_embd.weight": "visual.pos_embed.weight",
            "v.patch_embd.bias": "visual.patch_embed.proj.bias",
            "v.patch_embd.weight": "visual.patch_embed.proj.weight_0",
            "v.patch_embd.weight.1": "visual.patch_embed.proj.weight_1",
        }
        for name, key in table.items():
            self.assertEqual(mmproj.mmproj_state_key(name), key, name)

    def test_an_unknown_name_has_no_key(self) -> None:
        for name in ("v.blk.0.attn_q.weight", "v.deepstack.6.fc1.weight", "mm.1.weight", "v.patch_embd.weight.2", "v.head.weight", "blk.0.attn_q.weight"):
            self.assertIsNone(mmproj.mmproj_state_key(name), name)

    def test_either_file_maps_into_the_vl_model(self) -> None:
        self.assertEqual(mmproj.vl_gguf_state_key("blk.1.attn_q.weight", 2), "language_model.layers.1.self_attn.q_proj.weight")
        self.assertEqual(mmproj.vl_gguf_state_key("token_embd.weight", 2), "language_model.embed_tokens.weight")
        self.assertEqual(mmproj.vl_gguf_state_key("output_norm.weight", 2), "language_model.norm.weight")
        self.assertEqual(mmproj.vl_gguf_state_key("v.post_ln.bias", 2), "visual.merger.norm.bias")

    def test_what_is_never_read_is_none(self) -> None:
        self.assertIsNone(mmproj.vl_gguf_state_key("blk.2.attn_q.weight", 2))
        self.assertIsNone(mmproj.vl_gguf_state_key("output.weight", 2))

    def test_a_foreign_name_raises_instead_of_being_skipped(self) -> None:
        for name in ("v.head.weight", "rope_freqs.weight"):
            with self.assertRaises(ValueError):
                mmproj.vl_gguf_state_key(name, 2)


class HeaderFixtureTests(unittest.TestCase):
    """The recorded headers of the two towers that ship."""

    HEADERS: dict[str, Any] = json.loads(_FIXTURE.read_text(encoding="utf-8"))
    COUNTS = {"qwen3vl_4b": 316, "qwen3vl_8b": 352}

    def _each(self) -> Iterator[tuple[str, Any]]:
        self.assertEqual(set(self.HEADERS), set(self.COUNTS))
        for key, header in self.HEADERS.items():
            with self.subTest(model=key):
                yield key, header

    @staticmethod
    def _model_shapes(header: Any) -> dict[str, tuple[int, ...]]:
        """`{visual.* state key: shape}` of the real tower of `header`, patch convolution split."""
        with init_empty_weights(include_buffers=False):
            tower = Qwen3VLVisionModel(Qwen3VLVisionConfig(**header["vision_config"]))
        shapes = {f"visual.{key}": tuple(value.shape) for key, value in tower.state_dict().items()}
        out, channels, _, height, width = shapes.pop("visual.patch_embed.proj.weight")
        for index in (0, 1):
            shapes[f"visual.patch_embed.proj.weight_{index}"] = (out, channels, height, width)
        return shapes

    def test_the_table_covers_the_real_tower_one_to_one(self) -> None:
        for key, header in self._each():
            shapes = self._model_shapes(header)
            mapped = {tensor["name"]: mmproj.mmproj_state_key(tensor["name"]) for tensor in header["tensors"]}
            self.assertEqual(len(mapped), self.COUNTS[key])
            self.assertNotIn(None, mapped.values())
            self.assertEqual(len(set(mapped.values())), len(mapped), "never N:1")
            self.assertEqual(set(mapped.values()), set(shapes))
            for tensor in header["tensors"]:
                self.assertEqual(tuple(tensor["shape"]), shapes[mapped[tensor["name"]]], tensor["name"])

    def test_the_header_fits_its_config(self) -> None:
        for _, header in self._each():
            names = [tensor["name"] for tensor in header["tensors"]]
            self.assertEqual(mmproj.mmproj_mismatches(header["clip"], names, header["text_config"], header["vision_config"]), [])

    def test_the_deepstack_names_agree_with_the_metadata_array(self) -> None:
        for _, header in self._each():
            flags = header["clip"]["clip.vision.is_deepstack_layers"]
            self.assertEqual(sorted({int(tensor["name"].split(".")[2]) for tensor in header["tensors"] if tensor["name"].startswith("v.deepstack.")}), [index for index, flag in enumerate(flags) if flag])

    def test_no_tensor_is_block_quantized(self) -> None:
        for _, header in self._each():
            self.assertEqual({tensor["ggml_type"] for tensor in header["tensors"]}, {int(Q.F32), int(Q.BF16)})

    def test_the_two_patch_slices_are_plain_and_equal_in_shape(self) -> None:
        for _, header in self._each():
            shapes = {tensor["name"]: tensor["shape"] for tensor in header["tensors"]}
            self.assertEqual(shapes["v.patch_embd.weight"], shapes["v.patch_embd.weight.1"])


class MismatchTests(unittest.TestCase):
    TEXT = {"hidden_size": _HIDDEN}
    VISION = _tiny_config().vision_config.to_dict()

    def _names(self) -> list[str]:
        return sorted(mmproj._expected_names(self.VISION))

    def _found(self, metadata: dict[str, Any] | None = None, names: list[str] | None = None, vision: dict[str, Any] | None = None) -> list[str]:
        return mmproj.mmproj_mismatches(_clip_metadata() if metadata is None else metadata, self._names() if names is None else names, self.TEXT, {**self.VISION, **(vision or {})})

    def test_a_fitting_header_has_none(self) -> None:
        self.assertEqual(self._found(), [])

    def test_each_required_value(self) -> None:
        self.assertEqual(self._found(_clip_metadata(block_count=_DEPTH + 1)), [f"блоков: в файле {_DEPTH + 1}, в config.json {_DEPTH}"])
        self.assertEqual(self._found(_clip_metadata(embedding_length=8)), [f"ширина: в файле 8, в config.json {_VISION_HIDDEN}"])
        self.assertEqual(self._found(_clip_metadata(patch_size=14)), [f"размер патча: в файле 14, в config.json {_PATCH}"])
        self.assertEqual(self._found(_clip_metadata(spatial_merge_size=3)), ["слияние: в файле 3, в config.json 2"])

    def test_the_projection_must_fit_the_tower_and_the_text_width(self) -> None:
        self.assertEqual(self._found(_clip_metadata(projection_dim=64)), [f"выход: в файле 64, в config.json {_HIDDEN}", f"ширина текста: в файле 64, в config.json {_HIDDEN}"])

    def test_a_required_value_must_be_present(self) -> None:
        metadata = _clip_metadata()
        del metadata["clip.vision.patch_size"]
        self.assertEqual(self._found(metadata), [f"размер патча: в файле None, в config.json {_PATCH}"])

    def test_optional_values_are_compared_only_when_stated(self) -> None:
        metadata = _clip_metadata()
        del metadata["clip.vision.feed_forward_length"]
        del metadata["clip.vision.attention.head_count"]
        self.assertEqual(self._found(metadata), [])
        self.assertEqual(self._found(_clip_metadata(feed_forward_length=8)), [f"ширина MLP: в файле 8, в config.json {_VISION_FFN}"])
        self.assertEqual(self._found(_clip_metadata(attention__head_count=4)), ["голов внимания: в файле 4, в config.json 2"])

    def test_a_foreign_projector(self) -> None:
        self.assertEqual(self._found({**_clip_metadata(), "clip.projector_type": "qwen2vl_merger"}), ["проектор «qwen2vl_merger», а нужен «qwen3vl_merger»"])

    def test_a_temporal_patch_other_than_two(self) -> None:
        self.assertEqual(self._found(vision={"temporal_patch_size": 3}), ["временной размер патча в config.json 3, а файл хранит 2"])

    def test_missing_and_foreign_tensors_are_named(self) -> None:
        self.assertEqual(self._found(names=[name for name in self._names() if name != "v.patch_embd.weight.1"]), ["в файле нет тензоров v.patch_embd.weight.1"])
        self.assertEqual(self._found(names=[*self._names(), "v.head.weight"]), ["лишние тензоры v.head.weight"])

    def test_a_deepstack_block_the_file_lacks_is_a_missing_tensor(self) -> None:
        names = [name for name in self._names() if not name.startswith("v.deepstack.11.")]
        self.assertEqual(len(self._found(names=names)), 1)

    def test_a_deepstack_config_off_the_table_is_refused(self) -> None:
        for indexes in ([11, 5], [4, 5], [5, 11, 17, 8], ["5"], None):
            with self.subTest(indexes=indexes):
                found = self._found(vision={"deepstack_visual_indexes": indexes})
                self.assertIn(f"слои deepstack {indexes} в config.json не поддерживаются", found)


class _Package(_Directory):
    """`config.json` of the tiny model beside a seeded source model."""

    def setUp(self) -> None:
        super().setUp()
        self.config = _tiny_config()
        self.config.save_pretrained(self.root)
        torch.manual_seed(7)
        self.source = Qwen3VLModel(self.config).eval()
        self.text = _text_tensors(self.source.language_model)

    def _text_file(self) -> Path:
        return write_gguf(self.root / "enc.gguf", list(self.text.values()), architecture="qwen3vl", metadata=_text_metadata())

    def _tower_file(self, *, tensors: list[FixtureTensor] | None = None, architecture: str = "clip", metadata: dict[str, Any] | None = None, swap_slices: bool = False) -> Path:
        chosen = _tower_tensors(self.source.visual, swap_slices=swap_slices) if tensors is None else tensors
        return write_gguf(self.root / "mmproj.gguf", chosen, architecture=architecture, metadata=_clip_metadata() if metadata is None else metadata)

    def _require(self, path: Path) -> None:
        text = enc.text_config_json(self.root, owner=_OWNER)
        vision = enc.vision_config_json(self.root, owner=_OWNER)
        mmproj.require_mmproj(path, text, vision, format_id=_FORMAT, owner=_OWNER, field=_FIELD, logger=_LOG)

    def _build(self, tower: Path) -> Any:
        return mmproj.build_vl_gguf_meta(self.root, self.root / "enc.gguf", tower, format_id=_FORMAT, keep_layers=_KEEP, owner=_OWNER, service=_SERVICE, field=_FIELD, logger=_LOG)


class RequireMmprojTests(_Package):
    def test_the_tiny_file_passes(self) -> None:
        self._require(self._tower_file())

    def test_a_foreign_architecture_is_refused_with_the_callers_strings_and_logger(self) -> None:
        path = self._tower_file(architecture="qwen3vl")
        with self.assertLogs(_LOG, level="ERROR") as captured, self.assertRaises(ValueError) as caught:
            self._require(path)
        self.assertEqual(str(caught.exception), f"{_OWNER}: формат «{_FORMAT}» (поле «{_FIELD}», mmproj.gguf): это GGUF модели «qwen3vl», а нужна башня зрения (general.architecture = «clip»)")
        self.assertTrue(captured.records[0].getMessage().startswith(f"{_OWNER}: mmproj {path} (формат «{_FORMAT}») отклонён: "))

    def test_a_header_off_the_config_is_refused(self) -> None:
        with self.assertRaises(ValueError) as caught:
            self._require(self._tower_file(metadata=_clip_metadata(block_count=_DEPTH + 1)))
        self.assertIn(f"файл не совпадает с text_encoder/config.json пакета: блоков: в файле {_DEPTH + 1}, в config.json {_DEPTH}", str(caught.exception))

    def test_a_block_quantized_tower_is_refused_naming_the_type(self) -> None:
        tensors = [make_tensor(tensor.name, Q.Q8_0, (32, 32)) if tensor.name == "v.blk.0.attn_out.weight" else tensor for tensor in _tower_tensors(self.source.visual)]
        with self.assertRaises(ValueError) as caught:
            self._require(self._tower_file(tensors=tensors))
        self.assertIn(f"квантованные типы {ggml_type_name(int(Q.Q8_0))} не поддерживаются: нужен файл mmproj-BF16", str(caught.exception))

    def test_not_a_gguf_and_an_absent_file(self) -> None:
        other = self.root / "other.gguf"
        other.write_bytes(b"not a container")
        with self.assertRaises(ValueError) as caught:
            self._require(other)
        self.assertTrue(str(caught.exception).startswith(f"{_OWNER}: формат «{_FORMAT}» (поле «{_FIELD}», other.gguf): "))
        with self.assertRaises(FileNotFoundError) as absent:
            self._require(self.root / "absent.gguf")
        self.assertEqual(str(absent.exception), f"{_OWNER}: формат «{_FORMAT}» (поле «{_FIELD}»): не найден файл {self.root / 'absent.gguf'}")


class SplitPatchConvTests(unittest.TestCase):
    def _conv(self) -> nn.Conv3d:
        torch.manual_seed(3)
        return nn.Conv3d(3, 8, kernel_size=[2, 4, 4], stride=[2, 4, 4], bias=True)

    def _split(self, conv: nn.Conv3d) -> SplitPatchConv:
        first = nn.Parameter(conv.weight[:, :, 0].detach().clone())
        second = nn.Parameter(conv.weight[:, :, 1].detach().clone())
        return SplitPatchConv(first, second, nn.Parameter(conv.bias.detach().clone()), stride=conv.stride)

    def test_it_answers_exactly_like_the_conv3d(self) -> None:
        conv = self._conv()
        pixels = torch.randn(5, 3, 2, 4, 4, generator=torch.Generator().manual_seed(1))
        self.assertTrue(torch.equal(self._split(conv)(pixels), conv(pixels)))

    def test_the_slices_are_not_interchangeable(self) -> None:
        conv = self._conv()
        split = self._split(conv)
        split.weight_0, split.weight_1 = split.weight_1, split.weight_0
        pixels = torch.randn(5, 3, 2, 4, 4, generator=torch.Generator().manual_seed(1))
        self.assertFalse(torch.equal(split(pixels), conv(pixels)))

    def test_the_state_is_three_keys_and_weight_answers_the_dtype(self) -> None:
        split = self._split(self._conv()).to(torch.bfloat16)
        self.assertEqual(set(split.state_dict()), {"weight_0", "weight_1", "bias"})
        self.assertEqual(split.weight.dtype, torch.bfloat16)

    def test_the_swap_keeps_the_device_the_dtype_and_the_bias(self) -> None:
        with init_empty_weights(include_buffers=False):
            model = Qwen3VLModel(_tiny_config())
        bias = model.visual.patch_embed.proj.bias
        swap_patch_conv(model)
        proj = model.visual.patch_embed.proj
        self.assertIsInstance(proj, SplitPatchConv)
        self.assertIs(proj.bias, bias)
        self.assertTrue(proj.weight_0.is_meta and proj.weight_1.is_meta)
        self.assertEqual(tuple(proj.weight_1.shape), (_VISION_HIDDEN, 3, _PATCH, _PATCH))
        self.assertEqual(proj.stride, (2, _PATCH, _PATCH))

    def test_a_convolution_the_layout_does_not_describe_is_refused(self) -> None:
        wrong = (nn.Linear(2, 2), nn.Conv3d(3, 8, kernel_size=[3, 4, 4]), nn.Conv3d(3, 8, kernel_size=[2, 4, 4], bias=False), nn.Conv3d(3, 8, kernel_size=[2, 4, 4], padding=1))
        for proj in wrong:
            model = SimpleNamespace(visual=SimpleNamespace(patch_embed=SimpleNamespace(proj=proj)))
            with self.assertRaises(ValueError):
                swap_patch_conv(model)
            self.assertIs(model.visual.patch_embed.proj, proj)


class BuildTests(_Package):
    def test_the_text_half_is_gguf_and_the_tower_reads_the_mmproj(self) -> None:
        self._text_file()
        with self.assertLogs(_LOG, level="INFO") as captured:
            model = self._build(self._tower_file())
        self.assertIsInstance(model, Qwen3VLModel)
        self.assertEqual(len(model.language_model.layers), _KEEP)
        self.assertIsInstance(model.language_model.embed_tokens, GgufEmbedding)
        self.assertIsInstance(model.language_model.layers[1].self_attn.q_proj, GgufLinear)
        self.assertIsInstance(model.language_model.norm.weight, nn.Parameter)
        self.assertIsInstance(model.visual.patch_embed.proj, SplitPatchConv)
        self.assertIsInstance(model.visual.blocks[0].attn.qkv, nn.Linear)
        self.assertTrue(captured.records[0].getMessage().startswith(f"{_OWNER}: GGUF enc.gguf + mmproj.gguf — "))

    def test_every_state_key_has_exactly_one_source_tensor(self) -> None:
        self._text_file()
        tower = self._tower_file()
        model = self._build(tower)
        names = [span.name for path in (self.root / "enc.gguf", tower) for span in read_container_layout(path).spans]
        keys = [key for key in (mmproj.vl_gguf_state_key(name, _KEEP) for name in names) if key is not None]
        self.assertEqual(len(keys), len(set(keys)))
        self.assertEqual(set(keys), set(model.state_dict()))

    def test_either_file_is_checked_before_anything_is_built(self) -> None:
        self._text_file()
        with self.assertRaises(FileNotFoundError):
            self._build(self.root / "absent.gguf")
        with self.assertRaises(ValueError) as caught:
            self._build(self._tower_file(architecture="qwen3vl"))
        self.assertIn("mmproj.gguf", str(caught.exception))
        (self.root / "enc.gguf").unlink()
        with self.assertRaises(FileNotFoundError):
            self._build(self.root / "mmproj.gguf")


class TwinForwardTests(_Package):
    """The GGUF + mmproj encoder and the bf16 encoder of the same weights."""

    def _fill(self, model: Any, files: list[Path], key_map: Any) -> Any:
        fill_module_from_safetensors(model, files, device="cpu", key_map=key_map, cast=_to_bf16, owner=_OWNER, logger=_LOG)
        return model.eval()

    def _twin(self) -> Any:
        """The ordinary VL build filled from a bf16 export of the source model, its Q8_0 text weights dequantized."""
        state = {key: value.to(torch.bfloat16).clone() for key, value in self.source.state_dict().items()}
        for key, tensor in self.text.items():
            state[f"language_model.{key}"] = _dequantized(tensor)
        path = self.root / "twin.safetensors"
        save_file({f"model.{key}": value for key, value in state.items()}, path)
        model = enc.build_meta(self.root, build=enc.EncoderBuild.VL, keep_layers=_KEEP, owner=_OWNER)
        return self._fill(model, [path], enc.vl_key_map(_KEEP))

    def _gguf(self, *, swap_slices: bool = False) -> Any:
        text = self._text_file()
        tower = self._tower_file(swap_slices=swap_slices)
        return self._fill(self._build(tower), [text, tower], lambda key: mmproj.vl_gguf_state_key(key, _KEEP))

    @staticmethod
    def _states(model: Any) -> tuple[torch.Tensor, ...]:
        return enc.forward_hidden_states(model, **_inputs(), expected_layers=_KEEP, owner=_OWNER)

    def test_the_forward_equals_the_bf16_twin_bit_for_bit(self) -> None:
        ours = self._states(self._gguf())
        twin = self._states(self._twin())
        self.assertEqual(len(ours), _KEEP + 1)
        for index, (state, expected) in enumerate(zip(ours, twin, strict=True)):
            self.assertEqual(state.dtype, torch.bfloat16)
            self.assertTrue(torch.isfinite(state.float()).all(), index)
            self.assertTrue(torch.equal(state, expected), f"hidden state {index}")

    def test_the_vision_input_reaches_the_answer(self) -> None:
        model = self._gguf()
        inputs = _inputs()
        with_image = enc.forward_hidden_states(model, **inputs, expected_layers=_KEEP, owner=_OWNER)
        inputs["pixel_values"] = inputs["pixel_values"] + 1.0
        changed = enc.forward_hidden_states(model, **inputs, expected_layers=_KEEP, owner=_OWNER)
        self.assertFalse(torch.equal(with_image[-1], changed[-1]))

    def test_swapped_slices_change_the_answer(self) -> None:
        self.assertFalse(torch.equal(self._states(self._gguf(swap_slices=True))[-1], self._states(self._twin())[-1]))


class NeighbourTests(_Directory):
    def test_the_quant_map_takes_the_text_half_prefix(self) -> None:
        spans = [SimpleNamespace(name="blk.0.attn_q.weight", quant_type=7), SimpleNamespace(name="output_norm.weight", quant_type=None), SimpleNamespace(name="blk.3.attn_q.weight", quant_type=7)]
        self.assertEqual(qwen3_gguf.gguf_encoder_quant_types(spans, 2), {"layers.0.self_attn.q_proj.weight": 7})
        self.assertEqual(qwen3_gguf.gguf_encoder_quant_types(spans, 2, prefix="language_model."), {"language_model.layers.0.self_attn.q_proj.weight": 7})

    def test_the_vision_config_object(self) -> None:
        path = self.root / "config.json"
        path.write_text(json.dumps({"vision_config": {"depth": 4}}), encoding="utf-8")
        self.assertEqual(enc.vision_config_json(self.root, owner=_OWNER), {"depth": 4})
        path.write_text(json.dumps({"text_config": {}}), encoding="utf-8")
        with self.assertRaises(ValueError) as caught:
            enc.vision_config_json(self.root, owner=_OWNER)
        self.assertEqual(str(caught.exception), f"{_OWNER}: в {path} нет объекта vision_config (нужен config.json Qwen3-VL)")


@unittest.skipUnless(os.environ.get(_REAL_ENV), f"set {_REAL_ENV} to the side_models directory")
class RealMmprojTests(unittest.TestCase):
    """The real mmproj-BF16 files against the real `config.json` and, where present, the bf16 shards."""

    MODELS = (("Fibo-2.0-Edit-Turbo", 316, "Qwen3VL-4B-Instruct-Q4_K_M.gguf"), ("Qwen-Image-2.1-Turbo", 352, "Qwen3VL-8B-Instruct-Q4_K_M.gguf"))

    def _package(self, directory: str) -> Path:
        root = Path(os.environ[_REAL_ENV]) / directory
        if not (root / "text_encoder_gguf" / "mmproj-BF16.gguf").is_file():
            self.skipTest(f"no mmproj-BF16.gguf under {root}")
        return root

    def test_every_name_and_the_header_fit_the_config(self) -> None:
        for directory, count, _ in self.MODELS:
            with self.subTest(model=directory):
                root = self._package(directory)
                vision_file = root / "text_encoder_gguf" / "mmproj-BF16.gguf"
                names = [span.name for span in read_container_layout(vision_file).spans]
                self.assertEqual(len(names), count)
                self.assertEqual(len({mmproj.mmproj_state_key(name) for name in names} - {None}), count)
                directory_te = root / "text_encoder"
                mmproj.require_mmproj(vision_file, enc.text_config_json(directory_te, owner=_OWNER), enc.vision_config_json(directory_te, owner=_OWNER), format_id="mmproj", owner=_OWNER, field=_FIELD, logger=_LOG)

    def test_the_real_pair_builds_and_every_state_key_has_one_source(self) -> None:
        for directory, _, text_name in self.MODELS:
            with self.subTest(model=directory):
                root = self._package(directory)
                text_file = root / "text_encoder_gguf" / text_name
                vision_file = root / "text_encoder_gguf" / "mmproj-BF16.gguf"
                if not text_file.is_file():
                    self.skipTest(f"no {text_file}")
                keep = int(enc.text_config_json(root / "text_encoder", owner=_OWNER)["num_hidden_layers"])
                model = mmproj.build_vl_gguf_meta(root / "text_encoder", text_file, vision_file, format_id="q4_k_m", keep_layers=keep, owner=_OWNER, service=_SERVICE, field=_FIELD, logger=_LOG)
                names = [span.name for path in (text_file, vision_file) for span in read_container_layout(path).spans]
                keys = [key for key in (mmproj.vl_gguf_state_key(name, keep) for name in names) if key is not None]
                self.assertEqual(len(keys), len(set(keys)))
                self.assertEqual(set(keys), set(model.state_dict()))

    @staticmethod
    def _as_float32_bytes(tensor: torch.Tensor) -> bytes:
        """Bytes of `tensor` widened to float32: injective on bf16, so equal bytes mean equal bits."""
        return tensor.to(torch.float32).numpy().tobytes()

    def test_every_tensor_of_the_4b_tower_equals_the_bf16_shards(self) -> None:
        """G7: the slice order, and the whole tower, tensor by tensor through the project's own reader."""
        root = self._package("Fibo-2.0-Edit-Turbo")
        directory = root / "text_encoder"
        try:
            shards = enc.shard_files(directory, owner=_OWNER)
        except FileNotFoundError as exc:
            self.skipTest(str(exc))
        readers = {path: open_tensor_reader(path) for path in shards}
        spans = {span.name: (path, span) for path in shards for span in read_container_layout(path).spans}
        for reader in readers.values():
            reader.__enter__()
            self.addCleanup(reader.__exit__, None, None, None)

        def checkpoint(key: str) -> torch.Tensor:
            path, span = spans[key]
            return readers[path].read_tensor(span)

        counts = {"BF16": 0, "F32": 0}
        patch = checkpoint("model.visual.patch_embed.proj.weight")
        self.assertEqual(patch.dtype, torch.bfloat16)
        with open_tensor_reader(root / "text_encoder_gguf" / "mmproj-BF16.gguf") as reader:
            for span in read_container_layout(reader.path).spans:
                state_key = mmproj.mmproj_state_key(span.name)
                self.assertIsNotNone(state_key, span.name)
                value = reader.read_tensor(span)
                if span.name == "v.patch_embd.weight":
                    expected, other = patch[:, :, 0], patch[:, :, 1]
                elif span.name == "v.patch_embd.weight.1":
                    expected, other = patch[:, :, 1], patch[:, :, 0]
                else:
                    expected, other = checkpoint(f"model.{state_key}"), None
                self.assertEqual(value.shape, expected.shape, span.name)
                self.assertIn(span.dtype_token, counts, span.name)
                counts[span.dtype_token] += 1
                self.assertEqual(self._as_float32_bytes(value), self._as_float32_bytes(expected), span.name)
                if value.dtype == torch.float32:
                    self.assertTrue(torch.equal(value.to(torch.bfloat16), expected), span.name)
                if other is not None:
                    self.assertFalse(torch.equal(value.to(torch.bfloat16), other), f"{span.name} matches the other temporal slice too")
        _LOG.info("4B mmproj against the bf16 shards: %d BF16 tensors bit-equal, %d F32 tensors equal to bf16 exactly", counts["BF16"], counts["F32"])
        self.assertEqual(counts, {"BF16": 104, "F32": 212})


if __name__ == "__main__":
    unittest.main()
