"""
File: tools/large_model_calibration/vl_edit.py

Purpose:
What the `fibo2` and `qwen_image21` subcommands share: both models are one
`edit_engine.vl_service.VlEditService` over a Qwen3-VL encoder, so one matrix and
one run measure both, and each driver module is a `VlDriver` descriptor (its
package files, its region rule, its service). A region edit runs through the REAL
`service.generate` under the real large-model manager, step by step.

Key declarations:
- `VlDriver` - one model's descriptor; `FormatPair` - a DiT id and an encoder id
- `EditCombo` - one measured point (the report's combo protocol: `combo_id`,
  `grid_key`, `vram_step`, `ram_step`, `describe()`)
- `add_parser()`, `run()` - the subcommand
- `build_combos()`, `missing_inputs()`
- `forecast_edit()` - the manager's answer for the requested cell over both handles
- `run_combo()`

Matrix (`build_combos`): sizes x format pairs x encoder execution x encoder images x
the step cells.
A pair, not the cross product of DiT and encoder formats: an encoder entry of the
cost table is format `*`, so pairing the two reaches every key the cross product
reaches, in a quarter of the runs. The default cell is `auto:auto`: the fastest plan
that fits (resident on a card that holds it, juggled where it does not), which is
what a user gets.

Notes:
- `--encoder-images` (`all` default, `region`, `references`, `none`) sets
  `EditOptions.encoder_images`. The tool crops a region and attaches no reference, so
  `references` runs as `none` (`EncoderImages.effective`): the text build, which reads
  no mmproj, and its own `text` / `text_gguf` registration and calibration rows. A
  combo id names the images only when they are not `all`, so the ids of today's
  matrix stay as they were.
- `--dry-run` needs no weights, no image and no `--model-root`, and imports no torch.
- Every combo's prompt gets a fixed-width run number (`combo_prompt`). The encode
  cache outlives `unload` and would serve a repeated prompt; the width keeps the
  prompt's token bound equal over one size, so `fit` sees one `x` per size.
- The region is a center crop of `--image` (`flux2._region`). Fibo's mask rule
  (`fibo2_edit.region.grey_out`) is the region editor's, in front of the service,
  and only changes pixel values, so no measured quantity sees it.
- `forecast_edit` reaches the service's private `_plan` (the admission's own request
  shaping) and plans like `VlEditService.plan_profiles`; keep it in step.
- ROCm settings are `common.open_device`'s alone: nothing here sets an allocator or
  GGUF variable.
- torch is imported inside functions (a dry run imports none).
"""

from __future__ import annotations

import argparse
import logging
import os
import tempfile
import time
import traceback
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from modules.ai_backend.inpaint.edit_engine.formats import ENCODER_BF16, ENCODER_BF16_SOURCE, DitFile, EncoderSource
from modules.ai_backend.inpaint.edit_engine.run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EncoderImages
from modules.ai_backend.inpaint.edit_engine.vl_model import VL_PAIR, VlEditModel
from modules.ai_backend.inpaint.edit_engine.wire_fields import RegionRule
from modules.ai_backend.runtime.large_models.paired import plan_pair
from modules.ai_backend.runtime.large_models.tiers import RamStep, Steps, VramStep

from .common import parse_sizes, resolve_out, setup_logging
from .flux2 import DEFAULT_PROMPT, _cells, _region
from .measure import ComboOutcome, WorkCapture, image_stats, paired_answer, reset_device
from .recorder import StepRecorder, rss_private

log = logging.getLogger(__name__)

#: The default `--formats`: the two ends of the format range, each on both handles.
DEFAULT_FORMATS = "q4_k_m,bf16"

#: `--encoder-exec` values -> `EditOptions.encoder_on_cpu`. `gpu` leaves the placement to the steps.
ENCODER_EXEC = {"gpu": False, "cpu": True}

#: The default `--encoder-exec`.
DEFAULT_ENCODER_EXEC = ",".join(ENCODER_EXEC)

