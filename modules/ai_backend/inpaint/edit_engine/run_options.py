"""
File: modules/ai_backend/inpaint/edit_engine/run_options.py

Purpose:
What a region-edit request of a model with file DiT formats and a vision-capable
encoder always carries: the typed options of one run and the two request checks.
Torch-free.

Key declarations:
- `EncoderImages`: which images of a run the encoder's vision tower sees (the
  region, the other references), with `ENCODER_IMAGES_ALL` / `ENCODER_IMAGES_NONE`;
  THE owner of the rule that a switch with nothing to show is off (`effective`);
- `EditOptions`: which files, and how the components run; a model subclasses it
  (and adds its own switches) so its forecast and its run read one type;
- `require_instruction`, `require_seed`, `MAX_SEED`.

Notes:
- A GGUF encoder carries its mmproj whenever the tower sees an image
  (`encoder_images.any`); with no image for the tower the encode is text-only and
  the mmproj is neither required nor read.
- Every image still reaches the VAE: `EncoderImages` decides only the encoder's
  half of the conditioning.
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

from ...runtime.large_models.tiers import RamStep, Steps, VramStep
from .formats import ENCODER_BF16_SOURCE, DitFile, EncoderSource

#: Seeds are unsigned 64-bit, the range `torch.Generator.manual_seed` accepts.
MAX_SEED = 2**64 - 1


@dataclass(frozen=True)
class EncoderImages:
    """Which images of a run the encoder's vision tower sees; the VAE always sees all of them.

    `region` is image #0 (the edited region; FLUX.3: `references[0]`),
    `references` every other image (user references and the marks reference).
    The run's images are always ordered region first.

    # Raises
    `ValueError` (construction) for a non-bool flag.
    """

    region: bool
    references: bool

    def __post_init__(self) -> None:
        for name in ("region", "references"):
            value = getattr(self, name)
            if not isinstance(value, bool):
                raise ValueError(f"EncoderImages.{name} должен быть логическим значением, а не {value!r}")

    @property
    def any(self) -> bool:
        """Whether the tower sees at least one image as switched (before `effective`)."""
        return self.region or self.references

    def effective(self, extra_references: int) -> EncoderImages:
        """The switches as one run applies them: `references` is off when the run has no image after the region.

        `extra_references` is the number of images after the region (`len(images) - 1`).

        # Raises
        `ValueError` for a negative or non-int count.
        """
        if isinstance(extra_references, bool) or not isinstance(extra_references, int) or extra_references < 0:
            raise ValueError(f"extra_references должно быть неотрицательным целым, а не {extra_references!r}")
        if extra_references == 0 and self.references:
            return EncoderImages(self.region, False)
        return self

    def indices(self, image_count: int) -> tuple[int, ...]:
        """The positions among `image_count` images (region = 0) the tower sees, ascending.

        Applies the switches as they are; a caller wanting the presence rule calls
        `effective` first (the result is the same either way).

        # Raises
        `ValueError` for a non-int or non-positive count: a run always has the region.
        """
        if isinstance(image_count, bool) or not isinstance(image_count, int) or image_count < 1:
            raise ValueError(f"image_count должно быть положительным целым (область всегда есть), а не {image_count!r}")
        head = (0,) if self.region else ()
        tail = tuple(range(1, image_count)) if self.references else ()
        return head + tail

    @property
    def tag(self) -> str:
        """`region+references` | `region` | `references` | `none`: the logs' and the encode-cache key's name of the switches."""
        if self.region and self.references:
            return "region+references"
        if self.region:
            return "region"
        if self.references:
            return "references"
        return "none"


#: Both image kinds go to the tower: the trained layout of Fibo and Qwen, FLUX.3's `vl_refs`.
ENCODER_IMAGES_ALL = EncoderImages(region=True, references=True)
#: No image goes to the tower: a text-only encode (FLUX.3's `text`).
ENCODER_IMAGES_NONE = EncoderImages(region=False, references=False)


@dataclass(frozen=True)
class EditOptions:
    """Per-load options: the package, the formats and how the components run.

    `variant` is the user's DiT format, one of `dit_formats` (every format the
    client offers, best first; empty = `variant` alone); the manager never
    changes it. `encoder` is the text encoder, one of `encoder_formats` (empty =
    `bf16`, with a GGUF `encoder` appended). `vram_step` / `ram_step` are the two
    resource axes, `encoder_on_cpu` «Энкодер на CPU» (the spec's host pin), and
    `device` `None` means the backend's selected device. `encoder_images` are the
    switches as sent (the run applies `EncoderImages.effective`); the default
    `ENCODER_IMAGES_ALL` is the trained layout.

    # Raises
    `ValueError` (construction) for a `variant` that is not a `DitFile` or not
    offered, a duplicate DiT or encoder id, an `encoder` that is not offered, a
    GGUF encoder without `vision_path` while `encoder_images.any`, a step of the
    wrong type, a non-bool `encoder_on_cpu` or an `encoder_images` that is not
    `EncoderImages`.
    """

    model_root: Path
    variant: DitFile
    dit_formats: tuple[DitFile, ...] = ()
    encoder: EncoderSource = ENCODER_BF16_SOURCE
    encoder_formats: tuple[EncoderSource, ...] = ()
    vram_step: VramStep = VramStep.AUTO
    ram_step: RamStep = RamStep.AUTO
    encoder_on_cpu: bool = False
    device: str | None = None
    encoder_images: EncoderImages = ENCODER_IMAGES_ALL

    def __post_init__(self) -> None:
        if not isinstance(self.encoder_images, EncoderImages):
            raise ValueError(f"encoder_images должен быть EncoderImages, а не {self.encoder_images!r}")
        if not isinstance(self.variant, DitFile):
            raise ValueError(f"variant должен быть файлом DiT, а не {self.variant!r}")
        offered = tuple(self.dit_formats) or (self.variant,)
        ids = [source.id for source in offered]
        if len(set(ids)) != len(ids):
            raise ValueError(f"dit_formats: повторяющиеся идентификаторы форматов {ids}")
        if self.variant not in offered:
            raise ValueError(f"variant «{self.variant.id}» не входит в предложенные форматы {ids}")
        # Frozen dataclass: the normalized default is stored once, here.
        object.__setattr__(self, "dit_formats", offered)
        encoders = tuple(self.encoder_formats) or ((ENCODER_BF16_SOURCE, self.encoder) if self.encoder.is_gguf else (ENCODER_BF16_SOURCE,))
        encoder_ids = [source.id for source in encoders]
        if len(set(encoder_ids)) != len(encoder_ids):
            raise ValueError(f"encoder_formats: повторяющиеся идентификаторы форматов {encoder_ids}")
        if self.encoder not in encoders:
            raise ValueError(f"encoder «{self.encoder.id}» не входит в предложенные форматы энкодера {encoder_ids}")
        # A text-only encode (no image for the tower) reads no mmproj, so only a seeing tower needs one.
        without_vision = [source.id for source in encoders if source.is_gguf and source.vision_path is None]
        if without_vision and self.encoder_images.any:
            raise ValueError(f"энкодер GGUF {without_vision} без файла mmproj: при включённой передаче изображений в энкодер ({self.encoder_images.tag}) их видит зрительная часть")
        object.__setattr__(self, "encoder_formats", encoders)
        if not isinstance(self.vram_step, VramStep):
            raise ValueError(f"vram_step должен быть шагом видеопамяти ({[s.value for s in VramStep]}), а не {self.vram_step!r}")
        if not isinstance(self.ram_step, RamStep):
            raise ValueError(f"ram_step должен быть шагом оперативной памяти ({[s.value for s in RamStep]}), а не {self.ram_step!r}")
        if not isinstance(self.encoder_on_cpu, bool):
            raise ValueError(f"encoder_on_cpu должен быть логическим значением, а не {self.encoder_on_cpu!r}")

    @property
    def steps(self) -> Steps:
        """The requested position on both axes (may hold `AUTO` on either), as the manager takes it."""
        return Steps(self.vram_step, self.ram_step)


def require_instruction(instruction: object) -> None:
    """Refuse an instruction that is not a non-blank string.

    # Raises
    `ValueError`.
    """
    if not isinstance(instruction, str) or not instruction.strip():
        raise ValueError("Пустой запрос: опишите, что нужно сделать с областью")


def require_seed(seed: object) -> None:
    """Refuse a seed outside 0..2**64-1.

    # Raises
    `ValueError`.
    """
    if isinstance(seed, bool) or not isinstance(seed, int) or not 0 <= seed <= MAX_SEED:
        raise ValueError(f"seed={seed!r}: сид должен быть целым в пределах 0..{MAX_SEED}")
