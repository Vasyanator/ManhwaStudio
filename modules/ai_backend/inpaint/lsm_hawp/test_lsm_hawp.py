"""
File: modules/ai_backend/inpaint/lsm_hawp/test_lsm_hawp.py

Purpose:
Tests of the vendored LSM-HAWP detector and its loader on random weights, on
the CPU (no checkpoint, no network, no GPU).

Main responsibilities:
- a 512x512 forward answers the documented shapes, dtypes and value ranges;
- the `.pth` round trip through `read_pth_state_dict` (`torch.load` with
  `weights_only=True`) and `build_detector` reproduces the source detector;
- the two explicit empty answers (no junction; one junction, so no line)
  instead of an exception;
- refusals: pickled objects, no `model` entry, missing / unexpected keys, a
  wrong input dtype or shape, training mode, a missing file;
- placement: the detector is built and loaded on the CPU and reaches its
  device only through `runtime.rocm_mmap_transfer.move_module_to`, never a
  bare `Module.to` (`recorded_seam_placements`, also used by the ZITS and
  ZITS++ tests).
"""

from __future__ import annotations

import contextlib
import tempfile
import types
import unittest
from collections.abc import Iterator
from pathlib import Path
from typing import Any
from unittest import mock

import torch

from modules.ai_backend.inpaint.lsm_hawp import detector as detector_module
from modules.ai_backend.inpaint.lsm_hawp import loader as loader_module
from modules.ai_backend.inpaint.lsm_hawp import model_config
from modules.ai_backend.inpaint.lsm_hawp.detector import WireframeDetector
from modules.ai_backend.inpaint.lsm_hawp.loader import build_detector, read_pth_state_dict

_SIZE = model_config.INPUT_SIZE


# A device the placement tests name: never touched, because the recorder below
# moves nothing, so the tests run on a CPU-only machine.
GPU_TARGET = "cuda:1"


@contextlib.contextmanager
def recorded_seam_placements(*seam_owners: types.ModuleType) -> Iterator[list[tuple[torch.nn.Module, Any, Any]]]:
    """Replace `move_module_to` in every module of `seam_owners` with a recorder and forbid `nn.Module.to`.

    Yields the list of `(module, device, dtype)` calls. The recorder moves
    nothing, and any `Module.to` call inside the block raises `AssertionError`:
    that catches both a bare placement and a network constructed on its target
    device, the two ways around the ROCm weight-transfer seam.
    """
    calls: list[tuple[torch.nn.Module, Any, Any]] = []

    def record(module: torch.nn.Module, device: Any, dtype: Any = None) -> torch.nn.Module:
        calls.append((module, device, dtype))
        return module

    def refuse(module: torch.nn.Module, *args: Any, **kwargs: Any) -> torch.nn.Module:
        raise AssertionError(
            f"bare {type(module).__name__}.to(*{args}, **{kwargs}): weights must reach a device "
            "only through runtime.rocm_mmap_transfer.move_module_to"
        )

    with contextlib.ExitStack() as stack:
        stack.enter_context(mock.patch.object(torch.nn.Module, "to", refuse))
        for owner in seam_owners:
            stack.enter_context(mock.patch.object(owner, "move_module_to", record))
        yield calls


class _NotAWeight:
    """A picklable object `torch.load(weights_only=True)` must refuse."""


def _random_detector(seed: int) -> WireframeDetector:
    """A detector with seeded random weights and randomized BatchNorm statistics, in eval mode."""
    torch.manual_seed(seed)
    detector = WireframeDetector()
    with torch.no_grad():
        for module in detector.modules():
            if isinstance(module, torch.nn.BatchNorm2d):
                module.running_mean.uniform_(-0.1, 0.1)
                module.running_var.uniform_(0.5, 1.5)
    detector.eval()
    return detector


