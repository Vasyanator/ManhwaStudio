"""
File: modules/ai_backend/inpaint/edit_engine/region_host.py

Purpose:
The region-editor plumbing every two-handle model shares: the progress frames of
a run (step level and disk-read level), the cancel checks, the decoding of the
user references and the check of the generated size. A model's `region.py` holds
its answer dict and its request, and passes its owner string and cancel type.

Key functions:
- `progress_sinks(...)` -> `ProgressSinks`: THE frame builder (observer, disk-read
  sink, denoise step sink, the `prepare` frame);
- `progress_stages()` — the stable `stage` ids of the progress frames, in run order;
- `file_component_id()` / `file_label()` — the `file_component` id and the
  `file_label` of one disk-read frame;
- `decode_references()`, `require_generated_size()`, `edit_answer()`;
- `record_scope()` — the request's memory-record boundary
  (`run_report.RecordScope`) over the caller's sink, with the wire's
  `whole_region` recorded (the service does not know the wire switch); a
  model's `edit_region_bytes` opens it around the service call AND the answer,
  so the record's outcome is the request's.

Progress frames (`progress_callback(phase, step, total, label, *, stage=)`):
`phase:"load"` for every step but the denoise — `stage` = `"prepare"` (step 0)
or the observer `Phase` value, `step` = its position in `progress_stages()`,
`total` = the last position; `phase:"generate"` for the denoise, `step` /
`total` = sampler steps, `stage` = `"denoise"`. `label` is Russian log text;
the client localizes `stage`.

Disk-read frames (the second, byte level): every checkpoint read of the run (the
manager's `LoadProgress`) re-emits the `phase:"load"` frame of the stage in force
— same `step`, `total`, `label`, `stage` — plus `file_step` / `file_total` (bytes
of THIS read of the component), `file_label` (the file name; the folder name for
a sharded component) and `file_component` (`transformer` = the DiT, `text_encoder`
= the encoder, `vae` = the AE). A re-read of units brought back from disk reads
the same way. A read during the denoise stage (a reload after a degrade retry) is
a `load` frame of the `denoise` stage. Cadence is the manager's (<= 1 frame per
0.2 s per stream plus one 100% frame); nothing here throttles or adds frames.

Cancellation: `should_cancel()` is checked at every observer phase begin and after
every denoise step, raising the caller's `canceled` type.

Notes:
numpy and PIL are imported inside the functions.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING, Any

from ...runtime.large_models.run_report import MemoryReportSink, RecordScope

from .phases import Phase, PhaseObserver
from .spec_parts import COMPONENT_AE, COMPONENT_DIT, COMPONENT_ENCODER

if TYPE_CHECKING:
    from ...runtime.large_models.loader import LoadProgress

#: `progress_callback(phase, step, total, label, *, stage=None, file_step=None,
#: file_total=None, file_label=None, file_component=None)` (the IPC layer's
#: `streaming.progress_forwarder`); the four `file_*` fields come only with a
#: disk-read frame.
ProgressCallback = Callable[..., None]

#: The wire `file_component` id of each spec component (the ids the shared
#: Rust progress bar names; an id it does not know shows the file name alone).
FILE_COMPONENTS: Mapping[str, str] = {
    COMPONENT_DIT: "transformer",
    COMPONENT_ENCODER: "text_encoder",
    COMPONENT_AE: "vae",
}

#: The first progress stage, before the service is called.
STAGE_PREPARE = "prepare"

#: Log labels of the run's stages (the client shows its own text per `stage`);
#: a model adds its `STAGE_PREPARE` label.
PHASE_LABELS: Mapping[str, str] = {
    Phase.DIT_LOAD.value: "Загрузка DiT",
    Phase.AE_LOAD.value: "Загрузка автоэнкодера",
    Phase.DIT_OFFLOAD.value: "Размещение DiT",
    Phase.ENCODER_LOAD.value: "Загрузка текстового энкодера",
    Phase.ENCODE.value: "Кодирование промпта",
    Phase.ENCODER_RELEASE.value: "Освобождение энкодера",
    Phase.REF_ENCODE.value: "Кодирование референсов",
    Phase.DIT_RESTORE.value: "Возврат DiT",
    Phase.DENOISE.value: "Генерация",
    Phase.DIT_OFFLOAD_DECODE.value: "Размещение для декодирования",
    Phase.DECODE.value: "Декодирование",
}


def progress_stages() -> tuple[str, ...]:
    """Every `stage` id of the progress frames, in run order: `prepare`, then the observer `Phase` values."""
    return (STAGE_PREPARE, *(phase.value for phase in Phase))


def file_component_id(component: str, file_components: Mapping[str, str] = FILE_COMPONENTS) -> str:
    """The wire `file_component` id of spec component `component`; an unknown component passes through unchanged."""
    return file_components.get(component, component)


def file_label(progress: LoadProgress) -> str:
    """The `file_label` of one disk-read frame: what the user recognises as the component's checkpoint.

    A single-file component (the DiT, the AE) is named by its file; a
    component of several files in one folder (the sharded encoder) by that
    folder, because the byte counters span every file of the read and a
    per-shard name would change mid-bar. Several folders: the file being read.
    """
    files = progress.files
    if len(files) == 1:
        return files[0].name
    folders = {path.parent for path in files}
    if len(folders) == 1:
        return next(iter(folders)).name
    return progress.file.name if progress.file is not None else ""


@dataclass(frozen=True)
class ProgressSinks:
    """The progress plumbing of one call (`progress_sinks`).

    `observer`: the service's `PhaseObserver` (checks the cancel and emits
    the stage frame at every phase begin); `on_read`: the disk-read sink
    (`None` without a callback, so the service skips the byte frames);
    `on_step`: the denoise step sink (frame, then the cancel check);
    `prepare()`: the cancel check and the `prepare` frame, before the service
    is called.
    """

    observer: PhaseObserver
    on_read: Callable[[LoadProgress], None] | None
    on_step: Callable[[int, int], None]
    prepare: Callable[[], None]


def progress_sinks(
    progress_callback: ProgressCallback | None,
    should_cancel: Callable[[], bool] | None,
    *,
    labels: Mapping[str, str],
    file_components: Mapping[str, str],
    canceled: type[Exception],
    owner: str,
) -> ProgressSinks:
    """THE frame builder of a run (module notes "Progress frames" / "Disk-read frames" / "Cancellation").

    `labels`: the log label of every stage of `progress_stages()`;
    `file_components`: spec component -> wire id; `canceled`: raised with a
    message prefixed by `owner`. The sinks share the stage in force, so a
    disk-read frame names the observer phase whose step performs the read.
    """
    stages = progress_stages()
    last = len(stages) - 1
    # The stage in force: a disk-read frame belongs to the observer phase whose step reads.
    current_stage = STAGE_PREPARE

    def report(phase: str, step: int, total: int, stage: str) -> None:
        if progress_callback is not None:
            progress_callback(phase, step, total, labels[stage], stage=stage)

    def on_read(progress: LoadProgress) -> None:
        # Called synchronously on this thread by the session (the observer's thread
        # too), so `current_stage` is the phase that performs this read.
        if progress_callback is None:
            return
        stage = current_stage
        progress_callback(
            "load",
            stages.index(stage),
            last,
            labels[stage],
            stage=stage,
            file_step=int(progress.done_bytes),
            file_total=int(progress.total_bytes),
            file_label=file_label(progress),
            file_component=file_component_id(progress.component, file_components),
        )

    def check_cancel() -> None:
        if should_cancel is not None and should_cancel():
            raise canceled(f"{owner}: генерация отменена")

    def prepare() -> None:
        check_cancel()
        report("load", 0, last, STAGE_PREPARE)

    def observer(phase: Phase, event: str, info: Mapping[str, Any]) -> None:
        nonlocal current_stage
        if event != "begin":
            return
        check_cancel()
        current_stage = phase.value
        if phase is Phase.DENOISE:
            report("generate", 0, int(info["steps"]), phase.value)
        else:
            report("load", stages.index(phase.value), last, phase.value)

    def on_step(step: int, total: int) -> None:
        report("generate", step, total, Phase.DENOISE.value)
        check_cancel()

    return ProgressSinks(observer=observer, on_read=on_read if progress_callback is not None else None, on_step=on_step, prepare=prepare)


def record_scope(memory_report: MemoryReportSink | None, *, whole_region: bool, canceled: type[BaseException]) -> RecordScope:
    """The request's memory-record scope over `memory_report` (`None` = no record asked: a scope that emits nothing), recording the wire's `whole_region`; `canceled` is the model's cancel exception."""
    sink = replace(memory_report, whole_region=bool(whole_region)) if memory_report is not None else None
    return RecordScope(sink, canceled=(canceled,))


