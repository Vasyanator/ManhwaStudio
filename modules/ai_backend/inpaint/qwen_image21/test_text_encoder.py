"""
File: modules/ai_backend/inpaint/qwen_image21/test_text_encoder.py

Purpose:
`text_encoder.py` and `runtime.qwen3vl_encoder.RawLastLayer`:
- conformance with `fixtures/qwen3vl_encoder_conformance.json` (tiny seeded
  Qwen3-VL recorded on transformers 5.22.1): the raw last layer, the rope index and
  the image features, here on the pinned 4.57, so the trap and `get_rope_index`
  parity are measured, not assumed;
- the raw template byte for byte, against the strings diffusers builds;
- a real `Qwen3VLProcessor` over a tiny tokenizer: the slots at 128 x 128, the
  default resize that would break them, the refusal of a processor that resized;
- `encode`: the drop, the slot mask through `TokenLayout.from_slots`, bf16, owned
  memory, and both encoder builds (`vl`, `vl_gguf`) as twins;
- the G3 size rule; `image_digest` against `encode_key`'s rule; the import cost.

Notes:
CPU only, float32 in the conformance cases as the fixture was recorded. Files go to
temporary directories the tests remove. An absent conformance fixture skips its
class; `MS_FIBO_QWEN_DIR` (= `side_models`) opts into the real processor files.
"""

from __future__ import annotations

import base64
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping
from pathlib import Path
from typing import Any
from unittest import mock

import numpy as np
import torch
from PIL import Image
from tokenizers import Tokenizer, models, pre_tokenizers
from transformers import Qwen2TokenizerFast, Qwen2VLImageProcessorFast, Qwen3VLConfig, Qwen3VLProcessor
from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel
from transformers.models.qwen3_vl.video_processing_qwen3_vl import Qwen3VLVideoProcessor

from ...runtime import test_qwen3vl_mmproj as mm
from ...runtime import qwen3vl_encoder as enc
from ...runtime.qwen3vl_encoder import RawLastLayer
from ..edit_engine.encode_cache import encode_key
from . import text_encoder as te
from .config import TokenLayout

_PROJECT_ROOT = Path(__file__).resolve().parents[4]
_FIXTURE = Path(__file__).resolve().parent / "fixtures" / "qwen3vl_encoder_conformance.json"
_REAL_ENV = "MS_FIBO_QWEN_DIR"
_OWNER = "Test encoder"

#: The fixture was recorded on another transformers and torch build; float32 rounding
#: across the two stays under this (seen: 1.5e-6 on the raw last layer).
_TOLERANCE = 1e-5

_SYSTEM = "<|im_start|>system\nComprehend and analyze the provided prompt.<|im_end|>\n"
_BLOCK = "<|vision_start|><|image_pad|><|vision_end|>"
_REFUSAL = re.escape(te.OWNER)


def _tensor(value: Mapping[str, Any]) -> torch.Tensor:
    """A fixture float tensor."""
    raw = np.frombuffer(base64.b64decode(value["b64_f32le"]), dtype="<f4").copy()
    return torch.from_numpy(raw).reshape(value["shape"])


def _ints(value: Mapping[str, Any]) -> torch.Tensor:
    """A fixture integer tensor."""
    return torch.tensor(value["ints"], dtype=torch.long).reshape(value["shape"])


def _tiny_processor(root: Path) -> Any:
    """A real `Qwen3VLProcessor` (the export's image settings) over a one-word tokenizer in `root`."""
    vocab = {"word": 0, "<unk>": 1}
    tokenizer = Tokenizer(models.WordLevel(vocab, unk_token="<unk>"))
    tokenizer.pre_tokenizer = pre_tokenizers.Whitespace()
    tokenizer.add_special_tokens(["<|image_pad|>", "<|video_pad|>", "<|vision_start|>", "<|vision_end|>", "<|im_start|>", "<|im_end|>"])
    tokenizer.save(str(root / "tokenizer.json"))
    (root / "vocab.json").write_text(json.dumps(vocab), encoding="utf-8")
    (root / "merges.txt").write_text("#\n", encoding="utf-8")
    return Qwen3VLProcessor(
        image_processor=Qwen2VLImageProcessorFast(size={"shortest_edge": 65536, "longest_edge": 16777216}, patch_size=16, temporal_patch_size=2, merge_size=2, image_mean=[0.5] * 3, image_std=[0.5] * 3),
        tokenizer=Qwen2TokenizerFast(vocab_file=str(root / "vocab.json"), merges_file=str(root / "merges.txt"), tokenizer_file=str(root / "tokenizer.json")),
        video_processor=Qwen3VLVideoProcessor(),
    )


