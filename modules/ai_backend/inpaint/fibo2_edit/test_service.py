"""
File: modules/ai_backend/inpaint/fibo2_edit/test_service.py

Purpose:
`Fibo2EditService` over the real `LargeModelManager` (`_service_test_fixtures.ServiceRig`):
the phase order, what reaches the DiT, the two admissions under the lock in order,
the encode cache across variants, the region kept off the tower (`region_to_encoder`
false: the text build, its own registration and key, a key without the region's
pixels, no mmproj needed), every refusal before the admission (a GGUF encoder
without its mmproj first of all), the failure paths, a cancel, health, unload, the
profiles adapter and `.status`, and the lock order against a reclaim.

Notes:
CPU only, no weights.
"""

from __future__ import annotations

import threading
import unittest
from typing import Any
from unittest.mock import patch

import torch

from ...runtime import qwen3vl_encoder, qwen3vl_mmproj
from ...runtime.large_models import paired
from ...runtime.large_models.manager import LargeModelRefused, LargeModelRunFailed
from ...runtime.large_models.spec import RequestShape
from ...runtime.large_models.tiers import RamStep, Steps, VramStep
from ..edit_engine import flow_match
from ..edit_engine.formats import ENCODER_BF16_SOURCE, EncoderSource
from ..edit_engine.phases import Phase
from ..edit_engine.run_options import ENCODER_IMAGES_NONE
from . import service, text_encoder
from ._service_test_fixtures import SIZE, TEXT_LEN, Recorder, ServiceRig, request
from .config import SCHEDULE_MU, TURBO_STEPS
from .service import Fibo2Canceled

ALL_PHASES = [
    Phase.DIT_LOAD,
    Phase.AE_LOAD,
    Phase.DIT_OFFLOAD,
    Phase.ENCODER_LOAD,
    Phase.ENCODE,
    Phase.ENCODER_RELEASE,
    Phase.REF_ENCODE,
    Phase.DIT_RESTORE,
    Phase.DENOISE,
    Phase.DIT_OFFLOAD_DECODE,
    Phase.DECODE,
]


class _Case(unittest.TestCase):
    def setUp(self) -> None:
        self.rig = ServiceRig(self)
        self.service = self.rig.service
        self.recorder = Recorder()
        self.admissions: list[tuple[str, int | None]] = []
        real_acquire = self.rig.manager.acquire

        def acquire(model: str, *args: Any, **kwargs: Any) -> Any:
            session = real_acquire(model, *args, **kwargs)
            self.admissions.append((model, kwargs.get("device_cap_bytes")))
            return session

        patcher = patch.object(self.rig.manager, "acquire", acquire)
        patcher.start()
        self.addCleanup(patcher.stop)

    def run_once(self, **kwargs: Any) -> Any:
        options = kwargs.pop("options", None) or self.rig.options()
        return self.service.generate(request(**kwargs), options, observer=self.recorder)