def decode_references(pngs: Sequence[bytes], *, max_references: int, owner: str) -> list[Any]:
    """The user references as PIL RGB images (#1 and up).

    # Raises
    `ValueError` for more than `max_references` or an empty / undecodable one.
    """
    from PIL import Image, UnidentifiedImageError

    from ..region_imaging import decode_image_rgb

    if len(pngs) > max_references:
        raise ValueError(f"{owner}: слишком много референсов: {len(pngs)}, максимум {max_references}")
    images = []
    for index, data in enumerate(pngs, start=1):
        if not data:
            raise ValueError(f"{owner}: референс №{index} пуст")
        try:
            images.append(Image.fromarray(decode_image_rgb(data), "RGB"))
        except (UnidentifiedImageError, OSError, ValueError) as exc:
            raise ValueError(f"{owner}: референс №{index} не читается как изображение: {exc}") from exc
    return images


def require_generated_size(image: Any, width: int, height: int, *, owner: str) -> Any:
    """The generated PIL `image` as a contiguous uint8 RGB array, exactly the region's size.

    # Raises
    `ValueError` for any other size.
    """
    import numpy as np

    generated = np.ascontiguousarray(np.asarray(image.convert("RGB"), dtype=np.uint8))
    if generated.shape[:2] != (height, width):
        raise ValueError(f"{owner} вернул изображение {generated.shape[1]}x{generated.shape[0]} вместо области {width}x{height}")
    return generated