def _noise(width: int, height: int, *, mode: str = "RGB", seed: int = 3) -> Image.Image:
    """A seeded random image, so a resize or a channel swap cannot go unseen."""
    bands = len(mode)
    pixels = np.random.default_rng(seed).integers(0, 256, (height, width, bands), dtype=np.uint8)
    return Image.fromarray(pixels, mode)


def _system_batch(*, image: int, start: int, end: int, grid: tuple[int, int], pixel_values: torch.Tensor) -> te.EncoderBatch:
    """A tiny prompt: the 14 system tokens, one image, three text tokens."""
    slots = grid[0] * grid[1] // 4
    ids = torch.tensor([[1] * te.SYSTEM_TOKENS_DROPPED + [2, start, *([image] * slots), end, 3, 4, 5]])
    return te.EncoderBatch(input_ids=ids, attention_mask=torch.ones_like(ids), pixel_values=pixel_values, image_grid_thw=torch.tensor([[1, *grid]]), user_span=(te.SYSTEM_TOKENS_DROPPED + 1, int(ids.shape[1])))


class ImportTests(unittest.TestCase):
    def test_importing_the_module_never_imports_the_ai_stack(self) -> None:
        code = (
            "import sys\n"
            f"sys.path.insert(0, {str(_PROJECT_ROOT)!r})\n"
            "import modules.ai_backend.inpaint.qwen_image21.text_encoder as te\n"
            "assert te.extra_reference_size(2048, 2048, 4194304) == (1024, 1024)\n"
            "assert not {'torch', 'transformers', 'accelerate', 'PIL'} & set(sys.modules)\n"
        )
        result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=120, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)


@unittest.skipUnless(_FIXTURE.is_file(), "no qwen3vl_encoder_conformance.json")
class ConformanceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.recorded = json.loads(_FIXTURE.read_text(encoding="utf-8"))
        cls.model = Qwen3VLModel(Qwen3VLConfig(**cls.recorded["config"])).eval()
        cls.model.load_state_dict({key: _tensor(value) for key, value in cls.recorded["state"].items()})
        vision = cls.recorded["inputs"]["vision"]
        cls.inputs = {
            "input_ids": _ints(vision["input_ids"]),
            "attention_mask": _ints(vision["attention_mask"]),
            "pixel_values": _tensor(vision["pixel_values"]),
            "image_grid_thw": _ints(vision["image_grid_thw"]),
        }
        cls.outputs = cls.recorded["outputs"]["vision"]

    def _forward(self) -> tuple[torch.Tensor, tuple[torch.Tensor, ...]]:
        """The raw last layer and the hidden states of one forward."""
        with RawLastLayer(self.model, owner=_OWNER) as raw:
            states = enc.forward_hidden_states(self.model, **self.inputs, expected_layers=len(self.model.language_model.layers), owner=_OWNER)
        return raw.output(), states

    def test_the_raw_layer_equals_the_fixture_and_hidden_states_does_not(self) -> None:
        raw, states = self._forward()
        expected = _tensor(self.outputs["raw_last_layer"])
        self.assertLess(float((raw - expected).abs().max()), _TOLERANCE)
        self.assertFalse(torch.equal(raw, states[-1]))
        # The trap by size, so the comparison above cannot pass on a rounding.
        self.assertGreater(float((states[-1] - expected).abs().max()), 1000 * _TOLERANCE)

    def test_the_last_hidden_state_is_the_normed_output(self) -> None:
        _, states = self._forward()
        self.assertLess(float((states[-1] - _tensor(self.outputs["normed_last_layer"])).abs().max()), _TOLERANCE)

    def test_the_rope_index_is_the_recorded_one(self) -> None:
        ids = self.inputs
        position_ids, _ = self.model.get_rope_index(ids["input_ids"], image_grid_thw=ids["image_grid_thw"], attention_mask=ids["attention_mask"])
        self.assertTrue(torch.equal(position_ids, _ints(self.outputs["position_ids"])))

    def test_the_image_features_are_the_recorded_ones(self) -> None:
        with torch.inference_mode():
            merged, deepstack = self.model.get_image_features(self.inputs["pixel_values"], self.inputs["image_grid_thw"])
        self.assertLess(float((torch.cat(merged, dim=0) - _tensor(self.outputs["image_embeds"])).abs().max()), _TOLERANCE)
        self.assertEqual(len(deepstack), len(self.outputs["deepstack_features"]))
        for level, expected in zip(deepstack, self.outputs["deepstack_features"], strict=True):
            self.assertLess(float((level - _tensor(expected)).abs().max()), _TOLERANCE)

    def test_the_hook_changes_nothing_and_leaves_nothing_behind(self) -> None:
        norm = self.model.language_model.norm
        layers = len(self.model.language_model.layers)
        _, hooked = self._forward()
        self.assertFalse(norm._forward_hooks)
        plain = enc.forward_hidden_states(self.model, **self.inputs, expected_layers=layers, owner=_OWNER)
        self.assertTrue(torch.equal(hooked[-1], plain[-1]))

    def test_the_hook_goes_away_on_an_error(self) -> None:
        with self.assertRaises(RuntimeError):
            with RawLastLayer(self.model, owner=_OWNER):
                raise RuntimeError("inside")
        self.assertFalse(self.model.language_model.norm._forward_hooks)

    def test_anything_but_one_forward_is_refused(self) -> None:
        layers = len(self.model.language_model.layers)
        with RawLastLayer(self.model, owner=_OWNER) as raw:
            with self.assertRaisesRegex(ValueError, f"^{_OWNER}: .* 0 раз"):
                raw.output()
            enc.forward_hidden_states(self.model, **self.inputs, expected_layers=layers, owner=_OWNER)
            enc.forward_hidden_states(self.model, **self.inputs, expected_layers=layers, owner=_OWNER)
        with self.assertRaisesRegex(ValueError, f"^{_OWNER}: .* 2 раз"):
            raw.output()


