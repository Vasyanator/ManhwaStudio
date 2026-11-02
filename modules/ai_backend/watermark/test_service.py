"""
File: modules/ai_backend/watermark/test_service.py

Purpose:
Unit tests for `WatermarkRemovalService`: parameter contracts, the refusal of a
model that is not on disk, model residency, the checkpoint integrity gate, the tiling geometry and the detect-pass mask
round trip.

Main responsibilities:
- verify detect/remove parameter normalization, clamping and the refusal to
  silently substitute an unknown model;
- verify the model-key swap reports `mark_unloaded` for the previous key, that
  `unload()` reports true/false correctly and that `_unload_key` refuses a
  foreign key;
- verify the checkpoint magic-byte gate rejects a Google Drive HTML interstitial
  and accepts both legacy-pickle and zip checkpoints;
- verify `_load_state_dict` requests `weights_only=True` explicitly, unwraps
  `state_dict`, strips a `module.` prefix and turns torch's restricted-unpickler
  refusal into an explicit message rather than a blanket `weights_only=False`;
- verify a run refuses a relative `model_dir`, a missing directory, missing code
  and a checkpoint that is not at its exact size, before any lease;
- verify a failed forward is reported as a failed INFERENCE, not a failed load:
  the network stays resident, counted and evictable;
- verify the lease carries the service owner and the checkpoint's file size as
  its residency hint, and an unknown model still fails inside the load scope;
- verify the tiling geometry (tile count, full coverage) and that the
  cosine feather is a partition of unity across an overlap band;
- verify the downscale -> pad -> crop -> upscale mask round trip preserves the
  source resolution and the location of the marked region.

Notes:
- A fake `torch` module is injected into `sys.modules` with `patch.dict` +
  `addCleanup` where torch is needed at all, so the tests need neither torch,
  nor weights, nor a GPU, nor the network. `numpy` and `Pillow` are real (they
  are hard dependencies of the backend and are cheap).
- The model root is redirected into a temporary directory, so no test writes
  into the user's model tree.
"""

from __future__ import annotations

import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch

import numpy as np

from modules.ai_backend.runtime.model_manager import SmallModelManager
from modules.ai_backend.watermark import code_fetch as cf
from modules.ai_backend.watermark import service as svc


# =====================================================================
#  Parameters
# =====================================================================
class NormalizeDetectParamsTests(unittest.TestCase):
    def test_defaults(self) -> None:
        out = svc.normalize_detect_params(None)
        self.assertEqual(
            out,
            {
                "model": svc.DEFAULT_MODEL,
                "downscale_to": svc.DEFAULT_DOWNSCALE,
                "threshold": 0.5,
                "dilate_px": 4,
            },
        )

    def test_downscale_snaps_to_an_allowed_option(self) -> None:
        self.assertEqual(svc.normalize_detect_params({"downscale_to": 768})["downscale_to"], 768)
        self.assertEqual(svc.normalize_detect_params({"downscale_to": 999})["downscale_to"], 512)
        self.assertEqual(svc.normalize_detect_params({"downscale_to": "256"})["downscale_to"], 256)

    def test_numeric_clamping(self) -> None:
        out = svc.normalize_detect_params({"threshold": 9.0, "dilate_px": 5000})
        self.assertAlmostEqual(out["threshold"], 1.0)
        self.assertEqual(out["dilate_px"], 64)

        out = svc.normalize_detect_params({"threshold": -3.0, "dilate_px": -7})
        self.assertAlmostEqual(out["threshold"], 0.0)
        self.assertEqual(out["dilate_px"], 0)

    def test_garbage_falls_back_to_the_documented_defaults(self) -> None:
        out = svc.normalize_detect_params({"threshold": "abc", "dilate_px": None})
        self.assertAlmostEqual(out["threshold"], 0.5)
        self.assertEqual(out["dilate_px"], 4)

    def test_nan_threshold_falls_back_instead_of_clamping(self) -> None:
        out = svc.normalize_detect_params({"threshold": float("nan")})
        self.assertAlmostEqual(out["threshold"], 0.5)

    def test_unknown_model_raises_instead_of_falling_back(self) -> None:
        with self.assertRaises(ValueError):
            svc.normalize_detect_params({"model": "sd15"})

    def test_empty_model_means_the_default(self) -> None:
        self.assertEqual(svc.normalize_detect_params({"model": "  "})["model"], svc.DEFAULT_MODEL)
        self.assertEqual(svc.normalize_detect_params({"model": "SplitNet"})["model"], "splitnet")


