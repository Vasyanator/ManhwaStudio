"""
File: modules/ai_backend/inpaint/test_flux_fill.py

Purpose:
Unit tests for the Flux Fill parameter normalization and for the ROCm mmap->GPU
staging seam of the pipeline placement.

Main responsibilities:
- verify mode validation and numeric clamping of the generation params;
- verify `require_paths` refuses a relative path, a non-GGUF file and missing
  files, and that a run refuses them before any lease, never reaching a download
  (this backend has no download path left);
- verify the plain placement path moves the pipeline inside the staging patch;
- verify the CPU-offload path re-homes the safetensors components in anonymous
  host memory (staged move to the GPU, then back) before accelerate installs its
  lazy offload hooks, and leaves the GGUF transformer alone;
- verify the re-homing pass skips components that are absent, already on the GPU,
  or no longer file-backed (an fp16 run casts them into anonymous memory), and
  that it frees the allocator cache between components;
- verify a failed move degrades to a warning instead of a failed load;
- verify the GGUF transformer loads from the vendored config directory with
  `local_files_only=True`, so diffusers never contacts the gated Hub repo, and that
  a missing vendored config is an explicit error before any load;
- verify unloading and swapping quants drop the pipeline and report it;

Notes:
- Fake `torch` and `diffusers` modules are injected into `sys.modules`, so the
  tests need neither package, nor the FLUX weights, nor a GPU.
- Whether the staging patch does anything on the current host is
  `rocm_mmap_transfer`'s own contract (covered by `test_rocm_mmap_transfer.py`).
  What is pinned here is only how the service drives it.
"""

from __future__ import annotations

import json
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch

from modules.ai_backend.inpaint import flux_fill as svc
from modules.ai_backend.runtime.model_manager import SmallModelManager


#: Fictional model locations, for the tests that never open them.
GGUF = "/m/flux/flux1-fill-dev-Q8_0.gguf"
COMPONENTS = "/m/flux/components"
#: What `_components_present` requires under `components_dir`.
COMPONENT_FILES = (
    "model_index.json",
    "vae/diffusion_pytorch_model.safetensors",
    "text_encoder/model.safetensors",
    "text_encoder_2/model-00001-of-00002.safetensors",
    "tokenizer_2/spiece.model",
)


class NormalizeFluxFillParamsTests(unittest.TestCase):
    def test_unknown_mode_raises(self) -> None:
        with self.assertRaises(ValueError):
            svc.normalize_flux_fill_params({"mode": "bogus"})

    def test_object_removal_gets_default_prompt(self) -> None:
        out = svc.normalize_flux_fill_params({"mode": "object_removal"})
        self.assertEqual(out["prompt"], svc.OBJECT_REMOVAL_PROMPT)

    def test_quant_is_not_a_parameter(self) -> None:
        # The silent Q8_0 fallback lived here; the model file is now the request's
        # `gguf_path`, so a stale `quant` selects nothing.
        out = svc.normalize_flux_fill_params({"mode": "inpaint", "quant": "Q9_K_XXL"})
        self.assertNotIn("quant", out)

    def test_numeric_clamping(self) -> None:
        out = svc.normalize_flux_fill_params(
            {"mode": "inpaint", "steps": 9999, "guidance": -5.0, "max_seq": 4096}
        )
        self.assertEqual(out["steps"], 100)
        self.assertAlmostEqual(out["guidance"], 0.0)
        self.assertEqual(out["max_seq"], 512)


class _PatchRecorder:
    """Recording stand-in for `rocm_mmap_transfer.patched_module_to`.

    The instance is both the factory and the context manager, so `depth` can be
    sampled from inside a faked `.to()` to prove the move happened while the
    staging patch was installed.
    """

    def __init__(self) -> None:
        self.depth = 0
        self.enters = 0
        self.exits = 0

    def __call__(self) -> "_PatchRecorder":
        return self

    def __enter__(self) -> "_PatchRecorder":
        self.depth += 1
        self.enters += 1
        return self

    def __exit__(self, *exc_info: object) -> bool:
        self.depth -= 1
        self.exits += 1
        return False