class RunTests(_Case):
    def test_every_phase_runs_once_in_order(self) -> None:
        result = self.run_once()
        self.assertEqual(self.recorder.begins(), ALL_PHASES)
        self.assertEqual((result.width, result.height, result.steps, result.text_tokens), (SIZE, SIZE, TURBO_STEPS, TEXT_LEN))
        self.assertEqual(self.recorder.begin(Phase.DIT_LOAD)["action"], "loaded")
        self.assertEqual(self.recorder.begin(Phase.ENCODER_LOAD)["action"], "loaded")
        self.assertEqual(self.recorder.begin(Phase.ENCODER_RELEASE)["text_tokens"], TEXT_LEN)

    def test_the_pipeline_is_admitted_before_the_encoder(self) -> None:
        self.run_once()
        self.assertEqual([model for model, _cap in self.admissions], ["fibo2_edit.pipeline", "fibo2_edit_text_encoder.vl"])

    def test_a_format_runs_as_selected(self) -> None:
        result = self.run_once(options=self.rig.options("q4_k_m"))
        self.assertEqual((result.applied.variant.id, result.applied.compute_path), ("q4_k_m", "gguf"))
        self.assertEqual(self.run_once().applied.compute_path, "native")

    def test_the_dit_reads_the_schedule_the_source_and_six_bundles(self) -> None:
        self.run_once(seed=11)
        calls = self.rig.dit_calls
        self.assertEqual([call["sigma"] for call in calls], [torch.tensor(s, dtype=torch.float32).item() for s in flow_match.time_shift_sigmas(TURBO_STEPS, SCHEDULE_MU)[:-1]])
        tokens = (SIZE // 16) ** 2
        for call in calls:
            self.assertEqual(call["x"].shape[0], tokens)
            self.assertEqual(call["x"].dtype, torch.float32)
            self.assertEqual(call["refs"].shape[0], tokens)
            self.assertEqual(len(call["bundles"]), 6)
            self.assertEqual(int(call["image_ids"][0, 0]), 513)
            self.assertEqual(int(call["ref_ids"][0, 0]), 514)

    def test_the_noise_follows_the_seed(self) -> None:
        for seed in (11, 11, 12):
            self.run_once(seed=seed)
        first, again, other = (self.rig.dit_calls[index]["x"] for index in (0, 4, 8))
        self.assertTrue(torch.equal(first, again))
        self.assertFalse(torch.equal(first, other))

    def test_the_ae_and_the_encoder_see_the_same_image(self) -> None:
        self.run_once(value=10)
        _instruction, shown = self.rig.batches[-1]
        encoded = self.rig.aes[-1].encoded[-1]
        self.assertEqual(shown.size, (SIZE, SIZE))
        self.assertAlmostEqual(float(encoded[0, 0, 0]), 10 / 127.5 - 1, places=5)
        self.assertEqual(shown.getpixel((0, 0)), (10, 10, 10))

    def test_the_step_callback_sees_every_step(self) -> None:
        seen: list[tuple[int, int]] = []
        self.service.generate(request(), self.rig.options(), step_callback=lambda step, total: seen.append((step, total)))
        self.assertEqual(seen, [(1, 4), (2, 4), (3, 4), (4, 4)])

    def test_the_forecast_is_marked_an_estimate_and_nothing_refuses_on_it(self) -> None:
        self.run_once()
        self.assertFalse(self.recorder.begin(Phase.DENOISE)["forecast_calibrated"])

    def test_the_steps_are_the_users_and_the_answer_says_what_ran(self) -> None:
        steps = Steps(VramStep.PHASE, RamStep.RUN)
        result = self.run_once(options=self.rig.options(vram_step=steps.vram, ram_step=steps.ram))
        self.assertEqual(result.applied.steps_requested, steps)
        self.assertFalse(result.applied.degraded)

    def test_encoder_on_cpu_runs_the_encoder_on_the_cpu(self) -> None:
        self.run_once(options=self.rig.options(encoder_on_cpu=True, vram_step=VramStep.MAX))
        self.assertEqual(str(self.rig.encodes[-1]), "cpu")
        self.assertIn("|host_pin=encoder", self.service._held.encoder_key)


class EncodeCacheTests(_Case):
    def test_a_second_variant_opens_no_encoder_session(self) -> None:
        self.run_once(seed=1)
        self.assertEqual(len(self.rig.encodes), 1)
        self.recorder.events.clear()
        self.admissions.clear()
        result = self.run_once(seed=2)
        self.assertEqual(len(self.rig.encodes), 1)
        self.assertEqual(len(self.rig.batches), 1)
        self.assertEqual([model for model, _cap in self.admissions], ["fibo2_edit.pipeline"])
        self.assertEqual(self.recorder.begins(), ALL_PHASES)
        self.assertEqual(self.recorder.begin(Phase.ENCODER_LOAD)["action"], "cached")
        self.assertIsNone(self.recorder.begin(Phase.ENCODE)["forecast_device_peak"])
        self.assertEqual(result.text_tokens, TEXT_LEN)

    def test_other_pixels_or_another_prompt_or_encoder_miss(self) -> None:
        self.run_once()
        self.run_once(value=30)
        self.assertEqual(len(self.rig.encodes), 2)
        self.run_once(instruction="a blue door")
        self.assertEqual(len(self.rig.encodes), 3)
        self.run_once(options=self.rig.options(encoder_on_cpu=True))
        self.assertEqual(len(self.rig.encodes), 3, "where the encoder runs does not change what the key names")

    def test_the_cache_holds_host_tensors_and_survives_an_unload(self) -> None:
        self.run_once()
        self.service.unload()
        self.run_once(seed=2)
        self.assertEqual(len(self.rig.encodes), 1)

    def test_a_failed_run_after_the_encode_keeps_the_result(self) -> None:
        self.rig.dit_failures.append(RuntimeError("boom"))
        with self.assertRaisesRegex(RuntimeError, "boom"):
            self.run_once()
        self.run_once()
        self.assertEqual(len(self.rig.encodes), 1)

    def test_the_phase_leaves_the_bundles_on_the_host(self) -> None:
        stored: list[Any] = []
        real_store = self.service._encodes.store
        with patch.object(self.service._encodes, "store", lambda key, value: (stored.append(value), real_store(key, value))):
            self.run_once()
        self.assertEqual({bundle.device.type for bundle in stored[0].bundles}, {"cpu"})


class TextOnlyTests(_Case):
    """`region_to_encoder` off: the region reaches the AE alone; the encoder is the text build."""

    def _gguf(self, *, with_mmproj: bool) -> EncoderSource:
        text = self.rig.root / "text_encoder_gguf" / "te.gguf"
        text.parent.mkdir(exist_ok=True)
        text.write_bytes(b"x")
        return EncoderSource("q4_k_m", text, self.rig.root / "text_encoder_gguf" / "mmproj-BF16.gguf" if with_mmproj else None)

    def test_the_text_build_runs_with_the_prompt_alone(self) -> None:
        result = self.run_once(options=self.rig.options(encoder_images=ENCODER_IMAGES_NONE), value=10)
        self.assertEqual([model for model, _cap in self.admissions], ["fibo2_edit.pipeline", "fibo2_edit_text_encoder.text"])
        self.assertEqual(self.rig.encoder_builds, [qwen3vl_encoder.EncoderBuild.TEXT])
        self.assertEqual(self.rig.batches, [("a red door", None)])
        self.assertEqual(result.applied.encoder_mode, "text")
        self.assertEqual(self.recorder.begin(Phase.ENCODE)["encoder_mode"], "text")
        self.assertTrue(self.service._held.encoder_key.endswith("|text"))
        # The AE still sees the region.
        self.assertAlmostEqual(float(self.rig.aes[-1].encoded[-1][0, 0, 0]), 10 / 127.5 - 1, places=5)

    def test_the_default_is_todays_vision_build(self) -> None:
        result = self.run_once()
        self.assertEqual(result.applied.encoder_mode, "vl")
        self.assertEqual(self.rig.encoder_builds, [qwen3vl_encoder.EncoderBuild.VL])
        self.assertFalse(self.service._held.encoder_key.endswith("|text"))

    def test_another_region_hits_the_text_only_encode(self) -> None:
        options = self.rig.options(encoder_images=ENCODER_IMAGES_NONE)
        self.run_once(options=options, value=10)
        self.recorder.events.clear()
        self.run_once(options=options, value=200, seed=2)
        self.assertEqual(len(self.rig.encodes), 1)
        self.assertEqual(self.recorder.begin(Phase.ENCODER_LOAD)["action"], "cached")
        # The key is the prompt plus the encoder identity, and names the switches.
        plan = self.service._plan(request(value=99), options)
        self.assertEqual(plan.encoder_images, ())
        self.assertEqual(plan.encoder_indices, ())
        self.assertIn('"none"', plan.key[-2])
        self.assertEqual(len(plan.key), 4)

    def test_the_switch_is_in_the_key(self) -> None:
        self.run_once()
        self.run_once(options=self.rig.options(encoder_images=ENCODER_IMAGES_NONE), seed=2)
        self.assertEqual(len(self.rig.encodes), 2)

    def test_a_gguf_text_half_runs_without_its_mmproj_and_never_reads_one(self) -> None:
        for with_mmproj in (False, True):
            source = self._gguf(with_mmproj=with_mmproj)
            options = self.rig.options(encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source), encoder_images=ENCODER_IMAGES_NONE)
            with patch.object(qwen3vl_mmproj, "require_mmproj", side_effect=AssertionError("mmproj read")), patch.object(qwen3vl_encoder, "require_gguf_text_half") as checked:
                plan = self.service._plan(request(), options)
            checked.assert_called_once()
            self.assertEqual(plan.encoder.model, "fibo2_edit_text_encoder.text_gguf")
            inputs = self.service._model.encoder_inputs(self.rig.root, source, vision=False)
            self.assertEqual([name for name, _size, _mtime in inputs if name.endswith(".gguf")], ["te.gguf"])

    def test_profiles_name_the_text_registration(self) -> None:
        seen: list[str] = []
        real = paired.plan_pair

        def spy(manager: Any, pipeline: Any, encoder: Any, *args: Any, **kwargs: Any) -> Any:
            seen.append(encoder.model)
            return real(manager, pipeline, encoder, *args, **kwargs)

        shape = RequestShape(SIZE, SIZE, ((SIZE, SIZE),), steps=4)
        with patch.object(paired, "plan_pair", spy):
            self.service.large_model_profiles(self.rig.params(region_to_encoder=False), shape, format=None, steps=Steps(VramStep.AUTO, RamStep.AUTO))
            self.service.large_model_profiles(self.rig.params(), shape, format=None, steps=Steps(VramStep.AUTO, RamStep.AUTO))
        self.assertEqual(seen, ["fibo2_edit_text_encoder.text", "fibo2_edit_text_encoder.vl"])

    def test_status_lists_a_gguf_without_its_mmproj_available_while_off(self) -> None:
        text = self.rig.root / "te.gguf"
        text.write_bytes(b"xy")
        candidates = [{"id": "q4_k_m", "path": str(text)}]
        status = self.service.status(self.rig.params(region_to_encoder=False, text_encoder_format="q4_k_m", text_encoder_formats=candidates))
        self.assertEqual(status["text_encoder_formats"]["q4_k_m"], {"available": True, "reason": None, "bytes": 2})
        self.assertTrue(status["text_encoder_present"])
        with_missing = [{"id": "q4_k_m", "path": str(text), "vision_path": str(self.rig.root / "mmproj-BF16.gguf")}]
        status = self.service.status(self.rig.params(region_to_encoder=False, text_encoder_format="q4_k_m", text_encoder_formats=with_missing))
        self.assertTrue(status["text_encoder_formats"]["q4_k_m"]["available"])


