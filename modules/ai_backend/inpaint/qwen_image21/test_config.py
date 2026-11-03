"""
File: modules/ai_backend/inpaint/qwen_image21/test_config.py

Purpose:
The torch-free facts of `config.py`: the sigma table, the real DiT defaults, the
token layout (slots -> runs, adjacent references, references without slots inserted
at a token position, refusals) and the key rules.
"""

from __future__ import annotations

import subprocess
import sys
import unittest
from pathlib import Path

from .config import DIT_CONFIG, PASSES, SAMPLE_SIGMAS, DitConfig, TokenLayout, dit_block_of, dit_device_itemsize, dit_state_key, dit_state_keys_of

_REPO_ROOT = Path(__file__).resolve().parents[4]


class ConstantTests(unittest.TestCase):
    def test_the_schedule_is_eight_passes_ending_at_zero(self) -> None:
        self.assertEqual(PASSES, 8)
        self.assertEqual(SAMPLE_SIGMAS[0], 1.0)
        self.assertEqual(SAMPLE_SIGMAS[-1], 0.0)
        self.assertEqual(sorted(SAMPLE_SIGMAS, reverse=True), list(SAMPLE_SIGMAS))

    def test_the_defaults_are_the_real_model(self) -> None:
        self.assertEqual(DIT_CONFIG.hidden_size, 4096)
        self.assertEqual(DIT_CONFIG.axes_dims_rope, (16, 56, 56))
        self.assertEqual(DIT_CONFIG.num_layers, 32)

    def test_rope_axes_must_fill_a_head(self) -> None:
        with self.assertRaisesRegex(ValueError, "оси rope"):
            DitConfig(axes_dims_rope=(4, 6, 6))
        DitConfig(attention_head_dim=16, axes_dims_rope=(4, 6, 6))


