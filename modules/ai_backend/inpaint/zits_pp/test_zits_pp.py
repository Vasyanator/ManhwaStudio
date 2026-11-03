"""
File: modules/ai_backend/inpaint/zits_pp/test_zits_pp.py

Purpose:
Tests of the ZITS++ service: the request contract (roles, `inpaint_size`),
the weight reader (groups kept / dropped / refused, strict keys), the frozen
architecture against the pinned checkpoint's key counts, and one CPU run
through the whole service path over random-weight safetensors files, and
that every network (the line detector included) is loaded on the CPU and
placed only through `runtime.rocm_mmap_transfer.move_module_to`.

Notes:
- No network and no downloaded weights: the checkpoint files are random
  weights written to a unique temp directory (removed afterwards), shaped
  exactly like the pinned `last.safetensors` / `best_lsm_hawp.safetensors`.
  The end-to-end test also makes any socket connect fail.
- The device resolver is patched to the CPU, so a machine with a GPU still
  runs these on the CPU.
- Needs torch, numpy, cv2, PIL, safetensors (the backend's dependencies).
- The per-axis extent tests: a square working image takes exactly the former
  whole-square pass (byte-identical against `_whole_square_reference`, the
  pass as it was before the extent existed, kept here only as the
  reference); a strip reaches the FTR at its extent (each side >= 512) with
  the cropped MPE; the cropped structure path equals the whole-square one on
  the extent; a hole on the bottom / right edge continues into the mirrored
  padding like the image; a strip keeps its pixels outside the mask. They swap the TSR for
  `_FakeTsr` (deterministic, milliseconds): it runs on the fixed 256 square in
  both paths and is untouched by the extent.
"""

from __future__ import annotations

import io
import shutil
import socket
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import cv2
import numpy as np
import torch
from PIL import Image
from safetensors.torch import save_file

from modules.ai_backend.inpaint.lsm_hawp import loader as lsm_hawp_loader
from modules.ai_backend.inpaint.lsm_hawp.detector import WireframeDetector
from modules.ai_backend.inpaint.lsm_hawp.test_lsm_hawp import GPU_TARGET, recorded_seam_placements
from modules.ai_backend.inpaint.region_imaging import decode_image_rgb, encode_png_rgb
from modules.ai_backend.inpaint import mask_region
from modules.ai_backend.inpaint.zits_pp import config as cfg
from modules.ai_backend.inpaint.zits_pp import pipeline
from modules.ai_backend.inpaint.zits_pp import service as svc
from modules.ai_backend.inpaint.zits_pp import weights
from modules.ai_backend.inpaint.zits_pp.vendor.generators import FTRModel
from modules.ai_backend.inpaint.zits_pp.vendor.position_encoding import load_masked_position_encoding
from modules.ai_backend.inpaint.zits_pp.vendor.tsr import EdgeLineGPT256RelBCE_edge_pred_infer
from modules.ai_backend.inpaint.zits_pp.vendor.upsample import StructureUpsampling4
from modules.ai_backend.runtime.model_manager import SmallModelManager

# Tensor counts and inference bytes of the pinned `last.safetensors`
# (halffried/gyre_zitspp@e2a179c90ee0405a27038aa40038b74e5a4901fe), read from its header.
_PINNED_GROUP_TENSORS = {"structure_upsample": 12, "edgeline_tsr": 379, "ftr_ema": 774}
_PINNED_INFERENCE_BYTES = 331_337_588
_PINNED_LSM_HAWP_TENSORS = 729


def _frozen_networks() -> dict[str, torch.nn.Module]:
    """The three networks of the frozen architecture with their random initialization."""
    return {
        cfg.SSU_PREFIX: StructureUpsampling4(),
        cfg.TSR_PREFIX: EdgeLineGPT256RelBCE_edge_pred_infer(),
        cfg.FTR_PREFIX: FTRModel(config=cfg.FTR_ARGS),
    }


def _state_bytes(module: torch.nn.Module) -> int:
    return sum(int(t.numel()) * int(t.element_size()) for t in module.state_dict().values())