#: `--encoder-images` values -> `EditOptions.encoder_images` (the wire's `region_to_encoder` / `references_to_encoder`).
ENCODER_IMAGES: dict[str, EncoderImages] = {
    "all": ENCODER_IMAGES_ALL,
    "region": EncoderImages(region=True, references=False),
    "references": EncoderImages(region=False, references=True),
    "none": ENCODER_IMAGES_NONE,
}

#: The default `--encoder-images`: the trained layout, today's matrix.
DEFAULT_ENCODER_IMAGES = "all"

#: The AE's dtype on both models (`large_model.AE_DTYPE`; neither has a switch).
AE_DTYPE = "float32"


@dataclass(frozen=True)
class FormatPair:
    """One value of the `--formats` axis: the DiT format and the encoder format of a run (wire ids, `ms_config::EditDitFormat` / `EditEncoderFormat`)."""

    dit: str
    encoder: str


@dataclass(frozen=True)
class VlDriver:
    """One VL-encoder model as this tool sees it.

    `name` is the subcommand and the combo prefix, `title` the model's display name,
    `model` its `VlEditModel`, `options_type` / `request_type` its `EditOptions`
    subclass and request (`instruction=`, `image=`, `seed=`), `service_module` /
    `service_class` where its service lives (imported only to measure);
    `dit_files` maps a DiT id to its file below the package root, `encoder_files` a
    GGUF encoder id to its text half, `mmproj` is the GGUF encoders' vision file (the
    package layout `ai_models::external_catalog` installs); `region_rule` the frame
    rule, `default_sizes` the measured regions, `root_env` the variable that may name
    the package root, `out_prefix` the output directory's prefix.
    """

    name: str
    title: str
    model: VlEditModel
    options_type: type
    request_type: type
    service_module: str
    service_class: str
    dit_files: Mapping[str, str]
    encoder_files: Mapping[str, str]
    mmproj: str
    region_rule: RegionRule
    default_sizes: str
    root_env: str
    out_prefix: str

    def dit_source(self, root: Path, dit_id: str) -> DitFile:
        """The `DitFile` of `dit_id` under the absolute package `root`."""
        return DitFile(id=dit_id, path=root / self.dit_files[dit_id])

    def encoder_source(self, root: Path, encoder_id: str) -> EncoderSource:
        """The `EncoderSource` of `encoder_id` under the absolute package `root` (`bf16`: the package's shards)."""
        if encoder_id == ENCODER_BF16:
            return ENCODER_BF16_SOURCE
        return EncoderSource(id=encoder_id, path=root / self.encoder_files[encoder_id], vision_path=root / self.mmproj)


@dataclass(frozen=True)
class EditCombo:
    """One measured point: the subcommand `driver`, the model's cost-table `family`, the region `size`, the pair of formats, «Энкодер на CPU» (`encoder_on_cpu`), the step pair and `encoder_images` (a `ENCODER_IMAGES` label)."""

    driver: str
    family: str
    size: tuple[int, int]
    formats: FormatPair
    encoder_on_cpu: bool
    vram_step: VramStep
    ram_step: RamStep
    encoder_images: str = DEFAULT_ENCODER_IMAGES

    @property
    def steps(self) -> Steps:
        """The requested step pair."""
        return Steps(self.vram_step, self.ram_step)

    @property
    def size_label(self) -> str:
        """`WxH`."""
        return f"{self.size[0]}x{self.size[1]}"

    @property
    def encoder_exec(self) -> str:
        """The `--encoder-exec` value of this combo."""
        return next(label for label, on_cpu in ENCODER_EXEC.items() if on_cpu == self.encoder_on_cpu)

    @property
    def grid_key(self) -> str:
        """Identifier minus the two steps (the cells of one grid share it); `__img-<label>` only for images other than `all` (module notes)."""
        images = "" if self.encoder_images == DEFAULT_ENCODER_IMAGES else f"__img-{self.encoder_images}"
        return f"{self.driver}__dit-{self.formats.dit}__{self.size_label}__enc-{self.formats.encoder}-{self.encoder_exec}{images}"

    @property
    def combo_id(self) -> str:
        """ASCII file-name-safe identifier."""
        return f"{self.grid_key}__vram-{self.vram_step.value}__ram-{self.ram_step.value}"

    def describe(self) -> dict[str, Any]:
        """The report's descriptive fields of this combo."""
        return {
            "family": self.family,
            "variant": self.formats.dit,
            "size": self.size_label,
            "case": "region_edit",
            "encoder": self.formats.encoder,
            "encoder_on_cpu": self.encoder_on_cpu,
            "encoder_images": self.encoder_images,
            "ae_dtype": AE_DTYPE,
            "vram_step": self.vram_step.value,
            "ram_step": self.ram_step.value,
        }