class TokenLayoutTests(unittest.TestCase):
    def test_slots_become_runs(self) -> None:
        mask = [False] * 3 + [True] * 6 + [False] * 5
        layout = TokenLayout.from_slots(mask, ref_grids=[(4, 6)], target_grid=(4, 6))
        self.assertEqual(layout.text_runs, (3, 5))
        self.assertEqual((layout.prefix_tokens, layout.target_tokens, layout.encoder_tokens), (32, 24, 14))
        self.assertEqual(layout.prefix_segments(), ((0, 3, True), (3, 27, False), (27, 32, True)))

    def test_adjacent_references_stay_two_blocks(self) -> None:
        mask = [False] + [True] * 2 + [True] * 1 + [False] * 2
        layout = TokenLayout.from_slots(mask, ref_grids=[(2, 4), (2, 2)], target_grid=(2, 2))
        self.assertEqual(layout.text_runs, (1, 0, 2))
        self.assertEqual(layout.prefix_segments(), ((0, 1, True), (1, 9, False), (9, 13, False), (13, 15, True)))

    def test_no_reference_is_one_text_run(self) -> None:
        layout = TokenLayout.from_slots([False] * 4, ref_grids=[], target_grid=(2, 2))
        self.assertEqual(layout.text_runs, (4,))
        self.assertEqual(layout.prefix_segments(), ((0, 4, True),))

    def test_slots_that_do_not_match_are_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "меньше"):
            TokenLayout.from_slots([False, True, False], ref_grids=[(2, 4)], target_grid=(2, 2))
        with self.assertRaisesRegex(ValueError, "меньше"):
            TokenLayout.from_slots([False, True], ref_grids=[(2, 4)], target_grid=(2, 2))
        with self.assertRaisesRegex(ValueError, "больше"):
            TokenLayout.from_slots([True, True, False], ref_grids=[(2, 2)], target_grid=(2, 2))

    def test_a_slotless_reference_splits_the_text_run_it_lands_in(self) -> None:
        # The encoder saw the region (6 slots); the (2, 4) reference goes before encoder token 12, in the last run.
        mask = [False] * 3 + [True] * 6 + [False] * 5
        layout = TokenLayout.from_slots(mask, ref_grids=[(4, 6)], target_grid=(4, 6)).with_slotless([(2, 4)], at=12)
        self.assertEqual((layout.text_runs, layout.ref_grids, layout.slotless), ((3, 3, 2), ((4, 6), (2, 4)), (1,)))
        self.assertEqual((layout.ref_slots(0), layout.ref_slots(1)), (6, 0))
        self.assertEqual((layout.prefix_tokens, layout.encoder_tokens), (40, 14))
        self.assertEqual(layout.prefix_segments(), ((0, 3, True), (3, 27, False), (27, 30, True), (30, 38, False), (38, 40, True)))

    def test_slotless_references_before_a_seen_one_shift_its_index(self) -> None:
        mask = [False] * 3 + [True] * 6 + [False] * 5
        layout = TokenLayout.from_slots(mask, ref_grids=[(4, 6)], target_grid=(4, 6)).with_slotless([(2, 4), (2, 2)], at=1)
        self.assertEqual((layout.text_runs, layout.ref_grids, layout.slotless), ((1, 0, 2, 5), ((2, 4), (2, 2), (4, 6)), (0, 1)))
        self.assertEqual((layout.encoder_tokens, [layout.ref_slots(index) for index in range(3)]), (14, [0, 0, 6]))
        # Both ends of the sequence and the boundary right before the image's slots.
        self.assertEqual(TokenLayout.from_slots(mask, ref_grids=[(4, 6)], target_grid=(4, 6)).with_slotless([(2, 2)], at=3).text_runs, (3, 0, 5))
        self.assertEqual(TokenLayout.from_slots(mask, ref_grids=[(4, 6)], target_grid=(4, 6)).with_slotless([(2, 2)], at=14).text_runs, (3, 5, 0))
        self.assertEqual(TokenLayout.from_slots(mask, ref_grids=[(4, 6)], target_grid=(4, 6)).with_slotless([(2, 2)], at=0).text_runs, (0, 3, 5))

    def test_a_text_only_encode_takes_every_image_at_one_position(self) -> None:
        layout = TokenLayout.from_slots([False] * 4, ref_grids=[], target_grid=(2, 2)).with_slotless([(2, 4), (2, 2)], at=1)
        self.assertEqual((layout.text_runs, layout.slotless, layout.encoder_tokens, layout.prefix_tokens), ((1, 0, 3), (0, 1), 4, 16))
        self.assertEqual(layout.prefix_segments(), ((0, 1, True), (1, 9, False), (9, 13, False), (13, 16, True)))
        self.assertEqual(TokenLayout.from_slots([False] * 4, ref_grids=[], target_grid=(2, 2)).with_slotless([], at=99), TokenLayout((4,), (), (2, 2)))

    def test_a_position_inside_slots_or_out_of_range_and_bad_indices_are_refused(self) -> None:
        layout = TokenLayout.from_slots([False] * 3 + [True] * 6 + [False] * 5, ref_grids=[(4, 6)], target_grid=(4, 6))
        for at in (4, 8):
            with self.subTest(at=at), self.assertRaisesRegex(ValueError, "внутри слотов"):
                layout.with_slotless([(2, 2)], at=at)
        for at in (-1, 15, True):
            with self.subTest(at=at), self.assertRaisesRegex(ValueError, "вне"):
                layout.with_slotless([(2, 2)], at=at)
        for slotless in ((1,), (0, 0), (-1,), (True,)):
            with self.subTest(slotless=slotless), self.assertRaisesRegex(ValueError, "без слотов"):
                TokenLayout((1, 0), ((2, 2),), (2, 2), slotless=slotless)

    def test_a_grid_must_be_whole_slots_and_the_prefix_not_empty(self) -> None:
        with self.assertRaisesRegex(ValueError, "слоты"):
            TokenLayout((1,), (), (3, 3))
        with self.assertRaisesRegex(ValueError, "пустой префикс"):
            TokenLayout((0,), (), (2, 2))
        with self.assertRaisesRegex(ValueError, "раскладка"):
            TokenLayout((1,), ((2, 2),), (2, 2))


class KeyRuleTests(unittest.TestCase):
    def test_the_export_prefix_is_stripped_only_where_present(self) -> None:
        self.assertEqual(dit_state_key("model.diffusion_model.img_in.weight"), "img_in.weight")
        self.assertEqual(dit_state_key("img_in.weight"), "img_in.weight")
        self.assertEqual(dit_state_keys_of("model.diffusion_model.proj_out.weight"), ("proj_out.weight",))

    def test_blocks(self) -> None:
        self.assertEqual(dit_block_of("transformer_blocks.31.attn.to_q.weight"), "transformer_blocks.31")
        for key in ("img_in.weight", "modulation.1.weight", "norm_out.linear.weight", "txt_in.text_norm.weight"):
            self.assertIsNone(dit_block_of(key))

    def test_device_itemsize(self) -> None:
        self.assertEqual(dit_device_itemsize("x", "F32"), 2)
        self.assertEqual(dit_device_itemsize("x", "BF16"), 2)
        self.assertIsNone(dit_device_itemsize("x", "U8"))


class ImportCostTests(unittest.TestCase):
    def test_the_torch_free_modules_do_not_import_torch(self) -> None:
        code = (
            "import sys\n"
            "from modules.ai_backend.inpaint.qwen_image21 import config, kv_cache\n"
            "assert 'torch' not in sys.modules, 'torch imported'\n"
        )
        completed = subprocess.run([sys.executable, "-c", code], cwd=_REPO_ROOT, capture_output=True, text=True, check=False)
        self.assertEqual(completed.returncode, 0, completed.stderr)