def _write_checkpoints(root: Path) -> tuple[Path, Path]:
    """Write random-weight `last.safetensors` (inference groups + two dropped groups) and `best_lsm_hawp.safetensors`."""
    torch.manual_seed(0)
    tensors: dict[str, torch.Tensor] = {}
    for prefix, module in _frozen_networks().items():
        for key, value in module.state_dict().items():
            tensors[f"{prefix}.{key}"] = value.detach().clone().contiguous()
    # Training-only groups of the real file, which the reader must skip.
    tensors["ftr.G.deconv4.1.bias"] = torch.zeros(3)
    tensors["D.conv1.weight"] = torch.zeros(4, 3, 3, 3)
    model = root / "last.safetensors"
    save_file(tensors, str(model))
    detector = WireframeDetector()
    lsm = root / "best_lsm_hawp.safetensors"
    save_file({k: v.detach().clone().contiguous() for k, v in detector.state_dict().items()}, str(lsm))
    return model, lsm


def _mask_png(mask: np.ndarray) -> bytes:
    with io.BytesIO() as buf:
        Image.fromarray(mask, "L").save(buf, format="PNG")
        return buf.getvalue()


class RequestContractTests(unittest.TestCase):
    """Roles and `inpaint_size` are checked before anything is decoded or loaded."""

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="ms_zits_pp_roles_"))
        self.addCleanup(shutil.rmtree, self.tmp)
        self.model = self.tmp / "last.safetensors"
        self.lsm = self.tmp / "best_lsm_hawp.safetensors"
        self.model.write_bytes(b"x")
        self.lsm.write_bytes(b"x")

    def files(self, **override: object) -> dict[str, object]:
        files: dict[str, object] = {"model": str(self.model), "lsm_hawp": str(self.lsm)}
        files.update(override)
        return files

    def test_valid_roles_resolve(self) -> None:
        resolved = svc.resolve_model_files(self.files())
        self.assertEqual(resolved.model, self.model)
        self.assertEqual(resolved.lsm_hawp, self.lsm)

    def test_missing_role_is_named(self) -> None:
        with self.assertRaisesRegex(ValueError, "lsm_hawp"):
            svc.resolve_model_files({"model": str(self.model)})

    def test_extra_role_is_named(self) -> None:
        with self.assertRaisesRegex(ValueError, "tsr"):
            svc.resolve_model_files(self.files(tsr=str(self.model)))

    def test_relative_path_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "model.*absolute"):
            svc.resolve_model_files(self.files(model="last.safetensors"))

    def test_non_string_path_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "lsm_hawp"):
            svc.resolve_model_files(self.files(lsm_hawp=42))

    def test_missing_file_is_named(self) -> None:
        with self.assertRaisesRegex(FileNotFoundError, "model"):
            svc.resolve_model_files(self.files(model=str(self.tmp / "absent.safetensors")))

    def test_not_a_mapping_is_refused(self) -> None:
        with self.assertRaises(ValueError):
            svc.resolve_model_files(None)

    def test_service_refuses_roles_before_decoding(self) -> None:
        service = svc.ZitsPpInpaintService(SmallModelManager())
        with self.assertRaisesRegex(ValueError, "lsm_hawp"):
            service.inpaint_image_bytes(b"not a png", b"", params=None, model_files={"model": str(self.model)})
        self.assertIsNone(service._loaded)

    def test_inpaint_size_default_and_range(self) -> None:
        self.assertEqual(svc.normalize_inpaint_size(None), cfg.INPAINT_SIZE_DEFAULT)
        self.assertEqual(svc.normalize_inpaint_size({}), cfg.INPAINT_SIZE_DEFAULT)
        self.assertEqual(svc.normalize_inpaint_size({"inpaint_size": 512}), 512)
        self.assertEqual(svc.normalize_inpaint_size({"inpaint_size": 2048}), 2048)
        for bad in (511, 2049, "1024", 1024.0, True):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                svc.normalize_inpaint_size({"inpaint_size": bad})


