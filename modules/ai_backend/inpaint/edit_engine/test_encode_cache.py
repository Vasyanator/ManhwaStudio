"""
File: modules/ai_backend/inpaint/edit_engine/test_encode_cache.py

Purpose:
Unit tests for `edit_engine/encode_cache.py`: what separates two keys (the
`images` tag included; a key without images), the digest refusal, `pixel_digest`
against the old Fibo digest, `encoder_file_inputs` (scratch files under the
system temp dir), the entry and byte caps (newest always kept), payload shapes
and the byte charge of a composite payload.
"""

from __future__ import annotations

import hashlib
import json
import os
import tempfile
import unittest
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from unittest import mock

import torch
from PIL import Image

from . import encode_cache
from .encode_cache import BYTES, CACHE_FORMAT, ENTRIES, EncodeCache, encode_key, encoder_file_inputs, pixel_digest
from .run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EncoderImages

_DIGEST_A = "a" * 64
_DIGEST_B = "b" * 64
_TAG = "region"


@dataclass(frozen=True)
class _Bundles:
    """The shape of a model's encoder output: tensors and a plain number."""

    bundles: tuple[torch.Tensor, ...]
    length: int


def _key(prompt: str) -> tuple[str, ...]:
    return encode_key("bf16", "/models/encoder", (_DIGEST_A,), prompt, images=_TAG)


def _tensor(values: int) -> torch.Tensor:
    return torch.zeros(values, dtype=torch.float32)


def _ek(encoder_id: str, path: str, digests: Sequence[str], prompt: str, *, images: str = _TAG, inputs: Sequence[tuple[str, int, int]] = ()) -> tuple[str, ...]:
    return encode_key(encoder_id, path, digests, prompt, inputs=inputs, images=images)


class EncodeKeyTests(unittest.TestCase):
    def test_every_part_separates_keys(self) -> None:
        base = _ek("bf16", "/m/a", (_DIGEST_A,), "p")
        for other in (
            _ek("q8_0", "/m/a", (_DIGEST_A,), "p"),
            _ek("bf16", "/m/b", (_DIGEST_A,), "p"),
            _ek("bf16", "/m/a", (_DIGEST_B,), "p"),
            _ek("bf16", "/m/a", (_DIGEST_A,), "q"),
            _ek("bf16", "/m/a", (_DIGEST_A, _DIGEST_B), "p"),
            _ek("bf16", "/m/a", (), "p"),
            _ek("bf16", "/m/a", (_DIGEST_A,), "p", images=ENCODER_IMAGES_ALL.tag),
            _ek("bf16", "/m/a", (_DIGEST_A,), "p", inputs=(("a.json", 1, 2),)),
        ):
            self.assertNotEqual(base, other)

    def test_the_images_tag_separates_keys_with_the_same_digests(self) -> None:
        tags = [EncoderImages(region, references).tag for region in (True, False) for references in (True, False)]
        keys = {_ek("bf16", "/m/a", (_DIGEST_A,), "p", images=tag) for tag in tags}
        self.assertEqual(len(keys), 4)

    def test_the_identity_holds_the_format_the_tag_and_the_inputs(self) -> None:
        key = _ek("bf16", "/m/a", (_DIGEST_A,), "p", images="region", inputs=(("a.json", 1, 2),))
        self.assertEqual(CACHE_FORMAT, 2)
        self.assertEqual(json.loads(key[-2]), [2, "region", ["a.json", 1, 2]])

    def test_a_key_without_images_is_the_prompt_and_the_encoder(self) -> None:
        none = ENCODER_IMAGES_NONE.tag
        self.assertEqual(_ek("bf16", "/m/a", (), "p", images=none), _ek("bf16", "/m/a", [], "p", images=none))
        self.assertNotEqual(_ek("bf16", "/m/a", (), "p", images=none), _ek("bf16", "/m/a", (), "q", images=none))
        self.assertEqual(len(_ek("bf16", "/m/a", (), "p", images=none)), 4)

    def test_image_order_separates_keys(self) -> None:
        self.assertNotEqual(_ek("bf16", "/m/a", (_DIGEST_A, _DIGEST_B), "p"), _ek("bf16", "/m/a", (_DIGEST_B, _DIGEST_A), "p"))

    def test_equal_inputs_give_equal_keys(self) -> None:
        self.assertEqual(_ek("bf16", "/m/a", [_DIGEST_A], "p"), _ek("bf16", "/m/a", (_DIGEST_A,), "p"))

    def test_an_empty_prompt_is_a_key(self) -> None:
        self.assertEqual(_ek("bf16", "/m/a", (_DIGEST_A,), "")[-1], "")

    def test_a_path_is_not_a_digest(self) -> None:
        for digest in ("/tmp/region.png", "region.png", "ABCDEF" * 8, "abc", ""):
            with self.assertRaisesRegex(ValueError, "image_digests"):
                _ek("bf16", "/m/a", (digest,), "p")

    def test_an_empty_encoder_or_tag_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "encoder_id"):
            _ek("", "/m/a", (), "p")
        with self.assertRaisesRegex(ValueError, "encoder_path"):
            _ek("bf16", "", (), "p")
        with self.assertRaisesRegex(ValueError, "images"):
            _ek("bf16", "/m/a", (), "p", images="")