class RefusalTests(_Case):
    def _gguf(self, *, vision_exists: bool) -> EncoderSource:
        text = self.rig.root / "text_encoder_gguf" / "te.gguf"
        vision = self.rig.root / "text_encoder_gguf" / "mmproj-BF16.gguf"
        text.parent.mkdir(exist_ok=True)
        text.write_bytes(b"x")
        if vision_exists:
            vision.write_bytes(b"x")
        return EncoderSource("q4_k_m", text, vision)

    def assert_nothing_touched(self) -> None:
        self.assertEqual(self.admissions, [])
        self.assertEqual(self.rig.dits, [])
        self.assertEqual(self.rig.batches, [])
        self.assertEqual(self.rig.encodes, [])

    def test_a_gguf_encoder_without_its_mmproj_is_refused_before_any_admission(self) -> None:
        source = self._gguf(vision_exists=False)
        with self.assertRaisesRegex(FileNotFoundError, "text_encoder_format.*mmproj-BF16.gguf.*Скачайте"):
            self.run_once(options=self.rig.options(encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source)))
        self.assert_nothing_touched()

    def test_a_gguf_encoder_is_refused_on_a_cache_hit_too(self) -> None:
        source = self._gguf(vision_exists=True)
        options = self.rig.options(encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source))
        with patch.object(qwen3vl_encoder, "require_gguf_text_half"), patch.object(qwen3vl_mmproj, "require_mmproj"), patch.object(qwen3vl_encoder, "text_config_json"), patch.object(qwen3vl_encoder, "vision_config_json"):
            plan = self.service._plan(request(), options)
            self.service._encodes.store(plan.key, text_encoder.EncodedBundles((torch.zeros(1, 1),), 1))
            source.vision_path.unlink()
            with self.assertRaisesRegex(FileNotFoundError, "mmproj"):
                self.run_once(options=options)

    def test_the_header_of_a_gguf_encoder_is_checked_first(self) -> None:
        source = self._gguf(vision_exists=True)
        with patch.object(qwen3vl_encoder, "require_gguf_text_half", side_effect=ValueError("поле «text_encoder_format»: не тот файл")), self.assertRaisesRegex(ValueError, "не тот файл"):
            self.run_once(options=self.rig.options(encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source)))
        self.assert_nothing_touched()

    def test_a_bad_header_is_refused_before_the_admission(self) -> None:
        self.rig.bad_dit_header = True
        with self.assertRaisesRegex(ValueError, "поле «format»"):
            self.run_once()
        self.assertEqual(self.admissions, [])

    def test_missing_files_are_refused_by_name(self) -> None:
        self.rig.dit_files["bf16"].unlink()
        with self.assertRaisesRegex(FileNotFoundError, "поле «format»"):
            self.run_once()
        self.assertEqual(self.admissions, [])

    def test_a_missing_ae_is_refused(self) -> None:
        (self.rig.root / "vae" / "flux2-vae.safetensors").unlink()
        with self.assertRaisesRegex(FileNotFoundError, "автоэнкодер"):
            self.run_once()
        self.assert_nothing_touched()

    def test_the_request_is_checked(self) -> None:
        cases = (({"instruction": "  "}, "Пустой запрос"), ({"seed": -1}, "сид"), ({"size": 120}, "кратны 16"), ({"instruction": "<|image_pad|>"}, "служебные токены"))
        for kwargs, pattern in cases:
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                self.run_once(**kwargs)
        self.assert_nothing_touched()

    def test_an_overlong_prompt_is_refused_before_the_admission(self) -> None:
        with patch.object(text_encoder, "prepare_batch", side_effect=ValueError("сократите инструкцию")), self.assertRaisesRegex(ValueError, "сократите"):
            self.run_once()
        self.assert_nothing_touched()

    def test_an_admission_refusal_touches_nothing_and_is_recorded(self) -> None:
        self.rig.probes.device_total = 1
        self.rig.probes.host_available = 1
        with self.assertRaises(LargeModelRefused):
            self.run_once()
        self.assertEqual(self.rig.dits, [])
        self.assertIsNotNone(self.service.health()["last_error"])
        self.assertEqual(self.rig.holdings(), (0, 0, 0))