def add_parser(subparsers: argparse._SubParsersAction, driver: VlDriver) -> argparse.ArgumentParser:
    """Register `driver`'s subcommand (help text in English)."""
    parser = subparsers.add_parser(
        driver.name,
        help=f"measure {driver.title} region edits per step through the real service",
        description=f"{driver.title} measurement through the real service, per manager step, over sizes x format pairs x encoder execution x the VRAM x RAM step cells.",
    )
    parser.add_argument("--model-root", type=Path, default=None, help=f"package root (or env {driver.root_env}); a dry run needs none")
    parser.add_argument("--image", type=Path, default=None, help="source image the regions are cropped from; a dry run needs none")
    parser.add_argument("--out", type=Path, default=None, help=f"output dir (default: new {driver.out_prefix}* in the system temp dir)")
    parser.add_argument("--sizes", default=driver.default_sizes, help=f"comma list of WxH regions (default {driver.default_sizes})")
    parser.add_argument("--formats", default=DEFAULT_FORMATS, help=f"comma list of <id> (the same id on both handles) or <dit>:<encoder>; DiT ids {list(driver.dit_files)}, encoder ids {[ENCODER_BF16, *driver.encoder_files]} (default {DEFAULT_FORMATS})")
    parser.add_argument("--encoder-exec", default=DEFAULT_ENCODER_EXEC, help=f"comma list of {list(ENCODER_EXEC)}: 'cpu' is «Энкодер на CPU», 'gpu' leaves the encoder to the steps (default {DEFAULT_ENCODER_EXEC})")
    parser.add_argument("--encoder-images", default=DEFAULT_ENCODER_IMAGES, help=f"comma list of {list(ENCODER_IMAGES)}: which images go to the encoder's vision tower ('none' encodes the prompt alone, no mmproj read; no reference is attached, so 'references' runs as 'none') (default {DEFAULT_ENCODER_IMAGES})")
    parser.add_argument("--vram-steps", default=VramStep.AUTO.value, help=f"comma list of {[step.value for step in VramStep]}")
    parser.add_argument("--ram-steps", default=RamStep.AUTO.value, help=f"comma list of {[step.value for step in RamStep]}")
    parser.add_argument("--cells", default=None, help="explicit comma list of vram:ram pairs instead of the --vram-steps x --ram-steps grid")
    parser.add_argument("--seed", type=int, default=7)
    parser.add_argument("--prompt", default=DEFAULT_PROMPT)
    parser.add_argument("--vram-cap-gib", type=float, default=None, help="the manager's vram_cap plus torch's allocator cap (see flux3 --help)")
    parser.add_argument("--device", default="discrete", help="'discrete' (never the iGPU), 'service' (General.ai_device), or cuda:N")
    parser.add_argument("--keep-learned-floors", action="store_true", help="keep the manager's learned step floors between combos")
    parser.add_argument("--dry-run", action="store_true", help="print the combos and exit (no weights, no torch import)")
    return parser


