"""
File: modules/ai_backend/inpaint/qwen_image21/test_large_model.py

Purpose:
`large_model.py` without a manager: the registered names (both encoder builds) and
phases, the package's files, the DiT container check, the fallback rung, and the work
the forecast reads, the KV term above all and the encode of the images the switches
send to the tower.
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

import torch
from safetensors.torch import save_file

from ...runtime.large_models.spec import RequestShape
from ..edit_engine.formats import ENCODER_BF16_SOURCE, DitFile, EncoderSource
from ..edit_engine.run_options import ENCODER_IMAGES_NONE, EncoderImages
from ..edit_engine.spec_parts import COMPONENT_ENCODER, PHASE_DECODE, PHASE_DENOISE, PHASE_ENCODE, PHASE_REF_ENCODE
from ..edit_engine.vl_model import EditModelOptions
from . import dit, large_model, vae
from .config import DIT_CONFIG, PASSES
from .kv_cache import kv_host_bytes
from .params import DIT_OWNER, Qwen21Options
from .test_vae import REAL_VAE_DIR
from .text_encoder import EXTRA_REFERENCE_MAX_PIXELS

BF16 = DitFile("bf16", Path("/m/dit.safetensors"))
Q4 = DitFile("q4_k_m", Path("/m/dit.gguf"))
GGUF = EncoderSource("q4_k_m", Path("/m/te.gguf"), Path("/m/mmproj.gguf"))


def model_options(**overrides: object) -> EditModelOptions:
    return EditModelOptions(Qwen21Options(model_root=Path("/m"), variant=BF16, dit_formats=(BF16, Q4), **overrides), "cuda:0")


class SpecTests(unittest.TestCase):
    def test_names_and_phases(self) -> None:
        specs = large_model.model_specs()
        self.assertEqual(
            set(specs),
            {"qwen_image21.pipeline", "qwen_image21_text_encoder.vl", "qwen_image21_text_encoder.vl_gguf", "qwen_image21_text_encoder.text", "qwen_image21_text_encoder.text_gguf"},
        )
        self.assertEqual({spec.family for spec in specs.values()}, {"qwen_image21"})
        self.assertEqual([phase.name for phase in specs["qwen_image21.pipeline"].phases], [PHASE_REF_ENCODE, PHASE_DENOISE, PHASE_DECODE])
        self.assertEqual([phase.name for phase in specs["qwen_image21_text_encoder.vl"].phases], [PHASE_ENCODE])

    def test_the_keys_do_not_depend_on_the_kv_cache(self) -> None:
        on, off = model_options(), model_options(kv_cache=False)
        self.assertEqual(large_model.MODEL.pipeline_key(on.options, "bf16", "cpu"), large_model.MODEL.pipeline_key(off.options, "bf16", "cpu"))
        self.assertEqual(large_model.MODEL.pipeline_key(on.options, "q4_k_m", "cuda:0"), "qwen_image21:q4_k_m|cuda:0|/m|dit=/m/dit.gguf")

    def test_the_encoder_is_the_shared_component(self) -> None:
        spec = large_model.model_specs()["qwen_image21_text_encoder.vl"]
        self.assertEqual(spec.host_pin(model_options(encoder_on_cpu=True)), {COMPONENT_ENCODER})
        self.assertEqual(large_model.MODEL.encoder_model_name(ENCODER_BF16_SOURCE, vision=True), "qwen_image21_text_encoder.vl")
        self.assertEqual(large_model.MODEL.encoder_model_name(GGUF, vision=True), "qwen_image21_text_encoder.vl_gguf")
        self.assertEqual(large_model.MODEL.encoder_model_name(GGUF, vision=False), "qwen_image21_text_encoder.text_gguf")
        options = model_options(encoder=GGUF).options
        # The vision build's key is pinned byte for byte; the text build's ends `|text`.
        self.assertEqual(large_model.MODEL.encoder_key(options, "q4_k_m", "cuda:0", vision=True), "qwen_image21_text_encoder:q4_k_m|cuda:0|/m|enc=/m/te.gguf")
        self.assertEqual(large_model.MODEL.encoder_key(options, "bf16", "cuda:0", vision=False), "qwen_image21_text_encoder:bf16|cuda:0|/m|text")
        component = spec.components[0]
        self.assertEqual(component.block_of("language_model.layers.35.mlp.up_proj.weight"), "language_model.layers.35")
        self.assertIsNone(component.block_of("visual.merger.norm.weight"))

    def test_the_8b_head_is_never_read(self) -> None:
        component = large_model.model_specs()["qwen_image21_text_encoder.vl"].components[0]
        self.assertEqual(tuple(component.state_keys_of("lm_head.weight")), ())
        self.assertEqual(list(component.convert("lm_head.weight", torch.zeros(1))), [])

    def test_the_dit_strips_the_export_prefix_and_blocks_are_natural(self) -> None:
        component = large_model.pipeline_spec().components[0]
        self.assertEqual(tuple(component.state_keys_of("model.diffusion_model.transformer_blocks.3.ff.weight")), ("transformer_blocks.3.ff.weight",))
        self.assertEqual(component.block_of("transformer_blocks.3.ff.weight"), "transformer_blocks.3")
        self.assertEqual(component.ordered_blocks(["transformer_blocks.10", "transformer_blocks.9"]), ["transformer_blocks.9", "transformer_blocks.10"])

    def test_the_owner_mirrors_the_dit(self) -> None:
        self.assertEqual(DIT_OWNER, dit._OWNER)


class FallbackTests(unittest.TestCase):
    def test_the_rung_answers_the_denoise_and_leaves_its_argument(self) -> None:
        rung = large_model.pipeline_spec().fallbacks[0]
        self.assertEqual((rung.name, rung.phases), ("kv_cache_off", {PHASE_DENOISE}))
        before = model_options()
        after = rung.apply(before)
        self.assertTrue(before.options.kv_cache)
        self.assertFalse(after.options.kv_cache)
        self.assertEqual(after.device, before.device)

    def test_no_fallback_on_the_encoder(self) -> None:
        self.assertEqual(large_model.model_specs()["qwen_image21_text_encoder.vl"].fallbacks, ())


class PackageTests(unittest.TestCase):
    def setUp(self) -> None:
        held = tempfile.TemporaryDirectory(prefix="qwen21_files_")
        self.addCleanup(held.cleanup)
        self.root = Path(held.name)
        (self.root / "vae").mkdir()

    def test_the_ae_needs_its_config_too(self) -> None:
        self.assertEqual(large_model.MODEL.missing_ae_file(self.root), self.root / "vae/diffusion_pytorch_model.safetensors")
        (self.root / "vae/diffusion_pytorch_model.safetensors").write_bytes(b"x")
        self.assertEqual(large_model.MODEL.missing_ae_file(self.root), self.root / "vae/config.json")
        (self.root / "vae/config.json").write_text("{}", encoding="utf-8")
        self.assertIsNone(large_model.MODEL.missing_ae_file(self.root))

    def test_a_bf16_dit_must_be_safetensors_with_this_models_keys(self) -> None:
        path = self.root / "dit.safetensors"
        save_file({"a": torch.zeros(1)}, str(path))
        with self.assertRaisesRegex(ValueError, "поле «format»"):
            large_model.require_dit(DitFile("bf16", path))
        with self.assertRaisesRegex(ValueError, "поле «format».*не файл GGUF"):
            large_model.require_dit(DitFile("q4_k_m", path))

    def test_the_latent_token_is_the_vaes(self) -> None:
        if not REAL_VAE_DIR.is_dir():
            self.skipTest(f"no package at {REAL_VAE_DIR}")
        self.assertEqual(large_model.LATENT_PIXELS, vae.read_vae_config(REAL_VAE_DIR / "config.json").spatial_ratio)


class WorkTests(unittest.TestCase):
    def _work(self, phase: str, shape: RequestShape, **overrides: object) -> object:
        specs = large_model.model_specs()
        spec = specs["qwen_image21_text_encoder.vl"] if phase == PHASE_ENCODE else specs["qwen_image21.pipeline"]
        return next(item for item in spec.phases if item.name == phase).work(shape, model_options(**overrides))

    def test_the_region_counts_once_whatever_the_shape_says(self) -> None:
        self.assertEqual(large_model.image_sizes(RequestShape(1024, 1024)), ((1024, 1024),))
        self.assertEqual(large_model.image_sizes(RequestShape(1024, 1024, ((1024, 1024),))), ((1024, 1024),))

    def test_the_references_are_sized_by_the_runs_rule(self) -> None:
        sizes = large_model.image_sizes(RequestShape(2048, 2048, ((2048, 2048), (4000, 2000))))
        self.assertEqual(sizes[1], (1440, 704))
        self.assertLessEqual(sizes[1][0] * sizes[1][1], EXTRA_REFERENCE_MAX_PIXELS)

    def test_the_encode_counts_text_slots_and_every_pixel(self) -> None:
        shape = RequestShape(1024, 1024, ((1024, 1024), (512, 512)), prompt_tokens=100, steps=8)
        work = self._work(PHASE_ENCODE, shape)
        self.assertEqual((work.tokens, work.pixels, work.variant), (100 + 1024 + 256, 1024 * 1024 + 512 * 512, "vl"))
        self.assertEqual(self._work(PHASE_ENCODE, shape, encoder=GGUF).variant, "vl_gguf")

    def test_the_encode_counts_only_the_images_the_tower_sees(self) -> None:
        shape = RequestShape(1024, 1024, ((1024, 1024), (512, 512)), prompt_tokens=100, steps=8)
        region = self._work(PHASE_ENCODE, shape, encoder_images=EncoderImages(region=True, references=False))
        self.assertEqual((region.tokens, region.pixels, region.variant), (100 + 1024, 1024 * 1024, "vl"))
        references = self._work(PHASE_ENCODE, shape, encoder_images=EncoderImages(region=False, references=True))
        self.assertEqual((references.tokens, references.pixels, references.variant), (100 + 256, 512 * 512, "vl"))
        none = self._work(PHASE_ENCODE, shape, encoder=GGUF, encoder_images=ENCODER_IMAGES_NONE)
        self.assertEqual((none.tokens, none.pixels, none.variant), (100, 0, "text_gguf"))
        # The AE and the DiT still take every image.
        self.assertEqual(self._work(PHASE_REF_ENCODE, shape, encoder_images=ENCODER_IMAGES_NONE).passes, 2)
        self.assertEqual(self._work(PHASE_DENOISE, shape, encoder_images=ENCODER_IMAGES_NONE).tokens, self._work(PHASE_DENOISE, shape).tokens)

    def test_the_vae_encodes_every_image(self) -> None:
        work = self._work(PHASE_REF_ENCODE, RequestShape(1024, 1024, ((1024, 1024), (512, 512))))
        self.assertEqual((work.pixels, work.passes, work.variant), (1024 * 1024, 2, "float32"))

    def test_the_denoise_is_the_full_sequence_with_the_kv_store(self) -> None:
        shape = RequestShape(1024, 1024, ((1024, 1024),), prompt_tokens=100, steps=8)
        work = self._work(PHASE_DENOISE, shape)
        prefix = 100 + 4096
        self.assertEqual((work.tokens, work.passes), (prefix + 4096, PASSES))
        self.assertEqual(work.extra_host_bytes, kv_host_bytes(prefix, blocks=DIT_CONFIG.num_layers, dim=DIT_CONFIG.hidden_size))
        self.assertGreater(work.extra_host_bytes, 2 * 10**9)

    def test_the_kv_term_goes_with_the_cache(self) -> None:
        self.assertEqual(self._work(PHASE_DENOISE, RequestShape(512, 512), kv_cache=False).extra_host_bytes, 0)

    def test_only_the_denoise_holds_the_store(self) -> None:
        shape = RequestShape(512, 512)
        for phase in (PHASE_REF_ENCODE, PHASE_DECODE):
            self.assertEqual(self._work(phase, shape).extra_host_bytes, 0)

    def test_an_unknown_prompt_has_a_default(self) -> None:
        self.assertEqual(self._work(PHASE_ENCODE, RequestShape(512, 512)).tokens, large_model.DEFAULT_PROMPT_TOKENS + 256)

    def test_the_prompt_bound_grows_with_the_images(self) -> None:
        self.assertGreater(large_model.text_token_bound("дверь", 3), large_model.text_token_bound("дверь", 1))

    def test_a_reserved_token_is_refused_while_shaping(self) -> None:
        with self.assertRaisesRegex(ValueError, "служебные токены"):
            large_model.request_shape(128, 128, references=(), instruction="x <|image_pad|>")

    def test_a_forecast_takes_nine_references_at_most(self) -> None:
        region = (128, 128)
        large_model.require_references(RequestShape(128, 128, (region, *[(64, 64)] * 9)))
        with self.assertRaisesRegex(ValueError, r"shape\.references"):
            large_model.require_references(RequestShape(128, 128, (region, *[(64, 64)] * 10)))

    def test_a_reference_no_run_can_size_is_refused_by_index(self) -> None:
        with self.assertRaisesRegex(ValueError, r"shape\.references\[1\]"):
            large_model.require_references(RequestShape(128, 128, ((128, 128), (16, 16))))
