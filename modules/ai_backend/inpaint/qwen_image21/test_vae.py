"""
File: modules/ai_backend/inpaint/qwen_image21/test_vae.py

Purpose:
Conformance and contract tests of `vae.py`: the tiny diffusers-recorded fixture
(`fixtures/qwen_vae_conformance.json`) reproduced through the port, the
single-frame T axis, opaque alpha in and dropped out, normalization, the
large-model loading pieces and every refusal, plus the real catalog files when
they are present.

Notes:
Real torch on the CPU in float32; the module is skipped where torch or
safetensors is absent. The real-file tests read only `vae/config.json` and the
safetensors HEADER of the app-managed model folder, and skip cleanly when it is
missing. Temporary files live in a directory removed by the test.
"""

from __future__ import annotations

import base64
import importlib.util
import json
import logging
import tempfile
import unittest
from pathlib import Path
from typing import Any

if importlib.util.find_spec("torch") is None or importlib.util.find_spec("safetensors") is None:
    raise unittest.SkipTest("torch / safetensors не установлены")

import numpy as np
import torch
from safetensors.torch import save_file
from torch import Tensor, nn

from ...runtime.safetensors_stream import fill_module_from_safetensors, read_safetensors_header
from . import vae

FIXTURE = Path(__file__).parent / "fixtures" / "qwen_vae_conformance.json"
REAL_VAE_DIR = Path(__file__).parents[4] / "ManhwaStudio_AI_Models" / "side_models" / "Qwen-Image-2.1-Turbo" / "vae"

#: Largest absolute difference allowed against the fixture, in float32 on the CPU.
#: The port replays the fixture BYTE-EXACTLY on its recording setup (torch
#: 2.12.0+cpu, one thread). Other setups round differently: that same build with 8
#: threads moves values by up to 5.9e-6, torch 2.13.0+rocm by up to 4.1e-6.
TOLERANCE = 1e-5

log = logging.getLogger(__name__)


def _tensor(record: dict[str, Any]) -> Tensor:
    """A fixture tensor: base64 little-endian float32 plus shape."""
    data = np.frombuffer(base64.b64decode(record["b64_f32le"]), dtype="<f4").copy()
    return torch.from_numpy(data).reshape(record["shape"])


def _fixture() -> dict[str, Any]:
    return json.loads(FIXTURE.read_text(encoding="utf-8"))


def _fixture_vae(document: dict[str, Any]) -> vae.QwenVae:
    """The fixture's tiny VAE, loaded strictly: this is also the key-set gate in tracked data."""
    model = vae.QwenVae(vae.VaeConfig.from_mapping(document["config"]))
    model.load_state_dict({key: _tensor(value) for key, value in document["state"].items()}, strict=True)
    return model.eval()


def _tiny_config(**overrides: Any) -> dict[str, Any]:
    """A valid tiny `vae/config.json` mapping."""
    z_dim = 2
    config: dict[str, Any] = {
        "base_dim": 2,
        "decoder_base_dim": 2,
        "z_dim": z_dim,
        "dim_mult": [1, 1],
        "num_res_blocks": 1,
        "temperal_downsample": [True],
        "latents_mean": [0.5] * z_dim,
        "latents_std": [2.0] * z_dim,
        "is_residual": True,
        "attn_scales": [],
        "patch_size": None,
        "dropout": 0.0,
        "in_channels": 4,
        "out_channels": 4,
        "scale_factor_spatial": 2,
    }
    config.update(overrides)
    return config


class FixtureConformanceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.document = _fixture()
        cls.model = _fixture_vae(cls.document)
        cls.frame = _tensor(cls.document["inputs"]["one_frame"]["frame"])
        cls.outputs = {key: _tensor(value) for key, value in cls.document["outputs"]["one_frame"].items()}

    def _close(self, actual: Tensor, expected: Tensor) -> None:
        self.assertEqual(actual.dtype, torch.float32)
        torch.testing.assert_close(actual, expected, rtol=0.0, atol=TOLERANCE)

    def test_state_keys_equal_the_fixture_exactly(self) -> None:
        self.assertEqual(set(self.model.state_dict()), set(self.document["state"]))

    def test_fixture_state_has_as_many_keys_as_the_real_file(self) -> None:
        self.assertEqual(len(self.document["state"]), 238)

    def test_mode_latents(self) -> None:
        self._close(self.model.encode_frame(self.frame), self.outputs["latents_mode"])

    def test_normalized_latents(self) -> None:
        self._close(self.model.normalize(self.outputs["latents_mode"]), self.outputs["latents_normalized"])

    def test_decoded_frame(self) -> None:
        self._close(self.model.decode_frame(self.outputs["latents_mode"]), self.outputs["decoded"])

    def test_denormalize_inverts_normalize(self) -> None:
        latents = self.outputs["latents_mode"]
        torch.testing.assert_close(self.model.denormalize(self.model.normalize(latents)), latents, rtol=0.0, atol=TOLERANCE)

    def test_decode_is_decode_frame_of_the_denormalized_latents_without_alpha(self) -> None:
        image = self.model.decode(self.outputs["latents_normalized"][0, :, 0])
        self.assertEqual(tuple(image.shape), (3, 32, 48))
        self._close(image, self.outputs["decoded"][0, :3, 0])

    def test_encode_uses_opaque_alpha_and_normalizes(self) -> None:
        image = self.frame[0, :3, 0]
        opaque = self.frame.clone()
        opaque[:, 3] = 1.0
        expected = self.model.normalize(self.model.encode_frame(opaque))[0, :, 0]
        latents = self.model.encode(image)
        self.assertEqual(tuple(latents.shape), (8, 2, 3))
        self.assertEqual(latents.dtype, torch.float32)
        self.assertTrue(torch.equal(latents, expected))
        self.assertFalse(torch.equal(latents, self.outputs["latents_normalized"][0, :, 0]))

    def test_time_conv_is_loaded_but_never_runs(self) -> None:
        calls: list[str] = []
        handles = []
        names = [name for name, _ in self.model.named_modules() if name.endswith("time_conv")]
        self.assertEqual(len(names), 3 + 3)
        for name in names:
            module = self.model.get_submodule(name)
            handles.append(module.register_forward_hook(lambda *_: calls.append("ran")))
        try:
            latents = self.model.encode_frame(self.frame)
            self.model.decode_frame(latents)
        finally:
            for handle in handles:
                handle.remove()
        self.assertEqual(calls, [])

    def test_bf16_run_returns_float32_from_encode_and_decode(self) -> None:
        model = _fixture_vae(self.document).to(torch.bfloat16)
        latents = model.encode(self.frame[0, :3, 0])
        self.assertEqual(latents.dtype, torch.float32)
        self.assertEqual(model.decode(latents).dtype, torch.float32)
        self.assertEqual(model.encode_frame(self.frame).dtype, torch.bfloat16)


class TemporalAxisTests(unittest.TestCase):
    def test_down_shortcut_averages_one_frame_with_a_zero_frame(self) -> None:
        shortcut = vae.AvgDown3D(2, 2, factor_t=2, factor_s=2)
        out = shortcut(torch.ones(1, 2, 1, 4, 4))
        self.assertEqual(tuple(out.shape), (1, 2, 1, 2, 2))
        # Half of every group comes from the zero frame padded in front.
        self.assertTrue(torch.equal(out, torch.full_like(out, 0.5)))

    def test_down_shortcut_keeps_a_frame_without_a_temporal_factor(self) -> None:
        shortcut = vae.AvgDown3D(2, 2, factor_t=1, factor_s=1)
        x = torch.randn(1, 2, 1, 4, 4)
        self.assertTrue(torch.equal(shortcut(x), x))

    def test_up_shortcut_keeps_only_the_last_of_the_doubled_frames(self) -> None:
        shortcut = vae.DupUp3D(4, 2, factor_t=2, factor_s=2)
        x = torch.arange(4.0).reshape(1, 4, 1, 1, 1)
        out = shortcut(x)
        self.assertEqual(tuple(out.shape), (1, 2, 1, 2, 2))
        # `repeats` = 2 * 8 // 4 = 4 copies of each channel; the kept frame is the second half.
        self.assertEqual(out[0, 0, 0].flatten().tolist(), [1.0, 1.0, 1.0, 1.0])
        self.assertEqual(out[0, 1, 0].flatten().tolist(), [3.0, 3.0, 3.0, 3.0])

    def test_shortcuts_refuse_channels_that_do_not_divide(self) -> None:
        with self.assertRaisesRegex(ValueError, vae.OWNER):
            vae.AvgDown3D(3, 2, factor_t=1)
        with self.assertRaisesRegex(ValueError, vae.OWNER):
            vae.DupUp3D(3, 2, factor_t=1)

    def test_resample_refuses_an_unknown_mode(self) -> None:
        with self.assertRaisesRegex(ValueError, "none"):
            vae.Resample(4, "none")