class FrozenArchitectureTests(unittest.TestCase):
    """The frozen config builds exactly the tensors of the pinned checkpoint."""

    def test_key_counts_and_bytes_match_the_pinned_checkpoint(self) -> None:
        networks = _frozen_networks()
        counts = {prefix: len(module.state_dict()) for prefix, module in networks.items()}
        self.assertEqual(counts, _PINNED_GROUP_TENSORS)
        self.assertEqual(sum(_state_bytes(m) for m in networks.values()), _PINNED_INFERENCE_BYTES)
        self.assertEqual(len(WireframeDetector().state_dict()), _PINNED_LSM_HAWP_TENSORS)

    def test_unsupported_configurations_are_refused(self) -> None:
        for key, value in (("use_gradient", True), ("use_GFBlock", True), ("use_VAN_between_FFC", True),
                           ("activation", "gelu"), ("rezero_for_mpe", False), ("prior_ch", 5)):
            config = dict(cfg.FTR_ARGS)
            config[key] = value
            with self.subTest(key=key), self.assertRaises(ValueError):
                FTRModel(config=config)


class WeightReaderTests(unittest.TestCase):
    """`read_inference_state`: kept, dropped and refused groups; strict keys in `build_networks`."""

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="ms_zits_pp_weights_"))
        self.addCleanup(shutil.rmtree, self.tmp)

    def write(self, tensors: dict[str, torch.Tensor]) -> Path:
        path = self.tmp / "last.safetensors"
        save_file(tensors, str(path))
        return path

    def test_dropped_groups_are_counted_and_unknown_groups_refused(self) -> None:
        path = self.write({"structure_upsample.a": torch.zeros(2), "edgeline_tsr.b": torch.zeros(2),
                           "ftr_ema.c": torch.zeros(2), "ftr.c": torch.zeros(2), "grad_tsr.d": torch.zeros(1)})
        state = weights.read_inference_state(path)
        self.assertEqual(state.dropped_tensors, 2)
        self.assertEqual(state.loaded_bytes, 3 * 2 * 4)
        self.assertEqual(state.groups["ftr_ema"], {"c": mock.ANY})

        path = self.write({"structure_upsample.a": torch.zeros(1), "edgeline_tsr.b": torch.zeros(1),
                           "ftr_ema.c": torch.zeros(1), "surprise.x": torch.zeros(1)})
        with self.assertRaisesRegex(ValueError, "surprise"):
            weights.read_inference_state(path)

    def test_missing_group_and_bad_file_are_errors(self) -> None:
        path = self.write({"structure_upsample.a": torch.zeros(1), "ftr_ema.c": torch.zeros(1)})
        with self.assertRaisesRegex(ValueError, "edgeline_tsr"):
            weights.read_inference_state(path)
        broken = self.tmp / "broken.safetensors"
        broken.write_bytes(b"\x08\x00\x00\x00\x00\x00\x00\x00{not json")
        with self.assertRaisesRegex(ValueError, "broken.safetensors"):
            weights.read_inference_state(broken)
        with self.assertRaises(FileNotFoundError):
            weights.read_inference_state(self.tmp / "absent.safetensors")

    def test_missing_key_is_named(self) -> None:
        groups = {prefix: dict(module.state_dict()) for prefix, module in _frozen_networks().items()}
        removed = "convs.1.weight"
        del groups[cfg.SSU_PREFIX][removed]
        state = weights.InferenceState(groups=groups, loaded_bytes=0, dropped_tensors=0)
        with self.assertRaisesRegex(ValueError, removed):
            weights.build_networks(state, "cpu", source=self.tmp / "last.safetensors")

    def test_networks_and_detector_reach_the_device_only_through_the_seam(self) -> None:
        model, lsm = _write_checkpoints(self.tmp)
        state = weights.read_inference_state(model)
        with recorded_seam_placements(weights, lsm_hawp_loader) as calls:
            networks = weights.build_networks(state, GPU_TARGET, source=model)
            detector = weights.load_line_detector(lsm, GPU_TARGET)
        placed = [module for module, _device, _dtype in calls]
        expected = (networks.structure_upsample, networks.edgeline_tsr, networks.ftr, detector)
        self.assertEqual(len(placed), len(expected))
        for module in expected:
            self.assertTrue(any(module is seen for seen in placed), type(module).__name__)
            self.assertFalse(module.training)
        self.assertEqual({(device, dtype) for _module, device, dtype in calls}, {(GPU_TARGET, torch.float32)})
        # Loaded on the CPU before the placement: the recorder moved nothing, so the weights are the file's.
        for key, value in networks.structure_upsample.state_dict().items():
            self.assertEqual(value.device.type, "cpu", key)
            self.assertTrue(torch.equal(value, state.groups[cfg.SSU_PREFIX][key]), key)


