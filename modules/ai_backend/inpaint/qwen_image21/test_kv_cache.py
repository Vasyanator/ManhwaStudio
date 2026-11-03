"""
File: modules/ai_backend/inpaint/qwen_image21/test_kv_cache.py

Purpose:
`kv_cache.py`: the size table and what it feeds, and the store's contract (host
copies, one pair to the device per read, refusals). A recording stand-in plays
a device tensor, since the tests run on the CPU.
"""

from __future__ import annotations

import unittest
from typing import Any

import torch

from ...runtime.large_models.spec import PhaseWork
from .config import DIT_CONFIG
from .kv_cache import KvStore, kv_host_bytes

GIB = 2**30


class _DeviceTensor:
    """A stand-in for a tensor on a device: records where `.to` sends it."""

    def __init__(self, device: str, shape: tuple[int, ...] = (1, 2, 3, 4)) -> None:
        self.device = device
        self.shape = shape
        self.moves: list[Any] = []

    def detach(self) -> _DeviceTensor:
        return self

    def to(self, device: Any) -> _DeviceTensor:
        self.moves.append(device)
        return _DeviceTensor(device, self.shape)


class SizeTests(unittest.TestCase):
    def _real(self, tokens: int) -> int:
        return kv_host_bytes(tokens, blocks=DIT_CONFIG.num_layers, dim=DIT_CONFIG.hidden_size)

    def test_table(self) -> None:
        self.assertEqual(kv_host_bytes(1, blocks=1, dim=1), 4)
        # One 1024² reference is 64² tokens.
        self.assertEqual(self._real(64**2), 2 * GIB)
        # With a few hundred text tokens that is the planned 2.2 GB; a 2048² reference 8.6 GB.
        self.assertAlmostEqual(self._real(64**2 + 300) / 1e9, 2.3, delta=0.15)
        self.assertAlmostEqual(self._real(128**2) / 1e9, 8.6, delta=0.05)

    def test_it_is_a_host_term_of_the_phase(self) -> None:
        self.assertEqual(PhaseWork(extra_host_bytes=self._real(100)).extra_host_bytes, self._real(100))

    def test_a_full_store_holds_exactly_that(self) -> None:
        store = KvStore(3)
        tensors = torch.zeros(1, 2, 5, 16, dtype=torch.bfloat16)
        for block in range(3):
            store.write(block, tensors, tensors.clone())
        held = sum(tensor.numel() * tensor.element_size() for block in range(3) for tensor in store.read(block, "cpu"))
        self.assertEqual(held, kv_host_bytes(5, blocks=3, dim=32))

    def test_negative_tokens_are_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "отрицательное"):
            kv_host_bytes(-1, blocks=1, dim=1)


class StoreTests(unittest.TestCase):
    def test_a_write_goes_to_the_host_and_a_read_to_the_device(self) -> None:
        store = KvStore(2)
        k, v = _DeviceTensor("gpu"), _DeviceTensor("gpu")
        store.write(1, k, v)  # type: ignore[arg-type]
        self.assertEqual((k.moves, v.moves), (["cpu"], ["cpu"]))
        read_k, read_v = store.read(1, "gpu")
        self.assertEqual((read_k.device, read_v.device), ("gpu", "gpu"))

    def test_a_block_never_written_is_refused(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "блок 1 не записан"):
            KvStore(2).read(1, "cpu")

    def test_a_block_out_of_range_is_refused(self) -> None:
        tensor = torch.zeros(1)
        with self.assertRaises(IndexError):
            KvStore(1).write(1, tensor, tensor)
        with self.assertRaises(IndexError):
            KvStore(1).read(1, "cpu")

    def test_shapes_must_match(self) -> None:
        with self.assertRaisesRegex(ValueError, "формы"):
            KvStore(1).write(0, torch.zeros(1), torch.zeros(2))

    def test_stored_tensors_do_not_track_gradients(self) -> None:
        store = KvStore(1)
        tensor = torch.zeros(1, requires_grad=True)
        store.write(0, tensor, tensor)
        self.assertFalse(store.read(0, "cpu")[0].requires_grad)
