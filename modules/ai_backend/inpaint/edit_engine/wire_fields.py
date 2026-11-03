"""
File: modules/ai_backend/inpaint/edit_engine/wire_fields.py

Purpose:
The strict readers of one region-edit wire `params` object and the region frame
rule. Each refusal carries the caller's `owner` and names the field, so a model's
wire module holds its field table and defaults, never a second copy of a type
check. Torch-free.

Key declarations:
- `RegionRule` (`validate`), `Candidate`
- `enum_field`, `bool_field`, `int_field`, `candidates`, `absolute`, `selected`
- `REGION_TO_ENCODER`, `REFERENCES_TO_ENCODER`, `ENCODER_IMAGE_FIELDS`,
  `encoder_images_field`: THE reader of the two «через энкодер» switches
  (`run_options.EncoderImages`), shared by every reference-edit model
- `normalize_edit_params`, `normalize_edit_status_params` -> `EditWireParams`,
  `EditStatusParams`: the whole `params` object of a model whose DiT formats are
  all files and whose GGUF encoders carry an mmproj whenever an image goes to the
  encoder

Notes:
Strict on types: a bool field must be a JSON bool, an int field a JSON integer
(never a bool), an enum one of its values; a value out of range is a refusal,
never a clamp. Absent and `null` read the same. Nothing here checks a file.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, TypeVar

from ...runtime.large_models.tiers import RamStep, VramStep
from .formats import ENCODER_BF16, ENCODER_BF16_SOURCE, FORMAT_ID_PATTERN, DitFile, EncoderSource
from .run_options import MAX_SEED, EditOptions, EncoderImages

_EnumT = TypeVar("_EnumT", bound=Enum)
_SourceT = TypeVar("_SourceT")
_OptionsT = TypeVar("_OptionsT", bound=EditOptions)

#: `RegionRule`'s megapixel, for the refusal text only.
_PIXELS_PER_MEGAPIXEL = 1024 * 1024

#: The keys of one `text_encoder_formats` entry.
_ENCODER_KEYS = frozenset({"id", "path", "vision_path"})

#: «Пускать редактируемую область через энкодер»: image #0 goes to the vision tower.
REGION_TO_ENCODER = "region_to_encoder"
#: «Пускать остальные референсы через энкодер»: every image after the region goes to the vision tower.
REFERENCES_TO_ENCODER = "references_to_encoder"
#: Both switch fields, for the `FIELDS` of a model that takes references after the region.
ENCODER_IMAGE_FIELDS = frozenset({REGION_TO_ENCODER, REFERENCES_TO_ENCODER})


@dataclass(frozen=True)
class RegionRule:
    """The frame a model's region editor takes unchanged (mirrored by the Rust engine's `FrameConstraints`).

    `multiple`: both sides are multiples of it; `min_side`: the smaller side's
    floor; `max_pixels`: the area cap; `max_aspect`: the longer side at most
    this many times the shorter.
    """

    multiple: int
    min_side: int
    max_pixels: int
    max_aspect: int

    def validate(self, width: int, height: int, *, owner: str) -> None:
        """Refuse a region the rule does not take; nothing is ever resized.

        # Raises
        `ValueError` with the numbers, prefixed by `owner`, on the first rule broken.
        """
        if width % self.multiple or height % self.multiple:
            raise ValueError(f"{owner}: стороны области {width}x{height} должны быть кратны {self.multiple}")
        if min(width, height) < self.min_side:
            raise ValueError(f"{owner}: область {width}x{height} меньше минимальной стороны {self.min_side}")
        if width * height > self.max_pixels:
            raise ValueError(f"{owner}: область {width}x{height} больше {self.max_pixels} пикселей ({self.max_pixels / _PIXELS_PER_MEGAPIXEL:g} Мп)")
        if max(width, height) > self.max_aspect * min(width, height):
            raise ValueError(f"{owner}: соотношение сторон области {width}x{height} больше {self.max_aspect}:1")


@dataclass(frozen=True)
class Candidate:
    """One entry of a format candidate list, as sent. The meaning of an id and of each path is the caller's."""

    id: str
    path: str | None
    vision_path: str | None = None


def enum_field(params: Mapping[str, Any], field: str, kind: type[_EnumT], default: _EnumT, *, owner: str) -> _EnumT:
    """The `kind` member named by `params[field]`, `default` when absent.

    # Raises
    `ValueError` naming the field and the allowed values.
    """
    value = params.get(field)
    if value is None:
        return default
    if isinstance(value, str):
        for member in kind:
            if member.value == value:
                return member
    raise ValueError(f"{owner}: поле «{field}» должно быть одним из {[member.value for member in kind]}, получено {value!r}")