class _FakeDevice:
    """Stand-in for the `torch.device` returned by `_select_discrete_device`."""

    type = "cuda"

    def __str__(self) -> str:
        return "cuda:0"


class _FakeTensor:
    """Minimal parameter stand-in for `_largest_cpu_tensor`'s probe."""

    def __init__(self, ptr: int, nbytes: int, device_type: str = "cpu") -> None:
        self.device = types.SimpleNamespace(type=device_type)
        self._ptr = ptr
        self._nbytes = nbytes

    def numel(self) -> int:
        return self._nbytes

    def element_size(self) -> int:
        return 1

    def data_ptr(self) -> int:
        return self._ptr


def _install_fake_torch(
    recorder: _PatchRecorder, events: list[tuple] | None = None
) -> types.ModuleType:
    """Inject a `torch` module whose `nn.Module` records every `.to()` call.

    The fake deliberately has no `cuda` attribute, so `_clear_torch_cache` cannot
    initialize a real accelerator context. `events`, when given, receives an
    ordered `("to", name, target, patch_depth)` entry per move so a test can
    check the interleaving with other recorded steps.
    """

    class Module:
        def __init__(
            self,
            name: str = "component",
            *,
            ptr: int = 0,
            nbytes: int = 4 << 20,
            device_type: str = "cpu",
        ) -> None:
            # (target, staging patch depth at the time of the move).
            self.moves: list[tuple[object, int]] = []
            self.name = name
            self._tensors = [_FakeTensor(ptr, nbytes, device_type)] if nbytes else []

        def parameters(self) -> list[_FakeTensor]:
            return list(self._tensors)

        def buffers(self) -> list[_FakeTensor]:
            return []

        def to(self, target: object) -> "Module":
            self.moves.append((target, recorder.depth))
            if events is not None:
                events.append(("to", self.name, target, recorder.depth))
            return self

    nn = types.ModuleType("torch.nn")
    nn.Module = Module
    fake_torch = types.ModuleType("torch")
    fake_torch.nn = nn
    fake_torch.bfloat16 = object()
    fake_torch.float16 = object()
    fake_torch.backends = types.SimpleNamespace(cudnn=types.SimpleNamespace(benchmark=True))
    return fake_torch


# Distinct fake addresses so a test can declare exactly which component is still
# backed by the safetensors mapping.
_COMPONENT_PTRS = {"vae": 0x1000, "text_encoder": 0x2000, "text_encoder_2": 0x3000}


