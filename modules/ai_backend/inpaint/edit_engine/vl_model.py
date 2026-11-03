"""
File: modules/ai_backend/inpaint/edit_engine/vl_model.py

Purpose:
A two-handle region-edit model over a stock Qwen3-VL encoder as the large-model
manager sees it, minus its DiT rules and its phase work: the registrations, the
residency keys, the package's encoder files, the format rows and the
`LargeModelSpec`s. A model holds one `VlEditModel` and hands it its components
and its work functions.

Key declarations:
- `VlEditModel`: the methods below, bound to a family and a package layout;
- `EditModelOptions`: what every spec callable receives;
- `VL_PAIR`: the two-handle rule's phases;
- `encoder_block_of`, `text_encoder_block_of`, `encoder_variant`, `encoder_mode_of`,
  `compute_path`, `PATH_NATIVE`, `PATH_GGUF`, `ENCODE_VARIANT_VL`,
  `ENCODE_VARIANT_GGUF`, `ENCODE_VARIANT_TEXT`, `ENCODE_VARIANT_TEXT_GGUF`,
  `ENCODE_VARIANTS`, `ENCODER_FIELD`.

Components (names in `spec_parts`):
- pipeline `dit`, `ae`: the model's;
- encoder `encoder` (role ENCODER, run device or CPU), `keep_layers` layers, bf16,
  in one of two builds chosen by `vision` (= `EditOptions.encoder_images.any`, the
  switches as the run applies them):
  - vision: `Qwen3VLModel`; blocks are its text layers, the tower is one non-block
    weight. Files: the bf16 shards, or a GGUF text half plus its mmproj;
  - text: `Qwen3VLTextModel`, no tower. Files: the bf16 shards (their `visual.*`
    tensors are never read), or the GGUF text half alone: the mmproj is neither
    required, read nor loaded.

Notes:
- Why four encoder registrations for one component kind: the calibration tables
  and the learned floors are per model name, and the builds have different
  activation costs. Each registration is one build (`vision`); within it the
  component takes every format: `files`, `build_meta` and `state_key` read the
  format id or the key, so a `formats` row of the other container plans right.
- The text build's residency key ends `|text`; the vision build's key is the one
  it always was, so its learned floors and resident handles stay valid.
- `EncoderSource.vision_path` stays outside `encoder_key`, as `formats.py`
  states: a text half has one mmproj in the catalog.
- Calibration absent: the tables' catch-all entries answer, and the forecast is
  marked an estimate. Nothing refuses on it.
- Torch-free at import: `qwen3vl_mmproj`'s torch side is reached on call.
"""

from __future__ import annotations

import logging
import re
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from ...runtime import qwen3_gguf, qwen3vl_encoder, qwen3vl_mmproj
from ...runtime.large_models.paired import PairPhases
from ...runtime.large_models.spec import ComponentSpec, Fallback, FormatInfo, LargeModelSpec, PhaseSpec, PhaseWork, RequestShape
from .encode_cache import encoder_file_inputs
from .formats import DitFile, EncoderSource
from .run_options import EditOptions
from .spec_parts import COMPONENT_AE, COMPONENT_DIT, COMPONENT_ENCODER, PHASE_DECODE, PHASE_DENOISE, PHASE_ENCODE, PHASE_REF_ENCODE, encoder_component, encoder_format_rows

log = logging.getLogger(__name__)

#: The two-handle rule's phase names: the encoder runs beside the pipeline's
#: `ref_encode`-state weights (a run enters that placement before it encodes).
VL_PAIR = PairPhases(pipeline=(PHASE_REF_ENCODE, PHASE_DENOISE, PHASE_DECODE), rest=PHASE_REF_ENCODE, encode=PHASE_ENCODE)

#: Compute paths (`FormatInfo.compute_path`, calibration keys).
PATH_NATIVE = "native"
PATH_GGUF = "gguf"

#: `PhaseWork.variant` of the encode phase, also the encoder registrations' suffix:
#: the vision build over the shards / a GGUF text half + mmproj, the text build over
#: the shards / a GGUF text half alone.
ENCODE_VARIANT_VL = "vl"
ENCODE_VARIANT_GGUF = "vl_gguf"
ENCODE_VARIANT_TEXT = "text"
ENCODE_VARIANT_TEXT_GGUF = "text_gguf"

