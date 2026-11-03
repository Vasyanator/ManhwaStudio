"""
File: modules/ai_backend/ipc/handlers/region_blob.py

Purpose:
The request blob of the region-edit methods with several references:
`region_png ++ mask_png ++ reference_png_0 ++ ... ++ reference_png_{n-1}`, split by
the header fields `image_len`, `mask_len` and `reference_lens`. Registers no
method; not a group, so `__init__.py` does not import it.
"""

from __future__ import annotations

from typing import Any

from .streaming import require_segment_len


def split_region_blob(header: dict[str, Any], blob: bytes, *, method: str, max_references: int) -> tuple[bytes, bytes, list[bytes]]:
    """Split the request blob into region PNG + mask PNG + the reference PNGs (strict lengths).

    `method` names the method in a refusal; `max_references` caps `reference_lens`.

    # Raises
    `ValueError` for a missing / negative segment length, a `reference_lens`
    that is not an array of positive integers of at most `max_references`
    entries, an empty region or mask, or lengths that do not sum to the blob.
    """
    image_len = require_segment_len(header, "image_len", optional=False)
    mask_len = require_segment_len(header, "mask_len", optional=False)
    raw = header.get("reference_lens")
    if raw is None:
        raw = []
    if not isinstance(raw, list) or len(raw) > max_references:
        raise ValueError(f"Field 'reference_lens' must be an array of at most {max_references} integers.")
    reference_lens: list[int] = []
    for index, value in enumerate(raw):
        if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
            raise ValueError(f"Field 'reference_lens[{index}]' must be a positive integer.")
        reference_lens.append(value)
    total = image_len + mask_len + sum(reference_lens)
    if total != len(blob):
        raise ValueError(f"Inpaint blob length mismatch: image_len ({image_len}) + mask_len ({mask_len}) + reference_lens ({sum(reference_lens)}) != blob length ({len(blob)}).")
    if not image_len:
        raise ValueError(f"{method} requires a non-empty region image in the blob.")
    if not mask_len:
        raise ValueError(f"{method} requires a non-empty mask in the blob.")
    image_png = blob[:image_len]
    mask_png = blob[image_len : image_len + mask_len]
    references: list[bytes] = []
    offset = image_len + mask_len
    for length in reference_lens:
        references.append(blob[offset : offset + length])
        offset += length
    return image_png, mask_png, references