class MaterializeComponentsForOffloadTests(unittest.TestCase):
    """Cover the pre-offload re-homing pass in isolation."""

    def setUp(self) -> None:
        self.recorder = _PatchRecorder()
        self.events: list[tuple] = []
        self.torch = _install_fake_torch(self.recorder, self.events)
        modules_patch = patch.dict(sys.modules, {"torch": self.torch, "torch.nn": self.torch.nn})
        modules_patch.start()
        self.addCleanup(modules_patch.stop)

        staging_patch = patch.object(svc, "patched_module_to", self.recorder)
        staging_patch.start()
        self.addCleanup(staging_patch.stop)

        # Every component starts out file-backed; individual tests narrow this.
        self.file_backed_ptrs = set(_COMPONENT_PTRS.values())
        file_backed_patch = patch.object(
            svc, "tensor_needs_staging", lambda tensor: tensor.data_ptr() in self.file_backed_ptrs
        )
        file_backed_patch.start()
        self.addCleanup(file_backed_patch.stop)

        events = self.events
        clear_patch = patch.object(
            svc, "_clear_torch_cache", lambda: events.append(("clear",))
        )
        clear_patch.start()
        self.addCleanup(clear_patch.stop)

        module_cls = self.torch.nn.Module
        self.pipe = types.SimpleNamespace(
            vae=module_cls("vae", ptr=_COMPONENT_PTRS["vae"]),
            text_encoder=module_cls("text_encoder", ptr=_COMPONENT_PTRS["text_encoder"]),
            text_encoder_2=module_cls("text_encoder_2", ptr=_COMPONENT_PTRS["text_encoder_2"]),
            # The GGUF transformer is already in anonymous memory and must not be
            # round-tripped through the GPU.
            transformer=module_cls("transformer", ptr=0x4000),
        )
        self.device = _FakeDevice()

    def test_noop_when_staging_not_required(self) -> None:
        with patch.object(svc, "mmap_staging_required", return_value=False):
            svc._materialize_components_for_offload(self.pipe, self.device)

        for name in ("vae", "text_encoder", "text_encoder_2", "transformer"):
            self.assertEqual(getattr(self.pipe, name).moves, [], name)
        self.assertEqual(self.recorder.enters, 0)
        self.assertEqual(self.events, [])

    def test_components_round_trip_through_the_gpu(self) -> None:
        with patch.object(svc, "mmap_staging_required", return_value=True):
            svc._materialize_components_for_offload(self.pipe, self.device)

        for name in svc._MMAP_BACKED_COMPONENTS:
            with self.subTest(component=name):
                moves = getattr(self.pipe, name).moves
                # Staged move onto the GPU (patch depth 1), then back to the CPU
                # outside the patch, which is what allocates anonymous memory.
                self.assertEqual(moves, [(self.device, 1), ("cpu", 0)])
        self.assertEqual(self.pipe.transformer.moves, [])
        self.assertEqual(self.recorder.depth, 0)
        self.assertEqual(self.recorder.enters, len(svc._MMAP_BACKED_COMPONENTS))

    def test_allocator_cache_is_freed_between_components(self) -> None:
        with patch.object(svc, "mmap_staging_required", return_value=True):
            svc._materialize_components_for_offload(self.pipe, self.device)

        # A ~9 GiB T5 cannot be served out of the small blocks the VAE left
        # behind, so each component's device memory must be released before the
        # next one is staged.
        self.assertEqual(
            self.events,
            [
                ("to", "vae", self.device, 1),
                ("to", "vae", "cpu", 0),
                ("clear",),
                ("to", "text_encoder", self.device, 1),
                ("to", "text_encoder", "cpu", 0),
                ("clear",),
                ("to", "text_encoder_2", self.device, 1),
                ("to", "text_encoder_2", "cpu", 0),
                ("clear",),
                ("clear",),
            ],
        )

    def test_components_that_are_not_file_backed_are_skipped(self) -> None:
        # What an fp16 run looks like: the host-side cast off the BF16 checkpoint
        # already materialized every tensor in anonymous memory.
        self.file_backed_ptrs = set()

        with patch.object(svc, "mmap_staging_required", return_value=True):
            svc._materialize_components_for_offload(self.pipe, self.device)

        for name in svc._MMAP_BACKED_COMPONENTS:
            self.assertEqual(getattr(self.pipe, name).moves, [], name)
        self.assertEqual(self.recorder.enters, 0)
        self.assertEqual(self.events, [("clear",)])

    def test_component_already_on_the_gpu_is_skipped(self) -> None:
        module_cls = self.torch.nn.Module
        self.pipe.vae = module_cls(
            "vae", ptr=_COMPONENT_PTRS["vae"], device_type="cuda"
        )

        with patch.object(svc, "mmap_staging_required", return_value=True):
            svc._materialize_components_for_offload(self.pipe, self.device)

        self.assertEqual(self.pipe.vae.moves, [])
        self.assertEqual(len(self.pipe.text_encoder.moves), 2)

    def test_absent_component_is_skipped(self) -> None:
        del self.pipe.text_encoder

        with patch.object(svc, "mmap_staging_required", return_value=True):
            svc._materialize_components_for_offload(self.pipe, self.device)

        self.assertEqual(len(self.pipe.vae.moves), 2)
        self.assertEqual(len(self.pipe.text_encoder_2.moves), 2)

    def test_failed_move_does_not_fail_the_load(self) -> None:
        def explode(_target: object) -> None:
            raise RuntimeError("HIP out of memory")

        self.pipe.vae.to = explode

        with patch.object(svc, "mmap_staging_required", return_value=True):
            with self.assertLogs(svc.log, level="WARNING") as captured:
                svc._materialize_components_for_offload(self.pipe, self.device)

        self.assertIn("vae", captured.output[0])
        # The pass stops at the first failure; the remaining components keep
        # their file mapping and are moved lazily by accelerate as before.
        self.assertEqual(self.pipe.text_encoder.moves, [])
        self.assertEqual(self.recorder.depth, 0)


