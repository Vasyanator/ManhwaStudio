"""
File: modules/ai_backend/inpaint/flux2_klein/test_lora.py

Purpose:
Unit tests for `lora.py` and its wiring into `large_model.py`: the per-key
conversion (diffusers' own FLUX.2 LoRA converter, one tensor at a time), the
header-only layout and its refusals (alpha keys, foreign prefixes, truncated
files, half pairs), the attach on the transformer built on `meta` (every key
lands on a linear; a module the model lacks or a shape mismatch is refused and
leaves the model untouched), the side path's arithmetic on `nn.Linear` and on
`GgufLinear`, parity with diffusers' own (PEFT) LoRA application, the
transformer spec's files / keys / inventory with a LoRA, the denoise work's
side-path bytes, and managed loads of the tiny real transformer (bf16 and a
BFL GGUF) WITH the LoRA through the real manager on the CPU at the DEVICE,
HOST and DISK tiers, bit-identical to a reference model.

Notes:
Needs torch, diffusers, transformers, accelerate (and `gguf` / `peft` for the
tests that say so); each class skips cleanly without them. No GPU, no network;
files go to temporary directories the tests remove.
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from modules.ai_backend.inpaint import flux2_klein as svc
from modules.ai_backend.inpaint.flux2_klein import large_model, lora
from modules.ai_backend.runtime.large_models.manager import LargeModelManager, MemoryLimitsStore
from modules.ai_backend.runtime.residency.arbiter import ResidencyArbiter

from ._test_fixtures import TINY_TRANSFORMER_CONFIG, _RoomyProbes, _TempTreeCase, _flat_tables, _write_bfl_gguf_transformer, _write_flux2_lora


def _has(*modules: str) -> bool:
    try:
        for name in modules:
            __import__(name)
    except ImportError:
        return False
    return True


_TORCH_STACK = ("torch", "diffusers", "transformers", "accelerate", "safetensors")


def _tiny_config() -> dict[str, object]:
    return {key: value for key, value in TINY_TRANSFORMER_CONFIG.items() if key != "_class_name"}


class _LoraFileCase(unittest.TestCase):
    """A temp directory and a synthetic LoRA writer."""

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dir = Path(directory.name)

    def write(self, name: str = "lora.safetensors", **kwargs: object) -> Path:
        path = self.dir / name
        _write_flux2_lora(path, **kwargs)  # type: ignore[arg-type]
        return path


@unittest.skipUnless(_has(*_TORCH_STACK), "needs torch, diffusers, transformers, accelerate and safetensors")
class KeyConversionTests(unittest.TestCase):
    def test_lora_keys_are_recognized(self) -> None:
        self.assertTrue(lora.is_lora_key("diffusion_model.single_blocks.0.linear1.lora_A.weight"))
        self.assertTrue(lora.is_lora_key("diffusion_model.img_in.lora_up.weight"))
        self.assertTrue(lora.is_lora_key("diffusion_model.img_in.alpha"))
        self.assertFalse(lora.is_lora_key("double_blocks.0.img_attn.qkv.weight"))
        self.assertFalse(lora.is_lora_key("transformer_blocks.0.attn.to_q.weight"))

    def test_a_fused_qkv_fans_out_and_the_rest_renames(self) -> None:
        self.assertEqual(
            lora.lora_state_keys("diffusion_model.double_blocks.2.img_attn.qkv.lora_A.weight"),
            ("transformer_blocks.2.attn.to_q.lora_A.weight", "transformer_blocks.2.attn.to_k.lora_A.weight", "transformer_blocks.2.attn.to_v.lora_A.weight"),
        )
        self.assertEqual(
            set(lora.lora_state_keys("diffusion_model.double_blocks.0.txt_attn.qkv.lora_B.weight")),
            {"transformer_blocks.0.attn.add_q_proj.lora_B.weight", "transformer_blocks.0.attn.add_k_proj.lora_B.weight", "transformer_blocks.0.attn.add_v_proj.lora_B.weight"},
        )
        cases = {
            "diffusion_model.single_blocks.3.linear1.lora_B.weight": "single_transformer_blocks.3.attn.to_qkv_mlp_proj.lora_B.weight",
            "diffusion_model.single_blocks.3.linear2.lora_A.weight": "single_transformer_blocks.3.attn.to_out.lora_A.weight",
            "diffusion_model.double_blocks.1.img_attn.proj.lora_A.weight": "transformer_blocks.1.attn.to_out.0.lora_A.weight",
            "diffusion_model.double_blocks.1.txt_attn.proj.lora_B.weight": "transformer_blocks.1.attn.to_add_out.lora_B.weight",
            "diffusion_model.img_in.lora_A.weight": "x_embedder.lora_A.weight",
            "diffusion_model.txt_in.lora_B.weight": "context_embedder.lora_B.weight",
            "diffusion_model.time_in.in_layer.lora_A.weight": "time_guidance_embed.timestep_embedder.linear_1.lora_A.weight",
            "diffusion_model.final_layer.linear.lora_B.weight": "proj_out.lora_B.weight",
            "diffusion_model.single_stream_modulation.lin.lora_A.weight": "single_stream_modulation.linear.lora_A.weight",
            # PEFT's prefix, rewritten the way diffusers' own `lora_state_dict` does.
            "base_model.model.img_in.lora_A.weight": "x_embedder.lora_A.weight",
        }
        for file_key, state_key in cases.items():
            with self.subTest(file_key=file_key):
                self.assertEqual(lora.lora_state_keys(file_key), (state_key,))

    def test_the_spec_routes_lora_keys_through_the_lora_rule(self) -> None:
        key = "diffusion_model.single_blocks.0.linear1.lora_A.weight"
        self.assertEqual(large_model.transformer_state_keys(key), lora.lora_state_keys(key))
        self.assertEqual(large_model.transformer_block_of(lora.lora_state_keys(key)[0]), "single_transformer_blocks.0")
        self.assertIsNone(large_model.transformer_block_of("x_embedder.lora_A.weight"), "an embedder's LoRA is a non-block unit")

    def test_the_conversion_copies_a_fused_down_and_splits_a_fused_up(self) -> None:
        import torch

        down = torch.arange(8.0).reshape(2, 4)
        out = lora.convert_lora_tensor("diffusion_model.double_blocks.0.img_attn.qkv.lora_A.weight", down)
        self.assertEqual(len(out), 3)
        for value in out.values():
            self.assertTrue(torch.equal(value, down))
        up = torch.arange(12.0).reshape(6, 2)
        parts = lora.convert_lora_tensor("diffusion_model.double_blocks.0.img_attn.qkv.lora_B.weight", up)
        self.assertTrue(torch.equal(parts["transformer_blocks.0.attn.to_k.lora_B.weight"], up[2:4]))
        self.assertEqual(lora.lora_device_copies("diffusion_model.double_blocks.0.img_attn.qkv.lora_A.weight"), 3)
        self.assertEqual(lora.lora_device_copies("diffusion_model.double_blocks.0.img_attn.qkv.lora_B.weight"), 1)

    def test_refusals_name_the_key(self) -> None:
        for key, fragment in (
            ("diffusion_model.img_in.alpha", "alpha"),
            ("lora_unet_double_blocks_0_img_attn_qkv.lora_down.weight", "приставка"),
            ("transformer.x_embedder.lora_A.weight", "приставка"),
            ("diffusion_model.no_such_module.lora_A.weight", "no_such_module"),
        ):
            with self.subTest(key=key), self.assertRaises(ValueError) as caught:
                lora.lora_state_keys(key)
            self.assertIn(fragment, str(caught.exception))


@unittest.skipUnless(_has(*_TORCH_STACK), "needs torch, diffusers, transformers, accelerate and safetensors")
class LayoutTests(_LoraFileCase):
    def test_the_layout_lists_every_targeted_linear(self) -> None:
        layout = lora.lora_layout(str(self.write(rank=4)))
        # 6 q/k/v projections + 2 output projections of the double block, 2 x 2 single-block
        # linears, 2 embedders, 2 time linears, 3 modulations, proj_out.
        self.assertEqual(len(layout.modules), 20)
        self.assertEqual(layout.max_rank, 4)
        hidden = int(TINY_TRANSFORMER_CONFIG["num_attention_heads"]) * int(TINY_TRANSFORMER_CONFIG["attention_head_dim"])  # type: ignore[call-overload]
        # The single-stream fused projection is the widest: 3 x hidden + 2 x 3 x hidden.
        self.assertEqual(layout.max_out_features, 9 * hidden)
        self.assertEqual(layout.modules["transformer_blocks.0.attn.to_q"], lora.LoraModule(rank=4, in_features=hidden, out_features=hidden))
        self.assertEqual(layout.modules["context_embedder"].in_features, TINY_TRANSFORMER_CONFIG["joint_attention_dim"])

    def test_an_alpha_key_is_refused(self) -> None:
        import torch

        path = self.write(extra={"diffusion_model.img_in.alpha": torch.tensor(4.0).reshape(1, 1)})
        with self.assertRaisesRegex(ValueError, "alpha"):
            lora.lora_layout(str(path))

    def test_a_non_lora_tensor_is_refused(self) -> None:
        import torch

        path = self.write(extra={"diffusion_model.img_in.weight": torch.zeros(4, 4)})
        with self.assertRaisesRegex(ValueError, "не является весом LoRA"):
            lora.lora_layout(str(path))

    def test_a_half_pair_is_refused(self) -> None:
        import torch
        from safetensors.torch import save_file

        path = self.dir / "half.safetensors"
        save_file({"diffusion_model.img_in.lora_A.weight": torch.zeros(4, 8)}, str(path))
        with self.assertRaisesRegex(ValueError, "x_embedder"):
            lora.lora_layout(str(path))

    def test_a_truncated_file_is_refused(self) -> None:
        path = self.write()
        data = path.read_bytes()
        path.write_bytes(data[: len(data) - 64])
        with self.assertRaisesRegex(ValueError, "обрезан"):
            lora.lora_layout(str(path))

    def test_a_missing_file_is_refused(self) -> None:
        with self.assertRaises(FileNotFoundError):
            lora.lora_layout(str(self.dir / "absent.safetensors"))

    def test_side_path_bytes_come_from_the_file_shapes(self) -> None:
        layout = lora.lora_layout(str(self.write(rank=4)))
        self.assertEqual(lora.side_path_device_bytes(layout, 100, 2), 100 * (layout.max_out_features + 4) * 2)


@unittest.skipUnless(_has(*_TORCH_STACK), "needs torch, diffusers, transformers, accelerate and safetensors")
class AttachTests(_LoraFileCase):
    def _meta_model(self, config: dict[str, object] | None = None) -> object:
        import torch
        from diffusers import Flux2Transformer2DModel

        with torch.device("meta"):
            return Flux2Transformer2DModel.from_config(config or _tiny_config())

    def test_every_key_lands_on_a_linear(self) -> None:
        import torch

        path = self.write()
        model = self._meta_model()
        attachment = lora.attach_lora(model, str(path), compute_dtype=torch.bfloat16)
        self.assertIs(lora.lora_attachment_of(model), attachment)
        state = model.state_dict()  # type: ignore[attr-defined]
        expected = {key for file_key in lora.lora_layout(str(path)).modules for key in (f"{file_key}.lora_A.weight", f"{file_key}.lora_B.weight")}
        converted = {state_key for file_key in _lora_file_keys(path) for state_key in lora.lora_state_keys(file_key)}
        self.assertEqual(converted, expected, "every LoRA file tensor maps onto an attached child")
        self.assertTrue(expected <= set(state), sorted(expected - set(state))[:3])
        self.assertTrue(all(state[key].dtype == torch.bfloat16 for key in expected))

    def test_a_lora_of_another_variant_is_refused_and_leaves_the_model_untouched(self) -> None:
        import torch

        wider = {**_tiny_config(), "num_attention_heads": 4}
        path = self.write(config={"_class_name": "Flux2Transformer2DModel", **wider})
        model = self._meta_model()
        before = set(model.state_dict())  # type: ignore[attr-defined]
        with self.assertRaisesRegex(ValueError, "размеры слоя"):
            lora.attach_lora(model, str(path), compute_dtype=torch.bfloat16)
        self.assertEqual(set(model.state_dict()), before)  # type: ignore[attr-defined]
        self.assertIsNone(lora.lora_attachment_of(model))

    def test_a_module_the_model_lacks_is_refused(self) -> None:
        import torch

        deeper = {**_tiny_config(), "num_single_layers": 3}
        path = self.write(config={"_class_name": "Flux2Transformer2DModel", **deeper})
        with self.assertRaisesRegex(ValueError, "single_transformer_blocks.2"):
            lora.attach_lora(self._meta_model(), str(path), compute_dtype=torch.bfloat16)

    def test_the_scale_must_match_the_request(self) -> None:
        import torch

        model = self._meta_model()
        with self.assertRaisesRegex(RuntimeError, "без неё"):
            lora.set_lora_scale(model, 1.1)
        lora.set_lora_scale(model, None)
        lora.attach_lora(model, str(self.write()), compute_dtype=torch.bfloat16)
        with self.assertRaisesRegex(RuntimeError, "не просит"):
            lora.set_lora_scale(model, None)
        with self.assertRaises(ValueError):
            lora.set_lora_scale(model, float("nan"))
        lora.set_lora_scale(model, 1.1)
        self.assertEqual(lora.lora_attachment_of(model).scale, 1.1)  # type: ignore[union-attr]


def _lora_file_keys(path: Path) -> list[str]:
    from modules.ai_backend.runtime.tensor_container import read_container_layout

    return [span.name for span in read_container_layout(path).spans]


@unittest.skipUnless(_has(*_TORCH_STACK), "needs torch, diffusers, transformers, accelerate and safetensors")
class SidePathArithmeticTests(_LoraFileCase):
    """The hook's output is `base(x) + scale * B(A(x))` for a plain and a GGUF linear."""

    def _one_layer_lora(self, in_features: int, out_features: int, rank: int, seed: int) -> Path:
        import torch
        from safetensors.torch import save_file

        generator = torch.Generator().manual_seed(seed)
        path = self.dir / f"one-{seed}.safetensors"
        save_file({
            "diffusion_model.img_in.lora_A.weight": torch.randn(rank, in_features, generator=generator),
            "diffusion_model.img_in.lora_B.weight": torch.randn(out_features, rank, generator=generator),
        }, str(path))
        return path

    def _attach(self, layer: object, path: Path, dtype: object, scale: float) -> tuple[object, object]:
        """Wrap `layer` as `x_embedder` of a holder, attach the LoRA, fill its children from the file; return (holder, (A, B))."""
        import torch
        from safetensors.torch import load_file

        holder = torch.nn.Module()
        holder.x_embedder = layer  # type: ignore[assignment]
        lora.attach_lora(holder, str(path), compute_dtype=dtype)
        tensors = load_file(str(path))
        down = tensors["diffusion_model.img_in.lora_A.weight"].to(dtype)
        up = tensors["diffusion_model.img_in.lora_B.weight"].to(dtype)
        with torch.no_grad():
            holder.x_embedder.lora_A.weight.copy_(down)  # type: ignore[union-attr]
            holder.x_embedder.lora_B.weight.copy_(up)  # type: ignore[union-attr]
        lora.set_lora_scale(holder, scale)
        return holder, (down, up)

    def test_plain_linear(self) -> None:
        import torch

        for dtype in (torch.float32, torch.bfloat16):
            with self.subTest(dtype=dtype):
                torch.manual_seed(3)
                layer = torch.nn.Linear(32, 48).to(dtype)
                base_weight, base_bias = layer.weight.detach().clone(), layer.bias.detach().clone()
                holder, (down, up) = self._attach(layer, self._one_layer_lora(32, 48, 4, 5), dtype, 1.1)
                x = torch.randn(3, 7, 32).to(dtype)
                with torch.no_grad():
                    produced = holder.x_embedder(x)  # type: ignore[operator]
                    expected = torch.nn.functional.linear(x, base_weight, base_bias)
                    expected.add_((x @ down.T) @ up.T, alpha=1.1)
                self.assertEqual(produced.dtype, dtype)
                self.assertTrue(torch.equal(produced, expected), f"max abs diff {(produced.float() - expected.float()).abs().max().item()}")

    @unittest.skipUnless(_has("gguf"), "needs gguf")
    def test_gguf_linear(self) -> None:
        import torch

        from modules.ai_backend.runtime import _gguf_test_fixtures as gfx
        from modules.ai_backend.runtime.gguf_layers import GgufLinear, dequantize

        tensor = gfx.make_tensor("w", gfx.Q.Q8_0, (48, 64), seed=9)
        for dtype in (torch.float32, torch.bfloat16):
            with self.subTest(dtype=dtype):
                layer = GgufLinear(64, 48, quant_type=int(gfx.Q.Q8_0), compute_dtype=dtype, bias=False)
                layer.weight.copy_(torch.from_numpy(tensor.raw.copy()))
                holder, (down, up) = self._attach(layer, self._one_layer_lora(64, 48, 8, 6), dtype, 0.7)
                x = torch.randn(2, 5, 64).to(dtype)
                weight = dequantize(layer.weight, int(gfx.Q.Q8_0), row_elements=64).to(dtype)
                with torch.no_grad():
                    produced = holder.x_embedder(x)  # type: ignore[operator]
                    expected = torch.nn.functional.linear(x, weight)
                    expected.add_((x @ down.T) @ up.T, alpha=0.7)
                self.assertIsInstance(holder.x_embedder, GgufLinear)  # type: ignore[attr-defined]
                self.assertTrue(torch.equal(produced, expected), f"max abs diff {(produced.float() - expected.float()).abs().max().item()}")

    def test_a_forward_without_a_scale_is_refused(self) -> None:
        import torch

        holder = torch.nn.Module()
        holder.x_embedder = torch.nn.Linear(32, 48)
        lora.attach_lora(holder, str(self._one_layer_lora(32, 48, 4, 5)), compute_dtype=torch.float32)
        with self.assertRaisesRegex(RuntimeError, "масштаб"):
            holder.x_embedder(torch.zeros(1, 32))  # type: ignore[operator]