class NormalizeRemoveParamsTests(unittest.TestCase):
    def test_defaults(self) -> None:
        out = svc.normalize_remove_params(None)
        self.assertEqual(out["model"], svc.DEFAULT_MODEL)
        self.assertEqual(out["tile"], svc.DEFAULT_TILE)
        self.assertEqual(out["overlap"], svc.DEFAULT_OVERLAP)

    def test_tile_is_snapped_down_onto_the_16_grid(self) -> None:
        # SLBR and SplitNet reject any spatial size that is not a multiple of 16.
        for requested in (129, 200, 511, 1000):
            with self.subTest(tile=requested):
                tile = svc.normalize_remove_params({"tile": requested})["tile"]
                self.assertEqual(tile % 16, 0)
                self.assertLessEqual(tile, requested)
                self.assertGreaterEqual(tile, svc.MIN_TILE)

    def test_tile_is_clamped_to_the_supported_range(self) -> None:
        self.assertEqual(svc.normalize_remove_params({"tile": 1})["tile"], svc.MIN_TILE)
        self.assertEqual(svc.normalize_remove_params({"tile": 99999})["tile"], svc.MAX_TILE)

    def test_overlap_can_never_consume_a_whole_tile(self) -> None:
        out = svc.normalize_remove_params({"tile": 256, "overlap": 9999})
        self.assertEqual(out["overlap"], 128)
        self.assertEqual(svc.normalize_remove_params({"overlap": -5})["overlap"], 0)

    def test_unknown_model_raises(self) -> None:
        with self.assertRaises(ValueError):
            svc.normalize_remove_params({"model": "lama"})


# =====================================================================
#  Checkpoint integrity
# =====================================================================
class CheckpointMagicTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def _write(self, payload: bytes) -> Path:
        path = self.dir / "model_best.pth.tar"
        path.write_bytes(payload)
        return path

    def test_html_interstitial_is_rejected_with_a_pointed_message(self) -> None:
        path = self._write(
            b"<!DOCTYPE html><html><head><title>Google Drive - Virus scan warning</title>"
        )
        with self.assertRaises(RuntimeError) as caught:
            svc._validate_checkpoint_magic(path, "slbr")
        self.assertIn("Google Drive", str(caught.exception))

    def test_bare_html_tag_is_rejected(self) -> None:
        path = self._write(b"<html><body>quota exceeded</body></html>")
        with self.assertRaises(RuntimeError):
            svc._validate_checkpoint_magic(path, "wdnet")

    def test_arbitrary_garbage_is_rejected(self) -> None:
        path = self._write(b"not a checkpoint at all")
        with self.assertRaises(RuntimeError) as caught:
            svc._validate_checkpoint_magic(path, "splitnet")
        self.assertIn("повреждён", str(caught.exception))

    def test_legacy_pickle_checkpoint_is_accepted(self) -> None:
        # torch's legacy (pre-1.6) save is a protocol-2 pickle stream.
        svc._validate_checkpoint_magic(self._write(b"\x80\x02}q\x00."), "slbr")

    def test_zip_checkpoint_is_accepted(self) -> None:
        svc._validate_checkpoint_magic(self._write(b"PK\x03\x04\x00\x00\x00\x00"), "slbr")

    def test_missing_file_is_an_explicit_error(self) -> None:
        with self.assertRaises(RuntimeError):
            svc._validate_checkpoint_magic(self.dir / "absent.pth.tar", "slbr")

    def test_every_checkpoint_is_pinned_by_size(self) -> None:
        self.assertEqual(set(svc.WEIGHTS), set(svc.MODEL_IDS))
        for model_id in svc.WEIGHTS:
            with self.subTest(model=model_id):
                self.assertGreater(svc.checkpoint_size(model_id), 0)
        # The value captured from a real download; the old estimate was 80.4 MB.
        self.assertEqual(svc.checkpoint_size("wdnet"), 84_295_087)

    def test_a_damaged_size_table_refuses_the_run_not_the_import(self) -> None:
        for text in ("{not json", "[1, 2]", "[1, 2, true]", "[1, 2, 0]", '{"slbr": 1}'):
            with self.subTest(text=text):
                table = self.dir / "checkpoint_sizes.json"
                table.write_text(text, encoding="utf-8")
                svc._checkpoint_sizes.cache_clear()
                self.addCleanup(svc._checkpoint_sizes.cache_clear)
                with patch.object(svc, "_SIZES_PATH", table):
                    with self.assertRaisesRegex(RuntimeError, "sizes"):
                        svc.require_weights("slbr", self.dir)