@unittest.skipUnless(_FIXTURE.is_file(), "no qwen3vl_encoder_conformance.json")
class EncodeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        recorded = json.loads(_FIXTURE.read_text(encoding="utf-8"))
        config = recorded["config"]
        cls.model = Qwen3VLModel(Qwen3VLConfig(**config)).eval()
        cls.model.load_state_dict({key: _tensor(value) for key, value in recorded["state"].items()})
        cls.tokens = {name: config[f"{name}_token_id"] for name in ("image", "vision_start", "vision_end")}
        cls.layers = len(cls.model.language_model.layers)
        cls.pixels = _tensor(recorded["inputs"]["vision"]["pixel_values"])

    def _batch(self) -> te.EncoderBatch:
        return _system_batch(image=self.tokens["image"], start=self.tokens["vision_start"], end=self.tokens["vision_end"], grid=(4, 6), pixel_values=self.pixels)

    def _encode(self, batch: te.EncoderBatch) -> te.EncodedPrompt:
        with mock.patch.object(te, "ENCODER_KEEP_LAYERS", self.layers):
            return te.encode(self.model, batch, "cpu")

    def test_the_system_turn_is_gone_from_both_outputs(self) -> None:
        batch = self._batch()
        encoded = self._encode(batch)
        with RawLastLayer(self.model, owner=_OWNER) as raw:
            enc.forward_hidden_states(self.model, input_ids=batch.input_ids, attention_mask=batch.attention_mask, pixel_values=batch.pixel_values, image_grid_thw=batch.image_grid_thw, expected_layers=self.layers, owner=_OWNER)
        self.assertEqual(encoded.text.shape[1], batch.input_ids.shape[1] - te.SYSTEM_TOKENS_DROPPED)
        self.assertEqual(len(encoded.slot_mask), encoded.text.shape[1])
        self.assertEqual(encoded.text.dtype, torch.bfloat16)
        self.assertTrue(torch.equal(encoded.text, raw.output()[:, te.SYSTEM_TOKENS_DROPPED:].to(torch.bfloat16)))

    def test_the_slot_mask_gives_the_layout_of_the_dit(self) -> None:
        encoded = self._encode(self._batch())
        self.assertEqual(encoded.slot_mask, (False, False, *([True] * 6), False, False, False, False))
        layout = TokenLayout.from_slots(encoded.slot_mask, ref_grids=[(4, 6)], target_grid=(4, 6))
        self.assertEqual(layout.text_runs, (2, 4))
        self.assertEqual(layout.encoder_tokens, encoded.text.shape[1])

    def test_the_answer_owns_its_memory(self) -> None:
        encoded = self._encode(self._batch())
        self.assertIsNone(encoded.text._base)
        self.assertFalse(encoded.text.is_inference())

    def test_the_real_forward_answers_no_hidden_states(self) -> None:
        answers: list[Any] = []
        handle = self.model.register_forward_hook(lambda _module, _args, output: answers.append(output))
        self.addCleanup(handle.remove)
        self._encode(self._batch())
        self.assertIsNone(answers[-1].hidden_states)

    def test_a_depth_other_than_the_contract_is_refused(self) -> None:
        with mock.patch.object(te, "ENCODER_KEEP_LAYERS", self.layers + 1), self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: "):
            te.encode(self.model, self._batch(), "cpu")

    def _text_only(self) -> te.EncoderBatch:
        ids = torch.tensor([[1] * te.SYSTEM_TOKENS_DROPPED + [2, 3, 4, 5]])
        return te.EncoderBatch(input_ids=ids, attention_mask=torch.ones_like(ids), pixel_values=None, image_grid_thw=None, user_span=(te.SYSTEM_TOKENS_DROPPED + 1, te.SYSTEM_TOKENS_DROPPED + 3))

    def test_a_text_only_prompt_has_no_slot_and_both_builds_agree(self) -> None:
        batch = self._text_only()
        vl = self._encode(batch)
        # The text build is the VL build's language model; its config has no `image_token_id`.
        text_build = self.model.language_model
        self.assertFalse(hasattr(text_build.config, "image_token_id"))
        text = self._encode_with(text_build, batch)
        self.assertEqual(vl.slot_mask, (False,) * 4)
        self.assertEqual(text.slot_mask, vl.slot_mask)
        self.assertTrue(torch.allclose(text.text.float(), vl.text.float(), atol=1e-2))
        self.assertEqual(text.user_span, (1, 3))
        layout = TokenLayout.from_slots(text.slot_mask, ref_grids=[], target_grid=(4, 6)).with_slotless([(4, 6)], at=text.user_span[0])
        self.assertEqual(layout.encoder_tokens, text.text.shape[1])

    def _encode_with(self, model: Any, batch: te.EncoderBatch) -> te.EncodedPrompt:
        with mock.patch.object(te, "ENCODER_KEEP_LAYERS", self.layers):
            return te.encode(model, batch, "cpu")

    def test_a_sequence_without_the_system_turn_is_refused(self) -> None:
        image, start, end = self.tokens["image"], self.tokens["vision_start"], self.tokens["vision_end"]
        ids = torch.tensor([[2, start, *([image] * 6), end, 3]])
        batch = te.EncoderBatch(input_ids=ids, attention_mask=torch.ones_like(ids), pixel_values=self.pixels, image_grid_thw=torch.tensor([[1, 4, 6]]), user_span=(te.SYSTEM_TOKENS_DROPPED, int(ids.shape[1])))
        with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: "):
            self._encode(batch)
        ids = torch.tensor([[2, start, *([image] * 6), end, *([3] * 20)]])
        batch = te.EncoderBatch(input_ids=ids, attention_mask=torch.ones_like(ids), pixel_values=self.pixels, image_grid_thw=torch.tensor([[1, 4, 6]]), user_span=(te.SYSTEM_TOKENS_DROPPED, int(ids.shape[1])))
        with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: "):
            self._encode(batch)