def parse_formats(value: str, driver: VlDriver) -> list[FormatPair]:
    """`--formats` -> pairs, each `<id>` or `<dit>:<encoder>`; `ValueError` naming an id `driver` lacks."""
    encoders = {ENCODER_BF16, *driver.encoder_files}
    pairs: list[FormatPair] = []
    for token in (token.strip() for token in value.split(",") if token.strip()):
        dit, sep, encoder = token.partition(":")
        pair = FormatPair(dit, encoder if sep else dit)
        if pair.dit not in driver.dit_files or pair.encoder not in encoders:
            raise ValueError(f"--formats: {token!r}: DiT ids {list(driver.dit_files)}, encoder ids {sorted(encoders)}")
        pairs.append(pair)
    if not pairs:
        raise ValueError("--formats is empty")
    return pairs


def build_combos(driver: VlDriver, args: argparse.Namespace) -> list[EditCombo]:
    """Every combo, format-major (a DiT's files stay in the page cache), the step cells innermost.

    # Raises
    `ValueError` for an unknown value, or a size outside `driver.region_rule`
    (`service.generate` would refuse it after the whole grid before it ran).
    """
    pairs = parse_formats(args.formats, driver)
    sizes = [size for size in parse_sizes(args.sizes, allow_auto=False) if size is not None]
    for width, height in sizes:
        driver.region_rule.validate(width, height, owner=driver.title)
    tokens = [token.strip() for token in args.encoder_exec.split(",") if token.strip()]
    unknown = [token for token in tokens if token not in ENCODER_EXEC]
    if unknown or not tokens:
        raise ValueError(f"--encoder-exec: unknown or empty {unknown or args.encoder_exec!r}; allowed {list(ENCODER_EXEC)}")
    images = [token.strip() for token in args.encoder_images.split(",") if token.strip()]
    unknown_images = [token for token in images if token not in ENCODER_IMAGES]
    if unknown_images or not images:
        raise ValueError(f"--encoder-images: unknown or empty {unknown_images or args.encoder_images!r}; allowed {list(ENCODER_IMAGES)}")
    cells = _cells(args)
    return [
        EditCombo(driver.name, driver.model.family, size, pair, ENCODER_EXEC[token], cell.vram, cell.ram, label)
        for pair in pairs
        for size in sizes
        for token in tokens
        for label in images
        for cell in cells
    ]


def encoder_images_of(combo: EditCombo) -> EncoderImages:
    """The switches `combo` sends, as its run applies them: no reference is attached (module notes)."""
    return ENCODER_IMAGES[combo.encoder_images].effective(0)


def combo_prompt(prompt: str, index: int) -> str:
    """The instruction combo `index` runs: unique, so the encode cache never serves it, and of a fixed length (module notes)."""
    return f"{prompt} (calibration run {index:04d})"


def missing_inputs(driver: VlDriver, root: Path, combos: list[EditCombo]) -> list[str]:
    """What `combos` need under the absolute package `root` and do not find, one line each (file checks only).

    The encoder's files are those of the build each combo runs: a text-only combo
    needs no mmproj.
    """
    missing: list[str] = []
    absent_ae = driver.model.missing_ae_file(root)
    if absent_ae is not None:
        missing.append(f"autoencoder: {absent_ae}")
    for pair, vision in dict.fromkeys((combo.formats, encoder_images_of(combo).any) for combo in combos):
        dit = driver.dit_source(root, pair.dit)
        if not dit.path.is_file():
            missing.append(f"DiT {dit.id}: {dit.path}")
        reason, _size = driver.model.encoder_availability(root, driver.encoder_source(root, pair.encoder), vision=vision)
        if reason is not None:
            missing.append(f"encoder {pair.encoder}: {reason}")
    return list(dict.fromkeys(missing))


def options_of(driver: VlDriver, combo: EditCombo, root: Path, device: str | None) -> Any:
    """`driver.options_type` of `combo`: the two files alone are offered, so the run cannot plan another format."""
    return driver.options_type(
        model_root=root,
        variant=driver.dit_source(root, combo.formats.dit),
        encoder=driver.encoder_source(root, combo.formats.encoder),
        vram_step=combo.vram_step,
        ram_step=combo.ram_step,
        encoder_on_cpu=combo.encoder_on_cpu,
        device=device,
        encoder_images=ENCODER_IMAGES[combo.encoder_images],
    )