class ComponentFileBackingTests(unittest.TestCase):
    """Cover the probe that decides whether a component is worth re-homing."""

    def setUp(self) -> None:
        self.recorder = _PatchRecorder()
        self.torch = _install_fake_torch(self.recorder)
        modules_patch = patch.dict(sys.modules, {"torch": self.torch, "torch.nn": self.torch.nn})
        modules_patch.start()
        self.addCleanup(modules_patch.stop)

    def test_largest_cpu_tensor_ignores_device_tensors(self) -> None:
        module = self.torch.nn.Module("m", ptr=0x10, device_type="cuda")
        self.assertIsNone(svc._largest_cpu_tensor(module))

    def test_module_without_tensors_is_not_file_backed(self) -> None:
        module = self.torch.nn.Module("m", nbytes=0)
        with patch.object(svc, "tensor_needs_staging", side_effect=AssertionError):
            self.assertFalse(svc._component_is_file_backed(module))

    def test_probe_uses_the_largest_cpu_tensor(self) -> None:
        module = self.torch.nn.Module("m")
        module._tensors = [
            _FakeTensor(0x10, 1 << 10),
            _FakeTensor(0x20, 1 << 24),
            _FakeTensor(0x30, 1 << 20),
        ]
        seen: list[int] = []

        def probe(tensor: _FakeTensor) -> bool:
            seen.append(tensor.data_ptr())
            return True

        with patch.object(svc, "tensor_needs_staging", probe):
            self.assertTrue(svc._component_is_file_backed(module))
        self.assertEqual(seen, [0x20])