class FailureTests(_Case):
    def test_a_failed_load_registers_nothing(self) -> None:
        self.rig.fail_ae_build = True
        with self.assertRaisesRegex(ValueError, "bad autoencoder"):
            self.run_once()
        self.assertEqual(self.rig.holdings(), (0, 0, 0))
        self.assertEqual(self.service.health()["last_error"], "bad autoencoder")

    def test_a_failed_denoise_keeps_the_handle_and_is_the_last_error(self) -> None:
        self.run_once()
        self.rig.dit_failures.append(RuntimeError("denoise exploded"))
        with self.assertRaisesRegex(RuntimeError, "denoise exploded"):
            self.run_once(seed=2)
        self.assertIn("denoise exploded", self.service.health()["last_error"])
        self.assertEqual(self.rig.holdings()[1:], (0, 0))
        self.run_once(seed=3)
        self.assertIsNone(self.service.health()["last_error"])

    def test_an_out_of_memory_degrades_instead_of_failing(self) -> None:
        self.rig.dit_failures.append(torch.OutOfMemoryError("device out of memory"))
        try:
            result = self.run_once(options=self.rig.options(vram_step=VramStep.MAX))
        except LargeModelRunFailed as exc:
            self.fail(f"the memory failure was not retried: {exc}")
        self.assertTrue(result.applied.degraded)
        self.assertIsNotNone(result.applied.degrade_reason)

    def test_a_cancel_ends_the_run_and_unloads_nothing(self) -> None:
        self.run_once()

        def cancel(step: int, total: int) -> None:
            raise Fibo2Canceled("стоп")

        with self.assertRaises(Fibo2Canceled):
            self.service.generate(request(seed=2), self.rig.options(), step_callback=cancel)
        health = self.service.health()
        self.assertIsNone(health["last_error"])
        self.assertTrue(health["ready"])
        self.assertEqual(self.rig.holdings()[1:], (0, 0))
        self.run_once(seed=3)

    def test_a_cancel_at_a_phase_begin_records_nothing(self) -> None:
        def observer(phase: Phase, event: str, info: Any) -> None:
            if phase is Phase.ENCODE and event == "begin":
                raise Fibo2Canceled("стоп")

        with self.assertRaises(Fibo2Canceled):
            self.service.generate(request(), self.rig.options(), observer=observer)
        self.assertIsNone(self.service.health()["last_error"])
        self.assertEqual(self.rig.holdings()[1:], (0, 0))
        self.assertEqual(self.rig.encodes, [])