def forecast_edit(service: Any, large_models: Any, request: Any, options: Any, rss_before: int | None) -> dict[str, Any]:
    """The manager's answer for `request` / `options` before the admission (read-only: plans, never loads).

    The service's own pre-admission shaping, then the two-handle composition of
    `VlEditService.plan_profiles`, the encoder always counted (`missing_inputs` saw it
    installed); the answer is `measure.paired_answer`'s. A failure here (the request
    itself is invalid) is recorded as `error`; `generate` then fails the same way.
    """
    try:
        plan = service._plan(request, options)
        report = plan_pair(large_models, plan.pipeline, plan.encoder, plan.shape, plan.device, options.steps, VL_PAIR)
    except Exception as exc:  # noqa: BLE001 - recorded beside the combo; the generation reports the same failure
        log.warning("forecast of %s failed: %s", options.steps.label, exc)
        return {"error": f"{type(exc).__name__}: {exc}"}
    return paired_answer(report, rss_before, options.steps.label, VL_PAIR)


def run_combo(service: Any, large_models: Any, capture: WorkCapture, combo: EditCombo, request: Any, options: Any, *, out_png: Path, device: str, baseline_used: int | None) -> ComboOutcome:
    """One `service.generate` with a `StepRecorder` as its observer (the phases' work from `capture`).

    Saves the image to `out_png` on success. Never raises for a run failure
    (`oom` / `error`, logged with the traceback; a refused admission is an `error`
    with no steps, which `report` reads as a refused cell).
    """
    import torch

    recorder = StepRecorder(device, baseline_used=baseline_used, status=large_models.status)
    rss_before = rss_private()
    planned = forecast_edit(service, large_models, request, options, rss_before)
    capture.clear()
    started = time.monotonic()
    outcome: ComboOutcome
    try:
        result = service.generate(request, options, observer=recorder)
    except torch.OutOfMemoryError as exc:
        outcome = ComboOutcome(combo=combo, status="oom", error=str(exc), traceback=traceback.format_exc())
        log.error("combo %s: OUT OF MEMORY: %s", combo.combo_id, exc)
    except Exception as exc:  # noqa: BLE001 - recorded in the report and logged with traceback; the run goes on
        outcome = ComboOutcome(combo=combo, status="error", error=f"{type(exc).__name__}: {exc}", traceback=traceback.format_exc())
        log.exception("combo %s failed", combo.combo_id)
    else:
        out_png.parent.mkdir(parents=True, exist_ok=True)
        result.image.save(out_png)
        mean, std = image_stats(result.image)
        applied = result.applied
        outcome = ComboOutcome(
            combo=combo,
            status="ok",
            image_path=out_png,
            image_mean=mean,
            image_std=std,
            width=result.width,
            height=result.height,
            seed=result.seed,
            text_tokens=result.text_tokens,
            compute_path=applied.compute_path,
            vram_effective=applied.steps_effective.vram.value,
            ram_effective=applied.steps_effective.ram.value,
            degraded=applied.degraded,
        )
        log.info("combo %s: ok, steps %s%s, image mean %.1f std %.1f -> %s", combo.combo_id, applied.steps_effective.label, " DEGRADED" if applied.degraded else "", mean, std, out_png)
    finally:
        recorder.close()
    capture.annotate(recorder.records)
    outcome.planned = planned
    outcome.phases = recorder.records
    outcome.rss_private_before = rss_before
    outcome.wall_s = time.monotonic() - started
    failed = [record.step for record in recorder.records if record.failed or not record.ended]
    outcome.failed_phase = failed[-1] if failed else None
    return outcome


def _print_dry_run(driver: VlDriver, combos: list[EditCombo], root: Path | None, out_dir: Path | None) -> None:
    """The dry-run listing on stdout (it IS the program's output)."""
    for index, combo in enumerate(combos, 1):
        print(f"{index:4d}  {combo.combo_id}")
    if root is None:
        print(f"no --model-root and no {driver.root_env}: the files were not checked")
    else:
        for line in missing_inputs(driver, root, combos):
            print(f"missing  {line}")
    print(f"{len(combos)} combos; output: {out_dir or 'new ' + driver.out_prefix + '* in ' + tempfile.gettempdir()}")