class RequireModelAssetsTests(unittest.TestCase):
    """A model that is not on disk is refused; the backend has no way to fetch it."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        size_patch = patch.object(svc, "checkpoint_size", return_value=4)
        size_patch.start()
        self.addCleanup(size_patch.stop)
        self.weights = self.root / svc.WEIGHTS["slbr"].file_name

    def test_a_relative_or_empty_directory_is_a_value_error(self) -> None:
        for value in ("", "   ", "WatermarkRemoval/slbr"):
            with self.subTest(value=value):
                with self.assertRaises(ValueError):
                    svc.require_model_dir(value)

    def test_a_missing_directory_is_not_downloaded(self) -> None:
        with self.assertRaisesRegex(FileNotFoundError, "not downloaded"):
            svc.require_model_dir(str(self.root / "absent"))

    def test_an_existing_directory_comes_back_as_a_path(self) -> None:
        self.assertEqual(svc.require_model_dir(str(self.root)), self.root)

    def test_a_checkpoint_at_its_exact_size_passes(self) -> None:
        self.weights.write_bytes(b"\x80\x02}.")
        svc.require_weights("slbr", self.root)

    def test_an_absent_checkpoint_is_refused_naming_the_file(self) -> None:
        with self.assertRaisesRegex(FileNotFoundError, svc.WEIGHTS["slbr"].file_name):
            svc.require_weights("slbr", self.root)

    def test_a_checkpoint_at_another_size_is_refused(self) -> None:
        for payload in (b"\x80", b"\x80\x02}.\x00"):
            with self.subTest(size=len(payload)):
                self.weights.write_bytes(payload)
                with self.assertRaisesRegex(FileNotFoundError, "expected 4 bytes"):
                    svc.require_weights("slbr", self.root)

    def test_an_unknown_model_is_a_value_error(self) -> None:
        with self.assertRaises(ValueError):
            svc.require_weights("no-such-model", self.root)

    def test_missing_code_refuses_both_runs_before_any_lease(self) -> None:
        self.weights.write_bytes(b"\x80\x02}.")
        service = svc.WatermarkRemovalService(SmallModelManager(max_loaded_models=1))
        with patch.object(service._model_manager, "begin_model_use") as begin:
            with self.assertRaisesRegex(FileNotFoundError, "not downloaded"):
                service.detect_mask_bytes(b"not decoded", str(self.root))
            with self.assertRaisesRegex(FileNotFoundError, "not downloaded"):
                service.remove_watermark_bytes(b"not decoded", str(self.root))
        begin.assert_not_called()

    def test_both_checks_run_and_the_directory_comes_back(self) -> None:
        with patch.object(cf, "require_model_code") as code, patch.object(svc, "require_weights") as weights:
            result = svc.WatermarkRemovalService.require_model_assets("slbr", str(self.root))
        self.assertEqual(result, self.root)
        code.assert_called_once_with("slbr", self.root)
        weights.assert_called_once_with("slbr", self.root)


# =====================================================================
#  Checkpoint reading (fake torch)
# =====================================================================
def _install_fake_torch(
    load_result: object, calls: list[dict[str, object]] | None = None
) -> types.ModuleType:
    """Inject a `torch` whose `load()` returns (or raises) `load_result`.

    `calls`, when given, records the keyword arguments of every `load()` call.
    """

    def load(_path: object, **kwargs: object) -> object:
        if calls is not None:
            calls.append(dict(kwargs))
        if isinstance(load_result, Exception):
            raise load_result
        return load_result

    module = types.ModuleType("torch")
    module.load = load
    return module


class LoadStateDictTests(unittest.TestCase):
    def _load(
        self,
        payload: object,
        model_id: str = "slbr",
        calls: list[dict[str, object]] | None = None,
    ) -> dict[str, object]:
        fake = _install_fake_torch(payload, calls)
        with patch.dict(sys.modules, {"torch": fake}):
            return svc._load_state_dict(Path("/nowhere/model_best.pth.tar"), model_id)

    def test_weights_only_is_requested_explicitly(self) -> None:
        # Not inherited from the installed torch's default: `weights_only=True`
        # only became the default in torch 2.6, and these checkpoints come from
        # third-party Google Drive links.
        calls: list[dict[str, object]] = []
        self._load({"state_dict": {"w": 1}}, calls=calls)
        self.assertEqual(len(calls), 1)
        self.assertIs(calls[0].get("weights_only"), True)
        self.assertEqual(calls[0].get("map_location"), "cpu")

    def test_state_dict_entry_is_unwrapped(self) -> None:
        out = self._load({"epoch": 40, "state_dict": {"encoder.weight": 1}, "best_acc": 0.9})
        self.assertEqual(out, {"encoder.weight": 1})

    def test_bare_state_dict_is_accepted(self) -> None:
        out = self._load({"inc.weight": 2}, "wdnet")
        self.assertEqual(out, {"inc.weight": 2})

    def test_module_prefix_is_stripped_defensively(self) -> None:
        out = self._load({"state_dict": {"module.encoder.weight": 3, "decoder.bias": 4}})
        self.assertEqual(out, {"encoder.weight": 3, "decoder.bias": 4})

    def test_restricted_unpickler_error_is_explained_not_bypassed(self) -> None:
        error = RuntimeError(
            "Weights only load failed. Re-running `torch.load` with `weights_only=False`"
        )
        with self.assertRaises(RuntimeError) as caught:
            self._load(error)
        message = str(caught.exception)
        self.assertIn("weights_only=True", message)
        self.assertIn("небезопасном режиме", message)

    def test_non_mapping_payload_is_rejected(self) -> None:
        with self.assertRaises(RuntimeError):
            self._load([1, 2, 3])

    def test_non_mapping_state_dict_field_is_rejected(self) -> None:
        with self.assertRaises(RuntimeError):
            self._load({"state_dict": "oops"})


# =====================================================================
#  Residency
# =====================================================================
class _FakeNet:
    """Stand-in for a constructed `nn.Module`: records `eval()` and the device."""

    def __init__(self, model_id: str) -> None:
        self.model_id = model_id
        self.eval_calls = 0
        self.moved_to: list[object] = []
        self.loaded: dict[str, object] | None = None

    def eval(self) -> "_FakeNet":
        self.eval_calls += 1
        return self

    def load_state_dict(self, state_dict: dict[str, object]) -> None:
        self.loaded = state_dict


class ResidencyTests(unittest.TestCase):
    """Cover the lease protocol and the single-resident-model discipline."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

        checkpoint = b"\x80\x02}q\x00."
        # A present checkpoint is one at the pinned size, so each pin is shrunk to the stub.
        size_patch = patch.object(svc, "checkpoint_size", return_value=len(checkpoint))
        size_patch.start()
        self.addCleanup(size_patch.stop)
        for model_id in svc.MODEL_IDS:
            path = self.root / model_id / svc.WEIGHTS[model_id].file_name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(checkpoint)

        self.built: list[_FakeNet] = []
        self.moves: list[tuple[object, object]] = []

        def build_network(model_id: str, _model_dir: Path) -> _FakeNet:
            net = _FakeNet(model_id)
            self.built.append(net)
            return net

        def move_module_to(module: object, device: object) -> object:
            self.moves.append((module, device))
            return module

        for target, name, replacement in (
            (cf, "build_network", build_network),
            (svc, "move_module_to", move_module_to),
            (svc, "_load_state_dict", lambda _path, _model: {"w": 1}),
            (svc, "_clear_torch_cache", lambda: None),
            (svc, "_resolve_selected_backend_device", lambda _fallback: "cpu"),
        ):
            attr_patch = patch.object(target, name, replacement)
            attr_patch.start()
            self.addCleanup(attr_patch.stop)

        self.service = svc.WatermarkRemovalService(SmallModelManager(max_loaded_models=4))

    def test_first_use_loads_evaluates_and_stages_the_weights(self) -> None:
        result = self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net.model_id)

        self.assertEqual(result, "slbr")
        self.assertEqual(len(self.built), 1)
        self.assertEqual(self.built[0].eval_calls, 1)
        self.assertEqual(self.built[0].loaded, {"w": 1})
        self.assertEqual(self.moves, [(self.built[0], "cpu")])
        self.assertEqual(self.service._active_key, "watermark:slbr:cpu")

    def test_repeated_use_reuses_the_resident_network(self) -> None:
        self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)
        self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)
        self.assertEqual(len(self.built), 1)

    def test_model_swap_reports_the_previous_key_as_unloaded(self) -> None:
        self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)

        with patch.object(self.service._model_manager, "mark_unloaded") as unloaded:
            self.service._lease_and_run("wdnet", self.root / "wdnet", lambda net: net)

        unloaded.assert_called_once_with("watermark:slbr:cpu")
        self.assertEqual(self.service._active_key, "watermark:wdnet:cpu")
        self.assertEqual(len(self.built), 2)

    def test_health_reflects_the_resident_model(self) -> None:
        self.assertFalse(self.service.health()["ready"])
        self.service._lease_and_run("splitnet", self.root / "splitnet", lambda net: net)

        health = self.service.health()
        self.assertTrue(health["ready"])
        self.assertEqual(health["model"], "splitnet")
        self.assertEqual(health["device"], "cpu")
        self.assertEqual(health["active_key"], "watermark:splitnet:cpu")
        self.assertIsNone(health["last_error"])

    def test_failure_records_last_error_and_leaves_no_lease_behind(self) -> None:
        def boom(_net: object) -> None:
            raise RuntimeError("forward exploded")

        with self.assertRaises(RuntimeError):
            with self.assertLogs(svc.log, level="ERROR"):
                self.service._lease_and_run("slbr", self.root / "slbr", boom)

        self.assertEqual(self.service.health()["last_error"], "forward exploded")
        # `release()` ran in the `finally` branch, so nothing stays leased.
        self.assertEqual(self.service._model_manager.health()["active_model_count"], 0)

    def test_a_failed_forward_leaves_the_network_resident(self) -> None:
        """A failed INFERENCE is not a failed LOAD.

        `mark_load_failed()` reaches `abort_load`, which clears `resident` and
        drops the entry's unload callback — while `_net` still holds the network
        and its weights still occupy the device. The manager would then
        under-count residency and never be able to evict it again.
        """

        def boom(_net: object) -> None:
            raise RuntimeError("forward exploded")

        with self.assertRaises(RuntimeError):
            with self.assertLogs(svc.log, level="ERROR"):
                self.service._lease_and_run("slbr", self.root / "slbr", boom)

        self.assertIsNotNone(self.service._net)
        health = self.service._model_manager.health()
        self.assertEqual(health["resident_model_count"], 1)
        self.assertEqual(health["active_model_count"], 0)
        self.assertEqual(health["loading_model_count"], 0)

    def test_a_network_left_by_a_failed_forward_is_still_evictable(self) -> None:
        service = svc.WatermarkRemovalService(SmallModelManager(max_loaded_models=1))

        def boom(_net: object) -> None:
            raise RuntimeError("forward exploded")

        with self.assertRaises(RuntimeError):
            with self.assertLogs(svc.log, level="ERROR"):
                service._lease_and_run("slbr", self.root / "slbr", boom)

        # Another domain now needs the single resident slot, so the entry must
        # still carry this service's unload callback.
        lease = service._model_manager.begin_model_use("other_domain:model")
        self.addCleanup(lease.release)

        self.assertTrue(lease.needs_load)
        self.assertIsNone(service._net, "the eviction callback should have dropped the network")

    def test_unload_drops_the_network_and_reports_it(self) -> None:
        self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)

        with patch.object(self.service._model_manager, "mark_unloaded") as unloaded:
            self.assertTrue(self.service.unload())

        unloaded.assert_called_once_with("watermark:slbr:cpu")
        self.assertIsNone(self.service._net)
        self.assertIsNone(self.service._active_key)

    def test_unload_without_a_network_is_a_noop(self) -> None:
        self.assertFalse(self.service.unload())

    def test_unload_key_refuses_a_foreign_key(self) -> None:
        self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)

        self.assertFalse(self.service._unload_key("watermark:wdnet:cpu"))
        self.assertIsNotNone(self.service._net)
        self.assertTrue(self.service._unload_key("watermark:slbr:cpu"))
        self.assertIsNone(self.service._net)

    def test_missing_checkpoint_is_an_explicit_error(self) -> None:
        (self.root / "slbr" / svc.WEIGHTS["slbr"].file_name).unlink()

        with self.assertRaises(FileNotFoundError):
            with self.assertLogs(svc.log, level="ERROR"):
                self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)

    def test_html_interstitial_on_disk_blocks_the_load(self) -> None:
        (self.root / "slbr" / svc.WEIGHTS["slbr"].file_name).write_bytes(b"<!DOCTYPE html>")

        with self.assertRaises(RuntimeError):
            with self.assertLogs(svc.log, level="ERROR"):
                self.service._lease_and_run("slbr", self.root / "slbr", lambda net: net)