class HealthTests(_Case):
    def test_no_run(self) -> None:
        health = self.service.health()
        self.assertFalse(health["loaded"])
        self.assertIsNone(health["fp8_compute"])
        self.assertEqual({"loaded", "ready", "device", "model_key", "variant", "fp8_compute", "compute_path", "vram_step", "ram_step", "degraded", "last_error", "dit_device", "encoder_resident"} - set(health), set())

    def test_after_a_run_the_keys_and_the_unload(self) -> None:
        self.run_once(options=self.rig.options(vram_step=VramStep.MAX))
        health = self.service.health()
        self.assertTrue(health["ready"])
        self.assertTrue(health["model_key"].startswith("fibo2_edit:bf16|cpu|"))
        self.assertEqual(health["variant"], "bf16")
        self.assertEqual(health["compute_path"], "native")
        self.assertIsNone(health["fp8_compute"])
        self.assertTrue(self.service.unload())
        self.assertFalse(self.service.health()["loaded"])
        self.assertFalse(self.service.unload())

    def test_health_answers_while_the_lock_is_held(self) -> None:
        answers: list[dict[str, Any]] = []
        with self.service._lock:
            thread = threading.Thread(target=lambda: answers.append(self.service.health()))
            thread.start()
            thread.join(5.0)
        self.assertEqual(len(answers), 1)


