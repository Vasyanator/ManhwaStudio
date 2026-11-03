"""
File: modules/ai_backend/inpaint/zits/test_zits.py

Purpose:
Tests of the ZITS service on random weights, on the CPU (no checkpoint, no
network, no GPU).

Main responsibilities:
- the four checkpoints, saved in the authors' layout to a temp dir, load
  through the service path (`torch.load` with `weights_only=True`, strict keys)
  and their key sets are exactly the vendored networks';
- a 64x64 end-to-end request answers the source size with every pixel outside
  the mask byte-equal;
- `model_files` and `params` refusals happen before any lease or load;
- refused (pickled object) and mismatching checkpoints are named errors and a
  failed load; a mask covering everything is a named error, not a hang;
- health and unload transitions;
- placement: all four networks are built and loaded on the CPU and reach the
  device only through `runtime.rocm_mmap_transfer.move_module_to` in float32,
  never a bare `Module.to`;
- the per-axis extent: a square working image takes exactly the former
  whole-square forward (byte-identical against `_whole_square_reference`, the
  forward as it was before the extent existed, kept here only as the
  reference); a strip reaches the FTR at its extent with the cropped MPE;
  the cropped SSU path equals the whole-square one restricted to the extent;
  a hole touching the bottom / right edge continues into the mirrored
  padding exactly like the image (no masked content becomes known);
  outside the mask a strip's pixels stay byte-equal.

Notes:
- The extent tests replace the TSR sampling with `_fake_tsr` (deterministic,
  input-dependent, milliseconds): the TSR runs on the fixed 256 square in both
  the old and the new path, unchanged by the extent, and costs about 30 s per
  forward on the CPU with random weights.
"""

from __future__ import annotations

import io
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import numpy as np
import torch
from PIL import Image

from modules.ai_backend.inpaint.lsm_hawp import loader as lsm_hawp_loader
from modules.ai_backend.inpaint.lsm_hawp.detector import WireframeDetector
from modules.ai_backend.inpaint.lsm_hawp.test_lsm_hawp import GPU_TARGET, recorded_seam_placements
from modules.ai_backend.inpaint.zits import config as cfg
from modules.ai_backend.inpaint.zits import service as zits_service
from modules.ai_backend.inpaint.zits.service import MODEL_ROLES, ZitsInpaintService, normalize_params, require_model_files
from modules.ai_backend.inpaint import mask_region
from modules.ai_backend.inpaint.zits.vendor import single_image
from modules.ai_backend.inpaint.zits.vendor.ftr_model import FtrInpainter
from modules.ai_backend.inpaint.zits.vendor.tsr_model import EdgeLineGPT256RelBCE, EdgeLineGPTConfig
from modules.ai_backend.inpaint.zits.vendor.upsample import StructureUpsampling
from modules.ai_backend.runtime.model_manager import SmallModelManager

_FILE_NAMES = {
    "ftr": "InpaintingModel_best_gen.pth",
    "tsr": "best_transformer_places2.pth",
    "structure_upsample": "StructureUpsampling.pth",
    "lsm_hawp": "best_lsm_hawp.pth",
}


class _NotAWeight:
    """A picklable object `torch.load(weights_only=True)` must refuse."""


def _tsr() -> EdgeLineGPT256RelBCE:
    """A TSR network with the service's architecture constants."""
    return EdgeLineGPT256RelBCE(EdgeLineGPTConfig(
        embd_pdrop=cfg.TSR_DROPOUT, resid_pdrop=cfg.TSR_DROPOUT, attn_pdrop=cfg.TSR_DROPOUT,
        n_embd=cfg.TSR_N_EMBD, block_size=cfg.TSR_BLOCK_SIZE, n_layer=cfg.TSR_N_LAYER, n_head=cfg.TSR_N_HEAD,
    ))