def bool_field(params: Mapping[str, Any], field: str, default: bool, *, owner: str) -> bool:
    """`params[field]` as a JSON bool, `default` when absent.

    # Raises
    `ValueError` naming the field for any other type.
    """
    value = params.get(field)
    if value is None:
        return default
    if not isinstance(value, bool):
        raise ValueError(f"{owner}: поле «{field}» должно быть логическим значением, получено {value!r}")
    return value


def encoder_images_field(params: Mapping[str, Any], *, default: EncoderImages, references: bool, owner: str) -> EncoderImages:
    """The two «через энкодер» switches of `params`, each `default`'s flag when absent.

    `references` says whether the model takes images after the region: without
    them `references_to_encoder` reads `False` and must not be sent (the model's
    `FIELDS` lack it too). The answer is the switches as sent; a run applies
    `EncoderImages.effective`.

    # Raises
    `ValueError` naming the field for a non-bool value, and naming
    `references_to_encoder` when it is sent to a model without references.
    """
    region = bool_field(params, REGION_TO_ENCODER, default.region, owner=owner)
    if references:
        return EncoderImages(region=region, references=bool_field(params, REFERENCES_TO_ENCODER, default.references, owner=owner))
    # Never ignored silently: a caller whose `FIELDS` let the key through still gets a refusal.
    if params.get(REFERENCES_TO_ENCODER) is not None:
        raise ValueError(f"{owner}: поле «{REFERENCES_TO_ENCODER}» не поддерживается: модель не принимает референсов после области")
    return EncoderImages(region=region, references=False)


def int_field(params: Mapping[str, Any], field: str, *, low: int, high: int, owner: str) -> int | None:
    """`params[field]` as a JSON integer in `low..high`, `None` when absent.

    # Raises
    `ValueError` naming the field and the range for anything else.
    """
    value = params.get(field)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or not low <= value <= high:
        raise ValueError(f"{owner}: поле «{field}» должно быть целым числом в пределах {low}..{high}, получено {value!r}")
    return value


def candidates(params: Mapping[str, Any], field: str, *, owner: str, keys: frozenset[str] = frozenset({"id", "path"})) -> list[Candidate] | None:
    """`field` as `Candidate`s in the sent order, `None` when absent.

    `keys` are the keys one entry may carry (`id` and `path` always; a list of
    GGUF encoders that see images adds `vision_path`).

    # Raises
    `ValueError` (naming `field[i]` and the key) for anything but a non-empty
    list of objects with a string `id` and optional string-or-null paths,
    unknown keys, and duplicate ids (named at the SECOND occurrence,
    `field[i].id`).
    """
    raw = params.get(field)
    if raw is None:
        return None
    # Sorted, so the text of a refusal does not depend on set order.
    shape = "{" + ", ".join(sorted(keys)) + "}"
    if not isinstance(raw, list) or not raw:
        raise ValueError(f"{owner}: поле «{field}» должно быть непустым списком объектов {shape}, получено {raw!r}")
    found: list[Candidate] = []
    for index, entry in enumerate(raw):
        where = f"{field}[{index}]"
        if not isinstance(entry, Mapping):
            raise ValueError(f"{owner}: элемент «{where}» должен быть объектом {shape}, получено {entry!r}")
        unknown = sorted(set(entry) - keys)
        if unknown:
            raise ValueError(f"{owner}: неизвестные поля {unknown} в «{where}»; допустимы {sorted(keys)}")
        format_id, path, vision_path = entry.get("id"), entry.get("path"), entry.get("vision_path")
        if not isinstance(format_id, str) or FORMAT_ID_PATTERN.match(format_id) is None:
            raise ValueError(f"{owner}: поле «{where}.id» должно соответствовать {FORMAT_ID_PATTERN.pattern}, получено {format_id!r}")
        if path is not None and not isinstance(path, str):
            raise ValueError(f"{owner}: поле «{where}.path» должно быть строкой, получено {path!r}")
        if vision_path is not None and not isinstance(vision_path, str):
            raise ValueError(f"{owner}: поле «{where}.vision_path» должно быть строкой, получено {vision_path!r}")
        if any(format_id == seen.id for seen in found):
            raise ValueError(f"{owner}: поле «{where}.id»: идентификатор «{format_id}» повторяется в «{field}»")
        found.append(Candidate(format_id, path, vision_path))
    return found