class PixelDigestTests(unittest.TestCase):
    @staticmethod
    def _old_fibo_digest(image: Image.Image) -> str:
        """The digest Fibo's `text_encoder.image_digest` computed before `pixel_digest` existed, copied verbatim."""
        digest = hashlib.sha256(f"{image.width}x{image.height}:{image.mode}:".encode("ascii"))
        digest.update(image.tobytes())
        return digest.hexdigest()

    def test_it_equals_the_old_fibo_digest(self) -> None:
        for image in (Image.new("RGB", (32, 16), (1, 2, 3)), Image.new("RGBA", (8, 8), (9, 8, 7, 6)), Image.new("L", (5, 3), 200)):
            with self.subTest(image.mode):
                self.assertEqual(pixel_digest(image), self._old_fibo_digest(image))

    def test_it_is_a_key_digest_and_separates_size_mode_and_pixels(self) -> None:
        base = Image.new("RGB", (4, 4), (0, 0, 0))
        pixel = base.copy()
        pixel.putpixel((1, 1), (0, 0, 1))
        reshaped = Image.new("RGB", (8, 2), (0, 0, 0))
        other_mode = Image.frombytes("L", (12, 4), base.tobytes())
        digests = {pixel_digest(image) for image in (base, pixel, reshaped, other_mode)}
        self.assertEqual(len(digests), 4)
        self.assertEqual(_ek("bf16", "/m/a", (pixel_digest(base),), "p")[2], pixel_digest(base))


class EncoderFileInputsTests(unittest.TestCase):
    def setUp(self) -> None:
        self._scratch = tempfile.TemporaryDirectory(prefix="encode_cache_inputs_")
        self.addCleanup(self._scratch.cleanup)
        self.directory = Path(self._scratch.name) / "text_encoder"
        self.directory.mkdir()
        for name, size in (("config.json", 3), ("tokenizer.json", 5), ("model-00001.safetensors", 7), ("model-00002.safetensors", 11)):
            (self.directory / name).write_bytes(b"x" * size)
        self.gguf = Path(self._scratch.name) / "text.gguf"
        self.gguf.write_bytes(b"x" * 13)

    def test_weights_and_companions_sorted_by_path_without_foreign_shards(self) -> None:
        found = encoder_file_inputs([self.directory / "model-00001.safetensors"], self.directory)
        self.assertEqual([(name, size) for name, size, _ in found], [("config.json", 3), ("model-00001.safetensors", 7), ("tokenizer.json", 5)])
        self.assertTrue(all(isinstance(mtime, int) for _, _, mtime in found))

    def test_a_file_outside_the_directory_is_an_input(self) -> None:
        found = encoder_file_inputs([self.gguf], self.directory)
        self.assertEqual([name for name, _, _ in found], ["text.gguf", "config.json", "tokenizer.json"])  # sorted by full path: `<tmp>/text.gguf` < `<tmp>/text_encoder/…`

    def test_a_touched_file_changes_the_inputs(self) -> None:
        before = encoder_file_inputs([self.gguf], self.directory)
        stat = (self.directory / "config.json").stat()
        os.utime(self.directory / "config.json", ns=(stat.st_atime_ns, stat.st_mtime_ns + 1_000_000))
        self.assertNotEqual(encoder_file_inputs([self.gguf], self.directory), before)

    def test_a_missing_directory_or_weight_is_an_os_error(self) -> None:
        with self.assertRaises(OSError):
            encoder_file_inputs([self.gguf], self.directory / "absent")
        with self.assertRaises(OSError):
            encoder_file_inputs([Path(self._scratch.name) / "absent.gguf"], self.directory)


