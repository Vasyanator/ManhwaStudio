"""
File: modules/ai_backend/inpaint/fibo2_edit/test_text_encoder.py

Purpose:
Tests of `text_encoder.py`: the prompt bytes against the reference (with the region
for the tower and without), the region the tower sees, the batch (with pixels and
text-only), the bundle math against the recorded tiny model, the two vision builds
(`vl`, `vl_gguf`) as twins through `encode`, and the two text builds (`text`,
`text_gguf`, filled through `large_model`'s own components) on a text-only prompt.

Notes:
- `fixtures/fibo2_encoder_conformance.json` was recorded on transformers 5.x from a
  tiny model of 4 text layers, 2 vision blocks and 2 deepstack levels. Its bundles tap
  hidden-state entries 0 and 3 only, because 4.57 and 5.x disagree inside the deepstack
  zone (entries 1 and 2 differ by more than 1 there). `CONFORMANCE_TOLERANCE` states the
  distance on the project's transformers 4.57.
- The twin models hold all `ENCODER_KEEP_LAYERS` layers and reuse the tower spelled out by
  `runtime/test_qwen3vl_mmproj.py`, which owns the proof of the bridge itself; what is
  proved here is the wiring of `encode` and the encoder component's cast over both builds.
- Real files, under `MS_FIBO_QWEN_DIR` (the `side_models` directory), else skipped:
  `RealProcessorTests` reads only the small processor files. `RealEncodeTests` also needs
  `MS_FIBO_QWEN_ENCODE=1`: it loads the Q4_K_M + mmproj-BF16 pair (3.1 GiB) and the bf16
  shards (8.3 GiB) in turn on the CPU, for minutes. Nothing is written there.
- CPU only. Every other file is written into a temporary directory removed by the test.
"""

from __future__ import annotations

import base64
import json
import logging
import os
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import numpy as np
import torch
from gguf import MODEL_ARCH, get_tensor_name_map
from PIL import Image
from safetensors.torch import save_file
from transformers import Qwen3VLConfig
from transformers.models.qwen2_vl.image_processing_qwen2_vl import Qwen2VLImageProcessor, smart_resize
from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel

from ...runtime import qwen3vl_encoder as enc
from ...runtime import qwen3vl_mmproj as mmproj
from ...runtime._gguf_test_fixtures import FixtureTensor, Q, make_tensor, write_gguf
from ...runtime.safetensors_stream import fill_module_from_safetensors
from ...runtime.test_qwen3vl_mmproj import (
    _clip_metadata,
    _dequantized,
    _inputs,
    _tiny_config,
    _tower_tensors,
)
from ..edit_engine.encode_cache import EncodeCache, encode_key
from ..edit_engine.vl_model import encoder_block_of
from ..edit_engine.spec_parts import encoder_component
from . import large_model
from . import text_encoder as te
from .config import ENCODER_KEEP_LAYERS, TEXT_ENCODER_OUT_LAYERS

log = logging.getLogger(__name__)

_PROJECT_ROOT = Path(__file__).resolve().parents[4]
_FIXTURE = Path(__file__).resolve().parent / "fixtures" / "fibo2_encoder_conformance.json"

_ROOT_ENV = "MS_FIBO_QWEN_DIR"
_ENCODE_ENV = "MS_FIBO_QWEN_ENCODE"
_PACKAGE = Path("Fibo-2.0-Edit-Turbo")

#: Largest distance of a bundle from the recording, float32 on the CPU. Measured 1.1e-6 on
#: transformers 4.57.1 with torch 2.13 (recorded on 5.22 with torch 2.12): rounding only.
CONFORMANCE_TOLERANCE = 1e-5

#: Lowest correlation of a Q4_K_M + mmproj bundle with the bf16 one over the real encoder.
_REAL_CORRELATION_FLOOR = 0.95

_INSTRUCTION = "Make the sky a bright sunset in the masked region."
_FORMAT = "q8_0"
_OWNER = "Test encoder"
_LOG = logging.getLogger("test.fibo2_text_encoder")


def _pattern(width: int, height: int, *, mode: str = "RGB") -> Image.Image:
    """A deterministic busy image: a resampler's choice shows in its pixels."""
    pixels = np.random.default_rng(width * 10007 + height).integers(0, 256, (height, width, 3), dtype=np.uint8)
    return Image.fromarray(pixels).convert(mode)