def absolute(path: str | None, where: str, *, owner: str, target: str = "файлу GGUF") -> Path:
    """`path` as an absolute `Path`, or a refusal naming `where` (missing, empty, relative).

    `target` words what the path leads to, in the dative: a candidate list that is
    not all GGUF passes its own.

    # Raises
    `ValueError` as above.
    """
    if path is None or not path.strip() or not Path(path.strip()).is_absolute():
        raise ValueError(f"{owner}: поле «{where}» должно быть абсолютным путём к {target}, получено {path!r}")
    return Path(path.strip())


def selected(params: Mapping[str, Any], field: str, offered: Mapping[str, _SourceT], default: str, *, owner: str) -> _SourceT:
    """The source of `offered` (by id, in offer order) named by `params[field]` (absent: `default`).

    # Raises
    `ValueError` naming `field` and the offered ids.
    """
    value = params.get(field)
    if value is None:
        value = default
    if isinstance(value, str) and value in offered:
        return offered[value]
    raise ValueError(f"{owner}: поле «{field}» должно быть одним из предложенных форматов {list(offered)}, получено {value!r}")


@dataclass(frozen=True)
class EditStatusParams:
    """What a `.status` request supplied: `root` and `variant` `None` when absent, `dit_formats` empty when absent, `encoder_formats` always `bf16` first.

    `encoder_images` are the switches as sent (absent: the model's default). A
    `.status` has no request to count references in, so it reads them as they are
    (conservative: may ask for an mmproj a run would not need).
    """

    root: Path | None
    dit_formats: tuple[DitFile, ...]
    variant: DitFile | None
    encoder: EncoderSource
    encoder_formats: tuple[EncoderSource, ...]
    encoder_images: EncoderImages


@dataclass(frozen=True)
class EditWireParams:
    """One normalized run or forecast `params` object.

    `options` are the service's options (device `None`: the backend's selected
    device); `prompt` is stripped (empty only when no prompt was required);
    `seed` `None` = a random seed, drawn by the model's `region.py`.
    """

    options: Any
    prompt: str
    seed: int | None
    whole_region: bool


@dataclass(frozen=True)
class _Fields:
    """Every field of `params` after the type checks; a missing one stays absent."""

    files: EditStatusParams
    prompt: str
    seed: int | None
    whole_region: bool
    vram_step: VramStep
    ram_step: RamStep
    encoder_on_cpu: bool


def _dit_formats(params: Mapping[str, Any], *, owner: str) -> tuple[DitFile, ...]:
    """The offered DiT files in the sent order (`()` when absent)."""
    raw = candidates(params, "dit_formats", owner=owner) or []
    return tuple(DitFile(candidate.id, absolute(candidate.path, f"dit_formats[{index}].path", owner=owner, target="файлу весов")) for index, candidate in enumerate(raw))


def _encoder_formats(params: Mapping[str, Any], *, owner: str, vision: bool) -> tuple[EncoderSource, ...]:
    """`bf16` plus the GGUF encoder candidates, each with its text half and its mmproj.

    `vision`: an image goes to the encoder, so every candidate must carry its
    mmproj; otherwise `vision_path` is optional and kept (validated) when sent.
    """
    raw = candidates(params, "text_encoder_formats", owner=owner, keys=_ENCODER_KEYS) or []
    sources = [ENCODER_BF16_SOURCE]
    for index, candidate in enumerate(raw):
        where = f"text_encoder_formats[{index}]"
        if candidate.id == ENCODER_BF16:
            raise ValueError(f"{owner}: «{ENCODER_BF16}» ({where}.id) — энкодер из папки text_encoder пакета, в списке GGUF-кандидатов его нет")
        text = absolute(candidate.path, f"{where}.path", owner=owner)
        tower = None if candidate.vision_path is None and not vision else absolute(candidate.vision_path, f"{where}.vision_path", owner=owner, target="файлу mmproj")
        sources.append(EncoderSource(candidate.id, text, tower))
    return tuple(sources)


