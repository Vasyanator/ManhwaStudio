"""
File: modules/ai_backend/inpaint/flux3_klein/test_refactor_goldens.py

Purpose:
Recorded goldens of FLUX.3 klein's observable answers, the inertness proof of
the refactors that move its code (`dev-docs/fibo_qwen_image/work_packages.md`,
P1-P3: `runtime/qwen3vl_encoder.py`, `inpaint/edit_engine/`). A refactor must
leave `fixtures/flux3_refactor_goldens.json` byte-identical and this file green;
a golden that has to change is a behaviour change, to be reviewed as one.

Sections of the fixture (one test each, `EXPECTED_SECTIONS`):
- refusal texts, type name included: wire params (`normalize_flux3_params`, its
  library reading and `.status`), region frame, `edit_region_bytes` pre-run,
  request blob (through the registered handler: `split_region_blob` and
  `require_segment_len` are private, the wire is not), format sources and
  `Flux3Options`, `large_model` lookups, run-time service refusals, GGUF
  headers of the DiT and the encoder;
- `.status` JSON (a caption served from memory included) and `.unload` through
  the registered handlers;
- `large_model_profiles` answers: the grid (3 sizes x 2 reference counts x 4
  DiT formats x 2 encoders x 2 step pairs) and the option / budget extras;
- `model_specs()`: names, components (block, state-key and item-size samples,
  tiny block orders, files), phases and their work, format rows, residency keys;
- observer traces with `health()`, the pool's counters and the result, for the
  three option sets of the package and the failure / resident / served / degraded
  sequences;
- progress frames of `edit_region_bytes`, cancels, and the answer + frames
  through the registered handler;
- the tiny `Qwen3VLConfig` encoder through the REAL manager in TEXT, VL_REFS and
  GGUF: model structure, state-key sets, key-map outputs (`encoder_structure`,
  `encoder_key_maps`), the stacked `hidden_states` hash (`encoder_stack`).

Recording:
`MS_RECORD_GOLDENS=1 venv/bin/python -m pytest modules/ai_backend/inpaint/flux3_klein/test_refactor_goldens.py -q`
rewrites the sections that run (a `-k` selection leaves the others as they are).
Without the variable the fixture is only read; a missing section is a failure.

Determinism:
- No timing: `ByteProgress` runs on a frozen clock, so a read reports its final
  frame only and the frames do not depend on how fast the disk was.
- No wall clock: `created_at` of a prompt-cache entry is only checked for shape.
- No machine path: the rig's temporary root reads `<ROOT>` and Pillow's own
  error text (it prints an object address) `<PIL>`; lookups use a fictional root.
- Inputs outside the moved code, each a legitimate reason to re-record once the
  change is reviewed: the sizes of the tiny checkpoints (a `safetensors` / `gguf`
  writer upgrade may move `dit_bytes`) and `calibration/generic.json`, whose
  FLUX.3 rows the forecasts of the profiles and the observer read.
- `encoder_stack` is bit-exact only on the machine and library versions that
  recorded it: floating-point results depend on the CPU kernels torch dispatches
  to and on the library versions. The `sha256` is compared when `platform`
  matches (that is the refactor proof, on the machine doing the refactor); on
  any other machine the per-layer `signature` is compared within
  `SIGNATURE_TOLERANCE` and one line is logged, so a fresh clone stays green.
  The weights come from `random.Random`, not torch's generator, so neither the
  CPU kernel nor transformers' init draws shift them; the forward runs on one
  thread.

Not covered here, on purpose:
- a whole run with a GGUF DiT or a GGUF encoder through the service: `ServiceRig`
  stubs the meta builds with stand-ins whose keys no real GGUF check accepts
  (GGUF files still reach `.status`, the profiles grid and the encoder goldens;
  `test_gguf.py` runs them through the manager);
- `seed: null` (`secrets.randbits`, random by contract): every run sends a seed.

Notes:
CPU only, no weights; every file goes to a temporary directory removed by the
test. The rig's real helpers of the sibling test modules are reused; this file
reads no user document.
"""

from __future__ import annotations

import hashlib
import io
import json
import logging
import os
import random
import re
import tempfile
import threading
import unittest
from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from dataclasses import fields, is_dataclass
from enum import Enum
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

import numpy as np
import torch
import transformers
from gguf import MODEL_ARCH, GGMLQuantizationType, get_tensor_name_map
from PIL import Image
from safetensors.torch import save_file
from transformers.models.qwen3_vl.modeling_qwen3_vl import Qwen3VLModel, Qwen3VLTextModel

from ...ipc.dispatcher import ProgressEmitter
from ...ipc.handlers import flux3_klein as _registers_the_handlers  # noqa: F401 - importing registers the methods
from ...ipc.protocol import METHOD_INPAINT_FLUX3_KLEIN, METHOD_INPAINT_FLUX3_KLEIN_STATUS, METHOD_INPAINT_FLUX3_KLEIN_UNLOAD
from ...ipc.registry import HandlerContext, get_handler
from ...runtime import safetensors_stream
from ...runtime._gguf_test_fixtures import FixtureTensor, make_tensor, write_gguf
from ...runtime.large_models import moves
from ...runtime.large_models.cost_tables import load_tables
from ...runtime.large_models.manager import LargeModelManager, MemoryLimitsStore
from ...runtime.large_models.spec import ComponentSpec, RequestShape
from ...runtime.large_models.tiers import AUTO_STEPS, RamStep, Steps, VramStep
from ...runtime.residency.arbiter import ResidencyArbiter
from ..edit_engine import region_host
from ..edit_engine.phases import Phase
from ..edit_engine.run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE
from . import large_model, loading, prompt_cache, region, service, wire
from . import text_encoder as te
from ._service_test_fixtures import FakeProbes, Recorder, ServiceRig
from .config import ENCODER_BF16_SOURCE, EncoderSource, GgufDit, WeightFormat, read_package_config
from .params import AeDtype, EncoderMode, Flux3Options, Flux3Request, Fp8Compute
from .prompt_cache import LIBRARY_ID, Flux3PromptCacheRequest
from .test_gguf import _ENC_LAYERS, _dit_gguf, _encode, _encoder_config, _encoder_gguf, _encoder_metadata
from .test_loading import _config_json, _source_model
from .test_prompt_cache import _write_identity
from .test_text_encoder import _text_batch, _tiny_config, _vl_batch, _write_checkpoint

log = logging.getLogger(__name__)

_Q = GGMLQuantizationType

#: The recorded answers.
GOLDEN_FILE = Path(__file__).resolve().parent / "fixtures" / "flux3_refactor_goldens.json"

#: `1` re-arms the recording (module notes); anything else only reads the fixture.
RECORD_VARIABLE = "MS_RECORD_GOLDENS"

#: Every section of the fixture: a section that silently stopped running is a failure.
EXPECTED_SECTIONS = frozenset({
    "refusals_wire",
    "refusals_region_size",
    "refusals_region",
    "refusals_blob",
    "refusals_sources",
    "refusals_large_model",
    "refusals_service",
    "refusals_gguf_dit",
    "refusals_gguf_encoder",
    "status",
    "status_served",
    "profiles_grid",
    "profiles_extras",
    "model_specs",
    "constants",
    "observer_traces",
    "progress_frames",
    "wire_run",
    "encoder_structure",
    "encoder_key_maps",
    "encoder_stack",
})

#: What `_refusal` records for a call that raised nothing.
ACCEPTED = "<accepted>"

#: A fictional package root: never opened, only printed by the lookups.
FICTIONAL_ROOT = "/fictional/flux3"
FICTIONAL_GGUF = f"{FICTIONAL_ROOT}/transformer_gguf/tiny.gguf"
FICTIONAL_ENCODER_GGUF = f"{FICTIONAL_ROOT}/text_encoder_gguf/tiny-enc.gguf"

#: Largest difference of one `encoder_stack` signature figure on another
#: machine: far above rounding noise of a few ulps, far below a changed forward.
SIGNATURE_TOLERANCE = 1e-2

#: The DiT and encoder formats of the profiles grid (GGUF rows are real tiny files).
GRID_DIT_FORMATS = ("bf16", "fp8r", "nvfp4", "q4_k_m")
GRID_ENCODERS = ("bf16", "q8_0")
GRID_SIZES = ((128, 128), (512, 768), (1024, 1024))
GRID_REFERENCES: Mapping[str, tuple[tuple[int, int], ...]] = {"1": (), "3": ((256, 256), (512, 384))}
GRID_STEPS = (AUTO_STEPS, Steps(VramStep.HALF, RamStep.RUN))

_ALL_VARIANTS = (WeightFormat.BF16, WeightFormat.FP8R, WeightFormat.NVFP4)

#: Pillow's text inside a refusal (it prints an object address); the repository's own prefix stays.
_PIL_ERROR = re.compile(r"cannot identify image file .*")

#: A decoder / block index inside a state key.
_LAYER_INDEX = re.compile(r"(?<=\.)\d+(?=\.)")


def _recording() -> bool:
    """Whether this run rewrites the fixture (`RECORD_VARIABLE` is exactly `1`)."""
    return os.environ.get(RECORD_VARIABLE) == "1"


def _read_goldens() -> dict[str, Any]:
    """The fixture as JSON; an absent file reads empty (a recording starts from nothing, a check then fails by section)."""
    try:
        return json.loads(GOLDEN_FILE.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}


def _store(section: str, value: Any) -> None:
    """Replace one section of the fixture; only ever reached under `_recording()`."""
    goldens = _read_goldens()
    goldens[section] = value
    GOLDEN_FILE.write_text(json.dumps(goldens, ensure_ascii=False, sort_keys=True, indent=1) + "\n", encoding="utf-8")


