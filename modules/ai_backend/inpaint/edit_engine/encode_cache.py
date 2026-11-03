"""
File: modules/ai_backend/inpaint/edit_engine/encode_cache.py

Purpose:
The in-memory encoder outputs of a vision-conditioned edit model, keyed by the
encoder, the images it saw and the prompt, so that the next variant of the same
region runs no encoder session. A thin layer over
`runtime.prompt_cache_service.EmbeddingMemory`, which owns the LRU and both
caps; there is no library behind it (vision conditioning is per image).

Key declarations:
- `encode_key()` - THE key of one encode; `CACHE_FORMAT`
- `pixel_digest()` - THE digest of one image's pixels for that key
- `encoder_file_inputs()` - THE `(name, size, mtime_ns)` identity of an encoder's files
- `EncodeCache` - `get` / `store` (ENTRIES 4, BYTES 1 GiB, newest always kept)

Notes:
- Torch-free at import: payloads are opaque here.
- A hit replaces the encoder session, so the key names every input of the encoder:
  the pixels, the prompt, which images went to the tower (`EncoderImages.tag`) and
  the `(name, size, mtime_ns)` of its files, cheap stats and no hash of the
  weights. A file replaced in place misses. With no image for the tower the key
  holds no digest, so it is the prompt plus the encoder's identity.
- The cache only speeds up the variants of one frame. A run still requires its
  encoder present (`VlEditModel.require_encoder` runs on a hit too), so deleting the
  encoder files is not a way to keep using a cached prompt.
- `EmbeddingMemory` charges one tensor-like object, and nothing for an object it
  does not know. A model's payload is a tuple or a dataclass of tensors, so it
  is held in `_Held`, which carries the summed bytes as `nbytes`.
"""

from __future__ import annotations

import hashlib
import json
import logging
import re
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, fields, is_dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

from ...runtime.prompt_cache_service import EmbeddingMemory, MemoryEmbedding, tensor_bytes
from ...runtime.prompt_library import EncoderProvenance

if TYPE_CHECKING:
    from PIL.Image import Image

log = logging.getLogger(__name__)

#: The form of a cached payload and of the key's identity; bumped when a build reads a payload differently.
CACHE_FORMAT = 2

#: Entries kept by one service.
ENTRIES = 4
#: Bytes kept by one service; the newest entry stays even when it alone exceeds them.
BYTES = 1 << 30

#: A lowercase hex digest. A path or a file name does not match, which is the point:
#: the same path can hold other pixels on the next run.
_DIGEST_PATTERN = re.compile(r"[0-9a-f]{32,128}")

#: The suffix of a weight shard: a shard that is not the selected source's is no input of the encode.
_SHARD_SUFFIX = ".safetensors"


def encode_key(encoder_id: str, encoder_path: str, image_digests: Sequence[str], prompt: str, *, inputs: Sequence[tuple[str, int, int]] = (), images: str) -> tuple[str, ...]:
    """The cache key of one encode: `(encoder_id, encoder_path, *image_digests, identity, prompt)`.

    `encoder_id` is the weight-format id and `encoder_path` the file or folder of
    the weights. `image_digests` are hex digests (`pixel_digest`) of the PIXELS
    each image holds as the encoder receives it, in the order it receives them;
    only the images the tower sees, none for a text-only encode. `prompt` is the
    user's text and may be empty. `inputs` are the `(name, size, mtime_ns)` of the
    encoder's files (`encoder_file_inputs`). `images` names which images went to
    the tower (`EncoderImages.tag`, plus any setting that changes what it sees);
    with `CACHE_FORMAT` and `inputs` it makes up `identity`. Positions are fixed
    from both ends, so two different encodes never share a key.

    # Raises
    `ValueError` for an empty `encoder_id`, `encoder_path` or `images`, or a
    digest that is not 32-128 lowercase hex characters.
    """
    if not encoder_id:
        raise ValueError("encode_key: encoder_id не может быть пустым")
    if not encoder_path:
        raise ValueError("encode_key: encoder_path не может быть пустым")
    if not images:
        raise ValueError("encode_key: images не может быть пустым (EncoderImages.tag)")
    for digest in image_digests:
        if _DIGEST_PATTERN.fullmatch(digest) is None:
            raise ValueError(f"encode_key: image_digests должны быть hex-дайджестами пикселей, получено {digest!r}")
    return (encoder_id, encoder_path, *image_digests, json.dumps([CACHE_FORMAT, images, *inputs]), prompt)