class ImportTests(unittest.TestCase):
    def test_importing_the_module_never_imports_the_ai_stack(self) -> None:
        code = (
            "import sys\n"
            f"sys.path.insert(0, {str(_PROJECT_ROOT)!r})\n"
            "import modules.ai_backend.inpaint.fibo2_edit.text_encoder as te\n"
            "assert te.vision_size(1024, 512) == (768, 384)\n"
            "assert not {'torch', 'transformers', 'accelerate', 'PIL'} & set(sys.modules), sorted(set(sys.modules))\n"
        )
        result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=120, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)


class PromptTests(unittest.TestCase):
    """The expected strings spell `pipeline_bria_fibo2.py` `_get_edit_prompt` and `PROMPT_TEMPLATE`."""

    def test_the_prompt_bytes(self) -> None:
        expected = '{"image":"<|vision_start|><|image_pad|><|vision_end|>","edit_instruction":"Make the background a snowy forest"}'
        self.assertEqual(te.edit_prompt("Make the background a snowy forest", with_image=True), expected)

    def test_the_prompt_bytes_without_the_region(self) -> None:
        # One `image` / `image_N` key per image: none at all without an image (not verified upstream).
        self.assertEqual(te.edit_prompt("Make the background a snowy forest", with_image=False), '{"edit_instruction":"Make the background a snowy forest"}')
        self.assertEqual(te.edit_prompt('Сделай "небо"', with_image=False), '{"edit_instruction":"Сделай \\"небо\\""}')

    def test_non_ascii_stays_and_quotes_are_escaped(self) -> None:
        self.assertEqual(
            te.edit_prompt('Сделай "небо" синим\n', with_image=True),
            '{"image":"<|vision_start|><|image_pad|><|vision_end|>","edit_instruction":"Сделай \\"небо\\" синим\\n"}',
        )

    def test_a_json_looking_instruction_stays_plain_text(self) -> None:
        instruction = '{"edit_instruction":"x"}'
        for with_image in (True, False):
            self.assertEqual(json.loads(te.edit_prompt(instruction, with_image=with_image))["edit_instruction"], instruction)

    def test_the_chat_turn(self) -> None:
        self.assertEqual(te.chat_text('{"a":1}'), '<|im_start|>user\n{"a":1}<|im_end|>\n<|im_start|>assistant\n')

    def test_a_vision_token_in_the_instruction_is_refused_by_name(self) -> None:
        for token in ("<|vision_start|>", "<|vision_end|>", "<|image_pad|>", "<|video_pad|>"):
            for with_image in (True, False):
                with self.assertRaises(ValueError) as caught:
                    te.edit_prompt(f"a {token} b", with_image=with_image)
                self.assertIn(token, str(caught.exception))
                self.assertIn(te.OWNER, str(caught.exception))


class VisionSizeTests(unittest.TestCase):
    _SIDES = (1, 16, 64, 128, 500, 767, 768, 769, 1000, 1024, 1216, 1999, 2048, 4095)

    def test_the_table(self) -> None:
        table = {
            (768, 768): (768, 768),
            (1024, 1024): (768, 768),
            (1216, 832): (768, 512),
            (640, 1280): (384, 768),
            (1920, 1080): (768, 448),
            (128, 512): (128, 512),
            (200, 90): (192, 96),
            (16, 16): (64, 64),
        }
        for size, expected in table.items():
            self.assertEqual(te.vision_size(*size), expected, size)

    def test_the_thumbnail_rounding_is_pils(self) -> None:
        for width in self._SIDES:
            for height in self._SIDES:
                thumb = Image.new("1", (width, height))
                thumb.thumbnail((te.VISION_MAX_SIDE, te.VISION_MAX_SIDE))
                self.assertEqual(te._thumbnail_size(width, height), thumb.size, (width, height))

    def test_the_grid_is_the_processors(self) -> None:
        for width in self._SIDES:
            for height in self._SIDES:
                if max(width, height) / min(width, height) > 200:
                    continue
                thumb_width, thumb_height = te._thumbnail_size(width, height)
                expected_height, expected_width = smart_resize(thumb_height, thumb_width, factor=te.VISION_GRID, min_pixels=te.VISION_MIN_PIXELS, max_pixels=te.VISION_MAX_PIXELS)
                self.assertEqual(te.vision_size(width, height), (expected_width, expected_height), (width, height))

    def test_the_longest_side_never_passes_the_limit_and_sides_sit_on_the_grid(self) -> None:
        for width in self._SIDES:
            for height in self._SIDES:
                found = te.vision_size(width, height)
                self.assertEqual((found[0] % te.VISION_GRID, found[1] % te.VISION_GRID), (0, 0))
                if min(width, height) >= 64:
                    self.assertLessEqual(max(found), te.VISION_MAX_SIDE, (width, height))

    def test_the_upper_pixel_bound_cannot_apply(self) -> None:
        self.assertLess(te.VISION_MAX_SIDE**2, te.VISION_MAX_PIXELS)

    def test_a_side_that_is_not_positive_is_refused(self) -> None:
        for size in ((0, 10), (10, 0), (-1, 10)):
            with self.assertRaises(ValueError):
                te.vision_size(*size)