def _read_fields(params: Mapping[str, Any] | None, *, fields: frozenset[str], owner: str, encoder_images_default: EncoderImages, references: bool) -> _Fields:
    """Validate every supplied field of `params` (`fields`: the accepted keys); a missing one stays absent.

    `encoder_images_default` / `references` are `encoder_images_field`'s.

    # Raises
    `ValueError` naming the field for an unknown key, a wrong type, a value out of
    range, a malformed candidate list or a format that is not offered.
    """
    if params is None:
        params = {}
    if not isinstance(params, Mapping):
        raise ValueError(f"{owner}: поле «params» должно быть объектом")
    unknown = sorted(set(params) - fields)
    if unknown:
        raise ValueError(f"{owner}: неизвестные поля запроса {unknown}; допустимы {sorted(fields)}")
    root = params.get("source_root")
    if root is not None and not isinstance(root, str):
        raise ValueError(f"{owner}: поле «source_root» должно быть строкой, получено {root!r}")
    prompt = params.get("prompt")
    if prompt is not None and not isinstance(prompt, str):
        raise ValueError(f"{owner}: поле «prompt» должно быть строкой, получено {prompt!r}")
    whole_region = bool_field(params, "whole_region", False, owner=owner)
    encoder_on_cpu = bool_field(params, "encoder_on_cpu", False, owner=owner)
    seed = int_field(params, "seed", low=0, high=MAX_SEED, owner=owner)
    vram_step = enum_field(params, "vram_step", VramStep, VramStep.AUTO, owner=owner)
    ram_step = enum_field(params, "ram_step", RamStep, RamStep.AUTO, owner=owner)
    dit_formats = _dit_formats(params, owner=owner)
    # `format` absent is the caller's question: a run refuses it, `.status` does not.
    variant = None if params.get("format") is None else selected(params, "format", {source.id: source for source in dit_formats}, "", owner=owner)
    encoder_images = encoder_images_field(params, default=encoder_images_default, references=references, owner=owner)
    encoder_formats = _encoder_formats(params, owner=owner, vision=encoder_images.any)
    encoder = selected(params, "text_encoder_format", {source.id: source for source in encoder_formats}, ENCODER_BF16, owner=owner)
    files = EditStatusParams(
        root=Path(root.strip()) if root is not None and root.strip() else None,
        dit_formats=dit_formats,
        variant=variant,
        encoder=encoder,
        encoder_formats=encoder_formats,
        encoder_images=encoder_images,
    )
    return _Fields(files, (prompt or "").strip(), seed, whole_region, vram_step, ram_step, encoder_on_cpu)


def normalize_edit_params(params: Mapping[str, Any] | None, *, fields: frozenset[str], owner: str, options_type: type[_OptionsT], require_prompt: bool, encoder_images_default: EncoderImages, references: bool) -> EditWireParams:
    """Validate a wire `params` object and fill in its defaults; `options_type` is the model's `EditOptions`.

    `require_prompt`: a generation needs a non-empty `prompt`; a forecast does not.
    `encoder_images_default`: the model's switches when a field is absent;
    `references`: whether the model takes images after the region (see
    `encoder_images_field`). The options carry the switches as sent.

    # Raises
    `ValueError` naming the field for everything `normalize_edit_status_params`
    refuses, a missing `source_root`, `dit_formats` or `format`, and (with
    `require_prompt`) an empty prompt.
    """
    read = _read_fields(params, fields=fields, owner=owner, encoder_images_default=encoder_images_default, references=references)
    files = read.files
    if require_prompt and not read.prompt:
        raise ValueError("Пустой запрос: опишите, что нужно сделать с областью")
    if files.root is None:
        raise ValueError(f"{owner}: не указан каталог модели («source_root»)")
    if not files.dit_formats:
        raise ValueError(f"{owner}: не указаны форматы DiT («dit_formats»)")
    if files.variant is None:
        raise ValueError(f"{owner}: не выбран формат DiT («format»)")
    options = options_type(
        model_root=files.root,
        variant=files.variant,
        dit_formats=files.dit_formats,
        encoder=files.encoder,
        encoder_formats=files.encoder_formats,
        vram_step=read.vram_step,
        ram_step=read.ram_step,
        encoder_on_cpu=read.encoder_on_cpu,
        encoder_images=files.encoder_images,
    )
    return EditWireParams(options=options, prompt=read.prompt, seed=read.seed, whole_region=read.whole_region)


def normalize_edit_status_params(params: Mapping[str, Any] | None, *, fields: frozenset[str], owner: str, encoder_images_default: EncoderImages, references: bool) -> EditStatusParams:
    """The `.status` reading of `params`: every SUPPLIED field is validated, none is required.

    A malformed request is never hidden behind the "no model directory" answer.
    `encoder_images_default` / `references` as in `normalize_edit_params`.

    # Raises
    `ValueError` naming the field for an unknown key, a wrong type, a value out of
    range, a malformed candidate list or a format that is not offered.
    """
    return _read_fields(params, fields=fields, owner=owner, encoder_images_default=encoder_images_default, references=references).files
