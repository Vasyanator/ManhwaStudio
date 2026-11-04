"""
File: modules/ai_backend/inpaint/qwen_image21/test_service.py

Purpose:
`Qwen21EditService` over the real `LargeModelManager` (`_service_test_fixtures.ServiceRig`):
the phase order, what reaches the DiT and the VAE, the references' sizes, the KV cache
through a run, a retry and both ways it goes off, the encode cache across variants and
references, the two encoder switches (which images the encoder sees, the layout and
reference order the DiT gets, the text build, the presence rule, the key), the refusals
before an admission, the failure paths, health, the profiles adapter, `.status` and the
lock order.

Notes:
CPU only, no weights.
"""

from __future__ import annotations

import os
import threading
import unittest
import weakref
from typing import Any
from unittest.mock import patch

import torch
from PIL import Image

from ...runtime import qwen3vl_encoder, qwen3vl_mmproj
from ...runtime.large_models import paired
from ...runtime.large_models.degrade import FailureKind, classify_failure
from ...runtime.large_models.manager import LargeModelRefused, LargeModelRunFailed
from ...runtime.large_models.spec import RequestShape
from ...runtime.large_models.tiers import RamStep, Steps, VramStep
from ...runtime.memory_budget import HostMemoryShort
from ..edit_engine import flow_match
from ..edit_engine.formats import ENCODER_BF16_SOURCE, EncoderSource
from ..edit_engine.phases import Phase
from ..edit_engine.run_options import ENCODER_IMAGES_ALL, ENCODER_IMAGES_NONE, EncoderImages
from . import large_model, service, text_encoder
from ._service_test_fixtures import CHANNELS, SIZE, TEXT_RUN, USER_START, Recorder, ServiceRig, request
from .config import PASSES, SAMPLE_SIGMAS, TokenLayout
from .dit import model_timestep
from .kv_cache import KvStore
from .params import Qwen21Request
from .service import Qwen21Canceled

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

#: A KV store far above the probes' host budget and far under its total, in bytes.
_HUGE_KV = 1 << 43


