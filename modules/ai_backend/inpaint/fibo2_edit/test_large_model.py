"""
File: modules/ai_backend/inpaint/fibo2_edit/test_large_model.py

Purpose:
`large_model.py` (and its `edit_engine.vl_model.VlEditModel`) without a manager: the
registered names of both builds, the phases, the keys (the vision build's pinned, the
text build's `|text`), the package's file checks (a missing mmproj is the row's
reason only while the region goes to the tower), the encoder's kinds of file key in
each build, the work the forecast reads with the region in the tower and without.
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import torch
from safetensors.torch import save_file

from ...runtime.large_models.spec import RequestShape
from ...runtime import qwen3vl_encoder, qwen3vl_mmproj
from ..edit_engine.encode_cache import encoder_file_inputs
from ..edit_engine.formats import ENCODER_BF16_SOURCE, DitFile, EncoderSource
from ..edit_engine.run_options import ENCODER_IMAGES_NONE
from ..edit_engine.spec_parts import COMPONENT_ENCODER, PHASE_DECODE, PHASE_DENOISE, PHASE_ENCODE, PHASE_REF_ENCODE
from ..edit_engine.vl_model import VL_PAIR, EditModelOptions
from . import large_model
from .config import gist_count
from .params import Fibo2Options
from .text_encoder import MAX_TOKENS

BF16 = DitFile("bf16", Path("/m/dit.safetensors"))
Q4 = DitFile("q4_k_m", Path("/m/dit.gguf"))
GGUF = EncoderSource("q4_k_m", Path("/m/te.gguf"), Path("/m/mmproj.gguf"))


def model_options(**overrides: object) -> EditModelOptions:
    return EditModelOptions(Fibo2Options(model_root=Path("/m"), variant=BF16, dit_formats=(BF16, Q4), **overrides), "cuda:0")


class SpecTests(unittest.TestCase):
    def test_names_and_phases(self) -> None:
        specs = large_model.model_specs()
        self.assertEqual(
            set(specs),
            {"fibo2_edit.pipeline", "fibo2_edit_text_encoder.vl", "fibo2_edit_text_encoder.vl_gguf", "fibo2_edit_text_encoder.text", "fibo2_edit_text_encoder.text_gguf"},
        )
        self.assertEqual({spec.family for spec in specs.values()}, {"fibo2_edit"})
        self.assertEqual([phase.name for phase in specs["fibo2_edit.pipeline"].phases], [PHASE_REF_ENCODE, PHASE_DENOISE, PHASE_DECODE])
        for name in ("vl", "vl_gguf", "text", "text_gguf"):
            self.assertEqual([phase.name for phase in specs[f"fibo2_edit_text_encoder.{name}"].phases], [PHASE_ENCODE], name)
        self.assertEqual(VL_PAIR.rest, PHASE_REF_ENCODE)

    def test_the_registration_follows_the_encoder_build(self) -> None:
        name = large_model.MODEL.encoder_model_name
        self.assertEqual(name(ENCODER_BF16_SOURCE, vision=True), "fibo2_edit_text_encoder.vl")
        self.assertEqual(name(GGUF, vision=True), "fibo2_edit_text_encoder.vl_gguf")
        self.assertEqual(name(ENCODER_BF16_SOURCE, vision=False), "fibo2_edit_text_encoder.text")
        self.assertEqual(name(GGUF, vision=False), "fibo2_edit_text_encoder.text_gguf")

    def test_keys(self) -> None:
        options = model_options(encoder=GGUF).options
        self.assertEqual(large_model.MODEL.pipeline_key(options, "q4_k_m", "cuda:0"), "fibo2_edit:q4_k_m|cuda:0|/m|dit=/m/dit.gguf")
        # The vision build's keys are the ones every release before the switch wrote: pinned byte for byte.
        self.assertEqual(large_model.MODEL.encoder_key(options, "bf16", "cuda:0", vision=True), "fibo2_edit_text_encoder:bf16|cuda:0|/m")
        self.assertEqual(large_model.MODEL.encoder_key(options, "q4_k_m", "cuda:0", vision=True), "fibo2_edit_text_encoder:q4_k_m|cuda:0|/m|enc=/m/te.gguf")
        self.assertEqual(large_model.MODEL.encoder_key(options, "bf16", "cuda:0", vision=False), "fibo2_edit_text_encoder:bf16|cuda:0|/m|text")
        self.assertEqual(large_model.MODEL.encoder_key(options, "q4_k_m", "cuda:0", vision=False), "fibo2_edit_text_encoder:q4_k_m|cuda:0|/m|enc=/m/te.gguf|text")

    def test_each_registration_keys_its_own_build(self) -> None:
        specs = large_model.model_specs()
        given = model_options(encoder=GGUF)
        self.assertEqual(specs["fibo2_edit_text_encoder.vl_gguf"].key(given, "q4_k_m", "cuda:0"), "fibo2_edit_text_encoder:q4_k_m|cuda:0|/m|enc=/m/te.gguf")
        self.assertEqual(specs["fibo2_edit_text_encoder.text_gguf"].key(given, "q4_k_m", "cuda:0"), "fibo2_edit_text_encoder:q4_k_m|cuda:0|/m|enc=/m/te.gguf|text")
        self.assertEqual(specs["fibo2_edit_text_encoder.text"].key(given, "bf16", "cuda:0"), "fibo2_edit_text_encoder:bf16|cuda:0|/m|text")

    def test_the_host_pin_follows_encoder_on_cpu(self) -> None:
        spec = large_model.model_specs()["fibo2_edit_text_encoder.vl"]
        self.assertEqual(spec.host_pin(model_options()), frozenset())
        self.assertEqual(spec.host_pin(model_options(encoder_on_cpu=True)), {COMPONENT_ENCODER})

    def test_an_unoffered_format_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "«q8_0»"):
            large_model.MODEL.dit_source(model_options().options, "q8_0")
        with self.assertRaisesRegex(ValueError, "«q8_0»"):
            large_model.MODEL.encoder_source(model_options().options, "q8_0")

    def test_the_encoder_maps_all_three_kinds_of_key(self) -> None:
        spec = large_model.model_specs()["fibo2_edit_text_encoder.vl"]
        component = spec.components[0]
        cases = {
            "model.language_model.layers.3.mlp.up_proj.weight": "language_model.layers.3.mlp.up_proj.weight",
            "model.visual.merger.norm.weight": "visual.merger.norm.weight",
            "blk.3.ffn_up.weight": "language_model.layers.3.mlp.up_proj.weight",
            "v.patch_embd.weight": "visual.patch_embed.proj.weight_0",
            "v.patch_embd.weight.1": "visual.patch_embed.proj.weight_1",
        }
        for file_key, state_key in cases.items():
            with self.subTest(file_key):
                self.assertEqual(tuple(component.state_keys_of(file_key)), (state_key,))
        self.assertEqual(component.block_of("language_model.layers.3.mlp.up_proj.weight"), "language_model.layers.3")
        self.assertIsNone(component.block_of("visual.merger.norm.weight"))

    def test_the_text_build_maps_the_text_half_and_reads_no_tower(self) -> None:
        for name in ("text", "text_gguf"):
            component = large_model.model_specs()[f"fibo2_edit_text_encoder.{name}"].components[0]
            cases = {
                "model.language_model.layers.3.mlp.up_proj.weight": ("layers.3.mlp.up_proj.weight",),
                "model.language_model.norm.weight": ("norm.weight",),
                "model.visual.merger.norm.weight": (),
                "lm_head.weight": (),
                "blk.3.ffn_up.weight": ("layers.3.mlp.up_proj.weight",),
                "token_embd.weight": ("embed_tokens.weight",),
            }
            for file_key, state_keys in cases.items():
                with self.subTest(name=name, file_key=file_key):
                    self.assertEqual(tuple(component.state_keys_of(file_key)), state_keys)
            self.assertEqual(component.block_of("layers.3.mlp.up_proj.weight"), "layers.3")
            self.assertIsNone(component.block_of("embed_tokens.weight"))


class FileTests(unittest.TestCase):
    def setUp(self) -> None:
        held = tempfile.TemporaryDirectory(prefix="fibo2_files_")
        self.addCleanup(held.cleanup)
        self.root = Path(held.name)
        (self.root / "text_encoder").mkdir()
        self.text = self.root / "te.gguf"
        self.vision = self.root / "mmproj.gguf"
        self.text.write_bytes(b"12")
        self.vision.write_bytes(b"345")
        self.source = EncoderSource("q4_k_m", self.text, self.vision)

    def test_a_gguf_counts_both_files(self) -> None:
        self.assertEqual(large_model.MODEL.encoder_availability(self.root, self.source, vision=True), (None, 5))

    def test_the_text_build_counts_the_text_half_alone(self) -> None:
        self.assertEqual(large_model.MODEL.encoder_availability(self.root, self.source, vision=False), (None, 2))
        self.assertEqual(large_model.MODEL.encoder_files(self.root, self.source, vision=False), [self.text])

    def test_a_missing_mmproj_names_the_file(self) -> None:
        self.vision.unlink()
        reason, size = large_model.MODEL.encoder_availability(self.root, self.source, vision=True)
        self.assertIn("mmproj.gguf", reason or "")
        self.assertEqual(size, 0)

    def test_a_missing_or_unsent_mmproj_is_no_reason_for_the_text_build(self) -> None:
        self.vision.unlink()
        self.assertEqual(large_model.MODEL.encoder_availability(self.root, self.source, vision=False), (None, 2))
        unsent = EncoderSource("q4_k_m", self.text, None)
        self.assertEqual(large_model.MODEL.encoder_availability(self.root, unsent, vision=False), (None, 2))
        reason, _size = large_model.MODEL.encoder_availability(self.root, unsent, vision=True)
        self.assertIn("mmproj", reason or "")

    def test_the_inputs_of_the_text_build_leave_the_mmproj_out(self) -> None:
        (self.root / "text_encoder" / "config.json").write_text("{}", encoding="utf-8")
        names = [name for name, _size, _mtime in large_model.MODEL.encoder_inputs(self.root, self.source, vision=False)]
        self.assertEqual(names, ["te.gguf", "config.json"])
        with_tower = large_model.MODEL.encoder_inputs(self.root, self.source, vision=True)
        self.assertEqual([name for name, _size, _mtime in with_tower], ["mmproj.gguf", "te.gguf", "config.json"])
        # One owner of the rule: `encode_cache.encoder_file_inputs`.
        self.assertEqual(with_tower, encoder_file_inputs([self.text, self.vision], self.root / "text_encoder"))

    def test_the_text_build_checks_the_text_half_and_never_reads_the_mmproj(self) -> None:
        def no_mmproj(*_args: object, **_kwargs: object) -> None:
            raise AssertionError("the text build read the mmproj")

        checked: list[Path] = []
        with patch.object(qwen3vl_mmproj, "require_mmproj", no_mmproj), patch.object(qwen3vl_encoder, "require_gguf_text_half", lambda path, *_a, **_k: checked.append(path)):
            self.vision.unlink()
            large_model.MODEL.require_encoder(self.root, self.source, vision=False)
            large_model.MODEL.require_encoder(self.root, EncoderSource("q4_k_m", self.text, None), vision=False)
        self.assertEqual(checked, [self.text, self.text])

    def test_the_vision_build_still_checks_the_mmproj(self) -> None:
        seen: list[Path] = []
        with patch.object(qwen3vl_mmproj, "require_mmproj", lambda path, *_a, **_k: seen.append(path)), patch.object(qwen3vl_encoder, "require_gguf_text_half", lambda *_a, **_k: None), patch.object(qwen3vl_encoder, "text_config_json", lambda *_a, **_k: {}), patch.object(qwen3vl_encoder, "vision_config_json", lambda *_a, **_k: {}):
            large_model.MODEL.require_encoder(self.root, self.source, vision=True)
        self.assertEqual(seen, [self.vision])

    def test_no_encoder_directory_is_unavailable_for_a_gguf_too(self) -> None:
        (self.root / "text_encoder").rmdir()
        for vision in (True, False):
            reason, size = large_model.MODEL.encoder_availability(self.root, self.source, vision=vision)
            self.assertIn("text_encoder", reason or "")
            self.assertEqual(size, 0)

    def test_a_format_without_its_mmproj_is_never_listed_available(self) -> None:
        self.vision.unlink()
        options = Fibo2Options(model_root=self.root, variant=BF16, encoder=self.source, encoder_formats=(ENCODER_BF16_SOURCE, self.source))
        rows = large_model.MODEL.encoder_formats(EditModelOptions(options, "cpu"), vision=True)
        self.assertEqual(list(rows), ["bf16", "q4_k_m"])
        self.assertFalse(rows["q4_k_m"].available)
        self.assertEqual(rows["q4_k_m"].compute_path, "gguf")
        self.assertEqual(rows["bf16"].quality_rank, 2)

    def test_the_text_registration_lists_a_gguf_without_its_mmproj_available(self) -> None:
        self.vision.unlink()
        options = Fibo2Options(model_root=self.root, variant=BF16, encoder=self.source, encoder_formats=(ENCODER_BF16_SOURCE, self.source), encoder_images=ENCODER_IMAGES_NONE)
        rows = large_model.model_specs()["fibo2_edit_text_encoder.text_gguf"].formats(EditModelOptions(options, "cpu"))
        self.assertTrue(rows["q4_k_m"].available)
        self.assertEqual(rows["q4_k_m"].dit_bytes, 2)

    def test_the_dit_row_needs_the_ae(self) -> None:
        dit = self.root / "dit.gguf"
        dit.write_bytes(b"1234")
        source = DitFile("q4_k_m", dit)
        rows = large_model.MODEL.formats(EditModelOptions(Fibo2Options(model_root=self.root, variant=source), "cpu"))
        self.assertFalse(rows["q4_k_m"].available)
        self.assertIn("автоэнкодер", rows["q4_k_m"].reason or "")
        self.assertEqual((rows["q4_k_m"].dit_bytes, rows["q4_k_m"].compute_path), (4, "gguf"))


class DitContainerTests(unittest.TestCase):
    def setUp(self) -> None:
        held = tempfile.TemporaryDirectory(prefix="fibo2_dit_")
        self.addCleanup(held.cleanup)
        self.root = Path(held.name)

    def test_bf16_must_be_safetensors_and_a_gguf_id_must_be_gguf(self) -> None:
        path = self.root / "dit.safetensors"
        save_file({"a": torch.zeros(1)}, str(path))
        self.assertEqual(large_model._dit_layout(DitFile("bf16", path)).kind, "safetensors")
        with self.assertRaisesRegex(ValueError, "поле «format».*не файл GGUF"):
            large_model._dit_layout(DitFile("q4_k_m", path))

    def test_a_foreign_file_is_refused_by_name(self) -> None:
        path = self.root / "dit.gguf"
        path.write_bytes(b"GGUF" + bytes(32))
        with self.assertRaisesRegex(ValueError, "формат «bf16» .*поле «format»"):
            large_model._dit_layout(DitFile("bf16", path))

    def test_a_gguf_header_that_is_no_fibo_is_refused_before_the_build(self) -> None:
        path = self.root / "dit.safetensors"
        save_file({"a": torch.zeros(1)}, str(path))
        with self.assertRaisesRegex(ValueError, "поле «format»"):
            large_model.require_dit(DitFile("bf16", path))


class WorkTests(unittest.TestCase):
    def _work(self, phase: str, shape: RequestShape, **overrides: object) -> object:
        specs = large_model.model_specs()
        spec = specs["fibo2_edit_text_encoder.vl"] if phase == PHASE_ENCODE else specs["fibo2_edit.pipeline"]
        return next(item for item in spec.phases if item.name == phase).work(shape, model_options(**overrides))

    def test_the_encode_counts_text_and_image_tokens_and_the_tower_pixels(self) -> None:
        shape = RequestShape(1024, 1024, ((1024, 1024),), prompt_tokens=100, steps=4)
        work = self._work(PHASE_ENCODE, shape)
        self.assertEqual((work.tokens, work.pixels, work.variant), (100 + 576, 768 * 768, "vl"))
        self.assertEqual(self._work(PHASE_ENCODE, shape, encoder=GGUF).variant, "vl_gguf")

    def test_without_the_region_the_encode_is_text_tokens_and_no_pixels(self) -> None:
        shape = RequestShape(1024, 1024, ((1024, 1024),), prompt_tokens=100, steps=4)
        work = self._work(PHASE_ENCODE, shape, encoder_images=ENCODER_IMAGES_NONE)
        self.assertEqual((work.tokens, work.pixels, work.variant), (100, 0, "text"))
        self.assertEqual(self._work(PHASE_ENCODE, shape, encoder=GGUF, encoder_images=ENCODER_IMAGES_NONE).variant, "text_gguf")
        denoise = self._work(PHASE_DENOISE, shape, encoder_images=ENCODER_IMAGES_NONE)
        self.assertEqual(denoise.tokens, 4096 + 4096 + gist_count(100))

    def test_the_encoder_tokens_stop_at_the_limit(self) -> None:
        self.assertEqual(self._work(PHASE_ENCODE, RequestShape(512, 512, prompt_tokens=1 << 20)).tokens, MAX_TOKENS)

    def test_an_unknown_prompt_has_a_default(self) -> None:
        self.assertEqual(self._work(PHASE_ENCODE, RequestShape(512, 512)).tokens, large_model.DEFAULT_PROMPT_TOKENS + 16 * 16)

    def test_the_denoise_is_image_source_and_gist_over_four_passes(self) -> None:
        shape = RequestShape(1024, 1024, ((1024, 1024),), prompt_tokens=100, steps=4)
        work = self._work(PHASE_DENOISE, shape)
        self.assertEqual((work.tokens, work.passes), (4096 + 4096 + gist_count(676), 4))

    def test_the_latent_grid_mirrors_the_autoencoder(self) -> None:
        from ..edit_engine import flux2_autoencoder

        self.assertEqual(large_model.LATENT_PIXELS, flux2_autoencoder.DOWNSAMPLING_RATIO)

    def test_the_ae_phases_count_the_frame(self) -> None:
        shape = RequestShape(512, 256)
        for phase in (PHASE_REF_ENCODE, PHASE_DECODE):
            work = self._work(phase, shape)
            self.assertEqual((work.pixels, work.variant), (512 * 256, "float32"))

    def test_the_prompt_bound_covers_the_wrapper_and_escapes(self) -> None:
        plain = large_model.text_token_bound("дверь")
        self.assertGreater(large_model.text_token_bound('"\n' * 4), large_model.text_token_bound("xxxxxxxx"))
        self.assertGreater(plain, len("дверь".encode()))

    def test_a_reserved_token_is_refused_while_shaping(self) -> None:
        with self.assertRaisesRegex(ValueError, "служебные токены"):
            large_model.request_shape(128, 128, instruction="x <|image_pad|>")

    def test_a_forecast_takes_only_the_region(self) -> None:
        large_model.require_one_image(RequestShape(128, 128, ((128, 128),)))
        with self.assertRaisesRegex(ValueError, r"shape\.references"):
            large_model.require_one_image(RequestShape(128, 128, ((128, 128), (64, 64))))
