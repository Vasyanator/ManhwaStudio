"""
File: modules/ai_backend/runtime/test_qwen3vl_encoder.py

Purpose:
Unit tests for `runtime/qwen3vl_encoder.py` on a tiny random Qwen3-VL (3 decoder
layers, a 1-block vision tower): the torch-free import, the truncated config and
both meta builds, the key maps, the shard list, the `text_config` read, the GGUF
header comparison, the GGUF refusals (architecture, the caller's owner strings,
field and logger), the GGUF meta build, the forward's hidden-state contract and the
TEXT build as the VL build's twin on a text-only prompt (`RawLastLayer` on both).

Notes:
- The caller's texts are parameters here, so every refusal is checked to carry
  the test's own `owner` / `service` / `field`. FLUX.3's exact wording is pinned
  by `inpaint/flux3_klein/test_refactor_goldens.py`.
- CPU only, nothing is loaded into a weight. Every file is written into a
  temporary directory removed by the test.
"""

from __future__ import annotations

import json
import logging
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import torch
from accelerate import init_empty_weights
from gguf import MODEL_ARCH, get_tensor_name_map
from torch import nn
from transformers import Qwen3VLConfig
from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel, Qwen3VLTextModel

from . import qwen3vl_encoder as enc
from ._gguf_test_fixtures import FixtureTensor, Q, make_tensor, write_gguf
from .gguf_layers import GgufEmbedding, GgufLinear
from .tensor_container import read_container_layout

_PROJECT_ROOT = Path(__file__).resolve().parents[3]

_OWNER = "Test encoder"
_SERVICE = "Test service"
_FIELD = "test_field"
_LOG = logging.getLogger("test.qwen3vl_encoder")

_LAYERS = 3
_HIDDEN = 32
_FFN = 64
_VOCAB = 64


def _tiny_config(layers: int = _LAYERS) -> Qwen3VLConfig:
    """A tiny Qwen3-VL with GGUF-friendly text sizes (every row a multiple of 32)."""
    return Qwen3VLConfig(
        text_config={
            "hidden_size": _HIDDEN,
            "intermediate_size": _FFN,
            "num_hidden_layers": layers,
            "num_attention_heads": 2,
            "num_key_value_heads": 1,
            "head_dim": 16,
            "vocab_size": _VOCAB,
            "max_position_embeddings": 4096,
            "rope_theta": 5000000,
            "rope_scaling": {"rope_type": "default", "mrope_section": [4, 2, 2], "mrope_interleaved": True},
            "tie_word_embeddings": True,
        },
        vision_config={"depth": 1, "hidden_size": 16, "intermediate_size": 32, "num_heads": 2, "out_hidden_size": _HIDDEN, "num_position_embeddings": 16, "deepstack_visual_indexes": [0]},
        tie_word_embeddings=True,
        attn_implementation="sdpa",
    )


def _metadata(architecture: str = "qwen3vl", **overrides: Any) -> dict[str, Any]:
    """The hyper parameters of `_tiny_config` under `architecture`, as llama.cpp writes them."""
    data: dict[str, Any] = {
        f"{architecture}.block_count": _LAYERS,
        f"{architecture}.embedding_length": _HIDDEN,
        f"{architecture}.feed_forward_length": _FFN,
        f"{architecture}.attention.head_count": 2,
        f"{architecture}.attention.head_count_kv": 1,
        f"{architecture}.attention.key_length": 16,
    }
    data.update({f"{architecture}.{key.replace('__', '.')}": value for key, value in overrides.items()})
    return data