def _normalized_image(seed: int) -> torch.Tensor:
    """A (1, 3, 512, 512) random image in 0..255, normalized with the LCNN statistics."""
    generator = torch.Generator().manual_seed(seed)
    image = torch.rand((1, 3, _SIZE, _SIZE), generator=generator) * 255.0
    mean = torch.tensor(model_config.LCNN_MEAN).reshape(1, 3, 1, 1)
    std = torch.tensor(model_config.LCNN_STD).reshape(1, 3, 1, 1)
    return (image - mean) / std


def _check_answer(test: unittest.TestCase, answer: dict) -> None:
    """Assert the documented answer shape of `WireframeDetector.forward`."""
    lines = answer["lines_pred"]
    scores = answer["lines_score"]
    juncs = answer["juncs_pred"]
    junc_scores = answer["juncs_score"]
    test.assertIsInstance(answer["num_proposals"], int)
    test.assertEqual(lines.ndim, 2)
    test.assertEqual(lines.shape[1], 4)
    test.assertEqual(scores.shape, (lines.shape[0],))
    test.assertEqual(juncs.shape[1], 2)
    test.assertEqual(junc_scores.shape, (juncs.shape[0],))
    for tensor in (lines, scores, juncs, junc_scores):
        test.assertEqual(tensor.dtype, torch.float32)
    if lines.shape[0]:
        test.assertGreaterEqual(float(lines.min()), 0.0)
        test.assertLessEqual(float(lines.max()), 1.0)
        test.assertGreater(float(scores.min()), 0.05)


class DetectorForwardTests(unittest.TestCase):
    def test_a_512_forward_on_random_weights_answers_the_documented_shapes(self) -> None:
        detector = _random_detector(seed=1)
        answer = detector(_normalized_image(seed=2))
        _check_answer(self, answer)
        self.assertGreaterEqual(answer["num_proposals"], answer["lines_pred"].shape[0])

    def test_no_junction_answers_empty_tensors(self) -> None:
        detector = _random_detector(seed=3)
        # The junction head (4th output group) is the last conv of `heads[3]`: force its
        # "junction" class far below the background class in every stack.
        with torch.no_grad():
            for head in detector.backbone.score:
                final_conv = head.heads[3][2]
                final_conv.weight.zero_()
                final_conv.bias.copy_(torch.tensor([50.0, -50.0]))
        answer = detector(_normalized_image(seed=4))
        self.assertEqual(answer["num_proposals"], 0)
        self.assertEqual(tuple(answer["lines_pred"].shape), (0, 4))
        self.assertEqual(tuple(answer["lines_score"].shape), (0,))
        self.assertEqual(tuple(answer["juncs_pred"].shape), (0, 2))
        self.assertEqual(tuple(answer["juncs_score"].shape), (0,))

    def test_a_single_junction_answers_empty_tensors(self) -> None:
        # One junction is the end of every proposal, so no line joins two junctions:
        # the second empty case (upstream: an exception in `pooling`).
        detector = _random_detector(seed=12)
        one = (torch.tensor([[10.0, 20.0]]), torch.tensor([0.9]))
        with mock.patch.object(detector_module, "get_junctions", return_value=one):
            answer = detector(_normalized_image(seed=13))
        self.assertEqual(answer["num_proposals"], 0)
        self.assertEqual(tuple(answer["lines_pred"].shape), (0, 4))

    def test_the_detector_is_built_on_the_cpu_in_float32(self) -> None:
        detector = WireframeDetector()
        for tensor in list(detector.parameters()) + [detector.tspan]:
            self.assertEqual(tensor.dtype, torch.float32)
            self.assertEqual(tensor.device.type, "cpu")

    def test_input_refusals(self) -> None:
        detector = _random_detector(seed=5)
        image = _normalized_image(seed=6)
        with self.assertRaises(ValueError):
            detector(image.double())
        with self.assertRaises(ValueError):
            detector(image.repeat(2, 1, 1, 1))
        with self.assertRaises(ValueError):
            detector(image[:, :1])
        detector.train()
        with self.assertRaises(ValueError):
            detector(image)


class LoaderTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="ms_lsm_hawp_test_")
        self.dir = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_a_pth_round_trip_reproduces_the_detector(self) -> None:
        source = _random_detector(seed=7)
        path = self.dir / "best_lsm_hawp.pth"
        # The upstream layout: the state dict under "model", next to training bookkeeping.
        torch.save({"model": source.state_dict(), "epoch": 3}, path)

        state = read_pth_state_dict(path)
        self.assertEqual(set(state), set(source.state_dict()))
        loaded = build_detector(state, "cpu")
        self.assertFalse(loaded.training)

        image = _normalized_image(seed=8)
        expected = source(image)
        actual = loaded(image)
        self.assertEqual(actual["num_proposals"], expected["num_proposals"])
        for key in ("lines_pred", "lines_score", "juncs_pred", "juncs_score"):
            torch.testing.assert_close(actual[key], expected[key], rtol=0, atol=0)

    def test_a_half_precision_state_dict_still_runs_in_float32(self) -> None:
        state = {k: (v.half() if v.is_floating_point() else v) for k, v in _random_detector(seed=9).state_dict().items()}
        loaded = build_detector(state, "cpu")
        self.assertTrue(all(p.dtype == torch.float32 for p in loaded.parameters()))

    def test_a_pickled_object_is_refused_naming_the_file(self) -> None:
        path = self.dir / "evil.pth"
        torch.save({"model": {"x": torch.zeros(1)}, "extra": _NotAWeight()}, path)
        with self.assertRaises(ValueError) as caught:
            read_pth_state_dict(path)
        self.assertIn(str(path), str(caught.exception))

    def test_a_checkpoint_without_a_model_entry_is_refused(self) -> None:
        path = self.dir / "flat.pth"
        torch.save(_random_detector(seed=10).state_dict(), path)
        with self.assertRaises(ValueError) as caught:
            read_pth_state_dict(path)
        self.assertIn("'model'", str(caught.exception))

    def test_a_missing_file_is_refused(self) -> None:
        with self.assertRaises(FileNotFoundError):
            read_pth_state_dict(self.dir / "absent.pth")

    def test_missing_and_unexpected_keys_are_refused(self) -> None:
        state = _random_detector(seed=11).state_dict()
        missing = dict(state)
        missing.pop("fc1.weight")
        with self.assertRaises(ValueError) as caught:
            build_detector(missing, "cpu")
        self.assertIn("fc1.weight", str(caught.exception))

        extra = dict(state)
        extra["discriminator.weight"] = torch.zeros(1)
        with self.assertRaises(ValueError) as caught:
            build_detector(extra, "cpu")
        self.assertIn("discriminator.weight", str(caught.exception))


class PlacementTests(unittest.TestCase):
    """`build_detector` places the loaded detector only through the ROCm transfer seam."""

    def test_the_loaded_detector_is_placed_once_through_the_seam(self) -> None:
        state = _random_detector(seed=21).state_dict()
        with recorded_seam_placements(loader_module) as calls:
            detector = build_detector(state, GPU_TARGET)
        self.assertEqual(len(calls), 1)
        module, device, dtype = calls[0]
        self.assertIs(module, detector)
        self.assertEqual((device, dtype), (GPU_TARGET, torch.float32))
        # Built and loaded on the CPU before the placement: every tensor is the given weight.
        for key, value in detector.state_dict().items():
            self.assertEqual(value.device.type, "cpu", key)
            self.assertTrue(torch.equal(value, state[key]), key)
        self.assertFalse(detector.training)

    def test_a_key_mismatch_places_nothing(self) -> None:
        state = dict(_random_detector(seed=22).state_dict())
        state.pop("fc1.weight")
        with recorded_seam_placements(loader_module) as calls, self.assertRaises(ValueError):
            build_detector(state, GPU_TARGET)
        self.assertEqual(calls, [])


if __name__ == "__main__":
    unittest.main()