class ProfilesTests(_Case):
    SHAPE = RequestShape(SIZE, SIZE, ((SIZE, SIZE),), steps=4)

    def _profiles(self, **overrides: Any) -> dict[str, Any]:
        return self.service.large_model_profiles(self.rig.params(**overrides), self.SHAPE, format=None, steps=Steps(VramStep.AUTO, RamStep.AUTO))

    def test_the_answer_names_the_pipeline_and_counts_the_encoder(self) -> None:
        answer = self._profiles(prompt=None)
        self.assertEqual(answer["model"], "fibo2_edit.pipeline")
        self.assertEqual([row["id"] for row in answer["formats"]], ["bf16", "q4_k_m"])
        self.assertIsNotNone(answer["encoder"])
        self.assertEqual(answer["encoder"]["forecast"]["calibrated"], False)
        self.assertEqual([row["id"] for row in answer["encoder_formats"]], ["bf16"])

    def test_the_encoder_is_null_only_when_none_is_installed(self) -> None:
        for path in (self.rig.root / "text_encoder").iterdir():
            path.unlink()
        self.assertIsNone(self._profiles()["encoder"])

    def test_a_cache_hit_is_not_predicted(self) -> None:
        self.run_once()
        self.assertIsNotNone(self._profiles()["encoder"])

    def test_a_gguf_row_without_its_vision_path_is_unavailable(self) -> None:
        answer = self._profiles(text_encoder_formats=[{"id": "q4_k_m", "path": str(self.rig.root / "te.gguf"), "vision_path": str(self.rig.root / "mmproj.gguf")}])
        rows = {row["id"]: row for row in answer["encoder_formats"]}
        self.assertFalse(rows["q4_k_m"]["available"])

    def test_a_forecast_of_more_than_the_region_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, r"shape\.references"):
            self.service.large_model_profiles(self.rig.params(), RequestShape(SIZE, SIZE, ((SIZE, SIZE), (64, 64))), format=None, steps=Steps(VramStep.AUTO, RamStep.AUTO))