# =====================================================================
#  Geometry
# =====================================================================
class TilingGeometryTests(unittest.TestCase):
    def test_single_tile_when_the_area_fits(self) -> None:
        self.assertEqual(svc._plan_tiles(512, 512, 512, 64), [(0, 0)])
        self.assertEqual(svc._axis_offsets(300, 512, 64), [0])

    def test_offsets_are_strided_and_flushed_against_the_far_edge(self) -> None:
        offsets = svc._axis_offsets(1000, 512, 64)
        self.assertEqual(offsets[0], 0)
        self.assertEqual(offsets[-1], 1000 - 512)
        self.assertEqual(offsets, sorted(set(offsets)))

    def test_tile_count_is_the_product_of_the_axis_counts(self) -> None:
        rows = svc._axis_offsets(1300, 512, 64)
        cols = svc._axis_offsets(900, 512, 64)
        self.assertEqual(len(svc._plan_tiles(1300, 900, 512, 64)), len(rows) * len(cols))

    def test_every_pixel_is_covered_by_at_least_one_tile(self) -> None:
        height, width, tile, overlap = 1200, 700, 256, 64
        covered = np.zeros((height, width), dtype=bool)
        for top, left in svc._plan_tiles(height, width, tile, overlap):
            covered[top : top + tile, left : left + tile] = True
        self.assertTrue(covered.all())

    def test_zero_overlap_gives_a_plain_grid(self) -> None:
        self.assertEqual(svc._axis_offsets(1024, 256, 0), [0, 256, 512, 768])