class PositionEncodingTests(unittest.TestCase):
    def test_full_mask_is_refused_instead_of_looping(self) -> None:
        with self.assertRaisesRegex(ValueError, "whole image"):
            load_masked_position_encoding(np.full((512, 512), 255, np.uint8))

    def test_codes_are_zero_outside_the_hole(self) -> None:
        mask = np.zeros((512, 512), np.uint8)
        mask[200:300, 150:260] = 255
        rel_pos, direct = load_masked_position_encoding(mask)
        self.assertEqual(rel_pos.shape, (512, 512))
        self.assertEqual(direct.shape, (512, 512, 4))
        self.assertFalse(rel_pos[mask == 0].any())
        self.assertFalse(direct[mask == 0].any())
        self.assertTrue(rel_pos[mask > 0].any())
        self.assertLess(int(rel_pos.max()), cfg.FTR_ARGS["rel_pos_num"])


def _refuse_connect(*_args: object, **_kwargs: object) -> None:
    raise AssertionError("ZITS++ must not open a network connection")


class ServiceEndToEndTests(unittest.TestCase):
    """The whole service path on the CPU over random-weight safetensors files."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = Path(tempfile.mkdtemp(prefix="ms_zits_pp_e2e_"))
        try:
            cls.model, cls.lsm = _write_checkpoints(cls.tmp)
        except BaseException:
            shutil.rmtree(cls.tmp)
            raise

    @classmethod
    def tearDownClass(cls) -> None:
        shutil.rmtree(cls.tmp)

    def setUp(self) -> None:
        patcher = mock.patch.object(svc, "_resolve_selected_backend_device", lambda _fallback: "cpu")
        patcher.start()
        self.addCleanup(patcher.stop)
        connect = mock.patch.object(socket.socket, "connect", _refuse_connect)
        connect.start()
        self.addCleanup(connect.stop)
        self.manager = SmallModelManager()
        self.service = svc.ZitsPpInpaintService(self.manager)
        self.files = {"model": str(self.model), "lsm_hawp": str(self.lsm)}

    def test_cpu_run_keeps_outside_pixels_and_reuses_the_model(self) -> None:
        rng = np.random.default_rng(1)
        image = rng.integers(0, 256, size=(80, 100, 3), dtype=np.uint8)
        cv2.line(image, (0, 10), (99, 70), (0, 0, 0), 2)
        mask = np.zeros((80, 100), np.uint8)
        mask[30:50, 40:70] = 255

        answer = self.service.inpaint_image_bytes(
            encode_png_rgb(image), _mask_png(mask), params={"inpaint_size": 512}, model_files=self.files,
        )
        out = decode_image_rgb(answer["image_png"])
        self.assertEqual(out.shape, image.shape)
        self.assertEqual(answer["source_size"], [100, 80])
        self.assertEqual(answer["device"], "cpu")
        self.assertEqual(answer["inpaint_size"], 512)
        np.testing.assert_array_equal(out[mask == 0], image[mask == 0])

        loaded = self.service._loaded
        self.assertIsNotNone(loaded)
        health = self.service.health()
        self.assertTrue(health["ready"])
        self.assertEqual(health["model"], "zits_pp")
        self.assertEqual(health["model_files"], self.files)
        self.assertIsNone(health["last_error"])

        # A second request reuses the resident set; the model pass itself is stubbed
        # here (it was exercised above and costs seconds on the CPU).
        with mock.patch("modules.ai_backend.inpaint.zits_pp.pipeline.run_working",
                        side_effect=lambda _nets, _det, square, _mask, extent, _device: square[: extent[0], : extent[1]].copy()) as run:
            self.service.inpaint_image_bytes(encode_png_rgb(image), _mask_png(mask), params=None, model_files=self.files)
        self.assertIs(self.service._loaded, loaded)
        self.assertIs(run.call_args.args[0], loaded.networks)
        self.assertEqual(run.call_args.args[2].shape, (cfg.MIN_WORKING_SIZE, cfg.MIN_WORKING_SIZE, 3))
        self.assertEqual(run.call_args.args[4], (cfg.MIN_WORKING_SIZE, cfg.MIN_WORKING_SIZE))

        self.assertTrue(self.service.unload())
        self.assertFalse(self.service.unload())
        self.assertFalse(self.service.health()["ready"])

    def test_empty_mask_answers_the_source_without_loading(self) -> None:
        image = np.full((40, 60, 3), 100, np.uint8)
        answer = self.service.inpaint_image_bytes(
            encode_png_rgb(image), _mask_png(np.zeros((40, 60), np.uint8)), params=None, model_files=self.files,
        )
        np.testing.assert_array_equal(decode_image_rgb(answer["image_png"]), image)
        self.assertIsNone(self.service._loaded)

    def test_mask_size_mismatch_is_refused_before_loading(self) -> None:
        image = np.full((40, 60, 3), 100, np.uint8)
        with self.assertRaises(ValueError):
            self.service.inpaint_image_bytes(
                encode_png_rgb(image), _mask_png(np.full((41, 60), 255, np.uint8)), params=None, model_files=self.files,
            )
        self.assertIsNone(self.service._loaded)


class _FakeTsr(torch.nn.Module):
    """A deterministic stand-in for the edge/line TSR: maps derived from the 256 image and line prior."""

    def forward(self, img: torch.Tensor, line: torch.Tensor, masks: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        filled = torch.sigmoid(img.mean(dim=1, keepdim=True) * 3.0)
        return filled * (1 - 0.5 * masks), torch.clamp(line + 0.3 * masks * filled, 0, 1)


def _whole_square_reference(networks: weights.ZitsPpNetworks, detector: WireframeDetector, image_rgb: np.ndarray,
                            mask_u8: np.ndarray, device: str) -> np.ndarray:
    """The ZITS++ pass as it was before the per-axis extent (whole square everywhere); the identity reference."""
    import torch.nn.functional as F

    from modules.ai_backend.inpaint.zits_pp.vendor.nms import get_nms

    side = int(image_rgb.shape[0])
    with torch.no_grad():
        image_256 = pipeline._resize_to(image_rgb, cfg.TSR_SIZE)
        coverage_256 = pipeline._resize_to((mask_u8 > 0).astype(np.float32), cfg.TSR_SIZE)
        mask_256 = np.where(coverage_256 > 0, np.uint8(255), np.uint8(0)).astype(np.uint8)
        line_256 = pipeline.detect_line_map(detector, image_rgb, mask_u8, device)
        rel_pos, direct = load_masked_position_encoding(mask_u8)
        image_t = pipeline._image_tensor(image_rgb, device)
        mask_t = pipeline._mask_tensor(mask_u8, device)
        image_256_t = pipeline._image_tensor(image_256, device)
        mask_256_t = pipeline._mask_tensor(mask_256, device)
        line_256_t = torch.from_numpy(line_256).unsqueeze(0).unsqueeze(0).to(device)
        edge_pred, line_pred = networks.edgeline_tsr(image_256_t, line_256_t, masks=mask_256_t)
        line_pred = line_256_t * (1 - mask_256_t) + line_pred * mask_256_t
        current_size = cfg.TSR_SIZE
        edge_pred_nms = edge_pred
        while current_size * 2 <= side:
            line_pred = torch.sigmoid((networks.structure_upsample(line_pred)[0] + 2) * 2)
            edge_pred_nms = get_nms(edge_pred, binary_threshold=cfg.NMS_BINARY_THRESHOLD)
            edge_pred_nms = torch.sigmoid((networks.structure_upsample(edge_pred_nms)[0] + 2) * 2)
            current_size *= 2
        full = (side, side)
        edge_pred_nms = F.interpolate(edge_pred_nms, size=full, mode='bilinear', align_corners=False)
        edge_pred = F.interpolate(edge_pred, size=full, mode='bilinear', align_corners=False)
        strong = edge_pred >= cfg.EDGE_NMS_SWITCH
        edge_pred[strong] = edge_pred_nms[strong]
        line_pred = F.interpolate(line_pred, size=full, mode='bilinear', align_corners=False)
        batch = {
            "image": image_t, "mask": mask_t, "edge": edge_pred, "line": line_pred,
            "rel_pos": torch.from_numpy(rel_pos.astype(np.int64)).unsqueeze(0).to(device),
            "direct": torch.from_numpy(direct.astype(np.int64)).unsqueeze(0).to(device),
        }
        prediction = networks.ftr(batch)
        combined = (torch.clamp(image_t * (1 - mask_t) + prediction * mask_t, -1, 1) + 1) / 2
    out = combined[0].permute(1, 2, 0).cpu().numpy() * 255.0
    return np.ascontiguousarray(np.clip(np.round(out), 0, 255).astype(np.uint8))


class _RecordingFtr(torch.nn.Module):
    """Records the shapes and MPE of every FTR batch and answers a grey image."""

    def __init__(self) -> None:
        super().__init__()
        self.calls: list[dict[str, object]] = []

    def forward(self, batch: dict[str, torch.Tensor]) -> torch.Tensor:
        self.calls.append({key: (value.clone() if key in ("rel_pos", "direct") else tuple(value.shape)) for key, value in batch.items()})
        return torch.zeros_like(batch["image"])


class ExtentTests(unittest.TestCase):
    """The per-axis extent of the SSU + FTR stage, on random weights, the TSR replaced by `_FakeTsr`."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = Path(tempfile.mkdtemp(prefix="ms_zits_pp_extent_"))
        try:
            model, lsm = _write_checkpoints(cls.tmp)
            real = weights.build_networks(weights.read_inference_state(model), "cpu", source=model)
            cls.detector = weights.load_line_detector(lsm, "cpu")
        finally:
            shutil.rmtree(cls.tmp)
        cls.networks = weights.ZitsPpNetworks(structure_upsample=real.structure_upsample, edgeline_tsr=_FakeTsr(), ftr=real.ftr)

    @staticmethod
    def _scene(height: int, width: int, seed: int) -> tuple[np.ndarray, np.ndarray]:
        rng = np.random.default_rng(seed)
        image = rng.integers(0, 256, size=(height, width, 3), dtype=np.uint8)
        cv2.line(image, (0, height // 5), (width - 1, height // 2), (0, 0, 0), 3)
        mask = np.zeros((height, width), np.uint8)
        mask[height // 3: height // 2, width // 3: width // 2] = 255
        return image, mask

    def test_a_square_takes_exactly_the_whole_square_pass(self) -> None:
        image, mask = self._scene(512, 512, 2)
        new = pipeline.run_working(self.networks, self.detector, image, mask, (512, 512), "cpu")
        np.testing.assert_array_equal(new, _whole_square_reference(self.networks, self.detector, image, mask, "cpu"))

    def test_a_square_request_is_byte_identical_to_the_former_service_path(self) -> None:
        # 600 x 600 pads to a 608 square (one doubling, then up to 608).
        image, mask = self._scene(600, 600, 3)
        loaded = svc._LoadedModel(key="test", networks=self.networks, detector=self.detector)
        new = svc._inpaint(loaded, image, mask, 1024, "cpu")
        square_image, padding = mask_region.pad_square_mod(image, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
        square_mask, _ = mask_region.pad_square_mod(mask, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
        reference = _whole_square_reference(self.networks, self.detector, square_image, square_mask, "cpu")
        np.testing.assert_array_equal(new, mask_region.restore_and_composite(padding.crop(reference), image, mask))

    def test_a_strip_reaches_the_ftr_at_its_extent_with_the_cropped_mpe(self) -> None:
        image, mask = self._scene(1024, 205, 4)
        recorder = _RecordingFtr()
        networks = weights.ZitsPpNetworks(structure_upsample=self.networks.structure_upsample, edgeline_tsr=_FakeTsr(), ftr=recorder)
        loaded = svc._LoadedModel(key="test", networks=networks, detector=self.detector)
        with mock.patch.object(pipeline, "run_working", wraps=pipeline.run_working) as run:
            out = svc._inpaint(loaded, image, mask, 1024, "cpu")
        self.assertEqual(out.shape, image.shape)
        self.assertEqual(run.call_args.args[2].shape, (1024, 1024, 3))
        self.assertEqual(run.call_args.args[4], (1024, 512))
        (call,) = recorder.calls
        for key in ("image", "mask", "edge", "line"):
            self.assertEqual(call[key][2:], (1024, 512), key)
        rel_pos, direct = load_masked_position_encoding(run.call_args.args[3])
        np.testing.assert_array_equal(call["rel_pos"][0].numpy(), rel_pos[:1024, :512])
        np.testing.assert_array_equal(call["direct"][0].numpy(), direct[:1024, :512])

    def test_the_cropped_structure_path_equals_the_whole_square_one_on_the_extent(self) -> None:
        generator = torch.Generator().manual_seed(12)
        edge = torch.rand(1, 1, 256, 256, generator=generator)
        line = torch.rand(1, 1, 256, 256, generator=generator)
        # 1504: two line doublings (1024) then up; 800: one (512).
        for side, extent in ((1504, (1504, 512)), (1504, (512, 1504)), (800, (512, 800)), (2048, (2048, 512))):
            with self.subTest(side=side, extent=extent), torch.no_grad():
                whole_edge, whole_line = pipeline.restore_structure(self.networks, edge, line, side, (side, side))
                crop_edge, crop_line = pipeline.restore_structure(self.networks, edge, line, side, extent)
                self.assertEqual(tuple(crop_edge.shape), (1, 1, *extent))
                torch.testing.assert_close(crop_edge, whole_edge[:, :, : extent[0], : extent[1]], rtol=0, atol=1e-6)
                torch.testing.assert_close(crop_line, whole_line[:, :, : extent[0], : extent[1]], rtol=0, atol=1e-6)

    def test_a_hole_on_the_bottom_right_edge_continues_into_the_padding_like_the_image(self) -> None:
        # The mask mirrors with the image: the mirrored copy of the masked pixels stays a hole.
        image, _ = self._scene(500, 500, 5)
        mask = np.zeros((500, 500), np.uint8)
        mask[450:, 460:] = 255
        loaded = svc._LoadedModel(key="test", networks=self.networks, detector=self.detector)
        with mock.patch.object(pipeline, "run_working", side_effect=lambda _n, _d, square, _m, extent, _dev: square[: extent[0], : extent[1]].copy()) as run:
            svc._inpaint(loaded, image, mask, 1024, "cpu")
        square_mask = run.call_args.args[3]
        self.assertEqual(square_mask.shape, (512, 512))
        np.testing.assert_array_equal(square_mask[:500, :500], mask)
        self.assertTrue(square_mask[500:512, 460:500].all())
        self.assertTrue(square_mask[450:500, 500:512].all())
        self.assertFalse(square_mask[500:, :460].any())

    def test_a_strip_keeps_every_pixel_outside_the_mask(self) -> None:
        image, mask = self._scene(90, 600, 6)
        loaded = svc._LoadedModel(key="test", networks=self.networks, detector=self.detector)
        out = svc._inpaint(loaded, image, mask, 600, "cpu")
        self.assertEqual(out.shape, image.shape)
        np.testing.assert_array_equal(out[mask == 0], image[mask == 0])
        self.assertFalse(np.array_equal(out[mask > 0], image[mask > 0]))

    def test_an_invalid_extent_is_refused(self) -> None:
        image, mask = self._scene(512, 512, 7)
        for extent in ((256, 512), (512, 544), (512, 500)):
            with self.subTest(extent=extent), self.assertRaises(ValueError):
                pipeline.run_working(self.networks, self.detector, image, mask, extent, "cpu")


if __name__ == "__main__":
    unittest.main()