class PipelinePlacementTests(unittest.TestCase):
    """Cover which placement path `_ensure_pipeline_locked` takes."""

    def setUp(self) -> None:
        self.recorder = _PatchRecorder()
        self.torch = _install_fake_torch(self.recorder)
        recorder = self.recorder
        module_cls = self.torch.nn.Module

        class FakePipe:
            def __init__(self) -> None:
                self.vae = module_cls("vae", ptr=_COMPONENT_PTRS["vae"])
                self.text_encoder = module_cls(
                    "text_encoder", ptr=_COMPONENT_PTRS["text_encoder"]
                )
                self.text_encoder_2 = module_cls(
                    "text_encoder_2", ptr=_COMPONENT_PTRS["text_encoder_2"]
                )
                self.transformer = module_cls("transformer", ptr=0x4000)
                self.moves: list[tuple[object, int]] = []
                self.offload_devices: list[str] = []

            def to(self, device: object) -> "FakePipe":
                self.moves.append((device, recorder.depth))
                return self

            def set_progress_bar_config(self, **_kwargs: object) -> None:
                pass

            def enable_model_cpu_offload(self, device: str) -> None:
                self.offload_devices.append(device)

        self.pipes: list[FakePipe] = []
        pipes = self.pipes
        self.single_file_calls: list[tuple[tuple[object, ...], dict[str, object]]] = []
        single_file_calls = self.single_file_calls

        class FluxFillPipeline:
            @staticmethod
            def from_pretrained(*_args: object, **_kwargs: object) -> FakePipe:
                pipe = FakePipe()
                pipes.append(pipe)
                return pipe

        class FluxTransformer2DModel:
            @staticmethod
            def from_single_file(*args: object, **kwargs: object) -> object:
                single_file_calls.append((args, kwargs))
                return object()

        diffusers = types.ModuleType("diffusers")
        diffusers.FluxFillPipeline = FluxFillPipeline
        diffusers.FluxTransformer2DModel = FluxTransformer2DModel
        diffusers.GGUFQuantizationConfig = lambda **_kwargs: object()

        modules_patch = patch.dict(
            sys.modules,
            {"torch": self.torch, "torch.nn": self.torch.nn, "diffusers": diffusers},
        )
        modules_patch.start()
        self.addCleanup(modules_patch.stop)

        for name, replacement in (
            ("patched_module_to", self.recorder),
            ("_is_nonempty_file", lambda _path: True),
            ("_components_present", lambda _components_dir: True),
            ("_select_discrete_device", _FakeDevice),
            ("_apply_miopen_fast", lambda: None),
            (
                "tensor_needs_staging",
                lambda tensor: tensor.data_ptr() in set(_COMPONENT_PTRS.values()),
            ),
        ):
            attr_patch = patch.object(svc, name, replacement)
            attr_patch.start()
            self.addCleanup(attr_patch.stop)

        self.service = svc.FluxFillInpaintService(SmallModelManager())

    def _build(self, model_key: str = "flux_fill:test", *, gguf: str = GGUF, **overrides: object):
        params: dict[str, object] = {"mode": "inpaint"}
        params.update(overrides)
        normalized = svc.normalize_flux_fill_params(params)
        return self.service._ensure_pipeline_locked(normalized, gguf, COMPONENTS, model_key)

    def test_plain_placement_moves_pipeline_inside_staging_patch(self) -> None:
        pipe = self._build(cpu_offload=False)

        self.assertEqual([depth for _dev, depth in pipe.moves], [1])
        self.assertEqual(pipe.offload_devices, [])
        self.assertEqual(self.recorder.depth, 0)

    def test_offload_placement_rehomes_components_first(self) -> None:
        with patch.object(svc, "mmap_staging_required", return_value=True):
            pipe = self._build(cpu_offload=True)

        # The pipeline itself is never moved wholesale in the offload path.
        self.assertEqual(pipe.moves, [])
        self.assertEqual(pipe.offload_devices, ["cuda:0"])
        self.assertEqual(len(pipe.vae.moves), 2)
        self.assertEqual(pipe.transformer.moves, [])

    def test_cached_pipeline_is_reused(self) -> None:
        first = self._build()
        second = self._build()

        self.assertIs(first, second)
        self.assertEqual(len(self.pipes), 1)

    def test_quant_swap_rebuilds_and_reports_the_previous_key(self) -> None:
        self._build("flux_fill:Q8_0")
        with patch.object(self.service._model_manager, "mark_unloaded") as unloaded:
            second = self._build("flux_fill:Q4_0")

        unloaded.assert_called_once_with("flux_fill:Q8_0")
        self.assertEqual(len(self.pipes), 2)
        self.assertIs(second, self.pipes[1])
        self.assertEqual(self.service._active_key, "flux_fill:Q4_0")

    def test_transformer_loads_from_the_vendored_config_without_the_hub(self) -> None:
        self._build()

        self.assertEqual(len(self.single_file_calls), 1)
        args, kwargs = self.single_file_calls[0]
        self.assertEqual(args, (GGUF,))
        self.assertIs(kwargs["local_files_only"], True)
        config = kwargs["config"]
        # diffusers takes only a `str`, and any other type or a directory that does
        # not exist would not be the local-config path of `from_single_file`.
        self.assertIsInstance(config, str)
        self.assertTrue((Path(config) / "config.json").is_file())
        self.assertEqual(Path(config).parent, Path(svc.__file__).resolve().parent)

    def test_a_missing_vendored_config_refuses_the_load(self) -> None:
        with tempfile.TemporaryDirectory() as empty:
            with patch.object(svc, "_TRANSFORMER_CONFIG_DIR", Path(empty)):
                with self.assertRaisesRegex(FileNotFoundError, "config.json"):
                    self._build()

        self.assertEqual(self.single_file_calls, [])
        self.assertEqual(self.pipes, [])


class VendoredTransformerConfigTests(unittest.TestCase):
    """The vendored file must describe the Fill model, not plain FLUX.1."""

    def test_config_is_the_fill_transformer(self) -> None:
        path = svc._TRANSFORMER_CONFIG_DIR / "config.json"
        config = json.loads(path.read_text(encoding="utf-8"))

        self.assertEqual(config["_class_name"], "FluxTransformer2DModel")
        # 64 latent + 256 mask + 64 masked-image channels; the plain model has 64.
        self.assertEqual(config["in_channels"], 384)
        self.assertEqual(config["out_channels"], 64)