def _scrub(text: str, root: Path | None) -> str:
    """`text` without what differs between runs: the rig's root and Pillow's error wording."""
    if root is not None:
        # The full path first; a provenance label carries the directory's own (random) name.
        text = text.replace(str(root), "<ROOT>").replace(root.name, "<ROOT>")
    return _PIL_ERROR.sub("<PIL>", text)


def _plain(value: Any, root: Path | None = None) -> Any:
    """`value` as JSON-ready data with `_scrub`bed strings (enums by value, dataclasses by field, sets sorted)."""
    if isinstance(value, Enum):
        return _plain(value.value, root)
    if is_dataclass(value) and not isinstance(value, type):
        return {field.name: _plain(getattr(value, field.name), root) for field in fields(value) if not field.name.startswith("_")}
    if isinstance(value, Mapping):
        return {str(_plain(key, root)): _plain(item, root) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_plain(item, root) for item in value]
    if isinstance(value, (set, frozenset)):
        return sorted(_plain(item, root) for item in value)
    if isinstance(value, Path):
        return _scrub(str(value), root)
    if isinstance(value, str):
        return _scrub(value, root)
    return value


def _refusal(call: Callable[[], Any], root: Path | None = None) -> str:
    """`<type name>: <message>` of what `call` raises, `ACCEPTED` when it returns.

    Every exception type is caught on purpose: the type and the text ARE the
    recorded answer, and a change of either fails the comparison.
    """
    try:
        call()
    except Exception as exc:  # noqa: BLE001 - recorded and compared, see the docstring
        return _scrub(f"{type(exc).__name__}: {exc}", root)
    return ACCEPTED


def _pixels_sha256(image: Image.Image) -> str:
    """The hash of the decoded RGB pixels (never of PNG bytes: those depend on the zlib build)."""
    return hashlib.sha256(image.convert("RGB").tobytes()).hexdigest()


def _png(array: np.ndarray, mode: str) -> bytes:
    with io.BytesIO() as buffer:
        Image.fromarray(array, mode).save(buffer, format="PNG")
        return buffer.getvalue()


def _region_png(width: int = 128, height: int = 128) -> bytes:
    return _png(np.full((height, width, 3), 120, dtype=np.uint8), "RGB")


def _mask_png(width: int = 128, height: int = 128, *, solid: bool = False, empty: bool = False) -> bytes:
    mask = np.zeros((height, width), dtype=np.uint8)
    if solid:
        mask[:] = 255
    elif not empty:
        mask[32:96, 32:96] = 255
    return _png(mask, "L")


def _reference_png() -> bytes:
    return _png(np.full((64, 64, 3), 9, dtype=np.uint8), "RGB")


def _reference(side: int = 64) -> Image.Image:
    return Image.new("RGB", (side, side), (10, 20, 30))


class _GoldenCase(unittest.TestCase):
    """`check` compares (or, recording, stores) one section, key by key so a failure names the cell."""

    maxDiff = None

    def check(self, section: str, observed: Mapping[str, Any]) -> None:
        """Compare `observed` (JSON-ready after `_plain`) with the fixture's `section`, or store it when recording."""
        normalized = json.loads(json.dumps(observed, ensure_ascii=False, sort_keys=True))
        if _recording():
            _store(section, normalized)
            return
        goldens = _read_goldens()
        self.assertIn(section, goldens, f"{GOLDEN_FILE.name} has no section «{section}»; record it with {RECORD_VARIABLE}=1")
        recorded = goldens[section]
        self.assertEqual(sorted(normalized), sorted(recorded), section)
        for key, value in normalized.items():
            with self.subTest(section=section, key=key):
                self.assertEqual(value, recorded[key])


class _FrozenClock:
    """A `ByteProgress` clock that never advances: no interval report, only the final frame of a read."""

    def __call__(self) -> float:
        return 0.0