class BothBuildsTests(mm._Package):
    """`encode` over `vl` and `vl_gguf` builds of the same weights."""

    _fill = mm.TwinForwardTests._fill
    _twin = mm.TwinForwardTests._twin
    _gguf = mm.TwinForwardTests._gguf

    def _batch(self) -> te.EncoderBatch:
        inputs = mm._inputs()
        return _system_batch(image=mm._IMAGE_TOKEN, start=mm._VISION_START, end=mm._VISION_END, grid=(4, 4), pixel_values=inputs["pixel_values"])

    def test_the_two_builds_answer_alike(self) -> None:
        with mock.patch.object(te, "ENCODER_KEEP_LAYERS", mm._KEEP):
            ours = te.encode(self._gguf(), self._batch(), "cpu")
            twin = te.encode(self._twin(), self._batch(), "cpu")
        self.assertEqual(ours.slot_mask, twin.slot_mask)
        self.assertEqual(sum(ours.slot_mask), 4)
        self.assertTrue(torch.isfinite(ours.text.float()).all())
        self.assertTrue(torch.equal(ours.text, twin.text))


class PromptTests(unittest.TestCase):
    def test_one_image(self) -> None:
        self.assertEqual(te.prompt_text("edit", 1), f"{_SYSTEM}<|im_start|>user\n<image1>{_BLOCK}edit<|im_end|>\n<|im_start|>assistant\n")

    def test_references_are_separated_by_one_space_and_touch_the_instruction(self) -> None:
        self.assertEqual(te.prompt_text("edit", 3), f"{_SYSTEM}<|im_start|>user\n<image1>{_BLOCK} <image2>{_BLOCK} <image3>{_BLOCK}edit<|im_end|>\n<|im_start|>assistant\n")

    def test_an_empty_instruction_is_one_space(self) -> None:
        self.assertIn(f"{_BLOCK} <|im_end|>", te.prompt_text("", 1))

    def test_braces_are_plain_text(self) -> None:
        self.assertIn("{x} {}", te.prompt_text("{x} {}", 1))

    def test_no_image_has_no_block(self) -> None:
        # Nothing the encoder sees: the instruction alone in the same turn (a text-only encode).
        self.assertEqual(te.prompt_text("edit", 0), f"{_SYSTEM}<|im_start|>user\nedit<|im_end|>\n<|im_start|>assistant\n")
        self.assertEqual(te.prompt_text("", 0), f"{_SYSTEM}<|im_start|>user\n <|im_end|>\n<|im_start|>assistant\n")

    def test_a_negative_count_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: "):
            te.prompt_text("edit", -1)

    def test_an_instruction_cannot_spell_a_vision_token(self) -> None:
        for token in ("<|image_pad|>", "<|video_pad|>", "<|vision_start|>", "<|vision_end|>"):
            with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: .*{re.escape(token)}"):
                te.prompt_text(f"a {token} b", 1)