class FeatherWindowTests(unittest.TestCase):
    def test_window_is_flat_outside_the_ramps(self) -> None:
        window = svc._feather_window(256, 64)
        self.assertEqual(window.shape, (256,))
        np.testing.assert_allclose(window[64:192], 1.0, atol=1e-6)

    def test_zero_overlap_is_a_box_window(self) -> None:
        np.testing.assert_allclose(svc._feather_window(128, 0), 1.0)

    def test_adjacent_windows_sum_to_one_across_the_overlap(self) -> None:
        tile, overlap = 256, 64
        window = svc._feather_window(tile, overlap)
        # Two tiles spaced `tile - overlap` apart: the left tile's tail ramp and
        # the right tile's head ramp must form a partition of unity.
        left_tail = window[tile - overlap :]
        right_head = window[:overlap]
        np.testing.assert_allclose(left_tail + right_head, 1.0, atol=1e-6)

    def test_accumulated_weight_is_uniform_in_the_interior(self) -> None:
        tile, overlap, extent = 256, 64, 1024
        window = svc._feather_window(tile, overlap)
        accumulated = np.zeros(extent, dtype=np.float32)
        for offset in svc._axis_offsets(extent, tile, overlap):
            accumulated[offset : offset + tile] += window
        interior = accumulated[tile:-tile]
        np.testing.assert_allclose(interior, 1.0, atol=1e-5)
        # Borders are below 1 by construction, which is exactly why the tiled
        # pass divides by the accumulated weight instead of trusting the window.
        self.assertLess(float(accumulated[0]), 1.0)


