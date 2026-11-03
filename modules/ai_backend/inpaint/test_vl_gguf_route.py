"""
File: modules/ai_backend/inpaint/test_vl_gguf_route.py

Purpose:
The `vl_gguf` and `text_gguf` encoder routes of both VL models through the REAL
`LargeModelManager`: a tiny Qwen3-VL as a real GGUF text half plus a real mmproj, the
header checks, the format rows, the admission, the load into `GgufLinear` layers and a
forward; the text route with no mmproj anywhere. The unit twins compare the
conversion; this is the one path that otherwise ran only on real weights. Both models
are `edit_engine.vl_model.VlEditModel`, so the test is one.

Notes:
CPU only, no weights; files live in a temporary directory.
"""

from __future__ import annotations

import logging
import tempfile
import unittest
from pathlib import Path
from typing import Any

import torch
from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel

from ..runtime._gguf_test_fixtures import write_gguf
from ..runtime.gguf_layers import GgufLinear
from ..runtime.large_models.cost_tables import load_tables
from ..runtime.large_models.manager import LargeModelManager, MemoryLimitsStore
from ..runtime.large_models.spec import RequestShape
from ..runtime.residency.arbiter import ResidencyArbiter
from ..runtime.test_qwen3vl_mmproj import _clip_metadata, _inputs, _tiny_config, _tower_tensors
from .edit_engine._service_test_fixtures import FakeProbes
from .edit_engine.formats import ENCODER_BF16_SOURCE, DitFile, EncoderSource
from .edit_engine.spec_parts import COMPONENT_ENCODER, PHASE_ENCODE
from .edit_engine.run_options import ENCODER_IMAGES_NONE
from .edit_engine.vl_model import ENCODE_VARIANT_GGUF, ENCODE_VARIANT_TEXT_GGUF, EditModelOptions
from .fibo2_edit import large_model as fibo
from .fibo2_edit.params import Fibo2Options
from .fibo2_edit.test_text_encoder import _text_tensors
from .qwen_image21 import large_model as qwen
from .qwen_image21.params import Qwen21Options

log = logging.getLogger(__name__)

#: Both models keep all 36 layers.
_LAYERS = 36

_FORMAT = "q8_0"


class RouteTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="vl_gguf_route_")
        cls.addClassCleanup(cls._tmp.cleanup)
        cls.root = Path(cls._tmp.name)
        directory = cls.root / "text_encoder"
        config = _tiny_config()
        config.text_config.num_hidden_layers = _LAYERS
        layer_types = getattr(config.text_config, "layer_types", None)
        if layer_types is not None:
            config.text_config.layer_types = [layer_types[0]] * _LAYERS
        config.save_pretrained(directory)
        torch.manual_seed(11)
        source = Qwen3VLModel(config).eval()
        metadata = {
            "qwen3vl.block_count": _LAYERS,
            "qwen3vl.embedding_length": config.text_config.hidden_size,
            "qwen3vl.feed_forward_length": config.text_config.intermediate_size,
            "qwen3vl.attention.head_count": config.text_config.num_attention_heads,
            "qwen3vl.attention.head_count_kv": config.text_config.num_key_value_heads,
            "qwen3vl.attention.key_length": config.text_config.head_dim,
        }
        text = write_gguf(cls.root / "enc.gguf", list(_text_tensors(source).values()), architecture="qwen3vl", metadata=metadata)
        tower = write_gguf(cls.root / "mmproj.gguf", _tower_tensors(source.visual), architecture="clip", metadata=_clip_metadata())
        cls.encoder = EncoderSource(_FORMAT, text, tower)
        cls.config = config
        # The text route is offered no mmproj at all (`region_to_encoder` and `references_to_encoder` off).
        cls.text_only = EncoderSource(_FORMAT, text, None)

    def _encode_through_the_manager(self, module: Any, options_type: type, *, vision: bool = True) -> Any:
        probes = FakeProbes()
        manager = LargeModelManager(ResidencyArbiter(probes, admission_wait_s=0.0), limits_store=MemoryLimitsStore(), tables=load_tables("generic"), probes=probes, device_class=lambda device: "test_class", host_device=lambda device: False)
        for name, spec in module.model_specs().items():
            manager.register(spec, model=name)
        encoder = self.encoder if vision else self.text_only
        extra = {} if vision else {"encoder_images": ENCODER_IMAGES_NONE}
        options = options_type(model_root=self.root, variant=DitFile("bf16", self.root / "dit.safetensors"), encoder=encoder, **extra)
        model_name = module.MODEL.encoder_model_name(encoder, vision=vision)
        self.assertTrue(model_name.endswith(f".{ENCODE_VARIANT_GGUF if vision else ENCODE_VARIANT_TEXT_GGUF}"))
        session = manager.acquire(model_name, EditModelOptions(options, "cpu"), RequestShape(128, 128), device="cpu", format=_FORMAT)
        self.assertEqual(session.key.endswith("|text"), not vision)
        inputs = _inputs()
        if not vision:
            # A text-only prompt: no image token, no pixels.
            image_token = int(self.config.image_token_id)
            ids = inputs["input_ids"].clone()
            ids[ids == image_token] = 1
            inputs = {"input_ids": ids, "attention_mask": inputs["attention_mask"]}

        def encode(ctx: Any) -> Any:
            model = ctx.module(COMPONENT_ENCODER)
            self.assertTrue(any(isinstance(layer, GgufLinear) for layer in model.modules()))
            self.assertEqual(hasattr(model, "visual"), vision)
            return model(**{key: value.to(torch.bfloat16) if value.is_floating_point() else value for key, value in inputs.items()}).last_hidden_state

        try:
            session.transition(None, PHASE_ENCODE)
            return session.run_phase(PHASE_ENCODE, encode)
        finally:
            session.finish()

    def test_both_models_load_and_run_the_two_files(self) -> None:
        answers = []
        for module, options_type in ((fibo, Fibo2Options), (qwen, Qwen21Options)):
            with self.subTest(module.FAMILY):
                module.MODEL.require_encoder(self.root, self.encoder, vision=True)
                options = options_type(model_root=self.root, variant=DitFile("bf16", self.root / "dit.safetensors"), encoder=self.encoder)
                rows = module.MODEL.encoder_formats(EditModelOptions(options, "cpu"), vision=True)
                self.assertEqual(list(rows), [ENCODER_BF16_SOURCE.id, _FORMAT])
                self.assertTrue(rows[_FORMAT].available)
                answers.append(self._encode_through_the_manager(module, options_type))
                self.assertTrue(torch.isfinite(answers[-1].float()).all())
        self.assertTrue(torch.equal(answers[0], answers[1]), "one route, one answer")

    def test_both_models_load_and_run_the_text_half_without_an_mmproj(self) -> None:
        answers = []
        for module, options_type in ((fibo, Fibo2Options), (qwen, Qwen21Options)):
            with self.subTest(module.FAMILY):
                module.MODEL.require_encoder(self.root, self.text_only, vision=False)
                options = options_type(model_root=self.root, variant=DitFile("bf16", self.root / "dit.safetensors"), encoder=self.text_only, encoder_images=ENCODER_IMAGES_NONE)
                rows = module.model_specs()[module.MODEL.encoder_model_name(self.text_only, vision=False)].formats(EditModelOptions(options, "cpu"))
                self.assertTrue(rows[_FORMAT].available)
                answers.append(self._encode_through_the_manager(module, options_type, vision=False))
                self.assertTrue(torch.isfinite(answers[-1].float()).all())
        self.assertTrue(torch.equal(answers[0], answers[1]), "one route, one answer")