#: Every encoder registration's suffix, in registration order.
ENCODE_VARIANTS = (ENCODE_VARIANT_VL, ENCODE_VARIANT_GGUF, ENCODE_VARIANT_TEXT, ENCODE_VARIANT_TEXT_GGUF)

#: The suffix of the text build's residency key (the vision build's has none).
_TEXT_KEY_SUFFIX = "|text"

#: The wire field naming an encoder format.
ENCODER_FIELD = "text_encoder_format"

#: The encoder directory below `source_root`: config, tokenizer and processor of
#: every encoder format, the bf16 shards too.
_ENCODER_DIR = "text_encoder"

#: The generation head of the checkpoint: the encoder never runs it. The 8B
#: export stores it (untied, `config.json`), the tied 4B one has no such key.
_UNUSED_HEAD = "lm_head."

#: A `Qwen3VLModel` state key of a residency block.
_VL_LAYER = re.compile(r"^(language_model\.layers\.\d+)\.")

#: A `Qwen3VLTextModel` state key of a residency block.
_TEXT_LAYER = re.compile(r"^(layers\.\d+)\.")

#: A phase's forecast work.
Work = Callable[[RequestShape, Any], PhaseWork]


@dataclass(frozen=True)
class EditModelOptions:
    """What every spec callable receives: the user's `options` (an `EditOptions`) and the normalized run `device`."""

    options: Any
    device: str


def encoder_block_of(state_key: str) -> str | None:
    """The residency block of a `Qwen3VLModel` state key: `language_model.layers.N`.

    `None` for the rest, `visual.*` included: the tower is one non-block weight,
    since `Qwen3VLModel.forward` runs it whole, before the first layer.
    """
    match = _VL_LAYER.match(state_key)
    return match.group(1) if match else None


def text_encoder_block_of(state_key: str) -> str | None:
    """The residency block of a `Qwen3VLTextModel` state key: `layers.N`; `None` for the rest."""
    match = _TEXT_LAYER.match(state_key)
    return match.group(1) if match else None


def encoder_variant(source: EncoderSource, *, vision: bool) -> str:
    """The encode work's variant of `source` in the build `vision` chooses: `vl` / `vl_gguf` (tower), `text` / `text_gguf` (no tower)."""
    if vision:
        return ENCODE_VARIANT_GGUF if source.is_gguf else ENCODE_VARIANT_VL
    return ENCODE_VARIANT_TEXT_GGUF if source.is_gguf else ENCODE_VARIANT_TEXT


def encoder_mode_of(vision: bool) -> str:
    """`applied.encoder_mode` / the observer's `encoder_mode` of a run: `vl` when the tower saw an image, else `text` (the build, not the container)."""
    return ENCODE_VARIANT_VL if vision else ENCODE_VARIANT_TEXT


def compute_path(source: DitFile | EncoderSource) -> str:
    """How `source`'s matmuls run: bf16 native, a GGUF dequantized per forward."""
    return PATH_GGUF if source.is_gguf else PATH_NATIVE


def _require_readable(path: Path, *, what: str, owner: str) -> None:
    """Refuse a file that cannot be opened: a file listed in a catalog may be gone or unreadable by now.

    # Raises
    `FileNotFoundError` naming `what` and the path.
    """
    try:
        with path.open("rb"):
            pass
    except OSError as exc:
        raise FileNotFoundError(f"{owner}: не читается {what}: {path} ({exc})") from exc


def _is_gguf_key(file_key: str) -> bool:
    """Whether an encoder file key is a GGUF text half's or an mmproj's. A shard's key starts with `model.`, checked first, so the bf16 encoder never builds `qwen3_gguf`'s name tables."""
    return not file_key.startswith("model.") and (qwen3vl_mmproj.is_mmproj_name(file_key) or qwen3_gguf.is_gguf_encoder_name(file_key))