@unittest.skipUnless(_has(*_TORCH_STACK, "peft"), "needs torch, diffusers, transformers, accelerate, safetensors and peft")
class DiffusersParityTests(_LoraFileCase):
    """The side path equals diffusers' own LoRA application (PEFT) on the tiny transformer in float32."""

    def test_the_tiny_transformer_matches_peft(self) -> None:
        import copy

        import torch
        from diffusers import Flux2Transformer2DModel
        from diffusers.loaders.lora_conversion_utils import _convert_non_diffusers_flux2_lora_to_diffusers
        from safetensors.torch import load_file

        path = self.write(rank=4)
        torch.manual_seed(0)
        base = Flux2Transformer2DModel.from_config(_tiny_config()).eval()
        reference = copy.deepcopy(base)
        ours = copy.deepcopy(base)
        file_tensors = load_file(str(path))
        reference.load_lora_adapter(_convert_non_diffusers_flux2_lora_to_diffusers(dict(file_tensors)), prefix="transformer", adapter_name="object_remove")
        reference.set_adapters(["object_remove"], weights=[1.1])
        lora.attach_lora(ours, str(path), compute_dtype=torch.float32)
        converted: dict[str, object] = {}
        for key, value in file_tensors.items():
            converted.update(lora.convert_lora_tensor(key, value))
        result = ours.load_state_dict(converted, strict=False)
        self.assertEqual(result.unexpected_keys, [])
        self.assertEqual([key for key in result.missing_keys if "lora_" in key], [])
        lora.set_lora_scale(ours, 1.1)
        inputs = _transformer_inputs(torch.float32)
        with torch.no_grad():
            expected = reference(**inputs)[0]
            produced = ours(**inputs)[0]
            plain = base(**inputs)[0]
        self.assertGreater((expected - plain).abs().max().item(), 1e-2, "the LoRA changes the output")
        torch.testing.assert_close(produced, expected, rtol=1e-5, atol=1e-5)