def pixel_digest(image: Image) -> str:
    """Lowercase SHA-256 hex of `image`'s pixels, its size and mode included: one entry of `encode_key`'s `image_digests`.

    A caller hashes the image exactly as the encoder receives it (a model that
    flattens alpha first hashes the flattened image).
    """
    digest = hashlib.sha256(f"{image.width}x{image.height}:{image.mode}:".encode("ascii"))
    digest.update(image.tobytes())
    return digest.hexdigest()


def encoder_file_inputs(weight_files: Iterable[Path], directory: Path) -> tuple[tuple[str, int, int], ...]:
    """`(name, size, mtime_ns)` of every file an encode depends on: `weight_files` and every non-shard file of `directory` (config, tokenizer, processor), sorted by path.

    `encode_key`'s `inputs`. Stats only, no hash: a file replaced in place misses.

    # Raises
    `OSError` for a missing `directory`, or a file that vanishes under the walk.
    """
    companions = (path for path in directory.iterdir() if path.is_file() and path.suffix != _SHARD_SUFFIX)
    found = []
    for path in sorted({*weight_files, *companions}):
        stat = path.stat()
        found.append((path.name, stat.st_size, stat.st_mtime_ns))
    return tuple(found)


def _payload_bytes(value: Any) -> int:
    """The bytes the tensors in `value` occupy: a tensor-like object, or a tuple, list or dataclass of them (nested). A non-tensor field counts 0."""
    if is_dataclass(value) and not isinstance(value, type):
        return sum(_payload_bytes(getattr(value, field.name)) for field in fields(value))
    if isinstance(value, (tuple, list)):
        return sum(_payload_bytes(item) for item in value)
    return tensor_bytes(value)


@dataclass(frozen=True)
class _Held:
    """One payload as `EmbeddingMemory` sees it: `tensor_bytes` reads `nbytes`."""

    payload: Any
    nbytes: int


class EncodeCache:
    """The encoder outputs of one service, keyed by `encode_key`.

    Both methods mutate the LRU, so they run under the owning service's lock
    (`EmbeddingMemory`'s rule). A served payload is the stored object: a caller
    never changes it in place, and stores host tensors that own their memory
    (a slice of a large output would keep all of it alive uncharged).
    """

    def __init__(self) -> None:
        self._memory = EmbeddingMemory(ENTRIES, BYTES)

    def get(self, key: tuple[str, ...]) -> Any | None:
        """The payload stored under `key`, now the newest entry; `None` when absent or evicted."""
        held = self._memory.get(key)
        return None if held is None else held.payload

    def store(self, key: tuple[str, ...], tensors: Any) -> None:
        """Keep `tensors` (a tensor-like object, or a tuple, list or dataclass of them) under `key` as the newest entry.

        # Raises
        `ValueError` when `tensors` holds no tensor bytes: such a payload would
        pass the byte cap uncharged.
        """
        nbytes = _payload_bytes(tensors)
        if nbytes == 0:
            raise ValueError(f"EncodeCache: нечего хранить, в значении типа {type(tensors).__name__} нет тензоров")
        encoder_id, encoder_path = key[0], key[1]
        # The provenance index is `EmbeddingMemory`'s contract; nothing reads it for this cache.
        provenance = EncoderProvenance(source="", format=encoder_id, fp8=False, encoder_id=encoder_id, label=encoder_path)
        remembered = MemoryEmbedding(key=key, library="", text=key[-1], max_sequence_length=0, encoder=provenance, width=None, entry=None, created_at="")
        self._memory.store(remembered, _Held(payload=tensors, nbytes=nbytes))
        log.debug("Кэш кодирования: сохранено %d байт, энкодер %s.", nbytes, encoder_id)