def _gguf_tensors(config: Qwen3VLConfig) -> list[FixtureTensor]:
    """The tiny text model as llama.cpp tensors: 2-D weights Q8_0, 1-D norms F32.

    Names come from the `gguf` package's own QWEN3 map, independent of the code
    under test.
    """
    with init_empty_weights(include_buffers=False):
        model = Qwen3VLTextModel(config.text_config)
    name_map = get_tensor_name_map(MODEL_ARCH.QWEN3, _LAYERS)
    tensors: list[FixtureTensor] = []
    for seed, (key, value) in enumerate(model.state_dict().items()):
        if key.endswith("inv_freq"):
            continue
        name = name_map.get_name(f"model.{key}", try_suffixes=(".weight", ".bias"))
        assert name is not None, key
        tensors.append(make_tensor(name, Q.F32 if value.dim() == 1 else Q.Q8_0, tuple(value.shape), seed=seed))
    return tensors


class _Directory(unittest.TestCase):
    """A scratch directory per test."""

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="qwen3vl_encoder_")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)


class ImportTests(unittest.TestCase):
    def test_importing_the_module_never_imports_the_ai_stack(self) -> None:
        code = (
            "import sys\n"
            f"sys.path.insert(0, {str(_PROJECT_ROOT)!r})\n"
            "import modules.ai_backend.runtime.qwen3vl_encoder as enc\n"
            "enc.text_key_map(2)('model.language_model.norm.weight')\n"
            "assert not {'torch', 'transformers', 'accelerate'} & set(sys.modules)\n"
        )
        result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=120, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)


class BuildTests(_Directory):
    def setUp(self) -> None:
        super().setUp()
        _tiny_config().save_pretrained(self.root)

    def test_the_config_is_cut_to_the_kept_layers_with_sdpa(self) -> None:
        config = enc.truncated_config(self.root, 2, owner=_OWNER)
        self.assertEqual(config.text_config.num_hidden_layers, 2)
        self.assertEqual(config._attn_implementation, "sdpa")

    def test_declared_layer_types_are_cut_too(self) -> None:
        path = self.root / "config.json"
        data = json.loads(path.read_text(encoding="utf-8"))
        data["text_config"]["layer_types"] = ["full_attention"] * _LAYERS
        path.write_text(json.dumps(data), encoding="utf-8")
        self.assertEqual(enc.truncated_config(self.root, 2, owner=_OWNER).text_config.layer_types, ["full_attention"] * 2)

    def test_keeping_every_layer_is_accepted_and_one_more_refused_by_owner(self) -> None:
        self.assertEqual(enc.truncated_config(self.root, _LAYERS, owner=_OWNER).text_config.num_hidden_layers, _LAYERS)
        with self.assertRaises(ValueError) as caught:
            enc.truncated_config(self.root, _LAYERS + 1, owner=_OWNER)
        self.assertEqual(str(caught.exception), f"{_OWNER}: в модели {_LAYERS} слоёв декодера, а нужно не меньше {_LAYERS + 1}. Похоже, в папке text_encoder лежит другая модель.")

    def test_the_text_build_has_no_vision_tower(self) -> None:
        model = enc.build_meta(self.root, build=enc.EncoderBuild.TEXT, keep_layers=2, owner=_OWNER)
        self.assertIsInstance(model, Qwen3VLTextModel)
        self.assertEqual(len(model.layers), 2)
        self.assertFalse(hasattr(model, "visual"))

    def test_the_vl_build_has_the_vision_tower(self) -> None:
        model = enc.build_meta(self.root, build=enc.EncoderBuild.VL, keep_layers=2, owner=_OWNER)
        self.assertIsInstance(model, Qwen3VLModel)
        self.assertEqual(len(model.language_model.layers), 2)
        self.assertEqual(len(model.visual.blocks), 1)

    def test_weights_are_on_meta_and_rotary_buffers_are_real(self) -> None:
        for build in enc.EncoderBuild:
            model = enc.build_meta(self.root, build=build, keep_layers=2, owner=_OWNER)
            self.assertTrue(all(parameter.is_meta for parameter in model.parameters()), build)
            buffers = {name: value for name, value in model.named_buffers() if name.endswith("inv_freq")}
            self.assertTrue(buffers, build)
            self.assertFalse(any(value.is_meta for value in buffers.values()), build)