class _Case(unittest.TestCase):
    def setUp(self) -> None:
        self.rig = ServiceRig(self)
        self.service = self.rig.service
        self.recorder = Recorder()
        self.admissions: list[tuple[str, bool]] = []
        real_acquire = self.rig.manager.acquire

        def acquire(model: str, options: Any, *args: Any, **kwargs: Any) -> Any:
            session = real_acquire(model, options, *args, **kwargs)
            self.admissions.append((model, options.options.kv_cache))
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
        slots = (SIZE // 16) ** 2 // 4
        self.assertEqual((result.width, result.height, result.steps, result.text_tokens), (SIZE, SIZE, PASSES, TEXT_RUN + slots))

    def test_the_pipeline_is_admitted_before_the_encoder(self) -> None:
        self.run_once()
        self.assertEqual([model for model, _kv in self.admissions], ["qwen_image21.pipeline", "qwen_image21_text_encoder.vl"])

    def test_a_format_runs_as_selected(self) -> None:
        result = self.run_once(options=self.rig.options("q4_k_m"))
        self.assertEqual((result.applied.variant.id, result.applied.compute_path), ("q4_k_m", "gguf"))

    def test_the_dit_reads_the_table_as_the_pipeline_rounds_it(self) -> None:
        self.run_once()
        calls = self.rig.dit_calls
        self.assertEqual(len(calls), PASSES)
        for call, sigma in zip(calls, SAMPLE_SIGMAS[:-1], strict=True):
            self.assertTrue(torch.equal(call["sigma"], model_timestep(sigma, dtype=torch.bfloat16, device="cpu")))

    def test_the_tokens_are_packed_and_bf16(self) -> None:
        self.run_once()
        tokens = (SIZE // 16) ** 2
        call = self.rig.dit_calls[0]
        self.assertEqual(call["x"].shape, (1, tokens, CHANNELS))
        self.assertEqual(call["x"].dtype, torch.bfloat16)
        self.assertEqual(call["refs"][0].shape, (1, tokens, CHANNELS))
        self.assertEqual(call["refs"][0].dtype, torch.bfloat16)
        layout = call["layout"]
        self.assertIsInstance(layout, TokenLayout)
        self.assertEqual((layout.ref_grids, layout.target_grid), (((8, 8),), (8, 8)))
        self.assertEqual(layout.text_runs, (TEXT_RUN, 0))

    def test_the_packing_inverts(self) -> None:
        latents = torch.arange(2 * 3 * 4, dtype=torch.float32).reshape(2, 3, 4)
        packed = service._packed(latents)
        self.assertEqual(packed.shape, (1, 12, 2))
        self.assertEqual(packed[0, 5].tolist(), latents[:, 1, 1].tolist(), "row by row, as the pipeline packs")
        self.assertTrue(torch.equal(service._unpacked(packed, 3, 4), latents))

    def test_the_decoder_gets_the_grid(self) -> None:
        self.run_once()
        self.assertEqual(self.rig.vaes[-1].decoded[-1].shape, (CHANNELS, 8, 8))

    def test_the_noise_follows_the_seed(self) -> None:
        for seed in (11, 11, 12):
            self.run_once(seed=seed)
        first, again, other = (self.rig.dit_calls[index]["x"] for index in (0, PASSES, 2 * PASSES))
        self.assertTrue(torch.equal(first, again))
        self.assertFalse(torch.equal(first, other))

    def test_the_step_callback_sees_every_step(self) -> None:
        seen: list[tuple[int, int]] = []
        self.service.generate(request(), self.rig.options(), step_callback=lambda step, total: seen.append((step, total)))
        self.assertEqual(seen, [(step, PASSES) for step in range(1, PASSES + 1)])

    def test_the_answer_is_not_degraded_and_the_ae_is_float32(self) -> None:
        result = self.run_once()
        self.assertFalse(result.applied.degraded)
        self.assertIsNone(result.applied.degrade_reason)
        self.assertEqual(self.recorder.begin(Phase.REF_ENCODE)["ae_dtype"], "float32")
        self.assertFalse(self.recorder.begin(Phase.DENOISE)["forecast_calibrated"])

    def test_encoder_on_cpu_runs_the_encoder_on_the_cpu(self) -> None:
        self.run_once(options=self.rig.options(encoder_on_cpu=True, vram_step=VramStep.MAX))
        self.assertEqual(str(self.rig.encodes[-1]), "cpu")
        self.assertIn("|host_pin=encoder", self.service._held.encoder_key)


class ReferenceTests(_Case):
    def test_the_region_comes_first_and_both_encoders_see_the_same_sizes(self) -> None:
        references = (Image.new("RGB", (64, 64), (1, 2, 3)), Image.new("RGB", (96, 64), (4, 5, 6)))
        self.run_once(references=references)
        _instruction, shown = self.rig.batches[-1]
        self.assertEqual([image.size for image in shown], [(SIZE, SIZE), (64, 64), (96, 64)])
        self.assertEqual([tuple(image.shape[1:]) for image in self.rig.vaes[-1].encoded], [(SIZE, SIZE), (64, 64), (64, 96)])
        layout = self.rig.dit_calls[0]["layout"]
        self.assertEqual(layout.ref_grids, ((8, 8), (4, 4), (4, 6)))
        self.assertEqual(self.recorder.begin(Phase.DENOISE)["ref_tokens"], 64 + 16 + 24)

    def test_a_large_reference_shrinks_within_the_region(self) -> None:
        self.run_once(references=(Image.new("RGB", (640, 320), (9, 9, 9)),))
        self.assertEqual(self.rig.batches[-1][1][1].size, text_encoder.extra_reference_size(640, 320, SIZE * SIZE))

    def test_the_forecast_and_the_run_agree(self) -> None:
        references = (Image.new("RGB", (640, 320), (9, 9, 9)),)
        self.run_once(references=references)
        plan = self.service._plan(request(references=references), self.rig.options())
        self.assertEqual(large_model.image_sizes(plan.shape), tuple(image.size for image in plan.images))

    def test_a_reference_no_rule_fits_is_refused_by_name(self) -> None:
        with self.assertRaisesRegex(ValueError, "референс №2 .*reference_lens"):
            self.run_once(references=(Image.new("RGB", (64, 64)), Image.new("RGB", (16, 16))))
        self.assertEqual(self.admissions, [])
        self.assertEqual(self.rig.dits, [])

    def test_ten_references_are_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "слишком много референсов"):
            self.run_once(references=tuple(Image.new("RGB", (64, 64)) for _ in range(10)))


class KvCacheTests(_Case):
    def test_the_first_pass_writes_and_the_others_read_one_store(self) -> None:
        self.run_once()
        calls = self.rig.dit_calls
        self.assertEqual([call["writing"] for call in calls], [True] + [False] * (PASSES - 1))
        self.assertIsInstance(calls[0]["kv"], KvStore)
        self.assertEqual(len({id(call["kv"]) for call in calls}), 1)

    def test_off_recomputes_every_pass(self) -> None:
        self.run_once(options=self.rig.options(kv_cache=False))
        self.assertEqual({(call["kv"], call["writing"]) for call in self.rig.dit_calls}, {(None, False)})

    def test_a_failure_after_the_first_pass_starts_over_on_a_new_store(self) -> None:
        seen: list[Any] = []

        def fail_on_third(step: int, total: int) -> None:
            seen.append(step)
            if len(seen) == 3:
                self.rig.dit_failures.append(torch.OutOfMemoryError("device out of memory"))

        result = self.service.generate(request(), self.rig.options(vram_step=VramStep.MAX), step_callback=fail_on_third)
        self.assertTrue(result.applied.degraded)
        calls = self.rig.dit_calls
        # Three passes and the failed fourth, then the whole loop again.
        self.assertEqual(len(calls), 4 + PASSES)
        retried = calls[4:]
        if retried[0]["kv"] is None:
            self.assertEqual({call["kv"] for call in retried}, {None}, "the fallback rung ran the retry without a store")
        else:
            self.assertIsNot(retried[0]["kv"], calls[0]["kv"])
            self.assertTrue(retried[0]["writing"])

    def test_a_device_failure_in_the_denoise_takes_the_rung(self) -> None:
        self.rig.dit_failures.append(torch.OutOfMemoryError("device out of memory"))
        result = self.run_once(options=self.rig.options(vram_step=VramStep.MAX))
        self.assertTrue(result.applied.degraded)
        self.assertEqual(result.applied.degrade_reason, FailureKind.DEVICE_OOM.value)
        self.assertEqual(self.rig.dit_calls[-1]["kv"], None)

    def test_a_host_failure_in_the_denoise_is_classified_for_the_rung(self) -> None:
        failure = classify_failure(HostMemoryShort(needed=2, headroom=1), step=large_model.PHASE_DENOISE, phase=large_model.PHASE_DENOISE)
        self.assertIsNotNone(failure)
        self.assertEqual((failure.kind, failure.phase), (FailureKind.HOST_SHORT, large_model.PHASE_DENOISE))
        self.assertIn(failure.phase, large_model.pipeline_spec().fallbacks[0].phases)

    def test_a_host_failure_in_the_denoise_takes_the_rung(self) -> None:
        self.rig.dit_failures.append(HostMemoryShort(needed=2, headroom=1))
        result = self.run_once(options=self.rig.options(vram_step=VramStep.MAX))
        self.assertTrue(result.applied.degraded)
        self.assertEqual(result.applied.degrade_reason, FailureKind.HOST_SHORT.value)
        self.assertIsNone(self.rig.dit_calls[-1]["kv"])

    def _with_a_huge_store(self) -> Any:
        patcher = patch.object(large_model, "kv_host_bytes", lambda *args, **kwargs: _HUGE_KV)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.rig.probes.host_available = 1 << 42

    def test_a_host_refusal_retries_the_admission_once_without_the_store(self) -> None:
        self._with_a_huge_store()
        result = self.run_once()
        self.assertEqual({call["kv"] for call in self.rig.dit_calls}, {None})
        self.assertTrue(result.applied.degraded)
        self.assertEqual(result.applied.degrade_reason, FailureKind.HOST_SHORT.value)
        self.assertEqual(self.admissions, [("qwen_image21.pipeline", False), ("qwen_image21_text_encoder.vl", True)])
        health = self.service.health()
        self.assertTrue(health["degraded"])
        self.assertIsNone(health["last_error"])

    def test_health_shows_the_lowered_run_while_it_runs(self) -> None:
        self._with_a_huge_store()
        seen: list[dict[str, Any]] = []

        def observer(phase: Phase, event: str, info: Any) -> None:
            if phase is Phase.DENOISE and event == "begin":
                seen.append(self.service.health())

        self.service.generate(request(), self.rig.options(), observer=observer)
        self.assertTrue(seen[0]["degraded"])
        self.assertIsNone(seen[0]["last_error"], "the refusal was provisional")

    def test_the_retry_keeps_an_earlier_error(self) -> None:
        self.rig.dit_failures.append(RuntimeError("earlier"))
        with self.assertRaisesRegex(RuntimeError, "earlier"):
            self.run_once()
        self._with_a_huge_store()
        seen: list[Any] = []

        def observer(phase: Phase, event: str, info: Any) -> None:
            if phase is Phase.DENOISE and event == "begin":
                seen.append(self.service.health()["last_error"])

        self.service.generate(request(seed=2), self.rig.options(), observer=observer)
        self.assertEqual(seen, ["earlier"])
        self.assertIsNone(self.service.health()["last_error"])

    def test_the_next_run_is_not_degraded_by_the_last(self) -> None:
        self._with_a_huge_store()
        self.run_once()
        self.rig.probes.host_available = 1 << 44
        self.assertFalse(self.run_once(seed=8).applied.degraded)
        self.assertFalse(self.service.health()["degraded"])

    def test_a_second_refusal_is_the_answer(self) -> None:
        self.rig.probes.host_available = 1
        with self.assertRaises(LargeModelRefused) as caught:
            self.run_once()
        self.assertEqual(caught.exception.shortest_resource, "host")
        self.assertEqual(self.rig.dits, [])
        self.assertEqual(self.rig.holdings(), (0, 0, 0))

    def test_a_device_refusal_is_not_retried(self) -> None:
        calls: list[bool] = []
        real = self.service._acquire

        def acquire(handle: Any, plan: Any, **kwargs: Any) -> Any:
            calls.append(handle.options.options.kv_cache)
            return real(handle, plan, **kwargs)

        self.rig.probes.device_total = 1
        with patch.object(self.service, "_acquire", acquire):
            try:
                self.run_once()
            except LargeModelRefused as exc:
                self.assertNotEqual(exc.shortest_resource, "host")
        self.assertNotIn(False, calls)


_REGION_ONLY = EncoderImages(region=True, references=False)
_REFERENCES_ONLY = EncoderImages(region=False, references=True)


class EncoderSwitchTests(_Case):
    """`region_to_encoder` / `references_to_encoder`: what the tower sees; the VAE and the DiT take every image."""

    REFERENCE = Image.new("RGB", (64, 64), (1, 2, 3))

    def _run(self, images: EncoderImages, **kwargs: Any) -> Any:
        return self.run_once(options=self.rig.options(encoder_images=images), **kwargs)

    def test_both_on_is_todays_layout(self) -> None:
        result = self._run(ENCODER_IMAGES_ALL, references=(self.REFERENCE,))
        self.assertEqual([image.size for image in self.rig.batches[-1][1]], [(SIZE, SIZE), (64, 64)])
        layout = self.rig.dit_calls[0]["layout"]
        self.assertEqual((layout.ref_grids, layout.slotless, layout.text_runs), (((8, 8), (4, 4)), (), (TEXT_RUN, 0, 0)))
        self.assertEqual(result.applied.encoder_mode, "vl")
        self.assertEqual(self.rig.encoder_builds, [qwen3vl_encoder.EncoderBuild.VL])

    def test_region_only_puts_the_reference_at_the_end_of_the_users_turn(self) -> None:
        self._run(_REGION_ONLY, references=(self.REFERENCE,))
        self.assertEqual([image.size for image in self.rig.batches[-1][1]], [(SIZE, SIZE)])
        call = self.rig.dit_calls[0]
        # `user_span[1]` of the stub is the end of its sequence: after the region's slots.
        self.assertEqual((call["layout"].ref_grids, call["layout"].slotless, call["layout"].text_runs), (((8, 8), (4, 4)), (1,), (TEXT_RUN, 0, 0)))
        self.assertEqual([ref.shape[1] for ref in call["refs"]], [64, 16])
        self.assertEqual(len(self.rig.vaes[-1].encoded), 2)

    def test_references_only_puts_the_region_at_the_start_of_the_users_turn(self) -> None:
        result = self._run(_REFERENCES_ONLY, references=(self.REFERENCE,))
        self.assertEqual([image.size for image in self.rig.batches[-1][1]], [(64, 64)])
        call = self.rig.dit_calls[0]
        # Run order kept: the region before the reference's slots.
        self.assertEqual((call["layout"].ref_grids, call["layout"].slotless, call["layout"].text_runs), (((8, 8), (4, 4)), (0,), (USER_START, TEXT_RUN - USER_START, 0)))
        self.assertEqual([ref.shape[1] for ref in call["refs"]], [64, 16])
        self.assertEqual(call["text"].shape[1], call["layout"].encoder_tokens)
        self.assertEqual(result.applied.encoder_mode, "vl")
        # The VAE still encodes in run order, region first.
        self.assertEqual([tuple(image.shape[1:]) for image in self.rig.vaes[-1].encoded], [(SIZE, SIZE), (64, 64)])

    def test_none_is_the_text_build_with_every_image_at_the_start_of_the_users_turn(self) -> None:
        result = self._run(ENCODER_IMAGES_NONE, references=(self.REFERENCE,))
        self.assertEqual(self.rig.batches[-1][1], ())
        self.assertEqual([model for model, _kv in self.admissions], ["qwen_image21.pipeline", "qwen_image21_text_encoder.text"])
        self.assertEqual(self.rig.encoder_builds, [qwen3vl_encoder.EncoderBuild.TEXT])
        layout = self.rig.dit_calls[0]["layout"]
        self.assertEqual((layout.ref_grids, layout.slotless, layout.text_runs, layout.encoder_tokens), (((8, 8), (4, 4)), (0, 1), (USER_START, 0, TEXT_RUN - USER_START), TEXT_RUN))
        # Never after the whole turn: the checkpoint answers a blur there (`config.py` notes).
        self.assertGreater(layout.text_runs[-1], 0)
        self.assertEqual(result.applied.encoder_mode, "text")
        self.assertTrue(self.service._held.encoder_key.endswith("|text"))

    def test_a_references_switch_without_a_reference_is_off(self) -> None:
        self._run(_REFERENCES_ONLY)
        self.assertEqual(self.rig.batches[-1][1], ())
        self.assertEqual(self.rig.encoder_builds, [qwen3vl_encoder.EncoderBuild.TEXT])
        # Both on without a reference is the region alone: the same key.
        self.assertEqual(self.service._plan(request(), self.rig.options()).key, self.service._plan(request(), self.rig.options(encoder_images=_REGION_ONLY)).key)
        self.assertEqual(self.service._plan(request(), self.rig.options(encoder_images=_REFERENCES_ONLY)).key, self.service._plan(request(), self.rig.options(encoder_images=ENCODER_IMAGES_NONE)).key)

    def test_the_key_holds_only_the_images_the_tower_sees(self) -> None:
        self._run(_REFERENCES_ONLY, references=(self.REFERENCE,), value=10)
        self._run(_REFERENCES_ONLY, references=(self.REFERENCE,), value=200, seed=2)
        self.assertEqual(len(self.rig.encodes), 1, "another region the tower does not see still hits")
        self._run(_REFERENCES_ONLY, references=(Image.new("RGB", (64, 64), (9, 9, 9)),), value=200)
        self.assertEqual(len(self.rig.encodes), 2)
        self._run(ENCODER_IMAGES_ALL, references=(self.REFERENCE,), value=200)
        self.assertEqual(len(self.rig.encodes), 3, "the switches are in the key")

    def test_the_forecast_follows_the_effective_switches(self) -> None:
        seen: list[str] = []
        real = paired.plan_pair

        def spy(manager: Any, pipeline: Any, encoder: Any, *args: Any, **kwargs: Any) -> Any:
            seen.append(encoder.model)
            return real(manager, pipeline, encoder, *args, **kwargs)

        steps = Steps(VramStep.AUTO, RamStep.AUTO)
        alone = RequestShape(SIZE, SIZE, ((SIZE, SIZE),), steps=PASSES)
        with_reference = RequestShape(SIZE, SIZE, ((SIZE, SIZE), (64, 64)), steps=PASSES)
        with patch.object(paired, "plan_pair", spy):
            self.service.large_model_profiles(self.rig.params(region_to_encoder=False), alone, format=None, steps=steps)
            self.service.large_model_profiles(self.rig.params(region_to_encoder=False), with_reference, format=None, steps=steps)
            self.service.large_model_profiles(self.rig.params(), alone, format=None, steps=steps)
        self.assertEqual(seen, ["qwen_image21_text_encoder.text", "qwen_image21_text_encoder.vl", "qwen_image21_text_encoder.vl"])


class EncodeCacheTests(_Case):
    def test_a_second_variant_opens_no_encoder_session(self) -> None:
        self.run_once(seed=1)
        self.recorder.events.clear()
        self.admissions.clear()
        self.run_once(seed=2)
        self.assertEqual(len(self.rig.encodes), 1)
        self.assertEqual(len(self.rig.batches), 1)
        self.assertEqual([model for model, _kv in self.admissions], ["qwen_image21.pipeline"])
        self.assertEqual(self.recorder.begins(), ALL_PHASES)
        self.assertEqual(self.recorder.begin(Phase.ENCODER_LOAD)["action"], "cached")

    def test_a_cached_prompt_still_fills_its_own_store(self) -> None:
        self.run_once(seed=1)
        self.rig.dit_calls.clear()
        self.run_once(seed=2)
        self.assertTrue(self.rig.dit_calls[0]["writing"])

    def test_every_reference_is_in_the_key(self) -> None:
        red, blue = Image.new("RGB", (64, 64), (200, 0, 0)), Image.new("RGB", (64, 64), (0, 0, 200))
        self.run_once(references=(red, blue))
        self.assertEqual(len(self.rig.encodes), 1)
        self.run_once(references=(red, blue), seed=2)
        self.assertEqual(len(self.rig.encodes), 1)
        self.run_once(references=(blue, red))
        self.assertEqual(len(self.rig.encodes), 2, "the order is part of the prompt")
        self.run_once(references=(red,))
        self.assertEqual(len(self.rig.encodes), 3)

    def test_the_payload_is_host_side(self) -> None:
        stored: list[Any] = []
        real_store = self.service._encodes.store
        with patch.object(self.service._encodes, "store", lambda key, value: (stored.append(value), real_store(key, value))):
            self.run_once()
        self.assertEqual(stored[0].text.device.type, "cpu")


class EncoderIdentityTests(_Case):
    """A file replaced in place is another encoder; `Fibo`'s service is the same code."""

    def _gguf(self) -> Any:
        text, vision = self.rig.root / "te.gguf", self.rig.root / "mmproj.gguf"
        text.write_bytes(b"one")
        vision.write_bytes(b"two")
        source = EncoderSource("q4_k_m", text, vision)
        return source, self.rig.options(encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source))

    def _key(self, options: Any) -> tuple[str, ...]:
        with patch.object(qwen3vl_encoder, "require_gguf_text_half"), patch.object(qwen3vl_mmproj, "require_mmproj"), patch.object(qwen3vl_encoder, "text_config_json"), patch.object(qwen3vl_encoder, "vision_config_json"):
            return self.service._plan(request(), options).key

    def test_a_gguf_mmproj_or_config_replaced_in_place_misses(self) -> None:
        source, options = self._gguf()
        config = self.rig.root / "text_encoder" / "preprocessor_config.json"
        config.write_text("{}", encoding="utf-8")
        for path, data in ((source.path, b"ONE"), (source.vision_path, b"TWO"), (config, b"{ }")):
            with self.subTest(path.name):
                before = self._key(options)
                stat = path.stat()
                path.write_bytes(data)
                os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns + 1))
                self.assertNotEqual(self._key(options), before)

    def test_the_same_files_are_the_same_key(self) -> None:
        _source, options = self._gguf()
        self.assertEqual(self._key(options), self._key(options))

    def test_another_mmproj_with_the_same_name_and_stats_misses(self) -> None:
        source, options = self._gguf()
        twin_dir = self.rig.root / "twin"
        twin_dir.mkdir()
        twin = twin_dir / source.vision_path.name
        twin.write_bytes(source.vision_path.read_bytes())
        stat = source.vision_path.stat()
        os.utime(twin, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        moved = EncoderSource(source.id, source.path, twin)
        other = self.rig.options(encoder=moved, encoder_formats=(ENCODER_BF16_SOURCE, moved))
        self.assertNotEqual(self._key(other), self._key(options))

    def test_a_shard_of_another_source_is_no_input(self) -> None:
        _source, options = self._gguf()
        before = self._key(options)
        (self.rig.root / "text_encoder" / "model-00002-of-00002.safetensors").write_bytes(b"x")
        self.assertEqual(self._key(options), before)

    def test_a_replaced_shard_encodes_again(self) -> None:
        self.run_once()
        shard = self.rig.root / "text_encoder" / "model-00001-of-00001.safetensors"
        stat = shard.stat()
        os.utime(shard, ns=(stat.st_atime_ns, stat.st_mtime_ns + 1))
        self.run_once(seed=2)
        self.assertEqual(len(self.rig.encodes), 2)

    def test_a_cache_hit_still_needs_its_encoder(self) -> None:
        self.run_once()
        for path in (self.rig.root / "text_encoder").glob("*.safetensors"):
            path.unlink()
        with self.assertRaises(FileNotFoundError):
            self.run_once(seed=2)
        self.assertEqual(len(self.rig.encodes), 1)


class RefusalTests(_Case):
    def assert_nothing_touched(self) -> None:
        self.assertEqual(self.admissions, [])
        self.assertEqual(self.rig.dits, [])
        self.assertEqual(self.rig.batches, [])

    def test_a_gguf_encoder_without_its_mmproj_is_refused_before_any_admission(self) -> None:
        text = self.rig.root / "te.gguf"
        text.write_bytes(b"x")
        source = EncoderSource("q4_k_m", text, self.rig.root / "mmproj-BF16.gguf")
        with self.assertRaisesRegex(FileNotFoundError, "text_encoder_format.*mmproj-BF16.gguf.*Скачайте"):
            self.run_once(options=self.rig.options(encoder=source, encoder_formats=(ENCODER_BF16_SOURCE, source)))
        self.assert_nothing_touched()

    def test_a_bad_header_is_refused_before_the_admission(self) -> None:
        self.rig.bad_dit_header = True
        with self.assertRaisesRegex(ValueError, "поле «format»"):
            self.run_once()
        self.assert_nothing_touched()

    def test_a_missing_ae_file_is_refused_by_name(self) -> None:
        (self.rig.root / "vae" / "config.json").unlink()
        with self.assertRaisesRegex(FileNotFoundError, "автоэнкодер .*config.json"):
            self.run_once()
        self.assert_nothing_touched()

    def test_the_request_is_checked(self) -> None:
        for kwargs, pattern in (({"instruction": "  "}, "Пустой запрос"), ({"seed": -1}, "сид"), ({"size": 144}, "кратны 32"), ({"instruction": "<|image_pad|>"}, "служебные токены")):
            with self.subTest(pattern), self.assertRaisesRegex(ValueError, pattern):
                self.run_once(**kwargs)
        self.assert_nothing_touched()

    def test_prepare_batch_runs_before_the_admissions(self) -> None:
        with patch.object(text_encoder, "prepare_batch", side_effect=ValueError("стороны изображений")), self.assertRaisesRegex(ValueError, "стороны изображений"):
            self.run_once()
        self.assert_nothing_touched()


class _Stop(BaseException):
    """A failure no `except Exception` sees, as `KeyboardInterrupt` is."""


class FailureTests(_Case):
    def test_a_base_exception_releases_what_its_frames_hold(self) -> None:
        references: list[Any] = []
        releases: list[int] = []

        def explode(*_args: Any, **_kwargs: Any) -> Any:
            held = torch.zeros(16)
            references.append(weakref.ref(held))
            raise _Stop("стоп")

        with patch.object(flow_match, "euler_flow_match", explode), patch.object(service, "_clear_torch_cache", lambda: releases.append(1)):
            # Not `assertRaises`: it clears the frames itself.
            try:
                self.run_once()
            except _Stop as stop:
                self.assertEqual(str(stop), "стоп", "the run's own exception")
                self.assertIsNone(references[0](), "the failed frame still holds its tensor")
            else:
                self.fail("the failure was swallowed")
        self.assertEqual(len(releases), 1)
        self.assertEqual(self.service.health()["last_error"], "стоп")
        self.assertEqual(self.rig.holdings()[1:], (0, 0))
        self.run_once(seed=2)

    def test_a_failing_release_does_not_replace_the_failure(self) -> None:
        def broken() -> None:
            raise RuntimeError("release failed")

        self.rig.dit_failures.append(_Stop("стоп"))
        with patch.object(service, "_clear_torch_cache", broken), self.assertRaises(_Stop):
            self.run_once()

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

    def test_a_cancel_ends_the_run_and_unloads_nothing(self) -> None:
        self.run_once()

        def cancel(step: int, total: int) -> None:
            raise Qwen21Canceled("стоп")

        with self.assertRaises(Qwen21Canceled):
            self.service.generate(request(seed=2), self.rig.options(), step_callback=cancel)
        health = self.service.health()
        self.assertIsNone(health["last_error"])
        self.assertTrue(health["ready"])
        self.assertEqual(self.rig.holdings()[1:], (0, 0))
        self.run_once(seed=3)

    def test_an_unrecovered_failure_is_reported(self) -> None:
        self.rig.dit_failures.extend(torch.OutOfMemoryError("device out of memory") for _ in range(16))
        with self.assertRaises(LargeModelRunFailed):
            self.run_once(options=self.rig.options(vram_step=VramStep.MIN, ram_step=RamStep.MIN))
        self.rig.dit_failures.clear()
        self.assertIsNotNone(self.service.health()["last_error"])


class HealthTests(_Case):
    def test_no_run(self) -> None:
        health = self.service.health()
        self.assertFalse(health["loaded"])
        self.assertIsNone(health["fp8_compute"])

    def test_after_a_run_and_the_unload(self) -> None:
        self.run_once(options=self.rig.options(vram_step=VramStep.MAX))
        health = self.service.health()
        self.assertTrue(health["ready"])
        self.assertTrue(health["model_key"].startswith("qwen_image21:bf16|cpu|"))
        self.assertTrue(self.service.unload())
        self.assertFalse(self.service.health()["loaded"])


class ProfilesTests(_Case):
    SHAPE = RequestShape(SIZE, SIZE, ((SIZE, SIZE), (64, 64)), steps=PASSES)

    def _profiles(self, **overrides: Any) -> dict[str, Any]:
        return self.service.large_model_profiles(self.rig.params(**overrides), self.SHAPE, format=None, steps=Steps(VramStep.AUTO, RamStep.AUTO))

    def test_the_answer_names_the_pipeline_and_counts_the_encoder(self) -> None:
        answer = self._profiles(prompt=None)
        self.assertEqual(answer["model"], "qwen_image21.pipeline")
        self.assertEqual([row["id"] for row in answer["formats"]], ["bf16", "q4_k_m"])
        self.assertIsNotNone(answer["encoder"])

    def test_the_kv_store_is_in_the_host_forecast(self) -> None:
        on = self.rig.manager.profiles("qwen_image21.pipeline", self.rig_model_options(True), self.SHAPE, device="cpu", format="bf16")
        off = self.rig.manager.profiles("qwen_image21.pipeline", self.rig_model_options(False), self.SHAPE, device="cpu", format="bf16")
        self.assertGreater(on.selected.forecast.host_peak, off.selected.forecast.host_peak)

    def rig_model_options(self, kv_cache: bool) -> Any:
        return large_model.EditModelOptions(self.rig.options(kv_cache=kv_cache), "cpu")

    def _huge_store(self) -> None:
        patcher = patch.object(large_model, "kv_host_bytes", lambda *args, **kwargs: _HUGE_KV)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.rig.probes.host_available = 1 << 42

    def test_the_forecast_answers_what_the_retry_would_run(self) -> None:
        self._huge_store()
        answer = self._profiles()
        self.assertTrue(answer["selected"]["fits"])
        self.assertLess(answer["selected"]["forecast"]["host_peak"], _HUGE_KV)

    def test_a_forecast_with_no_room_even_without_the_store_stays_refused(self) -> None:
        self.rig.probes.host_available = 1
        selected = self._profiles()["selected"]
        self.assertFalse(selected["fits"])
        self.assertEqual(selected["shortest_resource"], "host")

    def test_a_forecast_of_more_than_nine_is_refused(self) -> None:
        shape = RequestShape(SIZE, SIZE, ((SIZE, SIZE), *[(64, 64)] * 10))
        with self.assertRaisesRegex(ValueError, r"shape\.references"):
            self.service.large_model_profiles(self.rig.params(), shape, format=None, steps=Steps(VramStep.AUTO, RamStep.AUTO))


class StatusTests(_Case):
    def test_the_keys_are_flux3s(self) -> None:
        status = self.service.status(self.rig.params())
        self.assertEqual({"available", "reason", "formats", "ae_present", "text_encoder_formats", "text_encoder_present", "prompt_cached", "prompt_cache_entry"} - set(status), set())
        self.assertTrue(status["available"])
        self.assertTrue(status["ae_present"])
        self.assertEqual((status["prompt_cached"], status["prompt_cache_entry"], status["fp8_compute"]), (False, None, None))

    def test_a_missing_vae_config_is_no_ae(self) -> None:
        (self.rig.root / "vae" / "config.json").unlink()
        status = self.service.status(self.rig.params())
        self.assertFalse(status["ae_present"])
        self.assertFalse(status["available"])
        self.assertIn("config.json", status["reason"])

    def test_without_a_root_nothing_is_available(self) -> None:
        params = self.rig.params()
        del params["source_root"]
        status = self.service.status(params)
        self.assertFalse(status["available"])
        self.assertIn("Qwen Image 2.1", status["reason"])

    def test_status_never_takes_the_lock(self) -> None:
        answers: list[dict[str, Any]] = []
        params = self.rig.params()
        with self.service._lock:
            thread = threading.Thread(target=lambda: answers.append(self.service.status(params)))
            thread.start()
            thread.join(5.0)
        self.assertEqual(len(answers), 1)


class RequestTests(unittest.TestCase):
    def test_the_defaults(self) -> None:
        self.assertEqual(Qwen21Request("x", Image.new("RGB", (32, 32)), 1).references, ())