class ConfigTests(unittest.TestCase):
    def test_tiny_config_reads_and_derives_the_ratio(self) -> None:
        config = vae.VaeConfig.from_mapping(_tiny_config())
        self.assertEqual(config.spatial_ratio, 2)
        self.assertEqual(config.dim_mult, (1, 1))
        self.assertEqual(config.latents_std, (2.0, 2.0))

    def test_every_invalid_or_unported_field_is_refused_by_name(self) -> None:
        cases: dict[str, Any] = {
            "is_residual": False,
            "attn_scales": [1.0],
            "patch_size": 2,
            "dropout": 0.1,
            "in_channels": 3,
            "out_channels": 3,
            "base_dim": 0,
            "decoder_base_dim": None,
            "z_dim": True,
            "dim_mult": [1],
            "num_res_blocks": 1.5,
            "temperal_downsample": [True, False],
            "latents_mean": [0.0],
            "latents_std": [1.0, 0.0],
            "scale_factor_spatial": 16,
        }
        for field, value in cases.items():
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, f"{vae.OWNER}.*{field}"):
                vae.VaeConfig.from_mapping(_tiny_config(**{field: value}))

    def test_missing_field_is_refused_by_name(self) -> None:
        for field in _tiny_config():
            mapping = _tiny_config()
            del mapping[field]
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, field):
                vae.VaeConfig.from_mapping(mapping)

    def test_read_vae_config_reads_a_file_and_names_a_bad_one(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "config.json"
            path.write_text(json.dumps(_tiny_config()), encoding="utf-8")
            self.assertEqual(vae.read_vae_config(path).z_dim, 2)
            path.write_text("{", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "config.json"):
                vae.read_vae_config(path)
            path.write_text("[]", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "config.json"):
                vae.read_vae_config(path)
            with self.assertRaisesRegex(ValueError, "absent.json"):
                vae.read_vae_config(Path(folder) / "absent.json")


class RefusalTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.model = vae.QwenVae(vae.VaeConfig.from_mapping(_tiny_config())).eval()

    def test_frames_of_another_shape_are_refused(self) -> None:
        for shape in ((4, 1, 4, 4), (1, 3, 1, 4, 4), (1, 4, 2, 4, 4), (1, 4, 1, 3, 4), (1, 4, 1, 4, 3), (1, 4, 1, 0, 4)):
            with self.subTest(shape=shape), self.assertRaisesRegex(ValueError, vae.OWNER):
                self.model.encode_frame(torch.zeros(shape))

    def test_latents_of_another_shape_are_refused(self) -> None:
        for shape in ((2, 1, 2, 2), (1, 3, 1, 2, 2), (1, 2, 2, 2, 2), (1, 2, 1, 0, 2)):
            with self.subTest(shape=shape), self.assertRaisesRegex(ValueError, vae.OWNER):
                self.model.decode_frame(torch.zeros(shape))

    def test_images_of_another_shape_are_refused(self) -> None:
        for shape in ((4, 4, 4), (3, 4)):
            with self.subTest(shape=shape), self.assertRaisesRegex(ValueError, vae.OWNER):
                self.model.encode(torch.zeros(shape))
        with self.assertRaisesRegex(ValueError, vae.OWNER):
            self.model.encode(torch.zeros(3, 3, 4))
        with self.assertRaisesRegex(ValueError, vae.OWNER):
            self.model.decode(torch.zeros(1, 2, 2, 2))
        with self.assertRaisesRegex(ValueError, vae.OWNER):
            self.model.decode(torch.zeros(3, 2, 2))

    def test_statistics_refuse_another_shape(self) -> None:
        for shape in ((2, 1, 2, 2), (1, 3, 1, 2, 2)):
            with self.subTest(shape=shape), self.assertRaisesRegex(ValueError, vae.OWNER):
                self.model.normalize(torch.zeros(shape))
            with self.subTest(shape=shape), self.assertRaisesRegex(ValueError, vae.OWNER):
                self.model.denormalize(torch.zeros(shape))


class DecodeOutputTests(unittest.TestCase):
    def test_output_is_clamped_and_alpha_is_dropped(self) -> None:
        model = vae.QwenVae(vae.VaeConfig.from_mapping(_tiny_config())).eval()
        nn.init.zeros_(model.decoder.conv_out.weight)
        with torch.no_grad():
            model.decoder.conv_out.bias.copy_(torch.tensor([5.0, -5.0, 0.25, 0.75]))
        frame = model.decode_frame(torch.zeros(1, 2, 1, 2, 2))
        self.assertEqual(frame[0, :, 0, 0, 0].tolist(), [1.0, -1.0, 0.25, 0.75])
        image = model.decode(torch.zeros(2, 2, 2))
        self.assertEqual(tuple(image.shape), (3, 4, 4))
        self.assertEqual(image[:, 0, 0].tolist(), [1.0, -1.0, 0.25])


class LoadingTests(unittest.TestCase):
    def test_meta_build_then_streaming_fill_reproduces_the_fixture(self) -> None:
        document = _fixture()
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "vae.safetensors"
            save_file({key: _tensor(value) for key, value in document["state"].items()}, path)
            model = vae.build_vae_meta(vae.VaeConfig.from_mapping(document["config"]))
            self.assertTrue(all(parameter.is_meta for parameter in model.parameters()))
            report = fill_module_from_safetensors(
                model, [path], device="cpu", key_map=lambda key: key, cast=vae.vae_tensor_cast(torch.float32), owner=vae.OWNER, logger=log
            )
        self.assertEqual(report.loaded, 238)
        self.assertTrue(all(parameter.dtype == torch.float32 for parameter in model.parameters()))
        frame = _tensor(document["inputs"]["one_frame"]["frame"])
        expected = _tensor(document["outputs"]["one_frame"]["latents_mode"])
        torch.testing.assert_close(model.eval().encode_frame(frame), expected, rtol=0.0, atol=TOLERANCE)

    def test_cast_moves_floats_and_keeps_integers(self) -> None:
        cast = vae.vae_tensor_cast(torch.bfloat16)
        self.assertEqual(cast("a", torch.zeros(1)).dtype, torch.bfloat16)
        self.assertEqual(cast("a", torch.zeros(1, dtype=torch.int64)).dtype, torch.int64)

    def test_cast_refuses_other_dtypes(self) -> None:
        with self.assertRaisesRegex(ValueError, vae.OWNER):
            vae.vae_tensor_cast(torch.float16)

    def test_no_state_key_has_a_block(self) -> None:
        self.assertIsNone(vae.vae_block_of("decoder.conv_in.weight"))


class RealCatalogFileTests(unittest.TestCase):
    def setUp(self) -> None:
        self.config_path = REAL_VAE_DIR / "config.json"
        self.weights_path = REAL_VAE_DIR / "diffusion_pytorch_model.safetensors"
        if not self.config_path.is_file() or not self.weights_path.is_file():
            self.skipTest(f"нет файлов VAE в {REAL_VAE_DIR}")

    def test_config_reads_with_64_channel_statistics_and_ratio_16(self) -> None:
        config = vae.read_vae_config(self.config_path)
        self.assertEqual(config.z_dim, 64)
        self.assertEqual(len(config.latents_mean), 64)
        self.assertEqual(config.spatial_ratio, 16)

    def test_keys_shapes_and_dtype_match_the_model(self) -> None:
        header = read_safetensors_header(self.weights_path)
        header.pop("__metadata__", None)
        model = vae.build_vae_meta(vae.read_vae_config(self.config_path))
        expected = {key: list(value.shape) for key, value in model.state_dict().items()}
        self.assertEqual(len(header), 238)
        self.assertEqual({key: value["shape"] for key, value in header.items()}, expected)
        self.assertEqual({value["dtype"] for value in header.values()}, {"BF16"})
        self.assertEqual(set(_fixture()["state"]), set(header))


if __name__ == "__main__":
    unittest.main()