class KeyMapTests(unittest.TestCase):
    def test_text_map(self) -> None:
        key_map = enc.text_key_map(2)
        self.assertIsNone(key_map("model.visual.blocks.0.attn.qkv.weight"))
        self.assertIsNone(key_map("model.language_model.layers.2.mlp.up_proj.weight"))
        self.assertEqual(key_map("model.language_model.layers.1.mlp.up_proj.weight"), "layers.1.mlp.up_proj.weight")
        self.assertEqual(key_map("model.language_model.norm.weight"), "norm.weight")
        self.assertEqual(key_map("model.other.weight"), "model.other.weight", "left for the fill to refuse")
        self.assertEqual(key_map("lm_head.weight"), "lm_head.weight", "left for the fill to refuse")

    def test_vl_map(self) -> None:
        key_map = enc.vl_key_map(2)
        self.assertEqual(key_map("model.visual.blocks.0.attn.qkv.weight"), "visual.blocks.0.attn.qkv.weight")
        self.assertIsNone(key_map("model.language_model.layers.2.mlp.up_proj.weight"))
        self.assertEqual(key_map("model.language_model.embed_tokens.weight"), "language_model.embed_tokens.weight")
        self.assertEqual(key_map("lm_head.weight"), "lm_head.weight", "left for the fill to refuse")


class ShardFilesTests(_Directory):
    def _index(self, data: Any) -> Path:
        path = self.root / "model.safetensors.index.json"
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def test_distinct_shards_in_name_order(self) -> None:
        for name in ("b.safetensors", "a.safetensors"):
            (self.root / name).touch()
        self._index({"weight_map": {"x": "b.safetensors", "y": "a.safetensors", "z": "b.safetensors"}})
        self.assertEqual(enc.shard_files(self.root, owner=_OWNER), [self.root / "a.safetensors", self.root / "b.safetensors"])

    def test_refusals_carry_the_owner(self) -> None:
        with self.assertRaises(FileNotFoundError) as absent:
            enc.shard_files(self.root, owner=_OWNER)
        self.assertEqual(str(absent.exception), f"{_OWNER}: не найден {self.root / 'model.safetensors.index.json'}")
        path = self._index({"weight_map": {}})
        with self.assertRaises(ValueError) as empty:
            enc.shard_files(self.root, owner=_OWNER)
        self.assertEqual(str(empty.exception), f"{_OWNER}: в {path} нет непустого объекта weight_map")
        path.write_text("{", encoding="utf-8")
        with self.assertRaises(ValueError) as garbled:
            enc.shard_files(self.root, owner=_OWNER)
        self.assertTrue(str(garbled.exception).startswith(f"{_OWNER}: не удалось прочитать {path}: "))
        self._index({"weight_map": {"x": "absent.safetensors"}})
        with self.assertRaises(FileNotFoundError) as shard:
            enc.shard_files(self.root, owner=_OWNER)
        self.assertEqual(str(shard.exception), f"{_OWNER}: не найдены файлы весов: {self.root / 'absent.safetensors'}")


class TextConfigJsonTests(_Directory):
    def test_the_text_config_object(self) -> None:
        (self.root / "config.json").write_text(json.dumps({"text_config": {"hidden_size": 4}}), encoding="utf-8")
        self.assertEqual(enc.text_config_json(self.root, owner=_OWNER), {"hidden_size": 4})

    def test_a_missing_file_stays_a_missing_file(self) -> None:
        with self.assertRaises(FileNotFoundError):
            enc.text_config_json(self.root, owner=_OWNER)

    def test_a_broken_or_foreign_config_is_refused_by_owner(self) -> None:
        path = self.root / "config.json"
        path.write_text("{", encoding="utf-8")
        with self.assertRaises(ValueError) as garbled:
            enc.text_config_json(self.root, owner=_OWNER)
        self.assertTrue(str(garbled.exception).startswith(f"{_OWNER}: не удалось прочитать {path}: "))
        path.write_text("[]", encoding="utf-8")
        with self.assertRaises(ValueError) as foreign:
            enc.text_config_json(self.root, owner=_OWNER)
        self.assertEqual(str(foreign.exception), f"{_OWNER}: в {path} нет объекта text_config (нужен config.json Qwen3-VL)")