def _transformer_inputs(dtype: object) -> dict[str, object]:
    """Seeded inputs of the tiny transformer: 16 image tokens, 6 text tokens."""
    import torch

    generator = torch.Generator().manual_seed(7)
    image_ids = torch.cartesian_prod(torch.tensor([0]), torch.arange(4), torch.arange(4), torch.tensor([0]))[None]
    text_ids = torch.cartesian_prod(torch.tensor([0]), torch.tensor([0]), torch.tensor([0]), torch.arange(6))[None]
    return {
        "hidden_states": torch.randn(1, 16, 8, generator=generator).to(dtype),
        "encoder_hidden_states": torch.randn(1, 6, 24, generator=generator).to(dtype),
        "timestep": torch.tensor([0.5], dtype=dtype),  # type: ignore[arg-type]
        "img_ids": image_ids,
        "txt_ids": text_ids,
        "guidance": None,
        "return_dict": False,
    }


@unittest.skipUnless(_has(*_TORCH_STACK), "needs torch, diffusers, transformers, accelerate and safetensors")
class SpecWithLoraTests(_TempTreeCase):
    """The pipeline spec of a request WITH a LoRA: options, key, files, inventory, denoise work, pre-admission refusals."""

    real_weights = True

    def setUp(self) -> None:
        super().setUp()
        self.lora = self.root / "loras" / "object-remove.safetensors"
        _write_flux2_lora(self.lora)

    def normalized(self, **overrides: object) -> dict[str, object]:
        return svc.normalize_flux2_klein_params(self.params(**overrides))

    def with_lora(self, **overrides: object) -> dict[str, object]:
        return self.normalized(lora_path=str(self.lora), lora_scale=1.1, **overrides)

    def test_options_and_key(self) -> None:
        plain = large_model.pipeline_options(self.normalized(), guidance=False)
        with_lora = large_model.pipeline_options(self.with_lora(), guidance=False)
        self.assertIsNone(plain.lora_path)
        self.assertEqual(with_lora.lora_path, str(self.lora))
        spec = large_model.pipeline_spec("bfloat16")
        plain_key = spec.key(plain, "bf16", "cuda:0")
        self.assertEqual(plain_key, f"flux2_klein:bfloat16|{self.paths['transformer_path']}|{self.paths['vae_path']}|cuda:0", "a LoRA-less key is unchanged")
        self.assertEqual(spec.key(with_lora, "bf16", "cuda:0"), f"{plain_key}|lora={self.lora}")

    def test_the_key_builder_has_one_owner(self) -> None:
        normalized = self.with_lora()
        options = large_model.pipeline_options(normalized, guidance=True)
        key_options = large_model.pipeline_key_options(normalized)
        spec = large_model.pipeline_spec("bfloat16")
        self.assertEqual(spec.key(options, "bf16", "cuda:0"), spec.key(key_options, "bf16", "cuda:0"))
        service = svc.Flux2KleinInpaintService.__new__(svc.Flux2KleinInpaintService)
        self.assertEqual(service._pipeline_key(normalized, "cuda:0"), spec.key(options, "bf16", "cuda:0"))
        lenient = {**svc._lenient_paths(self.params()), "dtype": "bfloat16", "lora_path": str(self.lora)}
        self.assertEqual(service._pipeline_key(lenient, "cuda:0"), spec.key(options, "bf16", "cuda:0"), "status (lenient paths) keys the same handle")

    def test_the_lora_file_joins_the_transformer_component(self) -> None:
        from modules.ai_backend.runtime.large_models.inventory import build_inventory

        options = large_model.pipeline_options(self.with_lora(), guidance=False)
        component = large_model.pipeline_spec("bfloat16").component("transformer")
        files = component.files(options, "bf16")
        self.assertEqual(files[-1], self.lora)
        self.assertNotIn(self.lora, component.files(large_model.pipeline_options(self.normalized(), guidance=False), "bf16"))
        inventory = build_inventory(component, files)
        block_keys = {key for spans in inventory.blocks.values() for span in spans if span.file == self.lora for key in span.state_keys}
        self.assertIn("transformer_blocks.0.attn.to_q.lora_A.weight", block_keys)
        self.assertIn("transformer_blocks.0.attn.to_q.lora_A.weight", {key for span in inventory.blocks["transformer_blocks.0"] for key in span.state_keys}, "a block's LoRA is a unit of that block")
        non_block = {key for span in inventory.non_block if span.file == self.lora for key in span.state_keys}
        self.assertIn("x_embedder.lora_A.weight", non_block)
        # Device bytes: every converted tensor at 2 bytes per element (a fused qkv `lora_A` three times).
        from safetensors.torch import load_file

        expected = sum(value.numel() * 2 for key, tensor in load_file(str(self.lora)).items() for value in lora.convert_lora_tensor(key, tensor).values())
        lora_bytes = sum(span.device_bytes for span in [*inventory.non_block, *(s for spans in inventory.blocks.values() for s in spans)] if span.file == self.lora)
        self.assertEqual(lora_bytes, expected)

    def test_the_denoise_work_declares_the_side_path(self) -> None:
        shape = large_model.request_shape(256, 256, with_reference=False, max_sequence_length=64, steps=4)
        plain = large_model._denoise_work(shape, large_model.pipeline_options(self.normalized(max_sequence_length=64), guidance=False))
        with_lora = large_model._denoise_work(shape, large_model.pipeline_options(self.with_lora(max_sequence_length=64), guidance=False))
        layout = lora.lora_layout(str(self.lora))
        self.assertEqual(with_lora.tokens, plain.tokens)
        self.assertEqual(with_lora.extra_device_bytes - plain.extra_device_bytes, plain.tokens * (layout.max_out_features + layout.max_rank) * 2)

    def test_require_loadable_refuses_a_lora_of_another_variant(self) -> None:
        large_model.require_loadable(self.with_lora(), encoder=False)
        foreign = self.root / "loras" / "other.safetensors"
        _write_flux2_lora(foreign, config={**TINY_TRANSFORMER_CONFIG, "num_attention_heads": 4})
        with self.assertRaisesRegex(ValueError, "размеры слоя"):
            large_model.require_loadable(self.normalized(lora_path=str(foreign), lora_scale=1.1), encoder=False)
        alpha = self.root / "loras" / "alpha.safetensors"
        import torch

        _write_flux2_lora(alpha, extra={"diffusion_model.img_in.alpha": torch.ones(1, 1)})
        with self.assertRaisesRegex(ValueError, "alpha"):
            large_model.require_loadable(self.normalized(lora_path=str(alpha), lora_scale=1.1), encoder=False)