class StatusTests(_Case):
    KEYS = {"available", "reason", "formats", "ae_present", "text_encoder_formats", "text_encoder_present", "prompt_cached", "prompt_cache_entry"}

    def test_every_offered_format_has_a_row(self) -> None:
        status = self.service.status(self.rig.params())
        self.assertEqual(self.KEYS - set(status), set())
        self.assertTrue(status["available"])
        self.assertIsNone(status["reason"])
        self.assertEqual(set(status["formats"]), {"bf16", "q4_k_m"})
        self.assertGreater(status["formats"]["bf16"]["dit_bytes"], 0)
        self.assertTrue(status["ae_present"])
        self.assertTrue(status["text_encoder_present"])
        self.assertGreater(status["text_encoder_formats"]["bf16"]["bytes"], 0)
        self.assertEqual((status["prompt_cached"], status["prompt_cache_entry"], status["fp8_compute"]), (False, None, None))

    def test_a_missing_mmproj_row_names_the_file(self) -> None:
        text = self.rig.root / "te.gguf"
        text.write_bytes(b"x")
        status = self.service.status(self.rig.params(text_encoder_format="q4_k_m", text_encoder_formats=[{"id": "q4_k_m", "path": str(text), "vision_path": str(self.rig.root / "mmproj-BF16.gguf")}]))
        row = status["text_encoder_formats"]["q4_k_m"]
        self.assertFalse(row["available"])
        self.assertIn("mmproj-BF16.gguf", row["reason"])
        self.assertEqual(row["bytes"], 0)
        self.assertFalse(status["text_encoder_present"])

    def test_without_a_root_the_supplied_rows_are_unavailable(self) -> None:
        params = self.rig.params(text_encoder_formats=[{"id": "q8", "path": "/a", "vision_path": "/b"}])
        del params["source_root"]
        status = self.service.status(params)
        self.assertFalse(status["available"])
        self.assertIn("каталог", status["reason"])
        self.assertEqual(set(status["formats"]), {"bf16", "q4_k_m"})
        self.assertEqual(set(status["text_encoder_formats"]), {"bf16", "q8"})
        self.assertFalse(status["formats"]["bf16"]["available"])
        self.assertFalse(status["ae_present"])

    def test_an_empty_request(self) -> None:
        status = self.service.status({})
        self.assertFalse(status["available"])
        self.assertEqual(status["formats"], {})
        self.assertEqual(set(status["text_encoder_formats"]), {"bf16"})

    def test_a_root_without_a_selected_format(self) -> None:
        status = self.service.status({"source_root": str(self.rig.root)})
        self.assertFalse(status["available"])
        self.assertIn("format", status["reason"])
        self.assertTrue(status["ae_present"])

    def test_malformed_params_are_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "steps"):
            self.service.status({"steps": 4})

    def test_status_never_takes_the_lock(self) -> None:
        answers: list[dict[str, Any]] = []
        params = self.rig.params()
        with self.service._lock:
            thread = threading.Thread(target=lambda: answers.append(self.service.status(params)))
            thread.start()
            thread.join(5.0)
        self.assertEqual(len(answers), 1)


class _RecordingLock:
    """An RLock that fails a test when a reclaim reaches it."""

    def __init__(self, in_reclaim: threading.local) -> None:
        self._lock = threading.RLock()
        self._in_reclaim = in_reclaim
        self.violations: list[str] = []

    def __enter__(self) -> None:
        if getattr(self._in_reclaim, "active", False):
            self.violations.append("a reclaim reached the service lock")
        self._lock.acquire()

    def __exit__(self, *exc: object) -> None:
        self._lock.release()


class LockOrderTests(_Case):
    """A run, a forecast and a reclaim at once: none deadlocks, and neither of the other two reaches the service lock."""

    JOIN_S = 10.0
    ROUNDS = 3

    def test_run_profiles_and_reclaim_never_deadlock(self) -> None:
        from ...runtime.model_manager import SmallModelManager
        from ...runtime.residency.arbiter import ModelMemoryShortError
        from ...runtime.residency.holdings import FootprintHint

        small = SmallModelManager(arbiter=self.rig.arbiter)
        in_reclaim = threading.local()
        lock = _RecordingLock(in_reclaim)
        self.service._lock = lock  # type: ignore[assignment]
        real_execute = self.rig.manager._execute_offer

        def execute(offer: Any) -> Any:
            in_reclaim.active = True
            try:
                return real_execute(offer)
            finally:
                in_reclaim.active = False

        def admission(key: str) -> None:
            try:
                lease = small.begin_model_use(key, hint=FootprintHint("cpu", device_bytes=0, host_bytes=self.rig.probes.host_available * 4))
            except ModelMemoryShortError:
                return
            lease.mark_load_failed()
            lease.release()

        shape = RequestShape(SIZE, SIZE, ((SIZE, SIZE),), steps=4)
        steps = Steps(VramStep.AUTO, RamStep.AUTO)
        params = self.rig.params()
        with patch.object(self.rig.manager, "_execute_offer", execute):
            for index in range(self.ROUNDS):
                barrier = threading.Barrier(3)

                def run(seed: int = index) -> None:
                    barrier.wait()
                    self.service.generate(request(seed=seed), self.rig.options())

                def forecast() -> None:
                    barrier.wait()
                    self.service.large_model_profiles(params, shape, format=None, steps=steps)

                def reclaim(key: str = f"small{index}") -> None:
                    barrier.wait()
                    admission(key)

                threads = [threading.Thread(target=target, daemon=True) for target in (run, forecast, reclaim)]
                for thread in threads:
                    thread.start()
                for thread in threads:
                    thread.join(self.JOIN_S)
                    self.assertFalse(thread.is_alive(), "deadlock")
        self.assertEqual(lock.violations, [])