class GgufMismatchTests(unittest.TestCase):
    TEXT_CONFIG = {"hidden_size": _HIDDEN, "intermediate_size": _FFN, "num_attention_heads": 2, "num_key_value_heads": 1, "head_dim": 16, "vocab_size": _VOCAB}

    def _mismatches(self, metadata: dict[str, Any], spans: tuple[Any, ...] = ()) -> list[str]:
        return enc.gguf_text_mismatches(metadata, list(spans), self.TEXT_CONFIG, keep_layers=2)

    def test_a_fitting_header_has_none(self) -> None:
        self.assertEqual(self._mismatches(_metadata()), [])

    def test_more_blocks_than_kept_fit_and_fewer_do_not(self) -> None:
        self.assertEqual(self._mismatches(_metadata(block_count=2)), [])
        self.assertEqual(self._mismatches(_metadata(block_count=1)), ["слоёв 1, а нужно не меньше 2"])

    def test_required_values_must_be_present(self) -> None:
        metadata = _metadata()
        del metadata["qwen3vl.embedding_length"]
        self.assertEqual(self._mismatches(metadata), [f"ширина: в файле None, в config.json {_HIDDEN}"])

    def test_optional_values_are_compared_only_when_stated(self) -> None:
        metadata = _metadata()
        del metadata["qwen3vl.feed_forward_length"]
        self.assertEqual(self._mismatches(metadata), [])
        self.assertEqual(self._mismatches(_metadata(feed_forward_length=128)), [f"ширина MLP: в файле 128, в config.json {_FFN}"])

    def test_the_vocabulary_is_read_from_the_embedding_rows(self) -> None:
        embedding = SimpleNamespace(name="token_embd.weight", shape=(_VOCAB + 1, _HIDDEN))
        self.assertEqual(self._mismatches(_metadata(), (embedding,)), [f"размер словаря: в файле {_VOCAB + 1}, в config.json {_VOCAB}"])

    def test_a_non_integer_value_counts_as_absent(self) -> None:
        self.assertEqual(self._mismatches(_metadata(block_count=True)), ["слоёв None, а нужно не меньше 2"])


class _GgufPackage(_Directory):
    """`config.json` of the tiny model beside its GGUF tensors."""

    def setUp(self) -> None:
        super().setUp()
        self.config = _tiny_config()
        self.config.save_pretrained(self.root)
        self.tensors = _gguf_tensors(self.config)

    def _file(self, name: str = "enc.gguf", *, architecture: str = "qwen3vl", tensors: list[FixtureTensor] | None = None, **metadata: Any) -> Path:
        return write_gguf(self.root / name, self.tensors if tensors is None else tensors, architecture=architecture, metadata=_metadata(architecture, **metadata))

    def _require(self, path: Path) -> None:
        enc.require_gguf_text_half(path, self.root, format_id="q8_0", keep_layers=2, owner=_OWNER, service=_SERVICE, field=_FIELD, logger=_LOG)


