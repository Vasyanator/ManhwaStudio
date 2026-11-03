"""
File: modules/ai_backend/inpaint/edit_engine/formats.py

Purpose:
The weight sources a two-handle region-edit request names: a GGUF DiT file and
the text encoder (the package's bf16 directory or a GGUF file), and the id rule
of both. Stdlib only.

Key declarations:
- `FORMAT_ID_PATTERN`, `ENCODER_BF16`, `ENCODER_BF16_SOURCE`, `DIT_BF16`
- `GgufDit`, `DitFile`, `EncoderSource`

Notes:
- Ids are owned by the Rust catalog and opaque here. Paths are absolute and come
  from the client; nothing here derives a path or checks a file.
- `EncoderSource.vision_path` is the mmproj file of a model that shows images to
  the encoder over GGUF. It is deliberately outside every residency key: FLUX.3
  never sets it, and its keys are pinned by `flux3_klein/test_refactor_goldens.py`.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path
from typing import ClassVar

#: A format / encoder id the client may send (owned by the Rust catalog; opaque
#: here except `ENCODER_BF16`).
FORMAT_ID_PATTERN = re.compile(r"^[a-z0-9_]{1,32}$")

#: The id of the bf16 text encoder: the shards of the package's encoder directory.
ENCODER_BF16 = "bf16"

#: The id of a safetensors DiT file; every other `DitFile` id is a GGUF file (the wire's contract).
DIT_BF16 = "bf16"


def _require_format_id(value: object, *, what: str) -> str:
    """`value` as a format id, or `ValueError` naming `what` (`FORMAT_ID_PATTERN`)."""
    if not isinstance(value, str) or FORMAT_ID_PATTERN.match(value) is None:
        raise ValueError(f"{what}: идентификатор формата должен соответствовать {FORMAT_ID_PATTERN.pattern}, получено {value!r}")
    return value


def _require_absolute(path: object, *, what: str) -> Path:
    """`path` as an absolute `Path`, or `ValueError` naming `what`."""
    if not isinstance(path, Path) or not path.is_absolute():
        raise ValueError(f"{what}: путь к файлу должен быть абсолютным, получено {path!r}")
    return path


@dataclass(frozen=True)
class GgufDit:
    """A GGUF DiT candidate: the client's format `id` (`q8_0`, ...) and the absolute `path` of its file.

    `value` equals `id`, so a DiT source names its format the same way whether
    it is a model's native export or a GGUF file. `native_ids` is the ids a
    model reserves for its native exports: a model with such exports subclasses
    this and overrides it.

    # Raises
    `ValueError` (construction) for an id outside `FORMAT_ID_PATTERN`, a
    reserved native id, or a relative path.
    """

    native_ids: ClassVar[frozenset[str]] = frozenset()

    id: str
    path: Path

    def __post_init__(self) -> None:
        _require_format_id(self.id, what="GGUF DiT")
        if self.id in self.native_ids:
            raise ValueError(f"GGUF DiT: «{self.id}» — идентификатор собственного формата пакета, а не GGUF")
        _require_absolute(self.path, what=f"GGUF DiT «{self.id}»")

    @property
    def value(self) -> str:
        """The format id (a native format's `.value` counterpart)."""
        return self.id


@dataclass(frozen=True)
class DitFile(GgufDit):
    """One DiT format of a model with no native package layout: its id and the absolute path of its file.

    `GgufDit`'s id and path rules hold, and no id is reserved, so `bf16` is an
    ordinary candidate here; what differs is the container, `is_gguf`.
    """

    @property
    def is_gguf(self) -> bool:
        """True for every id but `DIT_BF16`."""
        return self.id != DIT_BF16


@dataclass(frozen=True)
class EncoderSource:
    """The text encoder a request runs: `ENCODER_BF16` (`path` `None`: the
    package's encoder shards) or a GGUF file (`id` from the client, `path`
    absolute), with `vision_path` the absolute mmproj file of a model whose
    GGUF encoder also sees images (`None` otherwise; never part of a residency
    key).

    # Raises
    `ValueError` (construction) for an id outside `FORMAT_ID_PATTERN`, `bf16`
    with a path or a vision path, another id without an absolute path, or a
    relative vision path.
    """

    id: str
    path: Path | None = None
    vision_path: Path | None = None

    def __post_init__(self) -> None:
        _require_format_id(self.id, what="текстовый энкодер")
        if self.id == ENCODER_BF16:
            if self.path is not None:
                raise ValueError(f"текстовый энкодер «{ENCODER_BF16}» берётся из папки text_encoder пакета и не принимает путь ({self.path})")
            if self.vision_path is not None:
                raise ValueError(f"текстовый энкодер «{ENCODER_BF16}» берётся из папки text_encoder пакета и не принимает файл mmproj ({self.vision_path})")
            return
        _require_absolute(self.path, what=f"текстовый энкодер «{self.id}»")
        if self.vision_path is not None:
            _require_absolute(self.vision_path, what=f"файл mmproj энкодера «{self.id}»")

    @property
    def is_gguf(self) -> bool:
        """True for a GGUF file encoder (every id but `ENCODER_BF16`)."""
        return self.path is not None


#: The default encoder: the bf16 shards of the package.
ENCODER_BF16_SOURCE = EncoderSource(ENCODER_BF16)
