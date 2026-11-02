"""
File: modules/ai_backend/ocr/test_manga.py

Purpose:
Unit tests for the MangaOCR PyTorch runtime's model directory and device placement
contracts.

Main responsibilities:
- verify `base_torch` requires `manga_torch_dir` (absent, relative and missing are
  refused before any lease) and that all three `from_pretrained` load that
  directory with `local_files_only=True`, never a repository id; the ONNX variants
  ignore the field;
- verify the CUDA/ROCm placement goes through
  `runtime.rocm_mmap_transfer.move_module_to`
  instead of `Module.cuda()`, because `MangaOcrModel.from_pretrained` requests no
  dtype and therefore hands out mmap-backed weights;
- verify `force_cpu=True` leaves the model on the CPU;
- verify the MPS branch is untouched by the workaround;
- verify `close()` releases every object the runtime holds and leaves it unusable.

Notes:
`ocr.manga` imports `jaconv` at module scope and the runtime imports
`torch`, `manga_ocr` and `transformers` lazily. The tests skip when `jaconv` is
absent and substitute fake modules for the lazy imports, so no weights, GPU or
heavy packages are required.
"""

from __future__ import annotations

import sys
import tempfile
import types
import unittest
from pathlib import Path
from typing import Any
from unittest import mock


def _import_service_module():
    """Import `modules.ai_backend.ocr.manga`, skipping when `jaconv` is absent."""
    try:
        from modules.ai_backend.ocr import manga
    except ImportError as exc:  # pragma: no cover - environment specific
        raise unittest.SkipTest(
            f"modules.ai_backend.ocr.manga is not importable: {exc}"
        ) from exc
    return manga


class _FakeModel:
    """Stand-in for `MangaOcrModel`; records `.to()` and rejects `.cuda()`."""

    def __init__(self) -> None:
        self.to_calls: list[Any] = []

    def to(self, device: Any) -> "_FakeModel":
        self.to_calls.append(device)
        return self

    def cuda(self, *_args: Any, **_kwargs: Any) -> "_FakeModel":
        raise AssertionError(
            "MangaOCR weights are mmap-backed (from_pretrained requests no dtype), "
            "so the host->device move must go through "
            "rocm_mmap_transfer.move_module_to, not Module.cuda()"
        )


def _fake_modules(
    model: _FakeModel, *, cuda: bool, mps: bool, loads: list[tuple[Any, dict[str, Any]]] | None = None
) -> dict[str, Any]:
    """Build the lazy-import substitutes `_TorchMangaOcrRuntime.__init__` needs.

    Every `from_pretrained` call is appended to `loads` as `(source, kwargs)`.
    """
    recorded = loads if loads is not None else []

    def from_pretrained(result: Any):
        def load(source: Any, **kwargs: Any) -> Any:
            recorded.append((source, kwargs))
            return result

        return load

    torch_module = types.ModuleType("torch")
    torch_module.cuda = types.SimpleNamespace(is_available=lambda: cuda)
    torch_module.backends = types.SimpleNamespace(
        mps=types.SimpleNamespace(is_available=lambda: mps)
    )
    # The runtime only forwards the result to `move_module_to`, so representing a
    # device by its spec string keeps the assertions readable.
    torch_module.device = str

    manga_ocr_module = types.ModuleType("manga_ocr")
    ocr_module = types.ModuleType("manga_ocr.ocr")
    ocr_module.MangaOcrModel = types.SimpleNamespace(from_pretrained=from_pretrained(model))
    ocr_module.post_process = lambda text: text
    manga_ocr_module.ocr = ocr_module

    transformers_module = types.ModuleType("transformers")
    transformers_module.AutoTokenizer = types.SimpleNamespace(from_pretrained=from_pretrained(object()))
    transformers_module.ViTImageProcessor = types.SimpleNamespace(from_pretrained=from_pretrained(object()))

    return {
        "torch": torch_module,
        "manga_ocr": manga_ocr_module,
        "manga_ocr.ocr": ocr_module,
        "transformers": transformers_module,
    }