class RequirePathsTests(unittest.TestCase):
    """A location that does not hold the model is refused; nothing can fetch it."""

    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.gguf = self.root / "flux1-fill-dev-Q8_0.gguf"
        self.gguf.write_bytes(b"GGUF")
        self.components = self.root / "components"
        for relative in COMPONENT_FILES:
            path = self.components / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"x")

    def _call(self, gguf: object = None, components: object = None) -> tuple[str, str]:
        return svc.require_paths(
            os.fspath(self.gguf) if gguf is None else gguf,
            os.fspath(self.components) if components is None else components,
        )

    def test_a_complete_model_passes_unchanged(self) -> None:
        self.assertEqual(self._call(), (os.fspath(self.gguf), os.fspath(self.components)))

    def test_any_quant_on_disk_is_accepted(self) -> None:
        # The quant list is the Rust catalog's: the backend judges the file, not its name.
        other = self.root / "flux1-fill-dev-Q9_K_XXL.gguf"
        other.write_bytes(b"GGUF")
        self.assertEqual(self._call(os.fspath(other))[0], os.fspath(other))

    def test_a_relative_path_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "gguf_path"):
            self._call("flux1-fill-dev-Q8_0.gguf")
        with self.assertRaisesRegex(ValueError, "components_dir"):
            self._call(components="components")

    def test_an_empty_path_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "gguf_path"):
            self._call("  ")

    def test_a_file_that_is_no_gguf_is_refused(self) -> None:
        other = self.root / "model.safetensors"
        other.write_bytes(b"x")
        with self.assertRaisesRegex(ValueError, "GGUF"):
            self._call(os.fspath(other))

    def test_an_unknown_path_is_refused_naming_it(self) -> None:
        missing = os.fspath(self.root / "flux1-fill-dev-Q4_0.gguf")
        with self.assertRaisesRegex(FileNotFoundError, "Q4_0"):
            self._call(missing)

    def test_an_empty_gguf_is_not_downloaded(self) -> None:
        self.gguf.write_bytes(b"")
        with self.assertRaises(FileNotFoundError):
            self._call()

    def test_an_incomplete_components_dir_is_refused_naming_it(self) -> None:
        for relative in COMPONENT_FILES:
            with self.subTest(relative=relative):
                path = self.components / relative
                path.unlink()
                with self.assertRaisesRegex(FileNotFoundError, "components"):
                    self._call()
                path.write_bytes(b"x")

    def test_a_run_refuses_a_missing_model_before_any_lease(self) -> None:
        service = svc.FluxFillInpaintService(SmallModelManager())
        with patch.object(service._model_manager, "begin_model_use") as begin:
            with self.assertRaises(FileNotFoundError):
                service.inpaint_image_bytes(
                    b"not decoded",
                    b"not decoded",
                    gguf_path=os.fspath(self.root / "missing.gguf"),
                    components_dir=os.fspath(self.components),
                    params={"mode": "inpaint"},
                )
        begin.assert_not_called()


class HealthTests(unittest.TestCase):
    def test_health_reports_no_disk_state(self) -> None:
        # Whether a model is on disk is the Rust catalog's question.
        health = svc.FluxFillInpaintService(SmallModelManager()).health()
        self.assertEqual(set(health), {"ready", "model", "device", "active_key", "last_error"})


class UnloadTests(unittest.TestCase):
    def test_unload_drops_the_pipeline_and_reports_it(self) -> None:
        service = svc.FluxFillInpaintService(SmallModelManager())
        service._pipe = object()
        service._active_key = "flux_fill:Q8_0"

        with patch.object(service._model_manager, "mark_unloaded") as unloaded:
            self.assertTrue(service.unload())

        unloaded.assert_called_once_with("flux_fill:Q8_0")
        self.assertIsNone(service._pipe)
        self.assertIsNone(service._active_key)

    def test_unload_without_a_pipeline_is_a_noop(self) -> None:
        service = svc.FluxFillInpaintService(SmallModelManager())
        self.assertFalse(service.unload())

    def test_unload_key_refuses_a_foreign_key(self) -> None:
        service = svc.FluxFillInpaintService(SmallModelManager())
        service._pipe = object()
        service._active_key = "flux_fill:Q8_0"

        self.assertFalse(service._unload_key("flux_fill:Q4_0"))
        self.assertIsNotNone(service._pipe)


if __name__ == "__main__":
    unittest.main()