@dataclass(frozen=True)
class VlEditModel:
    """One model's registrations and package.

    `family` keys the calibration tables and the residency keys; `owner` is the
    model's display name, `encoder_owner` the encoder's in its refusals;
    `keep_layers` the decoder layers the encoder keeps; `ae_files` the package's
    autoencoder files below `source_root`, weights first.
    """

    family: str
    owner: str
    encoder_owner: str
    keep_layers: int
    ae_files: tuple[str, ...]

    @property
    def pipeline_model(self) -> str:
        """The registered pipeline model, DiT + AE."""
        return f"{self.family}.pipeline"

    @property
    def encoder_model(self) -> str:
        """Model-name / residency-key prefix of the text-encoder handle."""
        return f"{self.family}_text_encoder"

    def encoder_model_name(self, source: EncoderSource, *, vision: bool) -> str:
        """The registered encoder model of `source` in the build `vision` chooses: `<family>_text_encoder.<variant>`."""
        return f"{self.encoder_model}.{encoder_variant(source, vision=vision)}"

    # ---- sources and keys ----
    def dit_source(self, options: EditOptions, weight_format: str) -> DitFile:
        """The offered DiT format whose id is `weight_format`.

        # Raises
        `ValueError` naming the offered ids.
        """
        for source in options.dit_formats:
            if source.id == weight_format:
                return source
        raise ValueError(f"{self.owner}: формат DiT «{weight_format}» не входит в предложенные {[source.id for source in options.dit_formats]}")

    def encoder_source(self, options: EditOptions, weight_format: str) -> EncoderSource:
        """The offered encoder format whose id is `weight_format`.

        # Raises
        `ValueError` naming the offered ids.
        """
        for source in options.encoder_formats:
            if source.id == weight_format:
                return source
        raise ValueError(f"{self.owner}: формат текстового энкодера «{weight_format}» не входит в предложенные {[source.id for source in options.encoder_formats]}")

    def pipeline_key(self, options: EditOptions, weight_format: str, device: str) -> str:
        """The pipeline handle key: `<family>:{format}|{device}|{root}|dit={path}` (two files may share an id).

        # Raises
        `ValueError` when `weight_format` is not offered.
        """
        return f"{self.family}:{weight_format}|{device}|{options.model_root.absolute()}|dit={self.dit_source(options, weight_format).path}"

    def encoder_key(self, options: EditOptions, weight_format: str, device: str, *, vision: bool) -> str:
        """The encoder handle key: `<family>_text_encoder:{format}|{device}|{root}`, then `|enc={path}` for a GGUF, then `|text` for the text build.

        The vision build's key carries no build suffix (module notes). The manager
        appends `|host_pin=encoder` under «Энкодер на CPU».

        # Raises
        `ValueError` when `weight_format` is not offered.
        """
        source = self.encoder_source(options, weight_format)
        key = f"{self.encoder_model}:{source.id}|{device}|{options.model_root.absolute()}"
        if source.path is not None:
            key = f"{key}|enc={source.path}"
        return key if vision else f"{key}{_TEXT_KEY_SUFFIX}"

    # ---- the package on disk ----
    def package_ae_file(self, root: Path) -> Path:
        """The AE weights of the package under `root`."""
        return root / self.ae_files[0]

    def missing_ae_file(self, root: Path) -> Path | None:
        """The first AE file absent from the package under `root`, `None` when all are there."""
        return next((root / name for name in self.ae_files if not (root / name).is_file()), None)

    @staticmethod
    def package_text_encoder_dir(root: Path) -> Path:
        """`<root>/text_encoder`."""
        return root / _ENCODER_DIR

    def dit_file(self, source: DitFile) -> Path:
        """The file of `source`.

        # Raises
        `FileNotFoundError` naming the format when it is absent.
        """
        if not source.path.is_file():
            raise FileNotFoundError(f"{self.owner}: не найден файл формата DiT «{source.id}» (поле «format»): {source.path}")
        return source.path

    def encoder_files(self, root: Path, source: EncoderSource, *, vision: bool) -> list[Path]:
        """The weight files of `source` in the build `vision` chooses: the bf16 shards (either build), or the text half, then the mmproj only when `vision`.

        The text build never opens nor names the mmproj, sent or not.

        # Raises
        `FileNotFoundError` for a missing or unreadable file, `ValueError` for a broken
        shard index or (with `vision`) a GGUF source without `vision_path`.
        """
        owner = self.encoder_owner
        if source.path is None:
            return qwen3vl_encoder.shard_files(self.package_text_encoder_dir(root), owner=owner)
        _require_readable(source.path, what=f"файл формата «{source.id}»", owner=owner)
        if not vision:
            return [source.path]
        if source.vision_path is None:
            # `EditOptions` refuses this while an image goes to the tower; a vision build must not start from a stray source.
            raise ValueError(f"{owner}: у формата «{source.id}» нет файла mmproj")
        _require_readable(source.vision_path, what=f"файл mmproj формата «{source.id}»", owner=owner)
        return [source.path, source.vision_path]

    def encoder_availability(self, root: Path, source: EncoderSource, *, vision: bool) -> tuple[str | None, int]:
        """`(reason, bytes)` of `source` in the build `vision` chooses under `root`: `reason` `None` when its weights AND `text_encoder/` are there; `bytes` the weight files' total (0 when unavailable).

        Presence only: no header is read. Without `vision` a missing mmproj is no reason.
        """
        directory = self.package_text_encoder_dir(root)
        if not directory.is_dir():
            return f"{self.encoder_owner}: не найдена папка {directory}", 0
        try:
            return None, sum(path.stat().st_size for path in self.encoder_files(root, source, vision=vision))
        except (OSError, ValueError) as exc:
            return str(exc), 0

    def encoder_inputs(self, root: Path, source: EncoderSource, *, vision: bool) -> tuple[tuple[str, int, int], ...]:
        """`(name, size, mtime_ns)` of every file the encoder's answer depends on, by path (`encode_cache.encoder_file_inputs`): the build's weights (the mmproj only with `vision`) and the config, tokenizer and processor files of `text_encoder/`.

        Stats only; a shard that is not the selected source's is no input.

        # Raises
        `FileNotFoundError` / `ValueError` from `encoder_files`, `OSError` for a file
        that vanishes under the walk.
        """
        return encoder_file_inputs(self.encoder_files(root, source, vision=vision), self.package_text_encoder_dir(root))

    def require_encoder(self, root: Path, source: EncoderSource, *, vision: bool) -> None:
        """Refuse an encoder that cannot run in the build `vision` chooses, before the admissions.

        Its weights and `text_encoder/` must be there; a GGUF text half must match the
        package's `config.json`, and with `vision` its mmproj too (headers only).
        Without `vision` the mmproj is never read. The bf16 shards' headers are
        checked by the meta build.

        # Raises
        `FileNotFoundError` naming the wire field, the file and where to get it;
        `ValueError` from the header checks.
        """
        reason, _size = self.encoder_availability(root, source, vision=vision)
        if reason is not None:
            raise FileNotFoundError(f"{self.owner}: текстовый энкодер «{source.id}» (поле «{ENCODER_FIELD}») недоступен: {reason}. Скачайте его в разделе «Установка модели».")
        if source.path is None:
            return
        directory = self.package_text_encoder_dir(root)
        owner = self.encoder_owner
        qwen3vl_encoder.require_gguf_text_half(source.path, directory, format_id=source.id, keep_layers=self.keep_layers, owner=owner, service=self.owner, field=ENCODER_FIELD, logger=log)
        if not vision or source.vision_path is None:
            # Without `vision` no mmproj is read; with it, `encoder_availability` refused a missing one above.
            return
        qwen3vl_mmproj.require_mmproj(
            source.vision_path,
            qwen3vl_encoder.text_config_json(directory, owner=owner),
            qwen3vl_encoder.vision_config_json(directory, owner=owner),
            format_id=source.id,
            owner=owner,
            field=ENCODER_FIELD,
            logger=log,
        )

    # ---- format rows ----
    def formats(self, model_options: EditModelOptions) -> dict[str, FormatInfo]:
        """One row per offered DiT format, in offer order (file checks only).

        `available` = the format's file and the AE exist (the encoder is the other
        handle's); `dit_bytes` the file's size, 0 when absent; `quality_rank` = count -
        index (the client offers the best first).
        """
        options = model_options.options
        missing_ae = self.missing_ae_file(options.model_root)
        count = len(options.dit_formats)
        rows: dict[str, FormatInfo] = {}
        for index, source in enumerate(options.dit_formats):
            reason: str | None = None
            size = 0
            try:
                size = self.dit_file(source).stat().st_size
            except OSError as exc:
                reason = str(exc)
            if reason is None and missing_ae is not None:
                reason = f"{self.owner}: не найден автоэнкодер {missing_ae}"
            rows[source.id] = FormatInfo(available=reason is None, reason=reason, dit_bytes=size, compute_path=compute_path(source), quality_rank=count - index)
        return rows

    def encoder_formats(self, model_options: EditModelOptions, *, vision: bool) -> dict[str, FormatInfo]:
        """One row per offered encoder format of the build `vision` chooses, in offer order (file checks only, `encoder_availability`)."""
        options = model_options.options
        return encoder_format_rows(options.encoder_formats, availability=lambda source: self.encoder_availability(options.model_root, source, vision=vision), compute_path=compute_path)

    # ---- components and specs ----
    def dit_files(self, model_options: EditModelOptions, weight_format: str) -> list[Path]:
        """`ComponentSpec.files` of a DiT: the one file of the planned format."""
        return [self.dit_file(self.dit_source(model_options.options, weight_format))]

    def ae_weight_files(self, model_options: EditModelOptions, weight_format: str) -> list[Path]:
        """`ComponentSpec.files` of the AE: the same file in every format."""
        return [self.package_ae_file(model_options.options.model_root)]

    def _encoder_component(self, *, vision: bool) -> ComponentSpec:
        """The encoder component of the build `vision` chooses (module notes)."""
        return self._vl_encoder_component() if vision else self._text_encoder_component()

    def _text_encoder_component(self) -> ComponentSpec:
        """`Qwen3VLTextModel` over the shards (`text_key_map`: `visual.*` never read) or a GGUF text half (`qwen3_gguf`'s names, FLUX.3's text map)."""
        shard_key = qwen3vl_encoder.text_key_map(self.keep_layers)

        def state_key(file_key: str) -> str | None:
            """The state key of one encoder file key (a shard's or the text GGUF's), `None` = never read."""
            if file_key.startswith(_UNUSED_HEAD):
                return None
            if not file_key.startswith("model.") and qwen3_gguf.is_gguf_encoder_name(file_key):
                return qwen3_gguf.encoder_state_key_of_gguf(file_key, self.keep_layers)
            return shard_key(file_key)

        def files(model_options: EditModelOptions, weight_format: str) -> list[Path]:
            options = model_options.options
            return self.encoder_files(options.model_root, self.encoder_source(options, weight_format), vision=False)

        def build_meta(model_options: EditModelOptions, weight_format: str) -> Any:
            options = model_options.options
            directory = self.package_text_encoder_dir(options.model_root)
            source = self.encoder_source(options, weight_format)
            if source.path is None:
                return qwen3vl_encoder.build_meta(directory, build=qwen3vl_encoder.EncoderBuild.TEXT, keep_layers=self.keep_layers, owner=self.encoder_owner)
            return qwen3vl_encoder.build_gguf_text_meta(directory, source.path, format_id=source.id, keep_layers=self.keep_layers, owner=self.encoder_owner, service=self.owner, field=ENCODER_FIELD, logger=log)

        return encoder_component(state_key=state_key, files=files, block_of=text_encoder_block_of, build_meta=build_meta)

    def _vl_encoder_component(self) -> ComponentSpec:
        """`Qwen3VLModel` over the shards or a GGUF text half + its mmproj."""
        shard_key = qwen3vl_encoder.vl_key_map(self.keep_layers)

        def state_key(file_key: str) -> str | None:
            """The state key of one encoder file key (a shard's, the text GGUF's or the mmproj's), `None` = never read."""
            if file_key.startswith(_UNUSED_HEAD):
                return None
            return qwen3vl_mmproj.vl_gguf_state_key(file_key, self.keep_layers) if _is_gguf_key(file_key) else shard_key(file_key)

        def files(model_options: EditModelOptions, weight_format: str) -> list[Path]:
            options = model_options.options
            return self.encoder_files(options.model_root, self.encoder_source(options, weight_format), vision=True)

        def build_meta(model_options: EditModelOptions, weight_format: str) -> Any:
            options = model_options.options
            directory = self.package_text_encoder_dir(options.model_root)
            source = self.encoder_source(options, weight_format)
            if source.path is None:
                return qwen3vl_encoder.build_meta(directory, build=qwen3vl_encoder.EncoderBuild.VL, keep_layers=self.keep_layers, owner=self.encoder_owner)
            if source.vision_path is None:
                # `encoder_files` refused this before the manager gets here; a meta build must not guess a tower.
                raise ValueError(f"{self.encoder_owner}: у формата «{source.id}» нет файла mmproj")
            return qwen3vl_mmproj.build_vl_gguf_meta(
                directory,
                source.path,
                source.vision_path,
                format_id=source.id,
                keep_layers=self.keep_layers,
                owner=self.encoder_owner,
                service=self.owner,
                field=ENCODER_FIELD,
                logger=log,
            )

        return encoder_component(state_key=state_key, files=files, block_of=encoder_block_of, build_meta=build_meta)

    def _pipeline_key_of(self, model_options: EditModelOptions, weight_format: str, device: str) -> str:
        return self.pipeline_key(model_options.options, weight_format, device)


    def pipeline_spec(self, *, dit: ComponentSpec, ae: ComponentSpec, ref_encode: Work, denoise: Work, decode: Work, fallbacks: Sequence[Fallback] = ()) -> LargeModelSpec:
        """The pipeline `LargeModelSpec` (phases `ref_encode`, `denoise`, `decode`, each a work function of the model)."""
        return LargeModelSpec(
            family=self.family,
            components=(dit, ae),
            phases=(
                PhaseSpec(PHASE_REF_ENCODE, frozenset({COMPONENT_AE}), COMPONENT_AE, ref_encode),
                PhaseSpec(PHASE_DENOISE, frozenset({COMPONENT_DIT}), COMPONENT_DIT, denoise),
                PhaseSpec(PHASE_DECODE, frozenset({COMPONENT_AE}), COMPONENT_AE, decode),
            ),
            formats=self.formats,
            key_of=self._pipeline_key_of,
            fallbacks=tuple(fallbacks),
        )

    def encoder_spec(self, *, encode: Work, vision: bool) -> LargeModelSpec:
        """The text-encoder `LargeModelSpec` of the build `vision` chooses (one component, phase `encode`, the offered encoder formats); «Энкодер на CPU» is its host pin."""

        def host_pin(model_options: EditModelOptions) -> tuple[str, ...]:
            return (COMPONENT_ENCODER,) if model_options.options.encoder_on_cpu else ()

        def formats(model_options: EditModelOptions) -> dict[str, FormatInfo]:
            return self.encoder_formats(model_options, vision=vision)

        def key_of(model_options: EditModelOptions, weight_format: str, device: str) -> str:
            return self.encoder_key(model_options.options, weight_format, device, vision=vision)

        return LargeModelSpec(
            family=self.family,
            components=(self._encoder_component(vision=vision),),
            phases=(PhaseSpec(PHASE_ENCODE, frozenset({COMPONENT_ENCODER}), COMPONENT_ENCODER, encode),),
            formats=formats,
            key_of=key_of,
            fallbacks=(),
            host_pin_of=host_pin,
        )

    def specs(self, pipeline: LargeModelSpec, *, encode: Work) -> dict[str, LargeModelSpec]:
        """Every model to register with the manager, by name: `pipeline` and one encoder per build and container (`ENCODE_VARIANTS`)."""
        encoders = {
            ENCODE_VARIANT_VL: True,
            ENCODE_VARIANT_GGUF: True,
            ENCODE_VARIANT_TEXT: False,
            ENCODE_VARIANT_TEXT_GGUF: False,
        }
        return {self.pipeline_model: pipeline, **{f"{self.encoder_model}.{variant}": self.encoder_spec(encode=encode, vision=encoders[variant]) for variant in ENCODE_VARIANTS}}