class ImageTests(unittest.TestCase):
    def test_alpha_goes_over_white(self) -> None:
        image = Image.new("RGBA", (2, 1))
        image.putpixel((0, 0), (10, 20, 30, 255))
        image.putpixel((1, 0), (10, 20, 30, 0))
        flat = te.vision_image(image)
        self.assertEqual(flat.mode, "RGB")
        self.assertEqual(flat.getpixel((0, 0)), (10, 20, 30))
        self.assertEqual(flat.getpixel((1, 0)), (255, 255, 255))

    def test_an_opaque_image_keeps_its_bytes(self) -> None:
        image = _noise(32, 32)
        self.assertEqual(te.vision_image(image).tobytes(), image.tobytes())

    def test_the_digest_fits_the_key_rule(self) -> None:
        digest = te.image_digest(_noise(32, 32))
        self.assertEqual(encode_key("q4", "/m", [digest], "p", images="region+references")[2], digest)

    def test_the_digest_sees_size_and_pixels_only_as_the_encoder_does(self) -> None:
        self.assertEqual(te.image_digest(_noise(32, 64)), te.image_digest(_noise(32, 64)))
        self.assertNotEqual(te.image_digest(_noise(32, 64)), te.image_digest(_noise(32, 64, seed=4)))
        wide = Image.frombytes("RGB", (64, 32), _noise(32, 64).tobytes())
        self.assertNotEqual(te.image_digest(_noise(32, 64)), te.image_digest(wide))
        opaque = _noise(32, 32)
        self.assertEqual(te.image_digest(opaque), te.image_digest(opaque.convert("RGBA")))


class ProcessorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="qwen_image21_processor_")
        cls.addClassCleanup(cls._tmp.cleanup)
        cls.processor = _tiny_processor(Path(cls._tmp.name))
        cls.pad = cls.processor.image_token_id

    def _slots(self, batch: te.EncoderBatch) -> int:
        return int((batch.input_ids == self.pad).sum())

    def test_128_square_has_the_slots_of_its_latents(self) -> None:
        batch = te.prepare_batch(self.processor, "word", [_noise(128, 128)])
        self.assertEqual(batch.image_grid_thw.tolist(), [[1, 8, 8]])
        self.assertEqual(self._slots(batch), 16)

    def test_the_default_resize_is_what_would_break_it(self) -> None:
        inputs = self.processor(text=[te.prompt_text("word", 1)], images=[_noise(128, 128)], return_tensors="pt")
        self.assertEqual(inputs["image_grid_thw"].tolist(), [[1, 16, 16]])

    def test_each_reference_has_its_own_grid_in_order(self) -> None:
        batch = te.prepare_batch(self.processor, "word", [_noise(128, 64), _noise(64, 256, seed=4)])
        self.assertEqual(batch.image_grid_thw.tolist(), [[1, 4, 8], [1, 16, 4]])
        self.assertEqual(self._slots(batch), 8 + 16)

    def test_the_pixels_are_the_flattened_image_scaled_to_minus_one_one(self) -> None:
        image = Image.new("RGBA", (64, 64), (0, 0, 0, 0))
        batch = te.prepare_batch(self.processor, "word", [image])
        self.assertEqual(batch.pixel_values.shape, (16, 3 * 2 * 16 * 16))
        self.assertTrue(torch.equal(batch.pixel_values, torch.ones_like(batch.pixel_values)))

    def test_a_size_off_the_grid_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: "):
            te.prepare_batch(self.processor, "word", [_noise(128, 128), _noise(128, 100)])

    def test_no_image_is_the_prompt_alone(self) -> None:
        batch = te.prepare_batch(self.processor, "word", [])
        self.assertIsNone(batch.pixel_values)
        self.assertIsNone(batch.image_grid_thw)
        self.assertEqual(self._slots(batch), 0)
        self.assertEqual(batch.input_ids[0].tolist(), self.processor.tokenizer(te.prompt_text("word", 0))["input_ids"])

    def test_the_user_span_is_the_content_between_the_templates_head_and_tail(self) -> None:
        tokenizer = self.processor.tokenizer
        for images in ([], [_noise(128, 128)]):
            with self.subTest(images=len(images)):
                batch = te.prepare_batch(self.processor, "word", images)
                ids = batch.input_ids[0].tolist()
                start, end = batch.user_span
                head = tokenizer(te.prompt_text("word", 0).split("<|im_start|>user\n")[0] + "<|im_start|>user\n")["input_ids"]
                self.assertEqual(start, len(head))
                self.assertEqual(ids[end:], tokenizer("<|im_end|>\n<|im_start|>assistant\n")["input_ids"])
                # Every slot lies inside the span.
                slots = [index for index, token in enumerate(ids) if token == self.pad]
                self.assertTrue(all(start <= index < end for index in slots))

    def test_a_template_that_tokenizes_otherwise_is_refused(self) -> None:
        def shifted(**kwargs: Any) -> Any:
            inputs = dict(self.processor(**kwargs))
            inputs["input_ids"] = inputs["input_ids"][:, 1:]
            inputs["attention_mask"] = inputs["attention_mask"][:, 1:]
            return inputs

        shifted.tokenizer = self.processor.tokenizer  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: шаблон"):
            te.prepare_batch(shifted, "word", [])

    def test_a_processor_that_resized_is_refused(self) -> None:
        def resized(**kwargs: Any) -> Any:
            kwargs.pop("do_resize")
            return self.processor(**kwargs)

        with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: процессор"):
            te.prepare_batch(resized, "word", [_noise(128, 128)])