class _FrozenProgress(safetensors_stream.ByteProgress):
    """`ByteProgress` on the frozen clock."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **{**kwargs, "clock": _FrozenClock()})


class _Dispatcher:
    """Fake dispatcher: keeps the frames a real `ProgressEmitter` writes."""

    def __init__(self) -> None:
        self.frames: list[dict[str, Any]] = []

    def _write(self, header: dict[str, Any], blob: bytes = b"") -> None:
        self.frames.append(dict(header))


class _RigCase(_GoldenCase):
    """A `ServiceRig` with all three native variants, tiny GGUF formats beside them and a frozen byte clock."""

    def setUp(self) -> None:
        self.rig = ServiceRig(self, variants=_ALL_VARIANTS)
        self.root = self.rig.root
        self.service = self.rig.service
        self.dit_gguf, self.encoder_gguf = _write_gguf_formats(self.root)
        for owner in (safetensors_stream, moves):
            patcher = patch.object(owner, "ByteProgress", _FrozenProgress)
            patcher.start()
            self.addCleanup(patcher.stop)

    def _ctx(self, dispatcher: _Dispatcher | None = None) -> HandlerContext:
        ctx = HandlerContext(state=SimpleNamespace(flux3_klein=self.service), events=None, get_health_snapshot=lambda: {})
        ctx.progress_emitter = ProgressEmitter(dispatcher or _Dispatcher(), 7)  # type: ignore[attr-defined]
        return ctx

    def _status(self, params: Any) -> dict[str, Any]:
        """`.status` through its registered handler."""
        answer, _blob = get_handler(METHOD_INPAINT_FLUX3_KLEIN_STATUS)(self._ctx(), {"params": params}, b"", threading.Event())
        return answer

    def _wire_params(self, **overrides: Any) -> dict[str, Any]:
        """Params offering every format of the rig; `overrides` win."""
        return {
            "source_root": str(self.root),
            "dit_formats": [{"id": "bf16"}, {"id": "fp8r"}, {"id": "nvfp4"}, {"id": "q4_k_m", "path": str(self.dit_gguf)}],
            "text_encoder_formats": [{"id": "q8_0", "path": str(self.encoder_gguf)}],
            "prompt": "remove the text",
            **overrides,
        }


def _write_gguf_formats(root: Path) -> tuple[Path, Path]:
    """Tiny real GGUF files beside the rig's package: a DiT in the stand-in's key layout and a `qwen3vl` encoder (headers only are ever read)."""
    (root / "transformer_gguf").mkdir()
    (root / "text_encoder_gguf").mkdir()
    dit = [make_tensor("txt_in.weight", _Q.BF16, (4, 4), seed=1), make_tensor("single_blocks.0.weight", _Q.Q8_0, (4, 32), seed=2), make_tensor("single_blocks.1.weight", _Q.Q8_0, (4, 32), seed=3)]
    encoder = [make_tensor("token_embd.weight", _Q.Q8_0, (8, 32), seed=4), make_tensor("blk.0.attn_q.weight", _Q.Q8_0, (4, 32), seed=5), make_tensor("blk.1.attn_q.weight", _Q.Q8_0, (4, 32), seed=6), make_tensor("output_norm.weight", _Q.F32, (32,), seed=7)]
    dit_path = write_gguf(root / "transformer_gguf" / "tiny-Q4_K_M.gguf", dit, architecture="flux")
    encoder_path = write_gguf(root / "text_encoder_gguf" / "tiny-enc-Q8_0.gguf", encoder, architecture="qwen3vl", metadata=_encoder_metadata())
    return dit_path, encoder_path


# ---------------------------------------------------------------------------
# Refusal texts
# ---------------------------------------------------------------------------
#: name -> bad `params` (`source_root` added unless the case is about it).
_WIRE_CASES: dict[str, dict[str, Any]] = {
    "unknown_key": {"bogus": 1},
    "retired_post_field": {"feather": 3},
    "text_encoder_source_is_not_a_flux3_field": {"text_encoder_source": "stock"},
    "prompt_not_a_string": {"prompt": 5},
    "reference_max_pixels_low": {"reference_max_pixels": 1},
    "reference_max_pixels_high": {"reference_max_pixels": 1 << 40},
    "reference_max_pixels_bool": {"reference_max_pixels": True},
    "reference_max_pixels_string": {"reference_max_pixels": "big"},
    "whole_region_not_bool": {"whole_region": "yes"},
    "dit_formats_not_a_list": {"dit_formats": "bf16"},
    "dit_formats_empty": {"dit_formats": []},
    "dit_formats_entry_not_an_object": {"dit_formats": ["bf16"]},
    "dit_formats_unknown_entry_key": {"dit_formats": [{"id": "bf16", "size": 1}]},
    "dit_formats_bad_id": {"dit_formats": [{"id": "Q4 K"}]},
    "dit_formats_id_not_a_string": {"dit_formats": [{"id": 4}]},
    "dit_formats_path_not_a_string": {"dit_formats": [{"id": "q4", "path": 4}]},
    "dit_formats_duplicate": {"dit_formats": [{"id": "bf16"}, {"id": "bf16"}]},
    "dit_formats_native_with_a_path": {"dit_formats": [{"id": "bf16", "path": FICTIONAL_GGUF}]},
    "dit_formats_gguf_without_a_path": {"dit_formats": [{"id": "q4"}]},
    "dit_formats_gguf_blank_path": {"dit_formats": [{"id": "q4", "path": "  "}]},
    "dit_formats_gguf_relative_path": {"dit_formats": [{"id": "q4", "path": "tiny.gguf"}]},
    "encoder_formats_not_a_list": {"text_encoder_formats": 1},
    "encoder_formats_empty": {"text_encoder_formats": []},
    "encoder_formats_bf16_reserved": {"text_encoder_formats": [{"id": "bf16", "path": FICTIONAL_ENCODER_GGUF}]},
    "encoder_formats_relative_path": {"text_encoder_formats": [{"id": "q8_0", "path": "enc.gguf"}]},
    "encoder_formats_duplicate": {"text_encoder_formats": [{"id": "q8_0", "path": FICTIONAL_ENCODER_GGUF}, {"id": "q8_0", "path": FICTIONAL_ENCODER_GGUF}]},
    "text_encoder_format_not_offered": {"text_encoder_format": "q8_0"},
    "text_encoder_format_not_a_string": {"text_encoder_format": 1},
    "region_to_encoder_not_bool": {"region_to_encoder": "yes"},
    "references_to_encoder_not_bool": {"references_to_encoder": 1},
    "vl_refs_with_a_gguf_encoder": {"region_to_encoder": True, "references_to_encoder": True, "text_encoder_format": "q8_0", "text_encoder_formats": [{"id": "q8_0", "path": FICTIONAL_ENCODER_GGUF}]},
    "format_not_offered": {"format": "q4"},
    "format_not_a_string": {"format": 1},
    "format_outside_a_narrow_offer": {"format": "fp8r", "dit_formats": [{"id": "bf16"}]},
    "fp8_compute_bad": {"fp8_compute": "fast"},
    "ae_dtype_bad": {"ae_dtype": "float16"},
    "vram_step_bad": {"vram_step": "huge"},
    "ram_step_bad": {"ram_step": "huge"},
    "encoder_on_cpu_not_bool": {"encoder_on_cpu": 1},
    "steps_low": {"steps": 0},
    "steps_high": {"steps": 65},
    "steps_bool": {"steps": True},
    "seed_negative": {"seed": -1},
    "seed_high": {"seed": 1 << 64},
    "seed_string": {"seed": "1"},
    "prompt_library_bad_id": {"prompt_library": "Bad Id"},
    "prompt_library_foreign": {"prompt_library": "flux2_klein"},
    "precision_order_not_a_list": {"prompt_cache_precision_order": "bf16"},
    "precision_order_bad_id": {"prompt_cache_precision_order": ["Q 8"]},
    "precision_order_duplicate": {"prompt_cache_precision_order": ["bf16", "bf16"]},
    "accepted": {"prompt": "x", "format": "bf16"},
}


class WireRefusalGolden(_RigCase):
    def test_the_params_table(self) -> None:
        table: dict[str, dict[str, str]] = {}
        for name, bad in _WIRE_CASES.items():
            params = {"source_root": FICTIONAL_ROOT, **bad}
            table[name] = {
                "normalize": _refusal(lambda: wire.normalize_flux3_params(params, require_prompt=False)),
                "normalize_prompt": _refusal(lambda: wire.normalize_flux3_params(params, require_prompt=True)),
                "library": _refusal(lambda: wire.normalize_flux3_library_params(params)),
                "status": _refusal(lambda: self._status(params)),
            }
        for name, params in (("no_params", None), ("no_root", {}), ("blank_root", {"source_root": "   "}), ("root_not_a_string", {"source_root": 1}), ("not_an_object", "x"), ("empty_prompt", {"source_root": FICTIONAL_ROOT, "prompt": "  "})):
            table[name] = {
                "normalize": _refusal(lambda: wire.normalize_flux3_params(params, require_prompt=False)),  # type: ignore[arg-type]
                "normalize_prompt": _refusal(lambda: wire.normalize_flux3_params(params, require_prompt=True)),  # type: ignore[arg-type]
                "library": _refusal(lambda: wire.normalize_flux3_library_params(params)),  # type: ignore[arg-type]
                "status": _refusal(lambda: self._status(params)),
            }
        self.check("refusals_wire", table)

    def test_the_region_size_table(self) -> None:
        cases = ((128, 128), (2048, 2048), (2064, 2048), (120, 128), (128, 121), (112, 112), (128, 112), (2560, 1712), (128, 528), (528, 128), (512, 128), (0, 0))
        self.check("refusals_region_size", {f"{width}x{height}": _refusal(lambda: wire.validate_region_size(width, height)) for width, height in cases})


class RegionRefusalGolden(_RigCase):
    def _edit(self, *, image: bytes | None = None, mask: bytes | None = None, references: tuple[bytes, ...] = (), **params: Any) -> dict[str, Any]:
        return region.edit_region_bytes(self.service, _region_png() if image is None else image, _mask_png() if mask is None else mask, references, {"source_root": str(self.root), "prompt": "clean", "steps": 1, "seed": 5, **params})

    def test_the_pre_run_table(self) -> None:
        cases: dict[str, Callable[[], Any]] = {
            "empty_prompt": lambda: self._edit(prompt="  "),
            "region_off_the_grid": lambda: self._edit(image=_region_png(130, 128), mask=_mask_png(130, 128)),
            "region_too_small": lambda: self._edit(image=_region_png(112, 112), mask=_mask_png(112, 112)),
            "region_too_long": lambda: self._edit(image=_region_png(528, 128), mask=_mask_png(528, 128)),
            "region_undecodable": lambda: self._edit(image=b"not an image"),
            "mask_undecodable": lambda: self._edit(mask=b"not an image"),
            "mask_of_the_wrong_size": lambda: self._edit(mask=_mask_png(64, 64)),
            "mask_rgb": lambda: self._edit(mask=_region_png()),
            "mask_empty": lambda: self._edit(mask=_mask_png(empty=True)),
            "whole_region_with_a_partial_mask": lambda: self._edit(whole_region=True),
            "too_many_references": lambda: self._edit(references=(_reference_png(),) * 10),
            "empty_reference": lambda: self._edit(references=(_reference_png(), b"")),
            "undecodable_reference": lambda: self._edit(references=(b"not an image",)),
            "reference_nine_accepted": lambda: self._edit(references=(_reference_png(),) * 9),
        }
        self.check("refusals_region", {name: _refusal(call, self.root) for name, call in cases.items()})


class BlobRefusalGolden(_RigCase):
    """The request-blob refusals through the registered handler (`split_region_blob`, `require_segment_len`, `require_params`)."""

    def _call(self, overrides: Mapping[str, Any], *, blob: bytes | None = None, canceled: bool = False) -> None:
        image, mask = _region_png(), _mask_png()
        header: dict[str, Any] = {"image_len": len(image), "mask_len": len(mask), "reference_lens": [], "params": {"source_root": str(self.root), "prompt": "clean", "steps": 1, "seed": 5}, **overrides}
        header = {key: value for key, value in header.items() if value is not ...}
        cancel = threading.Event()
        if canceled:
            cancel.set()
        get_handler(METHOD_INPAINT_FLUX3_KLEIN)(self._ctx(), header, image + mask if blob is None else blob, cancel)

    def test_the_blob_table(self) -> None:
        image, mask = _region_png(), _mask_png()
        total = len(image) + len(mask)
        cases: dict[str, Callable[[], Any]] = {
            "image_len_absent": lambda: self._call({"image_len": ...}),
            "image_len_negative": lambda: self._call({"image_len": -1}),
            "image_len_bool": lambda: self._call({"image_len": True}),
            "image_len_string": lambda: self._call({"image_len": "1"}),
            "mask_len_absent": lambda: self._call({"mask_len": ...}),
            "mask_len_null": lambda: self._call({"mask_len": None}),
            "reference_lens_not_a_list": lambda: self._call({"reference_lens": "12"}),
            "reference_lens_too_long": lambda: self._call({"reference_lens": [1] * 10}),
            "reference_lens_zero": lambda: self._call({"reference_lens": [0]}),
            "reference_lens_negative": lambda: self._call({"reference_lens": [-1]}),
            "reference_lens_bool": lambda: self._call({"reference_lens": [True]}),
            "reference_lens_string": lambda: self._call({"reference_lens": ["1"]}),
            "lengths_short_of_the_blob": lambda: self._call({"image_len": len(image) - 1}),
            "lengths_past_the_blob": lambda: self._call({"image_len": len(image) + 1}),
            "lengths_with_a_reference_past_the_blob": lambda: self._call({"reference_lens": [4]}),
            "empty_region": lambda: self._call({"image_len": 0, "mask_len": total}),
            "empty_mask": lambda: self._call({"image_len": total, "mask_len": 0}),
            "params_not_an_object": lambda: self._call({"params": "x"}),
            "params_null_needs_a_root": lambda: self._call({"params": None}),
            "canceled_before_start": lambda: self._call({}, canceled=True),
            "reference_lens_null_accepted": lambda: self._call({"reference_lens": None}),
            "reference_lens_absent_accepted": lambda: self._call({"reference_lens": ...}),
        }
        self.check("refusals_blob", {name: _refusal(call, self.root) for name, call in cases.items()})


class SourceRefusalGolden(_GoldenCase):
    def test_the_format_sources_and_the_options(self) -> None:
        root = Path(FICTIONAL_ROOT)
        q8 = GgufDit("q8_0", Path(FICTIONAL_GGUF))
        encoder = EncoderSource("q8_0", Path(FICTIONAL_ENCODER_GGUF))
        cases: dict[str, Callable[[], Any]] = {
            "gguf_dit_native_id": lambda: GgufDit("fp8r", Path(FICTIONAL_GGUF)),
            "gguf_dit_bad_id": lambda: GgufDit("Q 8", Path(FICTIONAL_GGUF)),
            "gguf_dit_relative_path": lambda: GgufDit("q8_0", Path("tiny.gguf")),
            "encoder_bf16_with_a_path": lambda: EncoderSource("bf16", Path(FICTIONAL_ENCODER_GGUF)),
            "encoder_bad_id": lambda: EncoderSource("Q 8", Path(FICTIONAL_ENCODER_GGUF)),
            "encoder_relative_path": lambda: EncoderSource("q8_0", Path("enc.gguf")),
            "encoder_gguf_without_a_path": lambda: EncoderSource("q8_0"),
            "options_variant_not_a_format": lambda: Flux3Options(model_root=root, variant="fp8r"),  # type: ignore[arg-type]
            "options_duplicate_formats": lambda: Flux3Options(model_root=root, variant=q8, dit_formats=(q8, q8)),
            "options_variant_not_offered": lambda: Flux3Options(model_root=root, variant=q8, dit_formats=(WeightFormat.BF16,)),
            "options_encoder_not_a_source": lambda: Flux3Options(model_root=root, variant=WeightFormat.BF16, encoder="bf16"),  # type: ignore[arg-type]
            "options_encoder_not_offered": lambda: Flux3Options(model_root=root, variant=WeightFormat.BF16, encoder=encoder, encoder_formats=(ENCODER_BF16_SOURCE,)),
            "options_duplicate_encoders": lambda: Flux3Options(model_root=root, variant=WeightFormat.BF16, encoder_formats=(ENCODER_BF16_SOURCE, encoder, encoder)),
            "options_vl_refs_with_a_gguf_encoder": lambda: Flux3Options(model_root=root, variant=WeightFormat.BF16, encoder=encoder, encoder_formats=(ENCODER_BF16_SOURCE, encoder), encoder_images=ENCODER_IMAGES_ALL),
        }
        self.check("refusals_sources", {name: _refusal(call) for name, call in cases.items()})

    def test_the_large_model_lookups(self) -> None:
        options = Flux3Options(model_root=Path(FICTIONAL_ROOT), variant=WeightFormat.FP8R)
        vl = large_model.encoder_spec(EncoderMode.VL_REFS).component(large_model.COMPONENT_ENCODER)
        cases: dict[str, Callable[[], Any]] = {
            "dit_source": lambda: large_model.dit_source(options, "q8_0"),
            "encoder_source": lambda: large_model.encoder_source(options, "q8_0"),
            "pipeline_key": lambda: large_model.pipeline_key(options, "q8_0", "cpu"),
            "encoder_key": lambda: large_model.encoder_key(options, "q8_0", "cpu"),
            "auto_fp8_path": lambda: large_model.Flux3ModelOptions(options=options, device="cpu", fp8_compute=Fp8Compute.AUTO),
            "gguf_name_in_vl_mode": lambda: vl.state_keys_of("blk.0.attn_q.weight"),
            "unknown_dit_block": lambda: large_model.dit_block_order(["not_a_block"]),
        }
        self.check("refusals_large_model", {name: _refusal(call) for name, call in cases.items()})


class ServiceRefusalGolden(_GoldenCase):
    def _rig(self) -> ServiceRig:
        """A fresh rig; the bf16 variant gives the package root its `config.json`, which a GGUF DiT reads."""
        return ServiceRig(self, variants=(WeightFormat.BF16, WeightFormat.FP8R))

    def _generate(self, rig: ServiceRig, request: Flux3Request | None = None, **overrides: Any) -> Any:
        options = Flux3Options(model_root=rig.root, **{"variant": WeightFormat.FP8R, **overrides})
        return rig.service.generate(request or Flux3Request(caption="a cat"), options)

    def _case(self, rig: ServiceRig, call: Callable[[], Any]) -> dict[str, Any]:
        refusal = _refusal(call, rig.root)
        health = rig.service.health()
        return {"refusal": refusal, "last_error": _plain(health["last_error"], rig.root), "loaded": health["loaded"], "holdings": rig.large_holdings()}

    def test_the_run_time_table(self) -> None:
        table: dict[str, Any] = {}
        rig = self._rig()
        table["missing_variant"] = self._case(rig, lambda: self._generate(rig, variant=WeightFormat.NVFP4))
        rig = self._rig()
        table["vl_refs_without_references"] = self._case(rig, lambda: self._generate(rig, encoder_images=ENCODER_IMAGES_ALL))
        rig = self._rig()
        table["bad_request"] = self._case(rig, lambda: self._generate(rig, Flux3Request(caption="  ")))
        rig = self._rig()
        table["side_off_the_grid"] = self._case(rig, lambda: self._generate(rig, Flux3Request(caption="a cat", width=65)))
        rig = self._rig()
        (rig.root / "text_encoder" / "model.safetensors.index.json").unlink()
        table["encoder_weights_missing"] = self._case(rig, lambda: self._generate(rig))
        rig = self._rig()
        rig.fail_ae_build = True
        table["failed_load"] = self._case(rig, lambda: self._generate(rig))
        rig = self._rig()
        rig.probes.device_total = 1024
        table["device_too_small"] = self._case(rig, lambda: self._generate(rig))
        rig = self._rig()
        rig.probes.host_available = 1024
        table["host_tiny_streams_from_the_file"] = self._case(rig, lambda: self._generate(rig))
        rig = self._rig()
        self._generate(rig)
        rig.dits[-1].fail = True
        table["failed_denoise"] = self._case(rig, lambda: self._generate(rig))
        rig = self._rig()
        absent = GgufDit("q8_0", rig.root / "absent.gguf")
        table["gguf_dit_missing"] = self._case(rig, lambda: self._generate(rig, variant=absent, dit_formats=(absent,)))
        rig = self._rig()
        path = rig.root / "not.gguf"
        save_file({"x": torch.zeros(2)}, str(path))
        not_gguf = GgufDit("q8_0", path)
        table["gguf_dit_is_safetensors"] = self._case(rig, lambda: self._generate(rig, variant=not_gguf, dit_formats=(not_gguf,)))
        rig = self._rig()
        foreign = GgufDit("q4_k_m", _write_gguf_formats(rig.root)[0])
        table["gguf_dit_of_another_model"] = self._case(rig, lambda: self._generate(rig, variant=foreign, dit_formats=(foreign,)))
        rig = self._rig()
        encoder = EncoderSource("q8_0", rig.root / "absent-enc.gguf")
        table["gguf_encoder_missing"] = self._case(rig, lambda: self._generate(rig, encoder=encoder, encoder_formats=(ENCODER_BF16_SOURCE, encoder)))
        self.check("refusals_service", table)


class GgufHeaderRefusalGolden(_GoldenCase):
    """The GGUF header refusals, word for word (`test_gguf.py` checks them by a fragment)."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="flux3_goldens_")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        (self.root / "config.json").write_text(json.dumps(_config_json(None)), encoding="utf-8")
        self.package = read_package_config(self.root / "config.json")

    def _dit(self, name: str, tensors: list[FixtureTensor]) -> str:
        path = write_gguf(self.root / f"{name}.gguf", tensors, architecture="flux")
        return _refusal(lambda: loading.require_gguf_dit(loading.gguf_dit_layout(path, format_id="q8_0").spans, self.package, source=path, format_id="q8_0"), self.root)

    def test_the_dit_table(self) -> None:
        good, _twin = _dit_gguf(_source_model())
        quantized_norm = next(tensor.name for tensor in good if tensor.qtype == _Q.F32 and tensor.shape[0] % 32 == 0)
        not_gguf = self.root / "not.gguf"
        save_file({"x": torch.zeros(2)}, str(not_gguf))
        self.check("refusals_gguf_dit", {
            "good": self._dit("good", good),
            "missing_block_weight": self._dit("missing_block", [tensor for tensor in good if tensor.name != "ref_time_in.in_layer.weight"]),
            "missing_plain_weight": self._dit("missing_plain", [tensor for tensor in good if tensor.name != "txt_in.weight"]),
            "unexpected_tensor": self._dit("unexpected", [*good, FixtureTensor("extra.weight", _Q.F32, (4,), np.zeros(4, dtype=np.float32))]),
            "wrong_shape": self._dit("wrong_shape", [tensor if tensor.name != "final_layer.image.linear.weight" else _encode(tensor.name, _Q.BF16, torch.zeros(tensor.shape[0], 32))[0] for tensor in good]),
            "quantized_norm": self._dit("quantized_norm", [tensor if tensor.name != quantized_norm else _encode(tensor.name, _Q.Q8_0, torch.zeros(1, tensor.shape[0]))[0] for tensor in good]),
            "not_a_gguf": _refusal(lambda: loading.gguf_dit_layout(not_gguf, format_id="q8_0"), self.root),
            "absent_file": _refusal(lambda: loading.gguf_dit_layout(self.root / "absent.gguf", format_id="q8_0"), self.root),
        })

    def test_the_encoder_table(self) -> None:
        directory = self.root / "text_encoder"
        directory.mkdir()
        config = _encoder_config()
        config.save_pretrained(directory)
        tensors, _twin = _encoder_gguf(config)

        def header(name: str, kept: list[FixtureTensor] | None = None, *, architecture: str = "qwen3vl", **metadata: Any) -> str:
            path = self.root / f"enc-{name}.gguf"
            written = {key.replace("qwen3vl.", f"{architecture}."): value for key, value in _encoder_metadata().items()}
            write_gguf(path, tensors if kept is None else kept, architecture=architecture, metadata={**written, **metadata})
            return _refusal(lambda: te.require_gguf_text_encoder(path, directory, format_id="q4_k_m"), self.root)

        not_gguf = self.root / "enc-not.gguf"
        save_file({"x": torch.zeros(2)}, str(not_gguf))
        missing_config = self.root / "no_config"
        missing_config.mkdir()
        garbled_config = self.root / "garbled"
        garbled_config.mkdir()
        (garbled_config / "config.json").write_text("{", encoding="utf-8")
        no_text_config = self.root / "no_text_config"
        no_text_config.mkdir()
        (no_text_config / "config.json").write_text("{}", encoding="utf-8")
        good = write_gguf(self.root / "enc-for-config.gguf", tensors, architecture="qwen3vl", metadata=_encoder_metadata())
        self.check("refusals_gguf_encoder", {
            "good": header("good"),
            "foreign_architecture": header("arch", architecture="qwen3"),
            "too_few_blocks": header("blocks", **{"qwen3vl.block_count": 32}),
            "wrong_width": header("width", **{"qwen3vl.embedding_length": 64}),
            "wrong_head_count_kv": header("kv", **{"qwen3vl.attention.head_count_kv": 2}),
            "wrong_ffn": header("ffn", **{"qwen3vl.feed_forward_length": 8}),
            "wrong_head_dim": header("head", **{"qwen3vl.attention.key_length": 8}),
            "missing_kept_weight": header("missing", [tensor for tensor in tensors if tensor.name != "blk.5.attn_q.weight"]),
            "foreign_tensor": header("foreign", [*tensors, FixtureTensor("v.blk.0.attn_q.weight", _Q.F32, (4,), np.zeros(4, dtype=np.float32))]),
            "not_a_gguf": _refusal(lambda: te.require_gguf_text_encoder(not_gguf, directory, format_id="q4_k_m"), self.root),
            "absent_file": _refusal(lambda: te.require_gguf_text_encoder(self.root / "absent.gguf", directory, format_id="q4_k_m"), self.root),
            "absent_config": _refusal(lambda: te.require_gguf_text_encoder(good, missing_config, format_id="q4_k_m"), self.root),
            "garbled_config": _refusal(lambda: te.require_gguf_text_encoder(good, garbled_config, format_id="q4_k_m"), self.root),
            "no_text_config": _refusal(lambda: te.require_gguf_text_encoder(good, no_text_config, format_id="q4_k_m"), self.root),
        })