class VisionImageTests(unittest.TestCase):
    def test_the_size_is_vision_sizes(self) -> None:
        for size in ((1024, 1024), (1216, 832), (200, 90), (128, 512)):
            self.assertEqual(te.vision_image(_pattern(*size)).size, te.vision_size(*size))

    def test_the_two_steps_of_the_reference(self) -> None:
        region = _pattern(1216, 860)
        expected = region.copy()
        expected.thumbnail((768, 768))
        self.assertEqual(expected.size, (768, 543))
        expected = expected.resize((768, 544), Image.Resampling.BICUBIC)
        self.assertEqual(te.vision_image(region).tobytes(), expected.tobytes())

    def test_a_region_on_the_grid_keeps_its_pixels(self) -> None:
        region = _pattern(512, 256)
        self.assertEqual(te.vision_image(region).tobytes(), region.tobytes())

    def test_it_is_idempotent(self) -> None:
        once = te.vision_image(_pattern(1100, 700))
        self.assertEqual(te.vision_image(once).tobytes(), once.tobytes())

    def test_the_region_is_left_untouched(self) -> None:
        region = _pattern(1024, 1024)
        before = region.tobytes()
        shown = te.vision_image(region)
        self.assertEqual(region.size, (1024, 1024))
        self.assertEqual(region.tobytes(), before)
        self.assertIsNot(shown, region)

    def test_another_mode_arrives_as_rgb(self) -> None:
        self.assertEqual(te.vision_image(_pattern(64, 64, mode="RGBA")).mode, "RGB")


class DigestTests(unittest.TestCase):
    def test_it_is_a_key_the_cache_accepts(self) -> None:
        digest = te.image_digest(_pattern(32, 32))
        self.assertEqual(len(digest), 64)
        self.assertEqual(encode_key("q4_k_m", "/models/x.gguf", [digest], "p", images="region")[2], digest)

    def test_equal_pixels_answer_equally(self) -> None:
        self.assertEqual(te.image_digest(_pattern(32, 16)), te.image_digest(_pattern(32, 16)))

    def test_pixels_size_and_mode_each_change_it(self) -> None:
        base = Image.new("RGB", (4, 2), (1, 2, 3))
        pixel = base.copy()
        pixel.putpixel((3, 1), (1, 2, 4))
        same_bytes = Image.frombytes("RGB", (2, 4), base.tobytes())
        same_bytes_mode = Image.frombytes("RGBA", (6, 2), bytes(48))
        rgb_of_it = Image.frombytes("RGB", (8, 2), bytes(48))
        self.assertNotEqual(te.image_digest(base), te.image_digest(pixel))
        self.assertNotEqual(te.image_digest(base), te.image_digest(same_bytes))
        self.assertNotEqual(te.image_digest(same_bytes_mode), te.image_digest(rgb_of_it))


class _Processor:
    """The processor's call contract: it pops what it is given, as the real one does."""

    def __init__(self, *, length: int = 12) -> None:
        self.length = length
        self.calls: list[dict[str, Any]] = []

    def __call__(self, *, text: list[str], return_tensors: str, images: list[Image.Image] | None = None, size: dict[str, int] | None = None) -> dict[str, torch.Tensor]:
        self.calls.append({"text": text, "images": images, "return_tensors": return_tensors, "size": None if size is None else dict(size)})
        ids = {"input_ids": torch.ones(1, self.length, dtype=torch.long), "attention_mask": torch.ones(1, self.length, dtype=torch.long)}
        if images is None:
            return ids
        if size is not None:
            size.clear()
        return {**ids, "pixel_values": torch.zeros(4, 1176), "image_grid_thw": torch.tensor([[1, 2, 2]])}