def edit_answer(result: Any, *, width: int, height: int, encoder_mode: str, ae_dtype: str, owner: str) -> dict[str, Any]:
    """The answer dict of a model's `edit_region_bytes` for its `vl_service.EditResult` `result` (`width` x `height` = the region).

    `image_png` is the RAW generated region, RGB, the region's size: no colour
    match, no composite; `applied` has FLUX.3's keys, `fp8_compute` `None`.

    # Raises
    `ValueError` for a generated image that is not exactly the region's size.
    """
    from ..region_imaging import encode_png_rgb

    generated = require_generated_size(result.image, width, height, owner=owner)
    applied = result.applied
    return {
        "image_png": encode_png_rgb(generated),
        "seed": int(result.seed),
        "steps": int(result.steps),
        "width": int(width),
        "height": int(height),
        "text_tokens": int(result.text_tokens),
        "applied": {
            "format": applied.variant.id,
            "fp8_compute": None,
            "compute_path": applied.compute_path,
            "encoder_mode": encoder_mode,
            "ae_dtype": ae_dtype,
        },
        "vram_step": applied.steps_requested.vram.value,
        "ram_step": applied.steps_requested.ram.value,
        "vram_step_effective": applied.steps_effective.vram.value,
        "ram_step_effective": applied.steps_effective.ram.value,
        "degraded": bool(applied.degraded),
        "degrade_reason": applied.degrade_reason,
    }