class PaddingTests(unittest.TestCase):
    def test_pad_square_multiple_produces_a_square_multiple_of_16(self) -> None:
        image = np.zeros((300, 173, 3), dtype=np.uint8)
        padded, original = svc._pad_square_multiple(image, 16)
        self.assertEqual(original, (300, 173))
        self.assertEqual(padded.shape[0], padded.shape[1])
        self.assertEqual(padded.shape[0] % 16, 0)
        self.assertGreaterEqual(padded.shape[0], 300)

    def test_padding_keeps_the_original_pixels_in_place(self) -> None:
        image = np.arange(4 * 6 * 3, dtype=np.uint8).reshape(4, 6, 3)
        padded, _ = svc._pad_square_multiple(image, 16)
        np.testing.assert_array_equal(padded[:4, :6], image)

    def test_multiple_of_one_still_pads_to_a_square(self) -> None:
        padded, _ = svc._pad_square_multiple(np.zeros((7, 3, 3), dtype=np.uint8), 1)
        self.assertEqual(padded.shape[:2], (7, 7))

    def test_a_target_smaller_than_the_input_is_not_a_crop(self) -> None:
        image = np.zeros((40, 50, 3), dtype=np.uint8)
        padded, original = svc._pad_reflect(image, 10, 10)
        self.assertEqual(padded.shape[:2], (40, 50))
        self.assertEqual(original, (40, 50))