def _ftr() -> FtrInpainter:
    """An FTR module with the service's configuration constants."""
    return FtrInpainter(use_mpe=cfg.USE_MPE, rezero_for_mpe=cfg.REZERO_FOR_MPE, rel_pos_num=cfg.REL_POS_NUM)


def _save_random_checkpoints(directory: Path) -> dict[str, str]:
    """Save seeded random weights of all four networks in the authors' `.pth` layout; answer `model_files`."""
    torch.manual_seed(7)
    ftr = _ftr()
    # The ReZero alphas start at 0, which would hide the structure path; give them weight.
    with torch.no_grad():
        for name, param in ftr.str_encoder.named_parameters():
            if name.startswith("alpha"):
                param.fill_(0.1)
    torch.save(
        {"generator": ftr.generator.state_dict(), "str_encoder": ftr.str_encoder.state_dict(), "iteration": 1, "best_fid": 1.5},
        directory / _FILE_NAMES["ftr"],
    )
    torch.save({"model": _tsr().state_dict()}, directory / _FILE_NAMES["tsr"])
    torch.save({"model": StructureUpsampling().state_dict()}, directory / _FILE_NAMES["structure_upsample"])
    torch.save({"model": WireframeDetector().state_dict(), "optimizer": {"state": {}, "param_groups": []}}, directory / _FILE_NAMES["lsm_hawp"])
    return {role: str(directory / _FILE_NAMES[role]) for role in MODEL_ROLES}


def _png(image: np.ndarray, mode: str) -> bytes:
    """Encode a uint8 array as PNG in the given PIL mode."""
    with io.BytesIO() as buf:
        Image.fromarray(image, mode).save(buf, format="PNG")
        return buf.getvalue()