def run(driver: VlDriver, parser: argparse.ArgumentParser, args: argparse.Namespace, *, repo_root: Path) -> int:
    """Run the subcommand; returns the process exit code: 0, 1 (a combo failed) or 2 (a usage error, through `parser.error`, or missing files)."""
    root = args.model_root or (Path(os.environ[driver.root_env]) if os.environ.get(driver.root_env) else None)
    root = root.expanduser().resolve() if root is not None else None
    try:
        combos = build_combos(driver, args)
        if args.vram_cap_gib is not None and not args.vram_cap_gib > 0:
            raise ValueError(f"--vram-cap-gib must be positive, not {args.vram_cap_gib}")
        if not args.dry_run:
            if root is None:
                raise ValueError(f"--model-root is required (or set {driver.root_env})")
            if args.image is None or not args.image.is_file():
                raise ValueError(f"--image is required and must be a file, not {args.image}")
        out_dir = resolve_out(args.out, repo_root, args.dry_run, driver.out_prefix)
    except ValueError as exc:
        parser.error(str(exc))
    setup_logging(out_dir)
    if args.dry_run:
        _print_dry_run(driver, combos, root, out_dir)
        return 0
    assert root is not None and out_dir is not None  # both refused above / created by resolve_out
    missing = missing_inputs(driver, root, combos)
    for line in missing:
        log.error("missing %s", line)
    if missing:
        return 2
    return _measure(driver, args, combos, root, out_dir)


def _measure(driver: VlDriver, args: argparse.Namespace, combos: list[EditCombo], root: Path, out_dir: Path) -> int:
    """The GPU part of `run`: every combo cold, then the summary."""
    import importlib

    from PIL import Image

    from .common import build_large_models, open_device
    from .report import MONOTONIC_TOLERANCE, Report

    option_device, device, cap, env = open_device(args.device, args.vram_cap_gib)
    log.info("output %s", out_dir)
    settings = {
        "driver": driver.name,
        "model_root": str(root),
        "image": str(args.image),
        "seed": args.seed,
        "prompt": args.prompt,
        "keep_learned_floors": args.keep_learned_floors,
        "monotonic_tolerance_bytes": MONOTONIC_TOLERANCE,
        "vram_cap": cap.as_dict(),
    }
    report = Report(out_dir, env, settings)
    report.write()
    large_models, _small, _probes = build_large_models(None if args.vram_cap_gib is None else int(args.vram_cap_gib * 1024**3))
    capture = WorkCapture(large_models)
    service = getattr(importlib.import_module(driver.service_module), driver.service_class)(large_models)
    ran_any = False
    for index, combo in enumerate(combos, 1):
        log.info("[%d/%d] %s", index, len(combos), combo.combo_id)
        reset_device(service, device)
        if not args.keep_learned_floors:
            # A degrade of an earlier combo records a floor that would lift every later plan.
            cleared = large_models.reset_floors()
            if cleared:
                log.info("forgot %d learned step floor(s) before this combo", cleared)
        _png, _mask, region_rgb = _region(args.image, combo.size)
        request = driver.request_type(instruction=combo_prompt(args.prompt, index), image=Image.fromarray(region_rgb), seed=args.seed)
        options = options_of(driver, combo, root, option_device)
        outcome = run_combo(service, large_models, capture, combo, request, options, out_png=out_dir / "images" / f"{combo.combo_id}.png", device=device, baseline_used=cap.baseline_used)
        outcome.first_in_process = not ran_any and bool(outcome.phases)
        ran_any = ran_any or bool(outcome.phases)
        report.add(outcome)
    reset_device(service, device)
    report.log_summary()
    log.info("output directory: %s", out_dir)
    return 1 if report.failed() else 0