class MaskRoundTripTests(unittest.TestCase):
    """The detect pass returns a mask at the SOURCE resolution."""

    def test_downscale_pad_crop_upscale_restores_the_source_size(self) -> None:
        source_h, source_w = 900, 400
        image = np.zeros((source_h, source_w, 3), dtype=np.uint8)

        work = svc._downscale_long_side(image, 512)
        self.assertEqual(max(work.shape[:2]), 512)
        padded, (crop_h, crop_w) = svc._pad_square_multiple(work, 16)
        self.assertEqual(padded.shape[0], padded.shape[1])

        # A synthetic prediction at the padded resolution, marking a band.
        prediction = np.zeros(padded.shape[:2], dtype=np.float32)
        prediction[: crop_h // 2, :crop_w] = 1.0

        cropped = prediction[:crop_h, :crop_w]
        upscaled = svc._resize_mask_float(cropped, source_w, source_h)
        self.assertEqual(upscaled.shape, (source_h, source_w))

        binary = svc._binarize_and_dilate(upscaled, 0.5, 0)
        self.assertEqual(binary.shape, (source_h, source_w))
        self.assertEqual(binary.dtype, np.uint8)
        # The marked half stays the marked half after the round trip.
        self.assertTrue(binary[: source_h // 2 - 8].all())
        self.assertFalse(binary[source_h // 2 + 8 :].any())

    def test_small_images_are_not_upscaled(self) -> None:
        image = np.zeros((64, 32, 3), dtype=np.uint8)
        self.assertEqual(svc._downscale_long_side(image, 512).shape, image.shape)

    def test_resize_is_a_noop_at_the_target_size(self) -> None:
        mask = np.linspace(0.0, 1.0, 16, dtype=np.float32).reshape(4, 4)
        np.testing.assert_allclose(svc._resize_mask_float(mask, 4, 4), mask)

    def test_threshold_and_dilation_produce_l8_values(self) -> None:
        mask = np.zeros((32, 32), dtype=np.float32)
        mask[16, 16] = 1.0

        tight = svc._binarize_and_dilate(mask, 0.5, 0)
        self.assertEqual(int(tight.sum()) // 255, 1)

        grown = svc._binarize_and_dilate(mask, 0.5, 3)
        self.assertGreater(int(np.count_nonzero(grown)), 1)
        self.assertEqual(set(np.unique(grown).tolist()) - {0, 255}, set())

    def test_threshold_is_inclusive_at_its_own_value(self) -> None:
        mask = np.full((4, 4), 0.5, dtype=np.float32)
        self.assertTrue((svc._binarize_and_dilate(mask, 0.5, 0) == 255).all())
        self.assertTrue((svc._binarize_and_dilate(mask, 0.75, 0) == 0).all())


class OutputSelectionTests(unittest.TestCase):
    """Each model returns a differently shaped tuple; the adapter pins them."""

    def test_slbr_takes_the_refined_image_and_the_primary_mask(self) -> None:
        outputs = (["refined", "coarse"], ["mask", "aux"], ["watermark"])
        self.assertEqual(svc._select_outputs("slbr", outputs), ("refined", "mask"))

    def test_splitnet_mask_is_a_bare_tensor(self) -> None:
        outputs = (["refined", "coarse"], "mask", "watermark")
        self.assertEqual(svc._select_outputs("splitnet", outputs), ("refined", "mask"))

    def test_wdnet_returns_five_values(self) -> None:
        outputs = ("image", "mask", "alpha", "watermark", "intermediate")
        self.assertEqual(svc._select_outputs("wdnet", outputs), ("image", "mask"))

    def test_unexpected_shape_is_an_explicit_error(self) -> None:
        with self.assertRaises(RuntimeError):
            svc._select_outputs("slbr", ("only-one",))

    def test_unknown_model_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            svc._select_outputs("bogus", ("a", "b"))


class ProgressEmitTests(unittest.TestCase):
    def test_a_raising_callback_never_aborts_the_job(self) -> None:
        def explode(*_args: object) -> None:
            raise RuntimeError("sink is gone")

        svc._emit(explode, "download", 1, 2, "label")

    def test_no_callback_is_a_noop(self) -> None:
        svc._emit(None, "generate", 1, 1, "label")

    def test_total_is_never_zero(self) -> None:
        frames: list[tuple[str, int, int, str]] = []
        svc._emit(lambda *frame: frames.append(frame), "generate", 0, 0, "label")
        self.assertEqual(frames, [("generate", 0, 1, "label")])


class LeaseHintTests(unittest.TestCase):
    """The lease carries the service owner and the checkpoint's file size."""

    def test_the_checkpoint_size_and_owner_reach_the_manager(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="ms_wm_hint_")
        self.addCleanup(tmp.cleanup)
        weights = Path(tmp.name) / "w.pth"
        weights.write_bytes(b"x" * 1234)
        manager = SmallModelManager(max_loaded_models=1)
        service = svc.WatermarkRemovalService(manager)
        seen: list[tuple[object, object]] = []
        real = manager.begin_model_use

        def spy(key: str, unload_callback: object = None, *, owner: object = None, hint: object = None) -> object:
            seen.append((owner, hint))
            return real(key, unload_callback, owner=owner, hint=hint)

        with patch.object(manager, "begin_model_use", spy), \
                patch.object(svc, "weights_path", lambda _model_id, _model_dir: weights), \
                patch.object(svc, "_resolve_selected_backend_device", lambda _fallback: "cpu"), \
                patch.object(service, "_ensure_model_locked", lambda *_args: object()):
            self.assertEqual(service._lease_and_run(svc.DEFAULT_MODEL, Path(tmp.name), lambda _net: "ran"), "ran")
        self.assertEqual(seen, [(svc._LEASE_OWNER, svc.FootprintHint(device="cpu", device_bytes=0, host_bytes=1234))])

    def test_an_unknown_model_still_fails_in_the_load_scope(self) -> None:
        manager = SmallModelManager(max_loaded_models=1)
        service = svc.WatermarkRemovalService(manager)
        with patch.object(svc, "_resolve_selected_backend_device", lambda _fallback: "cpu"):
            with self.assertRaisesRegex(ValueError, "Неизвестная модель"):
                service._lease_and_run("no-such-model", Path("/m/wm/none"), lambda _net: None)
        self.assertEqual(manager.health()["resident_model_count"], 0)


if __name__ == "__main__":
    unittest.main()