class BatchTests(unittest.TestCase):
    def test_the_processor_receives_the_prompt_and_the_shown_image(self) -> None:
        processor = _Processor()
        batch = te.prepare_batch(processor, _INSTRUCTION, _pattern(1024, 512))
        call = processor.calls[0]
        self.assertEqual(call["text"], [te.chat_text(te.edit_prompt(_INSTRUCTION, with_image=True))])
        self.assertEqual([image.size for image in call["images"]], [(768, 384)])
        self.assertEqual(call["return_tensors"], "pt")
        self.assertEqual(batch.length, 12)

    def test_without_the_region_the_batch_is_the_prompt_alone(self) -> None:
        processor = _Processor()
        batch = te.prepare_batch(processor, _INSTRUCTION, None)
        self.assertEqual(processor.calls, [{"text": [te.chat_text(te.edit_prompt(_INSTRUCTION, with_image=False))], "images": None, "return_tensors": "pt", "size": None}])
        self.assertIsNone(batch.pixel_values)
        self.assertIsNone(batch.image_grid_thw)
        self.assertEqual(batch.length, 12)
        with self.assertRaisesRegex(ValueError, "4097"):
            te.prepare_batch(_Processor(length=te.MAX_TOKENS + 1), _INSTRUCTION, None)

    def test_every_call_gets_a_whole_size_dict(self) -> None:
        processor = _Processor()
        for _ in range(2):
            te.prepare_batch(processor, _INSTRUCTION, _pattern(64, 64))
        expected = {"shortest_edge": 3136, "longest_edge": 1605632}
        self.assertEqual([call["size"] for call in processor.calls], [expected, expected])

    def test_exactly_the_limit_passes(self) -> None:
        self.assertEqual(te.prepare_batch(_Processor(length=te.MAX_TOKENS), _INSTRUCTION, _pattern(64, 64)).length, te.MAX_TOKENS)

    def test_a_sequence_over_the_limit_is_refused(self) -> None:
        with self.assertRaises(ValueError) as caught:
            te.prepare_batch(_Processor(length=te.MAX_TOKENS + 1), _INSTRUCTION, _pattern(64, 64))
        self.assertIn(te.OWNER, str(caught.exception))
        self.assertIn("4097", str(caught.exception))


class BundleMathTests(unittest.TestCase):
    def test_unit_rms_per_token_with_the_references_epsilon(self) -> None:
        states = torch.tensor([[[3.0, 4.0], [0.0, 0.0]]])
        found = te.bundle_states([states], [[0]], dtype=torch.float32)[0]
        expected = torch.tensor([[3.0, 4.0], [0.0, 0.0]]) / torch.tensor(12.5 + 1e-6).sqrt()
        expected[1] = 0.0
        self.assertTrue(torch.allclose(found, expected))

    def test_a_bundle_keeps_its_layer_order(self) -> None:
        states = [torch.full((1, 2, 3), float(index + 1)) for index in range(3)]
        first, second = te.bundle_states(states, [[2, 0], [0, 2, 2]], dtype=torch.float32)
        self.assertEqual(tuple(first.shape), (2, 6))
        self.assertEqual(tuple(second.shape), (2, 9))
        normed = te.bundle_states(states, [[0], [2]], dtype=torch.float32)
        self.assertTrue(torch.equal(first, torch.cat([normed[1], normed[0]], dim=-1)))
        self.assertTrue(torch.equal(second, torch.cat([normed[0], normed[1], normed[1]], dim=-1)))

    def test_the_norm_runs_in_float32_whatever_the_state_dtype(self) -> None:
        states = torch.randn(1, 4, 8, generator=torch.Generator().manual_seed(1)).to(torch.bfloat16)
        found = te.bundle_states([states], [[0]], dtype=torch.float32)[0]
        wider = states.to(torch.float32)
        self.assertTrue(torch.equal(found, (wider * torch.rsqrt(wider.pow(2).mean(dim=-1, keepdim=True) + 1e-6)).squeeze(0)))

    def test_the_result_dtype_is_the_callers(self) -> None:
        found = te.bundle_states([torch.ones(1, 2, 4)], [[0]], dtype=torch.bfloat16)
        self.assertEqual(found[0].dtype, torch.bfloat16)