class TorchRuntimePlacementTests(unittest.TestCase):
    """Pin where `_TorchMangaOcrRuntime` puts the model and how it gets there."""

    def _build(
        self, *, force_cpu: bool, cuda: bool, mps: bool
    ) -> tuple[Any, _FakeModel, list[tuple]]:
        service_module = _import_service_module()
        model = _FakeModel()
        moves: list[tuple] = []

        def spy_move(module: Any, device: Any, dtype: Any = None) -> Any:
            moves.append((module, device, dtype))
            return module

        with mock.patch.dict(
            sys.modules, _fake_modules(model, cuda=cuda, mps=mps)
        ), mock.patch.object(service_module, "move_module_to", spy_move):
            runtime = service_module._TorchMangaOcrRuntime(force_cpu=force_cpu, model_dir=Path("/m/manga"))
        return runtime, model, moves

    def test_cuda_move_uses_the_staging_helper(self) -> None:
        _runtime, model, moves = self._build(force_cpu=False, cuda=True, mps=False)
        self.assertEqual(moves, [(model, "cuda", None)])
        self.assertEqual(model.to_calls, [])

    def test_force_cpu_leaves_the_model_untouched(self) -> None:
        _runtime, model, moves = self._build(force_cpu=True, cuda=True, mps=True)
        self.assertEqual(moves, [])
        self.assertEqual(model.to_calls, [])

    def test_mps_branch_bypasses_the_helper(self) -> None:
        _runtime, model, moves = self._build(force_cpu=False, cuda=False, mps=True)
        self.assertEqual(moves, [])
        self.assertEqual(model.to_calls, ["mps"])

    def test_close_releases_every_held_object(self) -> None:
        runtime, _model, _moves = self._build(force_cpu=True, cuda=False, mps=False)

        runtime.close()

        # Anything the runtime keeps a reference to pins the checkpoint in
        # memory, so `close` must drop all of it, not only the model.
        for attribute in ("_model", "_processor", "_tokenizer", "_post_process", "_torch"):
            with self.subTest(attribute=attribute):
                self.assertIsNone(getattr(runtime, attribute))

    def test_closed_runtime_refuses_to_recognize(self) -> None:
        runtime, _model, _moves = self._build(force_cpu=True, cuda=False, mps=False)
        runtime.close()

        class _FakeImage:
            def convert(self, _mode: str) -> "_FakeImage":
                return self

            size = (32, 32)

        # `close` makes the runtime unusable; the failure must surface as the
        # service's own RuntimeError, not as a raw TypeError from `None(...)`.
        with self.assertRaises(RuntimeError):
            runtime.recognize(_FakeImage())


class TorchModelDirectoryTests(unittest.TestCase):
    """`base_torch` loads Rust's download; a missing one is refused, never fetched."""

    def setUp(self) -> None:
        self.manga = _import_service_module()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.manager = mock.Mock()
        device_service = mock.Mock()
        device_service.get_state.return_value = {"selected_device": "cpu"}
        self.service = self.manga.MangaOcrService(self.manager, device_service)

    def test_all_three_loads_read_the_directory_offline(self) -> None:
        loads: list[tuple[Any, dict[str, Any]]] = []
        with mock.patch.dict(sys.modules, _fake_modules(_FakeModel(), cuda=False, mps=False, loads=loads)):
            self.manga._TorchMangaOcrRuntime(force_cpu=True, model_dir=self.root)

        self.assertEqual(loads, [(str(self.root), {"local_files_only": True})] * 3)

    def test_absent_directory_is_refused_naming_the_field(self) -> None:
        for value in (None, "", "   "):
            with self.subTest(value=value):
                with self.assertRaisesRegex(ValueError, "manga_torch_dir"):
                    self.service.recognize_image_bytes(b"image", manga_model="base_torch", manga_torch_dir=value)
        self.manager.begin_model_use.assert_not_called()

    def test_a_pytorch_alias_needs_the_directory_too(self) -> None:
        with self.assertRaisesRegex(ValueError, "manga_torch_dir"):
            self.service.recognize_image_bytes(b"image", manga_model="pytorch")

    def test_a_relative_directory_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "absolute"):
            self.service.recognize_image_bytes(b"image", manga_model="base_torch", manga_torch_dir="MangaOCR-torch/base")
        self.manager.begin_model_use.assert_not_called()

    def test_a_missing_directory_is_not_downloaded(self) -> None:
        missing = self.root / "absent"
        with self.assertRaisesRegex(FileNotFoundError, "not downloaded"):
            self.service.recognize_image_bytes(b"image", manga_model="base_torch", manga_torch_dir=str(missing))
        self.manager.begin_model_use.assert_not_called()

    def test_the_lease_carries_the_directory_to_the_load(self) -> None:
        with mock.patch.object(self.manga, "_require_torch_model_dir", return_value=self.root):
            lease_ctx = self.service._begin_model_use("base_torch", str(self.root))

        self.assertEqual(lease_ctx.torch_model_dir, self.root)

    def test_the_onnx_variants_ignore_the_field(self) -> None:
        lease_ctx = self.service._begin_model_use("base_onnx", None)
        self.assertIsNone(lease_ctx.torch_model_dir)


if __name__ == "__main__":
    unittest.main()