def _scene(side: int) -> tuple[np.ndarray, np.ndarray]:
    """A (side, side) RGB image with straight edges and a square hole in the middle."""
    rng = np.random.default_rng(3)
    image = rng.integers(0, 256, size=(side, side, 3), dtype=np.uint8)
    image[side // 4: side // 2, :, :] = (200, 40, 40)
    image[:, side // 3: side // 3 + 2, :] = 0
    mask = np.zeros((side, side), dtype=np.uint8)
    mask[side // 3: 2 * side // 3, side // 3: 2 * side // 3] = 255
    return image, mask


class _ServiceCase(unittest.TestCase):
    """Random checkpoints once per class; every service on the CPU, without cache releases."""

    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="ms_zits_test_")
        cls.dir = Path(cls._tmp.name)
        cls.files = _save_random_checkpoints(cls.dir)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def setUp(self) -> None:
        patches = (
            mock.patch.object(zits_service, "_resolve_selected_backend_device", lambda _fallback: "cpu"),
            mock.patch.object(zits_service, "_clear_torch_cache", lambda: None),
        )
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)


class CheckpointKeyTests(_ServiceCase):
    def test_saved_key_sets_equal_the_vendored_networks(self) -> None:
        ftr = torch.load(self.files["ftr"], map_location="cpu", weights_only=True)
        fresh = _ftr()
        self.assertEqual(set(ftr["generator"]), set(fresh.generator.state_dict()))
        self.assertEqual(set(ftr["str_encoder"]), set(fresh.str_encoder.state_dict()))
        tsr = torch.load(self.files["tsr"], map_location="cpu", weights_only=True)["model"]
        self.assertEqual(set(tsr), set(_tsr().state_dict()))
        # The unused causal mask buffer is a checkpoint key and must stay one.
        self.assertIn("blocks.1.attn.mask", tsr)
        ssu = torch.load(self.files["structure_upsample"], map_location="cpu", weights_only=True)["model"]
        self.assertEqual(set(ssu), set(StructureUpsampling().state_dict()))

    def test_load_networks_reproduces_the_saved_weights(self) -> None:
        files = require_model_files(self.files)
        nets = zits_service._load_networks(files, "cpu")
        saved = torch.load(self.files["tsr"], map_location="cpu", weights_only=True)["model"]
        for key, value in nets.tsr.state_dict().items():
            self.assertTrue(torch.equal(value, saved[key]), key)
        for module in (nets.tsr, nets.structure_upsample, nets.ftr, nets.wireframe):
            self.assertFalse(module.training)
            for tensor in module.parameters():
                self.assertEqual(tensor.dtype, torch.float32)

    def test_every_network_reaches_the_device_only_through_the_seam(self) -> None:
        files = require_model_files(self.files)
        with recorded_seam_placements(zits_service, lsm_hawp_loader) as calls:
            nets = zits_service._load_networks(files, GPU_TARGET)
        placed = [module for module, _device, _dtype in calls]
        self.assertEqual(len(placed), 4)
        for module in (nets.tsr, nets.structure_upsample, nets.ftr, nets.wireframe):
            self.assertTrue(any(module is seen for seen in placed), type(module).__name__)
        self.assertEqual({(device, dtype) for _module, device, dtype in calls}, {(GPU_TARGET, torch.float32)})
        # Loaded on the CPU before the placement: the recorder moved nothing, so the weights are the file's.
        saved = torch.load(self.files["structure_upsample"], map_location="cpu", weights_only=True)["model"]
        for key, value in nets.structure_upsample.state_dict().items():
            self.assertEqual(value.device.type, "cpu", key)
            self.assertTrue(torch.equal(value, saved[key]), key)


class EndToEndTests(_ServiceCase):
    def test_a_64x64_request_keeps_every_pixel_outside_the_mask(self) -> None:
        manager = SmallModelManager()
        service = ZitsInpaintService(manager)
        image, mask = _scene(64)
        rgba = np.dstack([image, np.full((64, 64), 255, dtype=np.uint8)])

        answer = service.inpaint_image_bytes(_png(rgba, "RGBA"), _png(mask, "L"), params={"inpaint_size": 512}, model_files=self.files)

        with Image.open(io.BytesIO(answer["image_png"])) as img:
            result = np.array(img.convert("RGB"))
        self.assertEqual(result.shape, (64, 64, 3))
        outside = mask == 0
        np.testing.assert_array_equal(result[outside], image[outside])
        self.assertEqual(answer["source_size"], [64, 64])
        self.assertEqual(answer["device"], "cpu")
        self.assertEqual(answer["inpaint_size"], 512)
        self.assertEqual(service.health(), {"ready": True, "model": "zits", "device": "cpu", "last_error": None})

        self.assertTrue(service.unload())
        self.assertFalse(service.unload())
        self.assertFalse(service.health()["ready"])

    def test_a_mask_covering_everything_is_a_named_error_and_the_model_stays_counted(self) -> None:
        service = ZitsInpaintService(SmallModelManager())
        image, _ = _scene(64)
        full = np.full((64, 64), 255, dtype=np.uint8)
        with self.assertRaisesRegex(ValueError, "covers the whole image"):
            service.inpaint_image_bytes(_png(image, "RGB"), _png(full, "L"), params=None, model_files=self.files)
        health = service.health()
        self.assertTrue(health["ready"])
        self.assertIn("covers the whole image", health["last_error"])

    def test_an_empty_mask_answers_the_source_without_a_lease(self) -> None:
        manager = mock.Mock()
        service = ZitsInpaintService(manager)
        image, _ = _scene(32)
        empty = np.zeros((32, 32), dtype=np.uint8)
        answer = service.inpaint_image_bytes(_png(image, "RGB"), _png(empty, "L"), params=None, model_files=self.files)
        with Image.open(io.BytesIO(answer["image_png"])) as img:
            np.testing.assert_array_equal(np.array(img.convert("RGB")), image)
        manager.begin_model_use.assert_not_called()


class RequestRefusalTests(_ServiceCase):
    def _refuse(self, model_files: object, error: type[Exception], pattern: str) -> None:
        manager = mock.Mock()
        service = ZitsInpaintService(manager)
        image, mask = _scene(32)
        with self.assertRaisesRegex(error, pattern):
            service.inpaint_image_bytes(_png(image, "RGB"), _png(mask, "L"), params=None, model_files=model_files)
        manager.begin_model_use.assert_not_called()
        self.assertFalse(service.health()["ready"])

    def test_a_missing_role_is_named(self) -> None:
        files = dict(self.files)
        del files["tsr"]
        self._refuse(files, ValueError, "missing the role.*tsr")

    def test_an_extra_role_is_named(self) -> None:
        self._refuse({**self.files, "model": self.files["ftr"]}, ValueError, "unknown role.*model")

    def test_a_relative_path_is_named(self) -> None:
        self._refuse({**self.files, "lsm_hawp": "best_lsm_hawp.pth"}, ValueError, "lsm_hawp must be an absolute path")

    def test_a_missing_file_is_named(self) -> None:
        self._refuse({**self.files, "structure_upsample": str(self.dir / "absent.pth")}, FileNotFoundError, "structure_upsample does not exist")

    def test_a_non_string_path_is_named(self) -> None:
        self._refuse({**self.files, "ftr": 5}, ValueError, "ftr must be a non-empty path string")

    def test_a_non_mapping_is_refused(self) -> None:
        self._refuse([self.files["ftr"]], ValueError, "model_files must be an object")

    def test_params(self) -> None:
        self.assertEqual(normalize_params(None), {"inpaint_size": cfg.INPAINT_SIZE_DEFAULT})
        self.assertEqual(normalize_params({}), {"inpaint_size": 1024})
        self.assertEqual(normalize_params({"inpaint_size": 10}), {"inpaint_size": 256})
        self.assertEqual(normalize_params({"inpaint_size": 99999}), {"inpaint_size": 2048})
        self.assertEqual(normalize_params({"inpaint_size": 700, "other": 1}), {"inpaint_size": 700})
        for bad in ({"inpaint_size": True}, {"inpaint_size": "1024"}, {"inpaint_size": 1.5}, [1]):
            with self.assertRaises(ValueError):
                normalize_params(bad)


class CheckpointRefusalTests(_ServiceCase):
    def _request_with(self, role: str, payload: object) -> tuple[Exception, dict]:
        """Run a request whose `role` checkpoint holds `payload`; answer the error and the manager's leases."""
        broken = self.dir / f"broken_{role}.pth"
        torch.save(payload, broken)
        self.addCleanup(broken.unlink)
        manager = SmallModelManager()
        service = ZitsInpaintService(manager)
        image, mask = _scene(32)
        with self.assertRaises(ValueError) as raised:
            service.inpaint_image_bytes(_png(image, "RGB"), _png(mask, "L"), params=None, model_files={**self.files, role: str(broken)})
        self.assertFalse(service.health()["ready"])
        return raised.exception, service.health()

    def test_a_pickled_object_is_refused_naming_the_file(self) -> None:
        error, health = self._request_with("tsr", {"model": _NotAWeight()})
        self.assertIn("broken_tsr.pth", str(error))
        self.assertIn("objects other than weights", str(error))
        self.assertIn("broken_tsr.pth", health["last_error"])

    def test_a_key_mismatch_is_refused_listing_the_keys(self) -> None:
        state = StructureUpsampling().state_dict()
        state["extra.weight"] = torch.zeros(1)
        del state["out.0.bias"]
        error, _ = self._request_with("structure_upsample", {"model": state})
        self.assertIn("missing ['out.0.bias']", str(error))
        self.assertIn("unexpected ['extra.weight']", str(error))

    def test_an_ftr_without_its_structure_encoder_is_refused(self) -> None:
        error, _ = self._request_with("ftr", {"generator": _ftr().generator.state_dict()})
        self.assertIn("no 'str_encoder' state dict", str(error))


def _fake_tsr(_model: object, img: torch.Tensor, edge: torch.Tensor, line: torch.Tensor, mask: torch.Tensor,
              iterations: int, add_v: float, mul_v: float) -> tuple[torch.Tensor, torch.Tensor]:
    """A deterministic stand-in for `SampleEdgeLineLogits`: known structure kept, the hole filled from the image."""
    del iterations, add_v, mul_v
    filled = torch.sigmoid(img.mean(dim=1, keepdim=True) * 3.0)
    return edge * (1 - mask) + filled * mask, line * (1 - mask) + (1 - filled) * mask


def _whole_square_reference(nets: single_image.ZitsNetworks, image: np.ndarray, mask: np.ndarray, device: str) -> np.ndarray:
    """The ZITS forward as it was before the per-axis extent (whole square everywhere); the identity reference."""
    from skimage.color import rgb2gray
    from skimage.feature import canny

    import cv2
    import torch.nn.functional as F

    side = int(image.shape[0])
    str_size = cfg.STR_SIZE
    img_256 = single_image.resize_square(image, str_size)
    mask_256 = cv2.resize(mask, (str_size, str_size), interpolation=cv2.INTER_AREA)
    mask_256[mask_256 > 0] = 255
    mask_512 = cv2.resize(mask, (cfg.LINE_INPUT_SIZE, cfg.LINE_INPUT_SIZE), interpolation=cv2.INTER_AREA)
    mask_512[mask_512 > 0] = 255
    edge_256 = canny(rgb2gray(img_256), sigma=cfg.CANNY_SIGMA, mask=None).astype(np.float64)
    img_512 = single_image.resize_square(image, cfg.LINE_INPUT_SIZE)
    rel_pos, direct = single_image.load_masked_position_encoding(mask)
    to_tensor = single_image._to_tensor
    image_t = to_tensor(image).unsqueeze(0).to(device)
    img_256_t = (to_tensor(img_256).unsqueeze(0) - 0.5).div(0.5).to(device)
    mask_t = to_tensor(mask).unsqueeze(0).to(device)
    mask_256_t = to_tensor(mask_256).unsqueeze(0).to(device)
    mask_512_t = to_tensor(mask_512).unsqueeze(0).to(device)
    edge_256_t = to_tensor(edge_256).unsqueeze(0).to(device)
    img_512_t = to_tensor(img_512).unsqueeze(0).to(device)
    rel_pos_t = torch.from_numpy(rel_pos.astype(np.int64)).unsqueeze(0).to(device)
    direct_t = torch.from_numpy(direct.astype(np.int64)).unsqueeze(0).to(device)
    line_256_t = single_image.wireframe_line_map(nets.wireframe, img_512_t, mask_512_t, size=str_size, mask_th=cfg.LINE_MASK_TH)
    with torch.no_grad():
        edge_pred, line_pred = single_image.SampleEdgeLineLogits(
            nets.tsr, img_256_t, edge_256_t, line_256_t, mask_256_t,
            iterations=cfg.TSR_ITERATIONS, add_v=cfg.TSR_ADD_V, mul_v=cfg.TSR_MUL_V,
        )
        if side > str_size:
            while edge_pred.shape[2] < side:
                edge_pred = torch.sigmoid((nets.structure_upsample(edge_pred)[0] + 2) * 2)
                line_pred = torch.sigmoid((nets.structure_upsample(line_pred)[0] + 2) * 2)
            edge_pred = F.interpolate(edge_pred, size=(side, side), mode='bilinear', align_corners=False)
            line_pred = F.interpolate(line_pred, size=(side, side), mode='bilinear', align_corners=False)
        predicted = nets.ftr(image_t, mask_t, edge_pred, line_pred, rel_pos_t, direct_t)
    out = predicted[0].permute(1, 2, 0).detach().cpu().numpy() * 255.0
    return np.ascontiguousarray(np.clip(np.round(out), 0, 255).astype(np.uint8))


def _whole_square_service_reference(nets: single_image.ZitsNetworks, image_rgb: np.ndarray, mask_u8: np.ndarray, inpaint_size: int) -> np.ndarray:
    """The service geometry as it was before the extent: image AND mask mirror-padded, whole-square forward."""
    fitted = mask_region.fit_working(image_rgb, mask_u8, inpaint_size)
    square_image, padding = mask_region.pad_square_mod(fitted.image, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
    square_mask, _ = mask_region.pad_square_mod(fitted.mask, cfg.PAD_MOD, cfg.MIN_WORKING_SIZE)
    predicted = _whole_square_reference(nets, square_image, square_mask, "cpu")
    return mask_region.restore_and_composite(padding.crop(predicted), image_rgb, mask_u8)


class _RecordingFtr(torch.nn.Module):
    """Wraps an FTR: records the shapes and MPE of every call, then runs it (or answers grey when `run` is off)."""

    def __init__(self, inner: FtrInpainter, run: bool) -> None:
        super().__init__()
        self.inner = inner
        self.run = run
        self.calls: list[dict[str, object]] = []

    def forward(self, image, mask, edge, line, rel_pos, direct):  # noqa: ANN001, ANN201 - mirrors FtrInpainter.forward
        self.calls.append({
            "image": tuple(image.shape), "mask": tuple(mask.shape), "edge": tuple(edge.shape), "line": tuple(line.shape),
            "rel_pos": rel_pos.clone(), "direct": direct.clone(),
        })
        if self.run:
            return self.inner(image, mask, edge, line, rel_pos, direct)
        return torch.full_like(image, 0.5)


class ExtentTests(_ServiceCase):
    """The per-axis extent of the SSU + FTR stage (the TSR replaced by `_fake_tsr`)."""

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls.nets = zits_service._load_networks(require_model_files(cls.files), "cpu")

    def setUp(self) -> None:
        super().setUp()
        patch = mock.patch.object(single_image, "SampleEdgeLineLogits", _fake_tsr)
        patch.start()
        self.addCleanup(patch.stop)

    def _nets_with(self, ftr: torch.nn.Module) -> single_image.ZitsNetworks:
        return single_image.ZitsNetworks(tsr=self.nets.tsr, structure_upsample=self.nets.structure_upsample, ftr=ftr, wireframe=self.nets.wireframe)

    def test_a_square_takes_exactly_the_whole_square_forward(self) -> None:
        # 320: one SSU doubling to 512, then down to 320; 256: no SSU at all.
        for side in (256, 320):
            with self.subTest(side=side):
                image, mask = _scene(side)
                new = single_image.inpaint_working(self.nets, image, mask, (side, side), "cpu")
                np.testing.assert_array_equal(new, _whole_square_reference(self.nets, image, mask, "cpu"))

    def test_a_square_request_is_byte_identical_to_the_former_service_path(self) -> None:
        # 300 x 300 pads to a 320 square (one SSU doubling to 512, then down to 320).
        image, mask = _scene(300)
        new = ZitsInpaintService._inpaint_locked(self.nets, image_rgb=image, mask_u8=mask, inpaint_size=1024, device="cpu")
        np.testing.assert_array_equal(new, _whole_square_service_reference(self.nets, image, mask, 1024))

    def test_a_strip_reaches_the_ftr_at_its_extent_with_the_cropped_mpe(self) -> None:
        rng = np.random.default_rng(5)
        image = rng.integers(0, 256, size=(1024, 205, 3), dtype=np.uint8)
        mask = np.zeros((1024, 205), dtype=np.uint8)
        mask[400:600, 50:150] = 255
        recorder = _RecordingFtr(self.nets.ftr, run=False)
        with mock.patch.object(single_image, "inpaint_working", wraps=single_image.inpaint_working) as forward:
            out = ZitsInpaintService._inpaint_locked(self._nets_with(recorder), image_rgb=image, mask_u8=mask, inpaint_size=1024, device="cpu")
        self.assertEqual(out.shape, image.shape)
        self.assertEqual(forward.call_args.args[1].shape, (1024, 1024, 3))
        self.assertEqual(forward.call_args.args[3], (1024, 256))
        (call,) = recorder.calls
        for key in ("image", "edge", "line"):
            self.assertEqual(call[key][2:], (1024, 256), key)
        self.assertEqual(call["mask"], (1, 1, 1024, 256))
        square_mask = forward.call_args.args[2]
        rel_pos, direct = single_image.load_masked_position_encoding(square_mask)
        np.testing.assert_array_equal(call["rel_pos"][0].numpy(), rel_pos[:1024, :256])
        np.testing.assert_array_equal(call["direct"][0].numpy(), direct[:1024, :256])

    def test_the_cropped_structure_path_equals_the_whole_square_one_on_the_extent(self) -> None:
        generator = torch.Generator().manual_seed(11)
        edge = torch.rand(1, 1, 256, 256, generator=generator)
        line = torch.rand(1, 1, 256, 256, generator=generator)
        ssu = self.nets.structure_upsample
        # 1504: three doublings (2048) then down; 800: two (1024); 288: one (512).
        for side, extent in ((1504, (1504, 320)), (1504, (320, 1504)), (800, (256, 800)), (288, (288, 256))):
            with self.subTest(side=side, extent=extent), torch.no_grad():
                whole_edge, whole_line = single_image.restore_structure(ssu, edge, line, side, (side, side))
                crop_edge, crop_line = single_image.restore_structure(ssu, edge, line, side, extent)
                self.assertEqual(tuple(crop_edge.shape), (1, 1, *extent))
                torch.testing.assert_close(crop_edge, whole_edge[:, :, : extent[0], : extent[1]], rtol=0, atol=1e-6)
                torch.testing.assert_close(crop_line, whole_line[:, :, : extent[0], : extent[1]], rtol=0, atol=1e-6)

    def test_a_hole_on_the_bottom_right_edge_continues_into_the_padding_like_the_image(self) -> None:
        # The mask mirrors with the image: the mirrored copy of the masked pixels stays a
        # hole, never known context (zero padding leaked the removed text back, measured).
        image, _ = _scene(300)
        mask = np.zeros((300, 300), dtype=np.uint8)
        mask[260:, 260:] = 255
        with mock.patch.object(single_image, "inpaint_working", side_effect=lambda _n, square, _m, extent, _d: square[: extent[0], : extent[1]].copy()) as forward:
            ZitsInpaintService._inpaint_locked(self.nets, image_rgb=image, mask_u8=mask, inpaint_size=1024, device="cpu")
        square_mask = forward.call_args.args[2]
        self.assertEqual(square_mask.shape, (320, 320))
        np.testing.assert_array_equal(square_mask[:300, :300], mask)
        self.assertTrue(square_mask[300:320, 260:300].all())
        self.assertTrue(square_mask[260:300, 300:320].all())
        self.assertFalse(square_mask[300:, :260].any())

    def test_a_strip_keeps_every_pixel_outside_the_mask(self) -> None:
        rng = np.random.default_rng(9)
        image = rng.integers(0, 256, size=(90, 600, 3), dtype=np.uint8)
        mask = np.zeros((90, 600), dtype=np.uint8)
        mask[30:89, 200:330] = 255
        out = ZitsInpaintService._inpaint_locked(self.nets, image_rgb=image, mask_u8=mask, inpaint_size=512, device="cpu")
        self.assertEqual(out.shape, image.shape)
        np.testing.assert_array_equal(out[mask == 0], image[mask == 0])
        self.assertFalse(np.array_equal(out[mask > 0], image[mask > 0]))

    def test_an_invalid_extent_is_refused(self) -> None:
        image, mask = _scene(320)
        for extent in ((128, 320), (320, 352), (320, 300)):
            with self.subTest(extent=extent), self.assertRaises(ValueError):
                single_image.inpaint_working(self.nets, image, mask, extent, "cpu")


if __name__ == "__main__":
    unittest.main()