class ConformanceTests(unittest.TestCase):
    """The recorded tiny Qwen3-VL over the reference's image input, bundled by this module."""

    def setUp(self) -> None:
        if not _FIXTURE.is_file():
            log.info("%s is absent: encoder conformance pending", _FIXTURE)
            self.skipTest("conformance fixture is absent")
        self.recorded = json.loads(_FIXTURE.read_text(encoding="utf-8"))

    @staticmethod
    def _floats(entry: dict[str, Any]) -> torch.Tensor:
        values = np.frombuffer(base64.b64decode(entry["b64_f32le"]), dtype="<f4").copy()
        return torch.from_numpy(values).reshape(entry["shape"])

    @staticmethod
    def _ints(entry: dict[str, Any]) -> torch.Tensor:
        return torch.tensor(entry["ints"]).reshape(entry["shape"])

    def test_the_bundles_match_the_reference(self) -> None:
        config = self.recorded["config"]
        layers = config["bundle_layers"]
        model = Qwen3VLModel(Qwen3VLConfig(**{key: value for key, value in config.items() if key != "bundle_layers"})).eval()
        model.load_state_dict({key: self._floats(entry) for key, entry in self.recorded["state"].items()})
        inputs = self.recorded["inputs"]["vision"]
        states = enc.forward_hidden_states(
            model,
            input_ids=self._ints(inputs["input_ids"]),
            attention_mask=self._ints(inputs["attention_mask"]),
            pixel_values=self._floats(inputs["pixel_values"]),
            image_grid_thw=self._ints(inputs["image_grid_thw"]),
            expected_layers=config["text_config"]["num_hidden_layers"],
            owner=_OWNER,
        )
        found = torch.stack(te.bundle_states(states, layers, dtype=torch.float32))
        expected = self._floats(self.recorded["outputs"]["vision"]["bundles"]).squeeze(0)
        self.assertEqual(found.shape, expected.shape)
        distance = (found - expected).abs().max().item()
        self.assertLessEqual(distance, CONFORMANCE_TOLERANCE)


def _text_tensors(model: Any) -> dict[str, FixtureTensor]:
    """`{state key below language_model: tensor}` as llama.cpp stores them, for a model of all kept layers."""
    name_map = get_tensor_name_map(MODEL_ARCH.QWEN3, ENCODER_KEEP_LAYERS)
    found: dict[str, FixtureTensor] = {}
    for seed, (key, value) in enumerate(model.language_model.state_dict().items()):
        name = name_map.get_name(f"model.{key}", try_suffixes=(".weight", ".bias"))
        assert name is not None, key
        found[key] = make_tensor(name, Q.F32 if value.dim() == 1 else Q.Q8_0, tuple(value.shape), seed=seed)
    return found