class ExtraReferenceSizeTests(unittest.TestCase):
    def test_the_table(self) -> None:
        cases = [
            # The megapixel cap, the region budget, neither.
            ((2048, 2048, 4_194_304), (1024, 1024)),
            ((2048, 2048, 262_144), (512, 512)),
            ((640, 480, 4_194_304), (640, 480)),
            # Rounded down without scaling, never up.
            ((100, 100, 4_194_304), (96, 96)),
            # At the budget exactly.
            ((1024, 1024, 1_048_576), (1024, 1024)),
            # A small region.
            ((2000, 1000, 16_384), (160, 64)),
            # An extreme aspect keeps its shape.
            ((4000, 500, 1_048_576), (2880, 352)),
        ]
        for (width, height, region), expected in cases:
            self.assertEqual(te.extra_reference_size(width, height, region), expected, (width, height, region))

    def test_the_budget_and_the_grid_hold_everywhere(self) -> None:
        for width in range(256, 4000, 397):
            for height in range(256, 4000, 389):
                for region in (65_536, 262_144, 1_048_576, 4_227_072):
                    out_width, out_height = te.extra_reference_size(width, height, region)
                    self.assertLessEqual(out_width * out_height, min(region, te.EXTRA_REFERENCE_MAX_PIXELS))
                    self.assertLessEqual(out_width, width)
                    self.assertLessEqual(out_height, height)
                    self.assertEqual((out_width % te.FRAME_MULTIPLE, out_height % te.FRAME_MULTIPLE), (0, 0))

    def test_what_cannot_keep_a_cell_is_refused(self) -> None:
        for arguments in ((20, 20, 1_048_576), (40, 8000, 16_384), (0, 64, 1024), (64, -1, 1024), (64, 64, 0)):
            with self.assertRaisesRegex(ValueError, f"^{_REFUSAL}: "):
                te.extra_reference_size(*arguments)


@unittest.skipUnless(os.environ.get(_REAL_ENV), f"set {_REAL_ENV} to the side_models directory")
class RealProcessorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        directory = Path(os.environ[_REAL_ENV]) / "Qwen-Image-2.1-Turbo" / "text_encoder"
        if not (directory / "tokenizer.json").is_file():
            raise unittest.SkipTest(f"no processor files in {directory}")
        cls.processor = te.load_processor(directory)

    def test_the_system_turn_has_the_dropped_length(self) -> None:
        ids = self.processor.tokenizer(_SYSTEM)["input_ids"]
        self.assertEqual(len(ids), te.SYSTEM_TOKENS_DROPPED)
        batch = te.prepare_batch(self.processor, "Make it red", [_noise(128, 128)])
        self.assertEqual(batch.input_ids[0, : te.SYSTEM_TOKENS_DROPPED].tolist(), ids)

    def test_128_square_with_the_real_files(self) -> None:
        batch = te.prepare_batch(self.processor, "Make it red", [_noise(128, 128)])
        self.assertEqual(batch.image_grid_thw.tolist(), [[1, 8, 8]])
        self.assertEqual(int((batch.input_ids == self.processor.image_token_id).sum()), 16)

    def test_two_references_stay_two_blocks(self) -> None:
        batch = te.prepare_batch(self.processor, "Make it red", [_noise(128, 64), _noise(64, 64, seed=4)])
        ids = batch.input_ids[0, te.SYSTEM_TOKENS_DROPPED:]
        slots = (ids == self.processor.image_token_id).tolist()
        layout = TokenLayout.from_slots(slots, ref_grids=[(4, 8), (4, 4)], target_grid=(4, 8))
        self.assertEqual(layout.encoder_tokens, len(slots))


if __name__ == "__main__":
    unittest.main()


class NoHiddenStatesTests(unittest.TestCase):
    """The Qwen path reads one layer: nothing collects the other 36."""

    def test_the_forward_collects_no_hidden_states(self) -> None:
        seen: list[Any] = []

        class Language(torch.nn.Module):
            def __init__(self) -> None:
                super().__init__()
                self.layers = torch.nn.ModuleList(torch.nn.Identity() for _ in range(te.ENCODER_KEEP_LAYERS))
                self.norm = torch.nn.Identity()

        class Model(torch.nn.Module):
            def __init__(self) -> None:
                super().__init__()
                self.language_model = Language()

            def forward(self, **kwargs: Any) -> None:
                seen.append(kwargs)
                self.language_model.norm(torch.zeros(1, 2, 3))

        raw = enc.forward_raw_last_layer(Model(), input_ids=None, attention_mask=None, pixel_values=None, image_grid_thw=None, expected_layers=te.ENCODER_KEEP_LAYERS, owner=_OWNER)
        self.assertEqual(raw.shape, (1, 2, 3))
        self.assertIs(seen[0]["output_hidden_states"], False)
