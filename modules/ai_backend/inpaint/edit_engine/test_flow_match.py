"""
File: modules/ai_backend/inpaint/edit_engine/test_flow_match.py

Purpose:
Unit tests for `edit_engine/flow_match.py`: Fibo's sigma tables, a fixed table
reaching the model unchanged, the Euler step on toy linear models, float32
latents, the step callback and every refusal.
"""

from __future__ import annotations

import subprocess
import sys
import unittest
from pathlib import Path

import torch

from .flow_match import euler_flow_match, time_shift_sigmas

#: Qwen-Image-2.1-Turbo's `sample_sigmas` (`dev-docs/fibo_qwen_image/configs`, model_index).
_QWEN_TURBO = (1.0, 0.978453, 0.95418, 0.926626, 0.89508, 0.845148, 0.704534, 0.414568, 0.0)


class TimeShiftSigmasTests(unittest.TestCase):
    def _assert_table(self, steps: int, mu: float, expected: tuple[float, ...]) -> None:
        sigmas = time_shift_sigmas(steps, mu)
        self.assertEqual(len(sigmas), len(expected))
        for sigma, value in zip(sigmas, expected):
            self.assertAlmostEqual(sigma, value, delta=5e-4)

    def test_fibo_at_1024_squared(self) -> None:
        sigmas = time_shift_sigmas(4, 1.15)
        for sigma, value in zip(sigmas, (1.0, 0.9045, 0.7595, 0.5128, 0.0), strict=True):
            self.assertAlmostEqual(sigma, value, delta=5e-5)

    def test_fibo_at_smaller_tables(self) -> None:
        self._assert_table(4, 0.847, (1.0, 0.875, 0.700, 0.437, 0.0))
        self._assert_table(4, 0.63, (1.0, 0.849, 0.652, 0.385, 0.0))

    def test_the_ends_are_exact(self) -> None:
        sigmas = time_shift_sigmas(4, 1.15)
        self.assertEqual(sigmas[0], 1.0)
        self.assertEqual(sigmas[-1], 0.0)

    def test_mu_zero_leaves_the_linspace(self) -> None:
        self.assertEqual(time_shift_sigmas(4, 0.0), (1.0, 0.75, 0.5, 0.25, 0.0))

    def test_one_step(self) -> None:
        self.assertEqual(time_shift_sigmas(1, 1.15), (1.0, 0.0))

    def test_refusals_name_the_field(self) -> None:
        for steps in (0, -1, True, 2.0):
            with self.assertRaisesRegex(ValueError, "steps="):
                time_shift_sigmas(steps, 1.0)  # type: ignore[arg-type]
        for mu in (float("nan"), float("inf")):
            with self.assertRaisesRegex(ValueError, "mu="):
                time_shift_sigmas(4, mu)