class RequireGgufTests(_GgufPackage):
    def test_the_tiny_file_passes(self) -> None:
        self._require(self._file())

    def test_a_foreign_architecture_is_refused_with_the_callers_strings_and_logger(self) -> None:
        path = self._file(architecture="qwen3")
        with self.assertLogs(_LOG, level="ERROR") as captured, self.assertRaises(ValueError) as caught:
            self._require(path)
        message = str(caught.exception)
        self.assertTrue(message.startswith(f"{_OWNER}: формат «q8_0» (поле «{_FIELD}», enc.gguf): "), message)
        self.assertIn(_SERVICE, message)
        self.assertIn("qwen3", message)
        self.assertTrue(captured.records[0].getMessage().startswith(f"{_OWNER}: GGUF {path} (формат «q8_0») отклонён: "))

    def test_a_header_off_the_config_is_refused(self) -> None:
        with self.assertRaises(ValueError) as caught:
            self._require(self._file(embedding_length=64))
        self.assertIn(f"файл не совпадает с text_encoder/config.json пакета: ширина: в файле 64, в config.json {_HIDDEN}", str(caught.exception))

    def test_a_missing_kept_weight_is_refused_and_logged_once(self) -> None:
        path = self._file(tensors=[tensor for tensor in self.tensors if tensor.name != "blk.1.attn_q.weight"])
        with self.assertLogs(_LOG, level="ERROR") as captured, self.assertRaises(ValueError) as caught:
            self._require(path)
        self.assertIn("layers.1.self_attn.q_proj.weight", str(caught.exception))
        self.assertEqual(len(captured.records), 1)

    def test_a_block_above_the_kept_layers_may_be_absent(self) -> None:
        self._require(self._file(tensors=[tensor for tensor in self.tensors if not tensor.name.startswith("blk.2.")]))

    def test_not_a_gguf_and_an_absent_file(self) -> None:
        other = self.root / "other.gguf"
        other.write_bytes(b"not a container")
        with self.assertRaises(ValueError) as caught:
            self._require(other)
        self.assertTrue(str(caught.exception).startswith(f"{_OWNER}: формат «q8_0» (поле «{_FIELD}», other.gguf): "))
        with self.assertRaises(FileNotFoundError) as absent:
            self._require(self.root / "absent.gguf")
        self.assertEqual(str(absent.exception), f"{_OWNER}: формат «q8_0» (поле «{_FIELD}»): не найден файл {self.root / 'absent.gguf'}")


class BuildGgufMetaTests(_GgufPackage):
    def _build(self, path: Path) -> Any:
        return enc.build_gguf_text_meta(self.root, path, format_id="q8_0", keep_layers=2, owner=_OWNER, service=_SERVICE, field=_FIELD, logger=_LOG)

    def test_block_quantized_weights_become_gguf_layers(self) -> None:
        with self.assertLogs(_LOG, level="INFO") as captured:
            model = self._build(self._file())
        self.assertIsInstance(model, Qwen3VLTextModel)
        self.assertEqual(len(model.layers), 2)
        self.assertIsInstance(model.embed_tokens, GgufEmbedding)
        self.assertIsInstance(model.layers[0].self_attn.q_proj, GgufLinear)
        self.assertIsInstance(model.norm.weight, nn.Parameter)
        self.assertTrue(captured.records[0].getMessage().startswith(f"{_OWNER}: GGUF enc.gguf — "))
        spans = {span.name for span in read_container_layout(self.root / "enc.gguf").spans}
        self.assertIn("blk.2.attn_q.weight", spans, "the dropped block is in the file, not in the model")

    def test_the_header_is_checked_before_anything_is_built(self) -> None:
        with self.assertRaises(ValueError):
            self._build(self._file(architecture="qwen3"))


class _StubModel:
    """Records the forward's kwargs and answers `states` hidden states."""

    def __init__(self, states: int) -> None:
        self.states = states
        self.kwargs: dict[str, Any] = {}
        self.inference = False

    def __call__(self, **kwargs: Any) -> SimpleNamespace:
        self.kwargs = kwargs
        self.inference = torch.is_inference_mode_enabled()
        return SimpleNamespace(hidden_states=[torch.full((1, 1), float(index)) for index in range(self.states)])