class TwinBuildTests(unittest.TestCase):
    """`vl` and `vl_gguf` of the same weights, filled through the encoder component's own conversion."""

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="fibo2_text_encoder_")
        cls.addClassCleanup(cls._tmp.cleanup)
        cls.root = Path(cls._tmp.name)
        config = _tiny_config()
        config.text_config.num_hidden_layers = ENCODER_KEEP_LAYERS
        layer_types = getattr(config.text_config, "layer_types", None)
        if layer_types is not None:
            config.text_config.layer_types = [layer_types[0]] * ENCODER_KEEP_LAYERS
        config.save_pretrained(cls.root)
        torch.manual_seed(11)
        source = Qwen3VLModel(config).eval()
        text = _text_tensors(source)
        metadata = {
            "qwen3vl.block_count": ENCODER_KEEP_LAYERS,
            "qwen3vl.embedding_length": config.text_config.hidden_size,
            "qwen3vl.feed_forward_length": config.text_config.intermediate_size,
            "qwen3vl.attention.head_count": config.text_config.num_attention_heads,
            "qwen3vl.attention.head_count_kv": config.text_config.num_key_value_heads,
            "qwen3vl.attention.key_length": config.text_config.head_dim,
        }
        cls.text_file = write_gguf(cls.root / "enc.gguf", list(text.values()), architecture="qwen3vl", metadata=metadata)
        cls.tower_file = write_gguf(cls.root / "mmproj.gguf", _tower_tensors(source.visual), architecture="clip", metadata=_clip_metadata())
        state = {key: value.to(torch.bfloat16).clone() for key, value in source.state_dict().items()}
        state.update({f"language_model.{key}": _dequantized(tensor) for key, tensor in text.items()})
        cls.shard = cls.root / "twin.safetensors"
        save_file({f"model.{key}": value for key, value in state.items()}, cls.shard)
        cls.vl = cls._fill(enc.build_meta(cls.root, build=enc.EncoderBuild.VL, keep_layers=ENCODER_KEEP_LAYERS, owner=_OWNER), [cls.shard], enc.vl_key_map(ENCODER_KEEP_LAYERS))
        gguf_model = mmproj.build_vl_gguf_meta(cls.root, cls.text_file, cls.tower_file, format_id=_FORMAT, keep_layers=ENCODER_KEEP_LAYERS, owner=_OWNER, service=_OWNER, field="text_encoder_formats", logger=_LOG)
        cls.vl_gguf = cls._fill(gguf_model, [cls.text_file, cls.tower_file], lambda key: mmproj.vl_gguf_state_key(key, ENCODER_KEEP_LAYERS))

    @staticmethod
    def _fill(model: Any, files: list[Path], state_key: Callable[[str], str | None]) -> Any:
        component = encoder_component(state_key=state_key, files=lambda _options, _format: files, block_of=encoder_block_of, build_meta=lambda _options, _format: model)
        fill_module_from_safetensors(model, files, device="cpu", convert=component.convert, expected_keys_of=component.state_keys_of, owner=_OWNER, logger=_LOG)
        return model.eval()

    @staticmethod
    def _batch() -> te.EncoderBatch:
        inputs = _inputs()
        return te.EncoderBatch(inputs["input_ids"], inputs["attention_mask"], inputs["pixel_values"], inputs["image_grid_thw"])

    def test_the_shape_of_the_answer(self) -> None:
        batch = self._batch()
        encoded = te.encode(self.vl, batch, "cpu")
        self.assertEqual(encoded.length, batch.length)
        self.assertEqual(len(encoded.bundles), 6)
        hidden = self.vl.config.text_config.hidden_size
        for bundle in encoded.bundles:
            self.assertEqual(tuple(bundle.shape), (batch.length, 3 * hidden))
            self.assertEqual(bundle.dtype, torch.bfloat16)
            self.assertTrue(torch.isfinite(bundle.float()).all())

    def test_the_bundles_tap_the_references_layers(self) -> None:
        batch = self._batch()
        states = enc.forward_hidden_states(self.vl, input_ids=batch.input_ids, attention_mask=batch.attention_mask, pixel_values=batch.pixel_values, image_grid_thw=batch.image_grid_thw, expected_layers=ENCODER_KEEP_LAYERS, owner=_OWNER)
        expected = te.bundle_states(states, TEXT_ENCODER_OUT_LAYERS, dtype=torch.bfloat16)
        for found, wanted in zip(te.encode(self.vl, batch, "cpu").bundles, expected, strict=True):
            self.assertTrue(torch.equal(found, wanted))

    def test_the_two_builds_answer_alike_bit_for_bit(self) -> None:
        batch = self._batch()
        for index, (ours, twin) in enumerate(zip(te.encode(self.vl_gguf, batch, "cpu").bundles, te.encode(self.vl, batch, "cpu").bundles, strict=True)):
            self.assertTrue(torch.equal(ours, twin), f"bundle {index}")

    def test_the_tower_reaches_every_bundle(self) -> None:
        batch = self._batch()
        other = te.EncoderBatch(batch.input_ids, batch.attention_mask, batch.pixel_values + 1.0, batch.image_grid_thw)
        for build in (self.vl, self.vl_gguf):
            for first, second in zip(te.encode(build, batch, "cpu").bundles, te.encode(build, other, "cpu").bundles, strict=True):
                self.assertFalse(torch.equal(first, second))

    def test_a_model_with_other_layers_is_refused(self) -> None:
        states = SimpleNamespace(hidden_states=tuple(torch.zeros(1, 3, 4) for _ in range(ENCODER_KEEP_LAYERS)))
        with self.assertRaises(ValueError) as caught:
            te.encode(lambda **_kwargs: states, self._batch(), "cpu")
        self.assertIn(te.OWNER, str(caught.exception))

    def test_the_cache_charges_every_bundle(self) -> None:
        encoded = te.encode(self.vl, self._batch(), "cpu")
        cache = EncodeCache()
        key = encode_key(_FORMAT, str(self.shard), [te.image_digest(_pattern(32, 32))], _INSTRUCTION, images="region")
        cache.store(key, encoded)
        self.assertIs(cache.get(key), encoded)
        self.assertEqual(sum(bundle.numel() * 2 for bundle in encoded.bundles), cache._memory.get(key).nbytes)

    def _text_build(self, registration: str, files: list[Path]) -> Any:
        """The text build of `registration`, built and filled through `large_model`'s own component."""
        component = large_model.model_specs()[registration].components[0]
        if registration.endswith("_gguf"):
            model = enc.build_gguf_text_meta(self.root, self.text_file, format_id=_FORMAT, keep_layers=ENCODER_KEEP_LAYERS, owner=_OWNER, service=_OWNER, field="text_encoder_formats", logger=_LOG)
        else:
            model = enc.build_meta(self.root, build=enc.EncoderBuild.TEXT, keep_layers=ENCODER_KEEP_LAYERS, owner=_OWNER)
        fill_module_from_safetensors(model, files, device="cpu", convert=component.convert, expected_keys_of=component.state_keys_of, owner=_OWNER, logger=_LOG)
        return model.eval()

    def test_the_text_builds_answer_a_text_only_prompt_as_the_vl_build(self) -> None:
        inputs = _inputs()
        # A text-only prompt: the same ids with no image token, no pixels.
        image_token = int(self.vl.config.image_token_id)
        ids = inputs["input_ids"].clone()
        ids[ids == image_token] = 1
        batch = te.EncoderBatch(ids, inputs["attention_mask"], None, None)
        shards = self._text_build("fibo2_edit_text_encoder.text", [self.shard])
        gguf = self._text_build("fibo2_edit_text_encoder.text_gguf", [self.text_file])
        reference = te.encode(self.vl, batch, "cpu").bundles
        for index, (text, quantized, vl) in enumerate(zip(te.encode(shards, batch, "cpu").bundles, te.encode(gguf, batch, "cpu").bundles, reference, strict=True)):
            # The shards hold the GGUF's dequantized text weights, so the two text builds agree exactly.
            self.assertTrue(torch.equal(text, quantized), f"bundle {index}")
            self.assertTrue(torch.allclose(text.float(), vl.float(), atol=2e-2, rtol=2e-2), f"bundle {index}")