@unittest.skipUnless(_has(*_TORCH_STACK, "gguf"), "needs torch, diffusers, transformers, accelerate, safetensors and gguf")
class ManagedLoraLoadTests(_TempTreeCase):
    """The tiny real transformer WITH the LoRA through the real manager on the CPU, bf16 and BFL GGUF, at every tier."""

    real_weights = True

    def setUp(self) -> None:
        super().setUp()
        self.lora = self.root / "loras" / "object-remove.safetensors"
        _write_flux2_lora(self.lora)
        self.gguf = self.root / "transformer_gguf" / "klein-q8.gguf"
        self.gguf_reference = _write_bfl_gguf_transformer(self.root, self.gguf)

    def _manager(self) -> LargeModelManager:
        from modules.ai_backend.runtime.large_models.loader import TorchTransport

        probes = _RoomyProbes()
        manager = LargeModelManager(ResidencyArbiter(probes), limits_store=MemoryLimitsStore(), tables=_flat_tables(), probes=probes, transport_factory=lambda _device: TorchTransport("cpu"), device_class=lambda _device: "test")
        large_model.register_specs(manager)
        return manager

    def _reference(self, base_state: dict[str, object]) -> object:
        """The bf16 tiny transformer from `base_state`, the LoRA attached and filled from the file (cast to bf16), scale 1.1."""
        import torch
        from diffusers import Flux2Transformer2DModel
        from safetensors.torch import load_file

        model = Flux2Transformer2DModel.from_config(_tiny_config()).to(torch.bfloat16)
        model.load_state_dict(base_state, strict=True)
        lora.attach_lora(model, str(self.lora), compute_dtype=torch.bfloat16)
        converted: dict[str, object] = {}
        for key, value in load_file(str(self.lora)).items():
            converted.update({name: tensor.to(torch.bfloat16) for name, tensor in lora.convert_lora_tensor(key, value).items()})
        result = model.load_state_dict(converted, strict=False)
        self.assertEqual(result.unexpected_keys, [])
        lora.set_lora_scale(model, 1.1)
        return model.eval()

    def _bf16_state(self) -> dict[str, object]:
        from safetensors.torch import load_file

        return dict(load_file(str(Path(self.paths["transformer_path"]) / "diffusion_pytorch_model.safetensors")))

    def _run(self, normalized: dict[str, object], reference: object, label: str) -> None:
        import torch

        from modules.ai_backend.runtime.large_models.tiers import RamStep, Steps, VramStep

        options = large_model.pipeline_options(normalized, guidance=False)
        inputs = _transformer_inputs(torch.bfloat16)
        with torch.no_grad():
            expected = reference(**inputs)[0]  # type: ignore[operator]
        shape = large_model.request_shape(128, 128, with_reference=False, max_sequence_length=64, steps=1)
        manager = self._manager()
        for steps in (Steps(VramStep.MAX, RamStep.KEEP), Steps(VramStep.MIN, RamStep.KEEP), Steps(VramStep.MIN, RamStep.MIN)):
            with self.subTest(transformer=label, steps=steps.label):
                with manager.acquire("flux2_klein", options, shape, device="cuda:0", format=large_model.weight_format_of(options), steps=steps) as session:
                    self.assertTrue(session.key.endswith(f"|lora={self.lora}"))
                    session.load()
                    session.transition(None, large_model.PHASE_DENOISE)

                    def denoise(ctx: object) -> object:
                        transformer = ctx.module(large_model.TRANSFORMER)  # type: ignore[attr-defined]
                        lora.set_lora_scale(transformer, 1.1)
                        with torch.no_grad():
                            return transformer(**inputs)[0]

                    produced = session.run_phase(large_model.PHASE_DENOISE, denoise)
                    handle = next(iter(manager._handles.values()))
                    handle.ledger.assert_single_copy()
                    lora_units = {ref.block for ref, entries in handle.components["transformer"].units.items() for entry in entries if ".lora_" in entry.state_key}
                    self.assertIn("transformer_blocks.0", lora_units, "a block's LoRA moves with its block")
                    self.assertIn(None, lora_units, "the embedders' LoRA is a non-block unit")
                self.assertTrue(torch.equal(produced, expected), f"max abs diff {(produced.float() - expected.float()).abs().max().item()}")  # type: ignore[attr-defined]
                manager.unload()

    def test_bf16_transformer_with_lora(self) -> None:
        self._run(svc.normalize_flux2_klein_params(self.params(lora_path=str(self.lora), lora_scale=1.1)), self._reference(self._bf16_state()), "bf16")

    def test_gguf_transformer_with_lora(self) -> None:
        formats = [{"id": "bf16", "path": self.paths["transformer_path"]}, {"id": "q8_0", "path": str(self.gguf)}]
        normalized = svc.normalize_flux2_klein_params(self.params(transformer_path=str(self.gguf), transformer_format="q8_0", transformer_formats=formats, lora_path=str(self.lora), lora_scale=1.1))
        self._run(normalized, self._reference(self.gguf_reference), "gguf")

    def test_the_gguf_layers_keep_their_lora_children(self) -> None:
        import torch

        from modules.ai_backend.runtime.gguf_layers import GgufLinear

        formats = [{"id": "bf16", "path": self.paths["transformer_path"]}, {"id": "q8_0", "path": str(self.gguf)}]
        normalized = svc.normalize_flux2_klein_params(self.params(transformer_path=str(self.gguf), transformer_format="q8_0", transformer_formats=formats, lora_path=str(self.lora), lora_scale=1.1))
        model = large_model.pipeline_spec("bfloat16").component("transformer").build_meta(large_model.pipeline_options(normalized, guidance=False), "q8_0")  # type: ignore[misc]
        to_q = model.transformer_blocks[0].attn.to_q
        self.assertIsInstance(to_q, GgufLinear)
        self.assertEqual(to_q.lora_A.weight.dtype, torch.bfloat16)
        self.assertTrue(to_q.lora_A.weight.is_meta)


if __name__ == "__main__":
    unittest.main()