class ForwardTests(unittest.TestCase):
    def test_the_answer_is_every_state_as_a_tuple(self) -> None:
        answer = enc.forward_hidden_states(_StubModel(3), input_ids="ids", attention_mask="mask", expected_layers=2, owner=_OWNER)
        self.assertIsInstance(answer, tuple)
        self.assertEqual([float(state) for state in answer], [0.0, 1.0, 2.0])

    def test_a_wrong_state_count_is_refused_by_owner(self) -> None:
        for states in (2, 4):
            with self.assertRaises(ValueError) as caught:
                enc.forward_hidden_states(_StubModel(states), input_ids="ids", attention_mask="mask", expected_layers=2, owner=_OWNER)
            self.assertEqual(str(caught.exception), f"{_OWNER}: энкодер вернул {states} скрытых состояний, ожидалось 3")

    def test_a_text_forward_passes_position_ids_and_no_image_input(self) -> None:
        model = _StubModel(3)
        enc.forward_hidden_states(model, input_ids="ids", attention_mask="mask", position_ids="positions", expected_layers=2, owner=_OWNER)
        self.assertEqual(model.kwargs, {"input_ids": "ids", "attention_mask": "mask", "position_ids": "positions", "output_hidden_states": True, "use_cache": False})

    def test_a_vl_forward_leaves_position_ids_to_the_model(self) -> None:
        model = _StubModel(3)
        enc.forward_hidden_states(model, input_ids="ids", attention_mask="mask", pixel_values="pixels", image_grid_thw="grid", expected_layers=2, owner=_OWNER)
        self.assertEqual(model.kwargs, {"input_ids": "ids", "attention_mask": "mask", "pixel_values": "pixels", "image_grid_thw": "grid", "output_hidden_states": True, "use_cache": False})

    def test_the_forward_runs_without_gradients(self) -> None:
        model = _StubModel(3)
        enc.forward_hidden_states(model, input_ids="ids", attention_mask="mask", expected_layers=2, owner=_OWNER)
        self.assertTrue(model.inference)


class TextBuildTwinTests(unittest.TestCase):
    """The TEXT build is the VL build's language model: without pixels both give the same states.

    A text-only encode runs `Qwen3VLTextModel` with `position_ids` unset, where the
    VL build would compute its mRoPE ids itself; with no image token both are the
    plain positions, so the outputs match. Random weights, CPU float32.
    """

    def setUp(self) -> None:
        torch.manual_seed(5)
        config = _tiny_config()
        self.vl = Qwen3VLModel(config).eval()
        self.text = Qwen3VLTextModel(config.text_config).eval()
        # The TEXT build's checkpoint keys are the VL build's below `language_model.`.
        self.text.load_state_dict(self.vl.language_model.state_dict())
        self.inputs = {"input_ids": torch.tensor([[3, 9, 27, 41, 5, 11, 60]]), "attention_mask": torch.ones(1, 7, dtype=torch.long)}

    def test_the_hidden_states_are_equal(self) -> None:
        vl = enc.forward_hidden_states(self.vl, **self.inputs, expected_layers=_LAYERS, owner=_OWNER)
        text = enc.forward_hidden_states(self.text, **self.inputs, expected_layers=_LAYERS, owner=_OWNER)
        for index, (left, right) in enumerate(zip(vl, text, strict=True)):
            self.assertTrue(torch.allclose(left, right, atol=1e-6), index)

    def test_the_raw_last_layer_reads_both_builds_alike(self) -> None:
        vl = enc.forward_raw_last_layer(self.vl, **self.inputs, expected_layers=_LAYERS, owner=_OWNER)
        text = enc.forward_raw_last_layer(self.text, **self.inputs, expected_layers=_LAYERS, owner=_OWNER)
        self.assertEqual(tuple(vl.shape), (1, 7, _HIDDEN))
        self.assertTrue(torch.allclose(vl, text, atol=1e-6))
        self.assertFalse(self.text.norm._forward_hooks)

    def test_the_language_model_of_either_build(self) -> None:
        self.assertIs(enc.language_model_of(self.vl), self.vl.language_model)
        self.assertIs(enc.language_model_of(self.text), self.text)

    def test_the_depth_check_reads_either_build(self) -> None:
        for model in (self.vl, self.text):
            with self.assertRaisesRegex(ValueError, f"^{_OWNER}: в энкодере {_LAYERS} слоёв, ожидалось 2$"):
                enc.forward_raw_last_layer(model, **self.inputs, expected_layers=2, owner=_OWNER)


if __name__ == "__main__":
    unittest.main()