class EulerFlowMatchTests(unittest.TestCase):
    def test_a_fixed_table_reaches_the_model_unchanged(self) -> None:
        seen: list[tuple[float, int]] = []

        def step(x: torch.Tensor, sigma: float, index: int) -> torch.Tensor:
            seen.append((sigma, index))
            return torch.zeros_like(x)

        euler_flow_match(step, torch.zeros(2, dtype=torch.float32), _QWEN_TURBO, step_callback=None)
        self.assertEqual(seen, [(sigma, index) for index, sigma in enumerate(_QWEN_TURBO[:-1])])

    def test_euler_on_a_linear_model(self) -> None:
        rate = 0.5
        sigmas = time_shift_sigmas(4, 1.15)
        start = torch.tensor([1.0, -2.0, 3.0], dtype=torch.float32)
        expected = start.clone().double()
        for current, following in zip(sigmas, sigmas[1:]):
            expected = expected * (1.0 + (following - current) * rate)
        result = euler_flow_match(lambda x, _sigma, _index: rate * x, start, sigmas, step_callback=None)
        self.assertTrue(torch.allclose(result.double(), expected, atol=1e-6, rtol=1e-6))

    def test_a_constant_velocity_lands_on_the_clean_sample(self) -> None:
        clean = torch.tensor([0.25, -0.5], dtype=torch.float32)
        noise = torch.tensor([1.0, 2.0], dtype=torch.float32)
        result = euler_flow_match(lambda _x, _sigma, _index: noise - clean, noise.clone(), _QWEN_TURBO, step_callback=None)
        self.assertTrue(torch.allclose(result, clean, atol=1e-6))

    def test_the_input_stays_untouched(self) -> None:
        start = torch.ones(2, dtype=torch.float32)
        euler_flow_match(lambda x, _sigma, _index: x, start, (1.0, 0.0), step_callback=None)
        self.assertTrue(torch.equal(start, torch.ones(2, dtype=torch.float32)))

    def test_latents_stay_float32_between_steps(self) -> None:
        seen: list[torch.dtype] = []

        def step(x: torch.Tensor, _sigma: float, _index: int) -> torch.Tensor:
            seen.append(x.dtype)
            return torch.ones_like(x, dtype=torch.bfloat16)

        result = euler_flow_match(step, torch.zeros(1, dtype=torch.float32), (1.0, 0.5, 0.0), step_callback=None)
        self.assertEqual(result.dtype, torch.float32)
        self.assertEqual(seen, [torch.float32, torch.float32])

    def test_a_bf16_velocity_is_widened_before_it_is_scaled(self) -> None:
        # -0.3 scaled in bf16 rounds to -0.30078125, far outside this tolerance.
        result = euler_flow_match(lambda x, _sigma, _index: torch.ones_like(x, dtype=torch.bfloat16), torch.zeros(1, dtype=torch.float32), (1.0, 0.7, 0.0), step_callback=None)
        self.assertAlmostEqual(result.item(), -1.0, delta=1e-6)
        one_step = euler_flow_match(lambda x, _sigma, _index: torch.ones_like(x, dtype=torch.bfloat16), torch.zeros(1, dtype=torch.float32), (0.3, 0.0), step_callback=None)
        self.assertAlmostEqual(one_step.item(), -0.3, delta=1e-6)

    def test_the_callback_follows_every_step(self) -> None:
        calls: list[tuple[int, int]] = []
        euler_flow_match(lambda x, _sigma, _index: x, torch.ones(1, dtype=torch.float32), time_shift_sigmas(4, 1.15), step_callback=lambda done, total: calls.append((done, total)))
        self.assertEqual(calls, [(1, 4), (2, 4), (3, 4), (4, 4)])

    def test_a_callback_exception_stops_the_loop(self) -> None:
        steps: list[int] = []

        def step(x: torch.Tensor, _sigma: float, index: int) -> torch.Tensor:
            steps.append(index)
            return x

        def cancel(done: int, _total: int) -> None:
            if done == 2:
                raise InterruptedError("canceled")

        with self.assertRaises(InterruptedError):
            euler_flow_match(step, torch.ones(1, dtype=torch.float32), time_shift_sigmas(4, 1.15), step_callback=cancel)
        self.assertEqual(steps, [0, 1])

    def test_sigma_refusals(self) -> None:
        for sigmas in ((), (0.0,), (1.0, 0.5), (0.5, 1.0, 0.0), (1.0, 1.0, 0.0), (1.0, float("nan"), 0.0)):
            with self.assertRaisesRegex(ValueError, "sigmas"):
                euler_flow_match(lambda x, _sigma, _index: x, torch.ones(1, dtype=torch.float32), sigmas, step_callback=None)

    def test_a_latent_of_another_dtype_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "float32"):
            euler_flow_match(lambda x, _sigma, _index: x, torch.ones(1, dtype=torch.bfloat16), (1.0, 0.0), step_callback=None)

    def test_a_velocity_of_another_shape_is_refused(self) -> None:
        # A one-element velocity would broadcast into every latent silently.
        with self.assertRaisesRegex(ValueError, "скорость"):
            euler_flow_match(lambda _x, _sigma, _index: torch.ones(1), torch.ones(3, dtype=torch.float32), (1.0, 0.0), step_callback=None)


class ImportTests(unittest.TestCase):
    def test_importing_loads_no_torch(self) -> None:
        repo_root = Path(__file__).resolve().parents[4]
        probe = (
            "import sys\n"
            "import modules.ai_backend.inpaint.edit_engine.flow_match\n"
            "import modules.ai_backend.inpaint.edit_engine.encode_cache\n"
            "sys.exit(1 if 'torch' in sys.modules else 0)\n"
        )
        result = subprocess.run([sys.executable, "-c", probe], cwd=repo_root, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