class BlockTests(unittest.TestCase):
    def test_the_table(self) -> None:
        table = {
            "language_model.layers.0.self_attn.q_proj.weight": "language_model.layers.0",
            "language_model.layers.35.mlp.down_proj.weight": "language_model.layers.35",
            "language_model.embed_tokens.weight": None,
            "language_model.norm.weight": None,
            "visual.blocks.3.attn.qkv.weight": None,
            "visual.patch_embed.proj.weight_0": None,
            "visual.merger.norm.weight": None,
        }
        for key, block in table.items():
            self.assertEqual(encoder_block_of(key), block, key)


def _real_package() -> Path:
    """`<side_models>/Fibo-2.0-Edit-Turbo`; skips the caller without the variable or the folder."""
    root = os.environ.get(_ROOT_ENV)
    if not root:
        raise unittest.SkipTest(f"{_ROOT_ENV} is not set")
    package = Path(root) / _PACKAGE
    if not (package / "text_encoder" / "tokenizer.json").is_file():
        raise unittest.SkipTest(f"{package} holds no text_encoder")
    return package


class RealProcessorTests(unittest.TestCase):
    """The official processor files, `Qwen/Qwen3-VL-4B-Instruct`. G8: fast and slow on Fibo's pixels."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.processor = te.load_processor(_real_package() / "text_encoder")

    def _tokens(self, name: str) -> int:
        return int(self.processor.tokenizer.convert_tokens_to_ids(name))

    def test_the_sequence_holds_the_prompt_and_one_token_per_grid_square(self) -> None:
        batch = te.prepare_batch(self.processor, _INSTRUCTION, _pattern(1024, 1024))
        self.assertEqual(batch.image_grid_thw.tolist(), [[1, 48, 48]])
        ids = batch.input_ids[0]
        self.assertEqual(int((ids == self._tokens("<|image_pad|>")).sum()), 576)
        self.assertEqual(int((ids == self._tokens("<|vision_start|>")).sum()), 1)
        self.assertEqual(int(batch.attention_mask.sum()), batch.length)
        kept = [int(token) for token in ids if int(token) != self._tokens("<|image_pad|>")]
        decoded = self.processor.tokenizer.decode(kept, skip_special_tokens=False)
        self.assertEqual(decoded, te.chat_text(te.edit_prompt(_INSTRUCTION, with_image=True)).replace("<|image_pad|>", ""))
        self.assertEqual(int(batch.pixel_values.shape[0]), 48 * 48)

    def test_fibos_bounds_apply_call_after_call(self) -> None:
        for _ in range(2):
            # The stock minimum of 65536 pixels would upscale this one.
            batch = te.prepare_batch(self.processor, _INSTRUCTION, _pattern(128, 128))
            self.assertEqual(batch.image_grid_thw.tolist(), [[1, 8, 8]])

    def test_the_pixels_are_the_references(self) -> None:
        """Bria's slow processor resizing the thumbnail itself against our batch from the official fast one."""
        slow = Qwen2VLImageProcessor(patch_size=16, merge_size=2, temporal_patch_size=2, image_mean=[0.5] * 3, image_std=[0.5] * 3, size={"shortest_edge": te.VISION_MIN_PIXELS, "longest_edge": te.VISION_MAX_PIXELS})
        for size in ((1024, 1024), (1216, 860), (640, 1280), (200, 90)):
            region = _pattern(*size)
            batch = te.prepare_batch(self.processor, _INSTRUCTION, region)
            thumbnail = region.copy()
            thumbnail.thumbnail((te.VISION_MAX_SIDE, te.VISION_MAX_SIDE))
            reference = slow(images=[thumbnail], return_tensors="pt")
            self.assertEqual(batch.image_grid_thw.tolist(), reference["image_grid_thw"].tolist(), size)
            distance = (batch.pixel_values.float() - reference["pixel_values"].float()).abs().max().item()
            self.assertLessEqual(distance, 1e-6, size)