class EncodeCacheTests(unittest.TestCase):
    def test_the_caps(self) -> None:
        self.assertEqual(ENTRIES, 4)
        self.assertEqual(BYTES, 1024**3)

    def test_a_miss_is_none(self) -> None:
        self.assertIsNone(EncodeCache().get(_key("p")))

    def test_a_hit_serves_the_stored_object(self) -> None:
        cache = EncodeCache()
        payload = _Bundles(bundles=(_tensor(2), _tensor(3)), length=5)
        cache.store(_key("p"), payload)
        self.assertIs(cache.get(_key("p")), payload)

    def test_payload_shapes(self) -> None:
        cache = EncodeCache()
        tensor = _tensor(1)
        pair = (_tensor(1), _tensor(1))
        cache.store(_key("single"), tensor)
        cache.store(_key("pair"), pair)
        self.assertIs(cache.get(_key("single")), tensor)
        self.assertIs(cache.get(_key("pair")), pair)

    def test_the_oldest_entry_goes_past_the_entry_cap(self) -> None:
        cache = EncodeCache()
        for index in range(ENTRIES + 1):
            cache.store(_key(str(index)), _tensor(1))
        self.assertIsNone(cache.get(_key("0")))
        for index in range(1, ENTRIES + 1):
            self.assertIsNotNone(cache.get(_key(str(index))))

    def test_get_makes_an_entry_the_newest(self) -> None:
        cache = EncodeCache()
        for index in range(ENTRIES):
            cache.store(_key(str(index)), _tensor(1))
        self.assertIsNotNone(cache.get(_key("0")))
        cache.store(_key("new"), _tensor(1))
        self.assertIsNotNone(cache.get(_key("0")))
        self.assertIsNone(cache.get(_key("1")))

    def test_a_composite_payload_counts_all_its_tensors(self) -> None:
        # 3 * 4 * 4 = 48 bytes each: one fits a 90-byte cap, two do not. Uncharged composites would both stay.
        with mock.patch.object(encode_cache, "BYTES", 90):
            cache = EncodeCache()
        cache.store(_key("first"), _Bundles(bundles=(_tensor(4), _tensor(4), _tensor(4)), length=1))
        cache.store(_key("second"), _Bundles(bundles=(_tensor(4), _tensor(4), _tensor(4)), length=1))
        self.assertIsNone(cache.get(_key("first")))
        self.assertIsNotNone(cache.get(_key("second")))

    def test_the_newest_entry_stays_over_the_byte_cap(self) -> None:
        with mock.patch.object(encode_cache, "BYTES", 8):
            cache = EncodeCache()
        cache.store(_key("old"), _tensor(1))
        cache.store(_key("huge"), _tensor(100))
        self.assertIsNone(cache.get(_key("old")))
        self.assertIsNotNone(cache.get(_key("huge")))

    def test_storing_a_key_again_replaces_it(self) -> None:
        cache = EncodeCache()
        newer = _tensor(2)
        cache.store(_key("p"), _tensor(1))
        cache.store(_key("p"), newer)
        self.assertIs(cache.get(_key("p")), newer)

    def test_a_payload_without_tensors_is_refused(self) -> None:
        for payload in ("text", (), {"a": _tensor(1)}, _Bundles(bundles=(), length=1)):
            with self.assertRaisesRegex(ValueError, "EncodeCache"):
                EncodeCache().store(_key("p"), payload)


if __name__ == "__main__":
    unittest.main()