# ---------------------------------------------------------------------------
# `.status`, `.unload`
# ---------------------------------------------------------------------------
class StatusGolden(_RigCase):
    def test_the_status_answers(self) -> None:
        absent_dit = str(self.root / "transformer_gguf" / "absent.gguf")
        absent_encoder = str(self.root / "text_encoder_gguf" / "absent.gguf")
        table: dict[str, Any] = {
            "no_params": self._status(None),
            "no_root": self._status({}),
            "blank_root": self._status({"source_root": "  "}),
            "defaults": self._status({"source_root": str(self.root)}),
            "absent_root": self._status({"source_root": FICTIONAL_ROOT, "format": "bf16"}),
            "every_format": self._status(self._wire_params()),
            "gguf_selected": self._status(self._wire_params(format="q4_k_m", text_encoder_format="q8_0")),
            "gguf_files_absent": self._status(self._wire_params(format="q4_k_m", text_encoder_format="q8_0", dit_formats=[{"id": "q4_k_m", "path": absent_dit}], text_encoder_formats=[{"id": "q8_0", "path": absent_encoder}])),
            "vl_refs": self._status(self._wire_params(region_to_encoder=True, references_to_encoder=True)),
            "no_prompt": self._status(self._wire_params(prompt="")),
        }
        self.service.generate(Flux3Request(caption="a cat"), Flux3Options(model_root=self.root, variant=WeightFormat.FP8R))
        table["after_a_run"] = self._status(self._wire_params(format="fp8r"))
        unload = get_handler(METHOD_INPAINT_FLUX3_KLEIN_UNLOAD)
        table["unload_held"] = unload(self._ctx(), {}, b"", threading.Event())[0]
        table["unload_again"] = unload(self._ctx(), {}, b"", threading.Event())[0]
        table["after_unload"] = self._status(self._wire_params(format="fp8r"))
        (self.root / "variants" / "nvfp4" / "model.safetensors").unlink()
        table["selected_format_files_missing"] = self._status(self._wire_params(format="nvfp4"))
        self.check("status", {name: _plain(answer, self.root) for name, answer in table.items()})

    def test_the_status_of_a_served_caption(self) -> None:
        # `_write_identity` gives the package an encoder identity, so the caption the run encoded is served from memory.
        _write_identity(self.root)
        with tempfile.TemporaryDirectory(prefix="flux3_goldens_library_") as library, patch.object(prompt_cache, "program_root", lambda: Path(library)):
            cache = Flux3PromptCacheRequest(LIBRARY_ID, ("bf16", "q8_0"))
            params = self._wire_params(format="fp8r", prompt="a cat", prompt_library=LIBRARY_ID, prompt_cache_precision_order=["bf16", "q8_0"])
            before = self._status(params)
            self.service.generate(Flux3Request(caption="a cat"), Flux3Options(model_root=self.root, variant=WeightFormat.FP8R), prompt_cache=cache)
            after = self._status(params)
            other = self._status({**params, "prompt": "a dog"})
        # The one wall-clock field of an answer: the moment the run encoded.
        self.assertRegex(after["prompt_cache_entry"].pop("created_at"), r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")
        self.check("status_served", _plain({"before": before, "after": after, "another_caption": other}, self.root))


# ---------------------------------------------------------------------------
# `large_model_profiles`
# ---------------------------------------------------------------------------
class ProfilesGolden(_RigCase):
    def _profiles(self, params: dict[str, Any], shape: RequestShape, *, format: str | None = None, steps: Steps = AUTO_STEPS) -> Any:
        return _plain(self.service.large_model_profiles(params, shape, format=format, steps=steps), self.root)

    @staticmethod
    def _shape(width: int, height: int, extra: tuple[tuple[int, int], ...] = ()) -> RequestShape:
        return RequestShape(width, height, references=((width, height), *extra), prompt_tokens=64, steps=4)

    def test_the_grid(self) -> None:
        cells: dict[str, Any] = {}
        for width, height in GRID_SIZES:
            for count, extra in GRID_REFERENCES.items():
                shape = self._shape(width, height, extra)
                for dit in GRID_DIT_FORMATS:
                    for encoder in GRID_ENCODERS:
                        for steps in GRID_STEPS:
                            params = self._wire_params(format=dit, text_encoder_format=encoder)
                            cell = f"{width}x{height}|refs={count}|dit={dit}|enc={encoder}|{steps.vram.value}/{steps.ram.value}"
                            cells[cell] = self._profiles(params, shape, format=dit, steps=steps)
        self.assertEqual(len(cells), 3 * 2 * 4 * 2 * 2)
        self.check("profiles_grid", cells)

    def _budget(self, *, device: int, host: int) -> Any:
        self.rig.probes.device_total, self.rig.probes.host_available = device, host
        try:
            return self._profiles(self._wire_params(format="fp8r"), self._shape(1024, 1024))
        finally:
            self.rig.probes.device_total, self.rig.probes.host_available = 1 << 44, 1 << 44

    def test_the_extras(self) -> None:
        shape = self._shape(512, 512, ((256, 256),))
        gib = 1 << 30
        table: dict[str, Any] = {
            "format_none_is_the_selected_one": self._profiles(self._wire_params(format="nvfp4"), shape),
            "default_params": self._profiles({"source_root": str(self.root)}, shape),
            "no_prompt": self._profiles(self._wire_params(prompt=""), shape),
            "unknown_prompt_tokens": self._profiles(self._wire_params(), RequestShape(512, 512)),
            "vl_refs_bfloat16": self._profiles(self._wire_params(region_to_encoder=True, references_to_encoder=True, ae_dtype="bfloat16"), shape),
            "vl_refs_gguf_row_is_unavailable": self._profiles(self._wire_params(region_to_encoder=True, references_to_encoder=True), shape, format="q4_k_m"),
            "encoder_on_the_card": self._profiles(self._wire_params(encoder_on_cpu=False), shape),
            "reference_cap": self._profiles(self._wire_params(reference_max_pixels=256 * 256), shape),
            "steps_max_keep": self._profiles(self._wire_params(), shape, steps=Steps(VramStep.MAX, RamStep.KEEP)),
            "steps_min_min": self._profiles(self._wire_params(), shape, steps=Steps(VramStep.MIN, RamStep.MIN)),
            "device_12_gib": self._budget(device=12 * gib, host=64 * gib),
            "device_6_gib": self._budget(device=6 * gib, host=64 * gib),
            "host_8_gib": self._budget(device=24 * gib, host=8 * gib),
            "device_1_mib_refused": self._budget(device=1 << 20, host=64 * gib),
            "host_1_mib_refused": self._budget(device=24 * gib, host=1 << 20),
            "format_not_available": _refusal(lambda: self._profiles(self._wire_params(dit_formats=[{"id": "fp8r"}]), shape, format="nvfp4"), self.root),
        }
        options = Flux3Options(model_root=self.root, variant=WeightFormat.FP8R)
        self.service.generate(Flux3Request(caption="remove the text", references=(_reference(),)), options)
        table["after_a_run_resident"] = self._profiles(self._wire_params(format="fp8r"), shape)
        self.check("profiles_extras", table)


# ---------------------------------------------------------------------------
# `model_specs()`
# ---------------------------------------------------------------------------
#: State / file keys every component's rules are sampled on.
_SPEC_KEYS = (
    "content_mode_blocks.image.0.attn.weight",
    "content_mode_blocks.image_cond.1.attn.weight",
    "txt_mode_blocks.2.attn.weight",
    "single_blocks.10.attn.weight",
    "txt_in.weight",
    "final_layer.image.linear.weight",
    "single_blocks.0.attn.weight_scale",
    "model.language_model.layers.0.self_attn.q_proj.weight",
    "model.language_model.layers.32.mlp.up_proj.weight",
    "model.language_model.layers.33.mlp.up_proj.weight",
    "model.language_model.embed_tokens.weight",
    "model.language_model.norm.weight",
    "model.visual.blocks.0.attn.qkv.weight",
    "lm_head.weight",
    "layers.3.self_attn.q_proj.weight",
    "language_model.layers.3.self_attn.q_proj.weight",
    "visual.blocks.0.attn.qkv.weight",
    "blk.3.attn_q.weight",
    "blk.33.attn_q.weight",
    "token_embd.weight",
    "output_norm.weight",
    "bn.running_mean",
    "decoder.up.0.weight",
)

_SPEC_TOKENS = ("F16", "BF16", "F32", "F64", "U8", "F8_E4M3", "F8_E5M2", "I32")

#: Tiny block orders per component (reversed on purpose: the rule must sort them).
_SPEC_BLOCKS: Mapping[str, tuple[str, ...]] = {
    large_model.COMPONENT_DIT: ("single_blocks.10", "single_blocks.2", "txt_mode_blocks.1", "content_mode_blocks.image_cond.1", "content_mode_blocks.image.1", "txt_mode_blocks.0", "content_mode_blocks.image_cond.0", "content_mode_blocks.image.0"),
    large_model.COMPONENT_ENCODER: ("layers.10", "layers.9", "layers.1"),
    large_model.COMPONENT_AE: (),
}

_SPEC_SHAPES: Mapping[str, RequestShape] = {
    "no_references": RequestShape(1024, 768, prompt_tokens=100, steps=4),
    "unknowns": RequestShape(512, 512),
    "references": RequestShape(512, 512, references=((512, 512), (3000, 200), (65, 129)), prompt_tokens=5000, steps=2),
    # Both sides of a padding boundary (80 tokens) in VL mode with one capped
    # reference: the padded length alone would hide a token count off by one.
    "pad_boundary_below": RequestShape(512, 512, references=((512, 512),), prompt_tokens=62, steps=2),
    "pad_boundary_above": RequestShape(512, 512, references=((512, 512),), prompt_tokens=63, steps=2),
}


def _component_facts(component: ComponentSpec) -> dict[str, Any]:
    """Every rule of `component` over the sampled keys (a refusal recorded as its text)."""

    def state_keys(key: str) -> Any:
        try:
            return list(component.state_keys_of(key))
        except ValueError as exc:
            return f"ValueError: {exc}"

    return {
        "role": component.role,
        "exec_devices_allowed": component.exec_devices_allowed,
        "block_of": {key: component.block_of(key) for key in _SPEC_KEYS},
        "state_keys_of": {key: state_keys(key) for key in _SPEC_KEYS},
        "device_itemsize": {key: {token: component.device_itemsize(key, token) for token in _SPEC_TOKENS} for key in _SPEC_KEYS},
        "ordered_blocks": component.ordered_blocks(_SPEC_BLOCKS[component.name]),
        "loadable": [component.build_meta is not None, component.convert is not None],
    }


class SpecGolden(_RigCase):
    def _model_options(self, **overrides: Any) -> large_model.Flux3ModelOptions:
        gguf_dit = GgufDit("q4_k_m", self.dit_gguf)
        gguf_encoder = EncoderSource("q8_0", self.encoder_gguf)
        options = Flux3Options(**{"model_root": self.root, "variant": WeightFormat.FP8R, "dit_formats": (WeightFormat.BF16, WeightFormat.FP8R, WeightFormat.NVFP4, gguf_dit), "encoder_formats": (ENCODER_BF16_SOURCE, gguf_encoder), **overrides})
        return large_model.Flux3ModelOptions(options=options, device="cpu", fp8_compute=Fp8Compute.DEQUANT)

    def test_the_specs(self) -> None:
        gguf_encoder = EncoderSource("q8_0", self.encoder_gguf)
        option_sets = {
            "defaults": self._model_options(),
            "encoder_on_the_card": self._model_options(encoder_on_cpu=False),
            "gguf_encoder": self._model_options(encoder=gguf_encoder),
            "vl_refs_bfloat16_capped": self._model_options(encoder_images=ENCODER_IMAGES_ALL, ae_dtype=AeDtype.BFLOAT16, reference_max_pixels=256 * 256, vl_ref_max_pixels=128 * 128),
        }
        specs = large_model.model_specs()
        answer: dict[str, Any] = {"names": list(specs)}
        for name, spec in specs.items():
            answer[name] = {
                "family": spec.family,
                "fallbacks": [fallback.name for fallback in spec.fallbacks],
                "components": {component.name: _component_facts(component) for component in spec.components},
                # The fields of `PhaseWork` by name: a field a later package adds with a neutral default is not a behaviour change.
                "phases": [
                    {
                        "name": phase.name,
                        "uses": phase.uses,
                        "compute": phase.compute,
                        "work": {
                            f"{option_name}|{shape_name}": (lambda work: {"tokens": work.tokens, "pixels": work.pixels, "passes": work.passes, "variant": work.variant, "extra_device_bytes": work.extra_device_bytes})(phase.work(shape, model_options))
                            for option_name, model_options in option_sets.items()
                            for shape_name, shape in _SPEC_SHAPES.items()
                        },
                    }
                    for phase in spec.phases
                ],
                "per_options": {
                    option_name: {
                        "host_pin": spec.host_pin(model_options),
                        "formats": spec.formats(model_options),
                        "keys": {weight_format: spec.key(model_options, weight_format, "cuda:0") for weight_format in spec.formats(model_options)},
                        "files": {component.name: {weight_format: list(component.files(model_options, weight_format)) for weight_format in spec.formats(model_options) if spec.formats(model_options)[weight_format].available} for component in spec.components},
                    }
                    for option_name, model_options in option_sets.items()
                },
            }
        self.check("model_specs", _plain(answer, self.root))

    def test_the_constants_a_refactor_moves(self) -> None:
        self.check("constants", _plain({
            "pair": large_model.FLUX3_PAIR,
            "encoder_keep_layers": te.ENCODER_KEEP_LAYERS,
            "vl_pixels_per_token": te.VL_PIXELS_PER_TOKEN,
            "wire_fields": wire.FIELDS,
            "max_extra_references": wire.MAX_EXTRA_REFERENCES,
            "progress_stages": region_host.progress_stages(),
            "phases": [(phase.name, phase.value) for phase in Phase],
            "file_components": {component: region_host.file_component_id(component) for component in ("dit", "encoder", "ae", "other")},
            "caption_bounds": {caption: large_model.caption_token_bound(caption) for caption in ("", "a cat", "кот")},
            "reference_pixel_bounds": {f"{width}x{height}|{count}|{cap}": large_model.reference_pixel_bound(width, height, count=count, max_pixels=cap) for width, height, count, cap in ((64, 64, 1, None), (5000, 5000, 1, None), (3000, 200, 2, None), (65, 129, 2, 4096), (1024, 1024, 1, 256 * 256))},
        }))


# ---------------------------------------------------------------------------
# Observer traces
# ---------------------------------------------------------------------------
class ObserverTraceGolden(_RigCase):
    def _options(self, **overrides: Any) -> Flux3Options:
        return Flux3Options(**{"model_root": self.root, "variant": WeightFormat.FP8R, **overrides})

    def _result(self, result: service.Flux3Result) -> dict[str, Any]:
        facts = {field.name: getattr(result, field.name) for field in fields(result) if field.name != "image"}
        return _plain({**facts, "image_size": result.image.size, "image_sha256": _pixels_sha256(result.image)}, self.root)

    def _trace(self, recorder: Recorder) -> list[Any]:
        """The events in order; an `end` shows only what it adds to its `begin` when it repeats the rest (the contract), else everything."""
        begins: dict[Phase, dict[str, Any]] = {}
        trace: list[Any] = []
        for phase, event, info in recorder.events:
            if event == "begin":
                begins[phase] = info
                trace.append([phase.value, event, _plain(info, self.root)])
                continue
            added = {key: value for key, value in info.items() if key not in begins[phase]}
            repeated = {key: value for key, value in info.items() if key in begins[phase]}
            trace.append([phase.value, event, _plain(added if repeated == begins[phase] else info, self.root)])
        return trace

    def _generate(self, options: Flux3Options, request: Flux3Request, *, cache: Flux3PromptCacheRequest | None = None) -> dict[str, Any]:
        """One call: its trace, what it returned or raised, `health()` and the pool's counters after it."""
        recorder = Recorder()
        steps: list[list[int]] = []
        kwargs: dict[str, Any] = {} if cache is None else {"prompt_cache": cache}
        outcome: dict[str, Any] = {}
        try:
            outcome["result"] = self._result(self.service.generate(request, options, observer=recorder, step_callback=lambda step, total: steps.append([step, total]), **kwargs))
        except (RuntimeError, ValueError, FileNotFoundError) as exc:
            outcome["raised"] = _scrub(f"{type(exc).__name__}: {exc}", self.root)
        return {"trace": self._trace(recorder), **outcome, "denoise_steps": steps, "health": _plain(self.service.health(), self.root), "holdings": self.rig.large_holdings()}

    def test_the_traces(self) -> None:
        table: dict[str, Any] = {}
        # The three option sets of the package.
        table["text_fp8r_auto"] = self._generate(self._options(), Flux3Request(caption="a cat"))
        self.service.unload()
        table["vl_refs_bf16_bfloat16_phase_run"] = self._generate(
            self._options(variant=WeightFormat.BF16, encoder_images=ENCODER_IMAGES_ALL, ae_dtype=AeDtype.BFLOAT16, vram_step=VramStep.PHASE, ram_step=RamStep.RUN),
            Flux3Request(caption="edit it", references=(_reference(),)),
        )
        self.service.unload()
        table["nvfp4_min_min_two_refs_on_the_card"] = self._generate(
            self._options(variant=WeightFormat.NVFP4, vram_step=VramStep.MIN, ram_step=RamStep.MIN, encoder_on_cpu=False, reference_max_pixels=64 * 64),
            Flux3Request(caption="mix them", references=(_reference(128), _reference(32)), width=96, height=64, seed=7, steps=3),
        )
        self.service.unload()
        # The sequences a refactor of the shared service core can bend.
        options = self._options(vram_step=VramStep.MAX, ram_step=RamStep.KEEP)
        self._generate(options, Flux3Request(caption="a cat"))
        table["second_call_resident"] = self._generate(options, Flux3Request(caption="a cat"))
        dit = self.rig.dits[-1]
        original = type(dit).forward
        failures = [torch.OutOfMemoryError("CUDA out of memory. Tried to allocate 4096 B")]

        def flaky(module: Any, packed: Any, timesteps_ref: torch.Tensor) -> torch.Tensor:
            if failures:
                raise failures.pop()
            return original(module, packed, timesteps_ref)

        with patch.object(type(dit), "forward", flaky):
            table["degraded_after_a_device_failure"] = self._generate(options, Flux3Request(caption="a cat"))
        self.service.unload()
        self._generate(self._options(), Flux3Request(caption="a cat"))
        self.rig.dits[-1].fail = True
        table["failed_denoise"] = self._generate(self._options(), Flux3Request(caption="a cat"))
        self.service.unload()
        self.rig.fail_ae_build = True
        table["failed_load"] = self._generate(self._options(), Flux3Request(caption="a cat"))
        self.rig.fail_ae_build = False
        self.service.unload()
        table["refused_vl_refs_without_references"] = self._generate(self._options(encoder_images=ENCODER_IMAGES_ALL), Flux3Request(caption="a cat"))
        _write_identity(self.root)
        with tempfile.TemporaryDirectory(prefix="flux3_goldens_library_") as library, patch.object(prompt_cache, "program_root", lambda: Path(library)):
            cache = Flux3PromptCacheRequest(LIBRARY_ID, ("bf16", "q8_0"))
            table["caption_encoded_then_remembered"] = self._generate(self._options(), Flux3Request(caption="a served cat"), cache=cache)
            table["caption_served_from_memory"] = self._generate(self._options(), Flux3Request(caption="a served cat"), cache=cache)
        self.check("observer_traces", table)


# ---------------------------------------------------------------------------
# Progress frames
# ---------------------------------------------------------------------------
class ProgressFramesGolden(_RigCase):
    def _edit(self, *, cancel_on: Callable[[list[dict[str, Any]]], bool] | None = None, references: tuple[bytes, ...] = (), **params: Any) -> dict[str, Any]:
        """One `edit_region_bytes`: the frames in order, the answer (pixels as a hash) or the refusal."""
        frames: list[dict[str, Any]] = []

        def progress(phase: str, step: int, total: int, label: str, *, stage: str | None = None, **file: Any) -> None:
            frames.append({"phase": phase, "step": step, "total": total, "label": label, "stage": stage, **file})

        outcome: dict[str, Any] = {}
        try:
            answer = region.edit_region_bytes(
                self.service,
                _region_png(),
                _mask_png(),
                references,
                {"source_root": str(self.root), "prompt": "remove the text", "steps": 2, "seed": 5, **params},
                progress_callback=progress,
                should_cancel=None if cancel_on is None else (lambda: cancel_on(frames)),
            )
        except service.Flux3Canceled as exc:
            outcome["canceled"] = str(exc)
        else:
            with Image.open(io.BytesIO(answer.pop("image_png"))) as image:
                outcome["answer"] = {**answer, "image_size": image.size, "image_sha256": _pixels_sha256(image)}
        return _plain({"frames": frames, **outcome}, self.root)

    def test_the_frames(self) -> None:
        references = (_reference_png(), _reference_png())
        table: dict[str, Any] = {
            "cold_fp8r": self._edit(format="fp8r"),
            "warm_fp8r": self._edit(format="fp8r"),
        }
        self.service.unload()
        table["bf16_vl_refs_bfloat16_two_references"] = self._edit(format="bf16", region_to_encoder=True, references_to_encoder=True, ae_dtype="bfloat16", references=references)
        self.service.unload()
        table["phase_run_cold"] = self._edit(format="nvfp4", vram_step="phase", ram_step="run")
        table["phase_run_warm"] = self._edit(format="nvfp4", vram_step="phase", ram_step="run")
        self.service.unload()
        table["min_min_cold"] = self._edit(format="fp8r", vram_step="min", ram_step="min")
        table["min_min_reread"] = self._edit(format="fp8r", vram_step="min", ram_step="min")
        self.service.unload()
        table["canceled_at_prepare"] = self._edit(format="fp8r", cancel_on=lambda frames: True)
        table["canceled_at_the_encode_begin"] = self._edit(format="fp8r", cancel_on=lambda frames: any(frame["stage"] == Phase.ENCODER_LOAD.value and "file_step" not in frame for frame in frames))
        table["canceled_at_a_denoise_step"] = self._edit(format="fp8r", cancel_on=lambda frames: any(frame["stage"] == Phase.DENOISE.value and frame["step"] == 1 for frame in frames))
        table["follow_up_after_a_cancel"] = self._edit(format="fp8r")
        self.check("progress_frames", table)

    def test_the_wire_run(self) -> None:
        image, mask, reference = _region_png(), _mask_png(), _reference_png()
        dispatcher = _Dispatcher()
        header = {"image_len": len(image), "mask_len": len(mask), "reference_lens": [len(reference)], "params": {"source_root": str(self.root), "prompt": "clean", "steps": 2, "seed": 5, "format": "fp8r"}}
        answer, blob = get_handler(METHOD_INPAINT_FLUX3_KLEIN)(self._ctx(dispatcher), header, image + mask + reference, threading.Event())
        with Image.open(io.BytesIO(blob)) as decoded:
            pixels = {"size": decoded.size, "sha256": _pixels_sha256(decoded), "image_len_matches": answer.pop("image_len") == len(blob)}
        # `v` is the protocol version, a fact of the wire and not of FLUX.3: a bump must not read as a regression.
        # The run's memory record (protocol 31): exactly one, the last frame before the terminal. Its
        # figures are machine and time facts, so it is checked here and left out of the golden.
        reports = [index for index, frame in enumerate(dispatcher.frames) if "memory_report" in frame]
        self.assertEqual(reports, [len(dispatcher.frames) - 1])
        self.assertEqual(dispatcher.frames[-1]["memory_report"]["schema"], 1)
        frames = [{key: value for key, value in frame.items() if key != "v"} for frame in dispatcher.frames if "memory_report" not in frame]
        self.check("wire_run", _plain({"answer": answer, "image": pixels, "frames": frames}, self.root))


# ---------------------------------------------------------------------------
# The tiny encoder
# ---------------------------------------------------------------------------
def _seed_parameters(model: torch.nn.Module) -> None:
    """Fill every parameter from `random.Random(<its name>)`: independent of torch's generator, of the CPU kernels and of transformers' init draws."""
    with torch.no_grad():
        for name, parameter in model.named_parameters():
            rng = random.Random(f"flux3-refactor-golden:{name}")
            values = [rng.gauss(0.0, 0.2) for _ in range(parameter.numel())]
            parameter.copy_(torch.tensor(values, dtype=parameter.dtype).reshape(parameter.shape))


def _write_gguf_package(root: Path) -> EncoderSource:
    """A package holding only `text_encoder/config.json` and a seeded `qwen3vl` GGUF of the kept and dropped blocks; returns its source."""
    directory = root / "text_encoder"
    directory.mkdir(parents=True)
    config = _encoder_config()
    config.save_pretrained(directory)
    model = Qwen3VLTextModel(config.text_config).eval()
    _seed_parameters(model)
    name_map = get_tensor_name_map(MODEL_ARCH.QWEN3, _ENC_LAYERS)
    tensors: list[FixtureTensor] = []
    cycle = (_Q.Q8_0, _Q.Q4_0, _Q.Q5_0)
    for index, (key, value) in enumerate(model.state_dict().items()):
        gguf_name = name_map.get_name(f"model.{key}", try_suffixes=(".weight", ".bias"))
        assert gguf_name is not None, key
        tensors.append(_encode(gguf_name, _Q.F32 if value.dim() == 1 else cycle[index % len(cycle)], value)[0])
    (root / "text_encoder_gguf").mkdir()
    return EncoderSource("q8_0", write_gguf(root / "text_encoder_gguf" / "tiny-enc.gguf", tensors, architecture="qwen3vl", metadata=_encoder_metadata()))


def _key_set(keys: list[str]) -> dict[str, Any]:
    """A key list as its count, the hash of the sorted names and the layer-collapsed patterns (readable, and small next to 33 copies of a layer)."""
    patterns: dict[str, int] = {}
    for key in sorted(keys):
        pattern = _LAYER_INDEX.sub("N", key)
        patterns[pattern] = patterns.get(pattern, 0) + 1
    return {"count": len(keys), "sha256": hashlib.sha256("\n".join(sorted(keys)).encode("utf-8")).hexdigest(), "patterns": patterns}


def _platform() -> dict[str, str]:
    """What the bit-exact `encoder_stack` hash depends on (module notes)."""
    return {"torch": torch.__version__, "transformers": transformers.__version__, "cpu": torch.backends.cpu.get_cpu_capability()}


@contextmanager
def _one_thread() -> Iterator[None]:
    """Run the forward on one thread (the reduction order of a parallel sum is not part of the contract)."""
    threads = torch.get_num_threads()
    torch.set_num_threads(1)
    try:
        yield
    finally:
        torch.set_num_threads(threads)


def _stack_facts(tokens: torch.Tensor) -> dict[str, Any]:
    """The `[L, 8 * hidden]` stack: shape, dtype, exact hash and the per-layer mean / std signature."""
    values = tokens.detach().float()
    layers = values.reshape(values.shape[0], 8, -1).permute(1, 0, 2).flatten(1)
    return {
        "shape": list(tokens.shape),
        "dtype": str(tokens.dtype),
        "sha256": hashlib.sha256(values.numpy().tobytes()).hexdigest(),
        "signature": [[round(float(layer.mean()), 4), round(float(layer.std()), 4)] for layer in layers],
    }


class EncoderGolden(_GoldenCase):
    """The tiny encoder through the real manager: real meta builds, key maps, fills and forwards."""

    runs: dict[str, dict[str, Any]]
    checkpoint_keys: list[str]
    standalone: dict[str, Any]

    @classmethod
    def setUpClass(cls) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="flux3_goldens_encoder_")
        cls.addClassCleanup(tmp.cleanup)
        root = Path(tmp.name)
        text_root = root / "shards"
        (text_root / "text_encoder").mkdir(parents=True)
        config = _tiny_config()
        full = Qwen3VLModel(config).eval()
        _seed_parameters(full)
        state = _write_checkpoint(text_root / "text_encoder", config, full)
        cls.checkpoint_keys = sorted(state)
        gguf_root = root / "gguf"
        gguf_source = _write_gguf_package(gguf_root)
        probes = FakeProbes()
        manager = LargeModelManager(ResidencyArbiter(probes, admission_wait_s=0.0), limits_store=MemoryLimitsStore(), tables=load_tables("generic"), probes=probes, device_class=lambda device: "test_class", host_device=lambda device: False)
        for name, spec in large_model.model_specs().items():
            manager.register(spec, model=name)
        shape = RequestShape(width=64, height=64, prompt_tokens=16, steps=2)

        def run(model_root: Path, mode: EncoderMode, source: EncoderSource, batch: te.TokenBatch) -> dict[str, Any]:
            options = Flux3Options(model_root=model_root, variant=WeightFormat.BF16, encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source) if source.is_gguf else (ENCODER_BF16_SOURCE,), encoder_images=ENCODER_IMAGES_ALL if mode is EncoderMode.VL_REFS else ENCODER_IMAGES_NONE)
            model_options = large_model.Flux3ModelOptions(options=options, device="cpu", fp8_compute=Fp8Compute.DEQUANT)
            session = manager.acquire(large_model.encoder_model_name(mode), model_options, shape, device="cpu", format=source.id, steps=Steps(VramStep.MAX, RamStep.KEEP))

            def phase(ctx: Any) -> dict[str, Any]:
                model = ctx.module(large_model.COMPONENT_ENCODER)
                handle = te.TextEncoderHandle(model=model, processor=None, mode=mode, device=torch.device(ctx.exec_device(large_model.COMPONENT_ENCODER)), keep_layers=te.ENCODER_KEEP_LAYERS)
                language = model if mode is EncoderMode.TEXT else model.language_model
                encoded = te.run_text_encoder(handle, batch)
                return {
                    "structure": {
                        "class": type(model).__name__,
                        "layers": len(language.layers),
                        "num_hidden_layers": language.config.num_hidden_layers,
                        "attn_implementation": language.config._attn_implementation,
                        "layer_types": len(getattr(language.config, "layer_types", None) or ()),
                        "embed_class": type(language.embed_tokens).__name__,
                        "q_proj_class": type(language.layers[0].self_attn.q_proj).__name__,
                        "has_visual": hasattr(model, "visual"),
                        "state_keys": _key_set(list(model.state_dict())),
                        "real_length": encoded.real_length,
                        "ids_shape": list(encoded.ids.shape),
                    },
                    "stack": _stack_facts(encoded.tokens),
                }

            try:
                with session:
                    return session.run_phase(large_model.PHASE_ENCODE, phase)
            finally:
                manager.unload()

        with _one_thread():
            cls.runs = {
                "text": run(text_root, EncoderMode.TEXT, ENCODER_BF16_SOURCE, _text_batch()),
                "vl_refs_text_batch": run(text_root, EncoderMode.VL_REFS, ENCODER_BF16_SOURCE, _text_batch()),
                "vl_refs": run(text_root, EncoderMode.VL_REFS, ENCODER_BF16_SOURCE, _vl_batch()),
                "gguf": run(gguf_root, EncoderMode.TEXT, gguf_source, _text_batch()),
            }
        cls.standalone = {mode.value: _plain(te.load_text_encoder_model(text_root / "text_encoder", mode=mode, device="cpu", dtype=torch.float32)[1]) for mode in EncoderMode}

    def test_the_structure(self) -> None:
        self.check("encoder_structure", {**{name: run["structure"] for name, run in self.runs.items()}, "standalone_fill_reports": self.standalone})

    def test_the_key_maps(self) -> None:
        keep = te.ENCODER_KEEP_LAYERS
        samples = [key for key in _SPEC_KEYS if key.startswith(("model.", "lm_head"))]
        keys = self.checkpoint_keys
        answer: dict[str, Any] = {}
        for mode in EncoderMode:
            mapped = te.encoder_key_map(mode, keep)
            answer[mode.value] = {
                "samples": {key: mapped(key) for key in samples},
                "checkpoint": _key_set([found for found in map(mapped, keys) if found is not None]),
                "skipped": _key_set([key for key in keys if mapped(key) is None]),
            }
        answer["config_text_32"] = {key: te.text_mode_key_map(32)(key) for key in samples}
        answer["config_vl_32"] = {key: te.vl_mode_key_map(32)(key) for key in samples}
        component = large_model.encoder_spec(EncoderMode.TEXT).component(large_model.COMPONENT_ENCODER)
        names = ("token_embd.weight", "output_norm.weight", "blk.0.attn_norm.weight", "blk.0.attn_q.weight", "blk.0.attn_k.weight", "blk.0.attn_v.weight", "blk.0.attn_output.weight", "blk.0.ffn_norm.weight", "blk.0.ffn_gate.weight", "blk.0.ffn_up.weight", "blk.0.ffn_down.weight", "blk.32.attn_q.weight", "blk.33.attn_q.weight", "blk.35.ffn_up.weight")
        answer["gguf_names"] = {name: list(component.state_keys_of(name)) for name in names}
        self.check("encoder_key_maps", answer)

    def test_the_hidden_states_stack(self) -> None:
        observed = {"platform": _platform(), **{name: run["stack"] for name, run in self.runs.items()}}
        if _recording():
            self.check("encoder_stack", observed)
            return
        recorded = _read_goldens().get("encoder_stack")
        self.assertIsNotNone(recorded, f"{GOLDEN_FILE.name} has no section «encoder_stack»; record it with {RECORD_VARIABLE}=1")
        if recorded["platform"] == observed["platform"]:
            self.check("encoder_stack", observed)
            return
        log.info("encoder_stack: записано на %s, сейчас %s: хеш не сравнивается, только сигнатура с допуском %s", recorded["platform"], observed["platform"], SIGNATURE_TOLERANCE)
        for name, run in self.runs.items():
            with self.subTest(run=name):
                golden = recorded[name]
                self.assertEqual((run["stack"]["shape"], run["stack"]["dtype"]), (golden["shape"], golden["dtype"]))
                np.testing.assert_allclose(np.array(run["stack"]["signature"]), np.array(golden["signature"]), rtol=0.0, atol=SIGNATURE_TOLERANCE)


# ---------------------------------------------------------------------------
# The fixture itself
# ---------------------------------------------------------------------------
class FixtureFileTests(unittest.TestCase):
    def test_every_section_is_recorded(self) -> None:
        if _recording():
            self.skipTest("the sections are being recorded")
        self.assertEqual(set(_read_goldens()), EXPECTED_SECTIONS)

    def test_the_recording_is_opt_in(self) -> None:
        with patch.dict(os.environ, {RECORD_VARIABLE: "0"}):
            self.assertFalse(_recording())
        with patch.dict(os.environ, {RECORD_VARIABLE: "true"}):
            self.assertFalse(_recording())
        with patch.dict(os.environ, {RECORD_VARIABLE: "1"}):
            self.assertTrue(_recording())

    def test_no_machine_path_is_recorded(self) -> None:
        if _recording():
            self.skipTest("the sections are being recorded")
        text = GOLDEN_FILE.read_text(encoding="utf-8")
        self.assertNotIn(tempfile.gettempdir(), text)
        self.assertNotIn(str(Path.home()), text)


if __name__ == "__main__":
    unittest.main()