class RealEncodeTests(unittest.TestCase):
    """The real encoder on the CPU through both builds: finite, and the two agree."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.package = _real_package()
        if not os.environ.get(_ENCODE_ENV):
            raise unittest.SkipTest(f"{_ENCODE_ENV} is not set")
        directory = cls.package / "text_encoder_gguf"
        cls.text_file = directory / "Qwen3VL-4B-Instruct-Q4_K_M.gguf"
        cls.tower_file = directory / "mmproj-BF16.gguf"
        if not (cls.text_file.is_file() and cls.tower_file.is_file()):
            raise unittest.SkipTest(f"{directory} holds no Q4_K_M + mmproj-BF16 pair")
        cls.directory = cls.package / "text_encoder"
        cls.batch = te.prepare_batch(te.load_processor(cls.directory), _INSTRUCTION, _pattern(512, 512))

    def _encode(self, model: Any, files: list[Path], state_key: Callable[[str], str | None]) -> list[torch.Tensor]:
        filled = TwinBuildTests._fill(model, files, state_key)
        return [bundle.float() for bundle in te.encode(filled, self.batch, "cpu").bundles]

    def test_the_q4_pair_stays_close_to_bf16(self) -> None:
        small = mmproj.build_vl_gguf_meta(self.directory, self.text_file, self.tower_file, format_id="q4_k_m", keep_layers=ENCODER_KEEP_LAYERS, owner=_OWNER, service=_OWNER, field="text_encoder_formats", logger=_LOG)
        quantized = self._encode(small, [self.text_file, self.tower_file], lambda key: mmproj.vl_gguf_state_key(key, ENCODER_KEEP_LAYERS))
        del small
        full = enc.build_meta(self.directory, build=enc.EncoderBuild.VL, keep_layers=ENCODER_KEEP_LAYERS, owner=_OWNER)
        reference = self._encode(full, enc.shard_files(self.directory, owner=_OWNER), enc.vl_key_map(ENCODER_KEEP_LAYERS))
        for index, (ours, wanted) in enumerate(zip(quantized, reference, strict=True)):
            self.assertEqual(tuple(ours.shape), (self.batch.length, 7680))
            self.assertTrue(torch.isfinite(ours).all(), index)
            correlation = torch.corrcoef(torch.stack([ours.flatten(), wanted.flatten()]))[0, 1].item()
            log.info("bundle %d: correlation %.4f", index, correlation)
            self.assertGreater(correlation, _REAL_CORRELATION_FLOOR, index)


if __name__ == "__main__":
    unittest.main()
