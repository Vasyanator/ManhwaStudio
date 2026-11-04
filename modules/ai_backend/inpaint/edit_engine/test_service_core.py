"""
File: modules/ai_backend/inpaint/edit_engine/test_service_core.py

Purpose:
Unit tests for `edit_engine/service_core.py` over a stand-in manager and sessions:
the seams, the admission order, the failure path of a run, the observer's run
figures (`_forecast_info` over `paired.run_forecast`), the encode steps and the
memory recorder (`memory_recorder`; begun after the admissions, measured until
the sessions finished on every outcome; the caller's scope finishes it).
The real manager and FLUX.3's exact traces are pinned by `flux3_klein/test_service.py`,
`test_characterization.py` and `test_refactor_goldens.py`.
"""

from __future__ import annotations

import unittest
from collections.abc import Mapping
from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock, patch

from ...runtime.large_models import paired
from ...runtime.large_models.manager import ComponentPlacement, LargeModelRefused
from ...runtime.large_models.paired import HandleRequest, PairPhases
from ...runtime.large_models.spec import ExecDevice
from ...runtime.large_models.tiers import AUTO_STEPS, Tier
from . import service_core
from .phases import Phase
from .service_core import EditPlan, EditServiceCore, HeldRun, Sessions, holds, placement_of, target_of
from .spec_parts import COMPONENT_ENCODER, PHASE_DECODE, PHASE_DENOISE, PHASE_ENCODE, PHASE_REF_ENCODE

PAIR = PairPhases(pipeline=(PHASE_REF_ENCODE, PHASE_DENOISE, PHASE_DECODE), rest=PHASE_REF_ENCODE, encode=PHASE_ENCODE)
PLAN = EditPlan(device="cpu", pipeline=HandleRequest("model.pipeline", None, "bf16"), encoder=HandleRequest("model.encoder", None, "bf16"), shape=MagicMock(), resource_steps=AUTO_STEPS, info={"seed": 1})


class Canceled(Exception):
    pass


class Service(EditServiceCore):
    """The smallest subclass: records its seams."""

    def __init__(self, large: Any) -> None:
        self.cleared: list[str] = []
        self.unloaded: list[str] = []
        super().__init__(large, owner="Model", specs={"model.pipeline": "pipeline spec", "model.encoder": "encoder spec"}, pair=PAIR, canceled=Canceled)  # type: ignore[dict-item]

    def _clear_cache(self) -> None:
        self.cleared.append("cache")

    def _health_fields(self, held: HeldRun | None) -> Mapping[str, Any]:
        return {"own": held.device if held is not None else None}

    def _on_unload_locked(self) -> None:
        self.unloaded.append("own")


def _session(key: str) -> MagicMock:
    session = MagicMock(key=key, degraded=False, steps_effective=AUTO_STEPS)
    session.placements.return_value = {}
    return session


def _held(session: Any) -> HeldRun:
    return HeldRun(session=session, pipeline_key="pipeline-key", encoder_key="encoder-key", device="cpu", variant=SimpleNamespace(value="bf16"), compute_path="native")


def _manager() -> MagicMock:
    manager = MagicMock()
    manager.models.return_value = ["model.encoder"]
    manager.placements.return_value = {}
    manager.unload.return_value = []
    return manager


class _Quiet(unittest.TestCase):
    """Stands in for the two-handle arithmetic the stand-in forecasts cannot answer."""

    def setUp(self) -> None:
        run = SimpleNamespace(device_peak=0, host_peak=0, calibrated=True)
        for name, value in (("run_forecast", run), ("host_baseline", 0), ("live_ceilings", None), ("encoder_cap_beside", 1)):
            patcher = patch.object(paired, name, return_value=value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.manager = _manager()
        self.service = Service(self.manager)
        self.events: list[tuple[Phase, str, dict[str, Any]]] = []

    def _observer(self, phase: Phase, event: str, info: Mapping[str, Any]) -> None:
        self.events.append((phase, event, dict(info)))

    def _sessions(self, *, encoder: bool = False) -> Sessions:
        pipeline = _session("pipeline-key")
        pipeline.forecast = MagicMock(host_peak=0, phases={}, transitions={})
        pipeline.plan.phases[0].components = {"dit": _plan(Tier.DEVICE), "ae": _plan(Tier.DEVICE)}
        session = None
        if encoder:
            session = _session("encoder-key")
            session.forecast = MagicMock(host_peak=0, phases={}, transitions={})
            session.plan.phase.return_value.components = {COMPONENT_ENCODER: _plan(Tier.DEVICE)}
        return Sessions(pipeline, session)


def _plan(tier: Tier, *, resident_blocks: int | None = None) -> Any:
    return SimpleNamespace(tier=tier, exec_device=ExecDevice.RUN_DEVICE, resident_blocks=resident_blocks)


class PlacementTests(unittest.TestCase):
    def test_placement_of(self) -> None:
        run = ExecDevice.RUN_DEVICE
        self.assertFalse(holds(placement_of(None)))
        self.assertEqual(placement_of(ComponentPlacement("dit", Tier.HOST, run, 0, 2, 0, 0, 0)), (Tier.HOST, run))
        self.assertEqual(placement_of(ComponentPlacement("dit", Tier.HOST, run, 1, 1, 0, 0, 0)), (Tier.DEVICE, run))

    def test_target_of(self) -> None:
        self.assertEqual(target_of(_plan(Tier.HOST, resident_blocks=2))[0], Tier.DEVICE)
        self.assertEqual(target_of(_plan(Tier.DISK))[0], Tier.DROPPED)


class SeamTests(_Quiet):
    def test_the_seams_are_abstract(self) -> None:
        with self.assertRaises(TypeError):
            EditServiceCore(self.manager, owner="Model", specs={}, pair=PAIR, canceled=Canceled)  # type: ignore[abstract]

    def test_only_a_missing_model_registers(self) -> None:
        self.manager.register.assert_called_once_with("pipeline spec", model="model.pipeline")

    def test_the_models_health_keys_sit_in_the_published_order(self) -> None:
        self.assertEqual(list(self.service.health()), ["device", "model_key", "variant", "own", "compute_path", "vram_step", "ram_step", "degraded", "last_error", "loaded", "ready", "dit_device", "encoder_resident"])

    def test_unload_drops_every_model_and_runs_the_seam(self) -> None:
        self.manager.unload.side_effect = lambda name: [name]
        self.assertTrue(self.service.unload())
        self.assertEqual([call.args[0] for call in self.manager.unload.call_args_list], ["model.pipeline", "model.encoder"])
        self.assertEqual(self.service.unloaded, ["own"])


class AdmissionTests(_Quiet):
    def test_the_pipeline_is_admitted_first_and_alone_without_an_encode(self) -> None:
        self.manager.acquire.side_effect = lambda model, *args, **kwargs: _session(model)
        sessions = self.service._admit_locked(PLAN, encodes=False)
        self.assertIsNone(sessions.encoder)
        self.assertEqual([call.args[0] for call in self.manager.acquire.call_args_list], ["model.pipeline"])
        self.manager.profiles.assert_not_called()

    def test_a_refused_encoder_finishes_the_pipeline_and_records_the_error(self) -> None:
        pipeline = _session("model.pipeline")
        refusal = LargeModelRefused("model.encoder", "bf16")
        self.manager.acquire.side_effect = [pipeline, refusal]
        with self.assertLogs(service_core.log, "WARNING"), self.assertRaises(LargeModelRefused):
            self.service._admit_locked(PLAN, encodes=True)
        pipeline.finish.assert_called_once_with(refusal)
        self.assertEqual(self.service.health()["last_error"], str(refusal))


class RunTests(_Quiet):
    def test_a_run_publishes_its_held_facts(self) -> None:
        sessions = self._sessions()
        held = _held(sessions.pipeline)
        self.assertEqual(self.service.run_admitted_locked(sessions, held, PLAN, None, None, lambda: "image"), "image")
        sessions.pipeline.finish.assert_called_once_with()
        health = self.service.health()
        self.assertEqual((health["own"], health["model_key"], health["variant"], health["last_error"]), ("cpu", "pipeline-key", "bf16", None))

    def test_a_failed_load_drops_the_pipeline_and_clears_the_cache(self) -> None:
        sessions = self._sessions()
        sessions.pipeline.load.side_effect = RuntimeError("bad checkpoint")
        with self.assertLogs(service_core.log, "ERROR"), self.assertRaises(RuntimeError):
            self.service.run_admitted_locked(sessions, _held(sessions.pipeline), PLAN, None, None, lambda: None)
        self.manager.unload_key.assert_called_once_with("pipeline-key")
        self.assertEqual(self.service.cleared, ["cache"])
        self.assertEqual(self.service.health()["last_error"], "bad checkpoint")

    def test_a_failed_run_keeps_the_handle(self) -> None:
        sessions = self._sessions(encoder=True)

        def fail() -> None:
            raise RuntimeError("no")

        with self.assertLogs(service_core.log, "ERROR"), self.assertRaises(RuntimeError):
            self.service.run_admitted_locked(sessions, _held(sessions.pipeline), PLAN, None, None, fail)
        self.manager.unload_key.assert_not_called()
        self.assertIsNotNone(sessions.encoder)
        sessions.encoder.finish.assert_called_once()
        self.assertEqual(self.service.cleared, ["cache"])

    def test_a_cancel_is_no_failure(self) -> None:
        sessions = self._sessions()

        def cancel() -> None:
            raise Canceled("стоп")

        with self.assertRaises(Canceled):
            self.service.run_admitted_locked(sessions, _held(sessions.pipeline), PLAN, None, None, cancel)
        self.manager.unload_key.assert_not_called()
        self.assertIsNone(self.service.health()["last_error"])
        self.assertEqual(self.service.cleared, ["cache"])

    def test_the_read_sink_reaches_both_sessions_before_the_load(self) -> None:
        sessions = self._sessions(encoder=True)
        sink = MagicMock()
        self.service.run_admitted_locked(sessions, _held(sessions.pipeline), PLAN, None, sink, lambda: None)
        sessions.pipeline.set_load_progress.assert_called_once_with(sink)
        assert sessions.encoder is not None
        sessions.encoder.set_load_progress.assert_called_once_with(sink)


class ForecastInfoTests(_Quiet):
    def test_the_run_figures_are_the_paired_run_forecast_encoding_with_an_encoder_session(self) -> None:
        """`_forecast_info` reads the run's three figures from `paired.run_forecast` over the sessions' forecasts; the run encodes exactly when it holds an encoder session."""
        figures = SimpleNamespace(device_peak=11, host_peak=22, calibrated=False)
        for with_encoder in (False, True):
            with self.subTest(encoder=with_encoder), patch.object(paired, "run_forecast", return_value=figures) as run_forecast:
                sessions = self._sessions(encoder=with_encoder)
                info = self.service._forecast_info(sessions, Phase.DENOISE)
                encoder = sessions.encoder.forecast if sessions.encoder is not None else None
                run_forecast.assert_called_once_with(sessions.pipeline.forecast, encoder, PAIR, encodes=with_encoder)
                self.assertEqual((info["forecast_run_device_peak"], info["forecast_run_host_peak"], info["forecast_calibrated"]), (11, 22, False))


class EncodeStepsTests(_Quiet):
    def test_the_steps_run_in_order(self) -> None:
        sessions = self._sessions(encoder=True)
        encoder = sessions.encoder
        assert encoder is not None
        order: list[str] = []
        encoder.transition.side_effect = lambda *args: order.append("transition")
        encoder.run_phase.side_effect = lambda name, phase: order.append("run") or "encoded"
        encoder.finish.side_effect = lambda: order.append("finish")

        def encode_phase() -> Any:
            order.append("phase built")
            return lambda ctx: None

        result = self.service.encode_steps_locked(
            sessions,
            {"seed": 1},
            self._observer,
            prepare=lambda: order.append("prepare"),
            encode_phase=encode_phase,
            text_info=lambda encoded: {"text_tokens": 80},
            on_encoded=lambda encoded: order.append(f"remember {encoded}"),
        )
        self.assertEqual(result, "encoded")
        self.assertEqual(order, ["prepare", "transition", "phase built", "run", "remember encoded", "finish"])
        begins = [(phase, info) for phase, event, info in self.events if event == "begin"]
        self.assertEqual([phase for phase, _ in begins], [Phase.ENCODER_LOAD, Phase.ENCODE, Phase.ENCODER_RELEASE])
        self.assertEqual(begins[0][1]["action"], "loaded")
        self.assertEqual(begins[2][1]["text_tokens"], 80)

    def test_an_encode_needs_its_session(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "^Model: "):
            self.service.encode_steps_locked(self._sessions(), {}, None, prepare=lambda: None, encode_phase=lambda: lambda ctx: None, text_info=lambda encoded: {})

    def test_a_served_result_touches_no_encoder(self) -> None:
        result = self.service.served_steps_locked(self._sessions(), {"seed": 1}, self._observer, build=lambda: "served", text_info=lambda encoded: {"text_tokens": 80})
        self.assertEqual(result, "served")
        begins = [(phase, info) for phase, event, info in self.events if event == "begin"]
        self.assertEqual([phase for phase, _ in begins], [Phase.ENCODER_LOAD, Phase.ENCODE, Phase.ENCODER_RELEASE])
        self.assertEqual(begins[0][1]["action"], "cached")
        self.assertIsNone(begins[0][1]["forecast_device_peak"])
        self.assertEqual(begins[2][1]["text_tokens"], 80)


class MemoryRecordTests(_Quiet):
    """The run's memory recorder (`run_report.RunRecorder`) begins after the admissions and takes its end readings, exactly once, after the sessions finished, on every outcome; its `RecordScope` (the caller) finishes it."""

    def _run(self, outcome: BaseException | None) -> tuple[MagicMock, list[str], Sessions]:
        sessions = self._sessions(encoder=True)
        order: list[str] = []
        recorder = MagicMock()
        recorder.begin.side_effect = lambda *args, **kwargs: order.append("begin")
        recorder.end_measure.side_effect = lambda: order.append("end readings")
        sessions.pipeline.load.side_effect = lambda *args: order.append("load")
        sessions.pipeline.finish.side_effect = lambda *args: order.append("pipeline.finish")

        def run() -> str:
            if outcome is not None:
                raise outcome
            return "image"

        try:
            result = self.service.run_admitted_locked(sessions, _held(sessions.pipeline), PLAN, None, None, run, recorder=recorder)
            self.assertEqual(result, "image")
        except BaseException as exc:  # noqa: BLE001 - the test inspects what was re-raised
            self.assertIs(exc, outcome)
        order.append("returned")
        recorder.finish.assert_not_called()
        return recorder, order, sessions

    def test_a_success_is_measured_until_the_pipeline_finished(self) -> None:
        recorder, order, sessions = self._run(None)
        recorder.begin.assert_called_once_with(sessions.pipeline, sessions.encoder, admission_degrade=None)
        recorder.end_measure.assert_called_once_with()
        self.assertEqual(order[0], "begin")
        self.assertEqual(order[-3:], ["pipeline.finish", "end readings", "returned"])

    def test_a_failure_is_measured_after_the_failure_path(self) -> None:
        with self.assertLogs(service_core.log, "ERROR"):
            recorder, order, _sessions = self._run(RuntimeError("no"))
        recorder.end_measure.assert_called_once_with()
        self.assertEqual(order[-3:], ["pipeline.finish", "end readings", "returned"])

    def test_a_cancel_is_measured_too(self) -> None:
        recorder, order, _sessions = self._run(Canceled("стоп"))
        recorder.end_measure.assert_called_once_with()
        self.assertEqual(order[-2:], ["end readings", "returned"])

    def test_no_scope_means_no_recorder_and_a_scope_gets_one_with_the_plans_facts(self) -> None:
        from ...runtime.large_models.paired import EncoderNeed
        from ...runtime.large_models.run_report import EncoderCount, MemoryReportSink, RecordScope, RunRecorder
        from ...runtime.large_models.spec import RequestShape

        plan = EditPlan(device="cpu", pipeline=HandleRequest("model.pipeline", None, "q4"), encoder=HandleRequest("model.encoder", None, "bf16"), shape=RequestShape(64, 32, references=((64, 32),), prompt_tokens=7), resource_steps=AUTO_STEPS, info={"steps": 4, "encoder_mode": "vl"})
        need = EncoderNeed(encodes=False, resident=True)
        self.assertIsNone(self.service.memory_recorder(plan, None, encoder_on_cpu=True, need=need, opens_session=False, encoder_key="encoder-key"))
        self.assertIsNone(self.service.memory_recorder(plan, RecordScope(None), encoder_on_cpu=True, need=need, opens_session=False, encoder_key="encoder-key"))
        self.manager.is_host_device.return_value = True
        scope = RecordScope(MemoryReportSink(method="inpaint.model", emit=lambda record: None))
        with patch.object(service_core, "encoder_count", return_value=EncoderCount(need, "encoder-key")) as count:
            recorder = self.service.memory_recorder(plan, scope, encoder_on_cpu=True, need=need, opens_session=False, encoder_key="encoder-key")
        count.assert_called_once_with(self.manager, plan.pipeline, plan.encoder, plan.shape, plan.device, plan.resource_steps, PAIR, need, key="encoder-key", opens_session=False, owner="Model")
        self.assertIsInstance(recorder, RunRecorder)
        assert recorder is not None
        facts = recorder._request
        self.assertEqual((facts.width, facts.height, facts.references, facts.prompt_tokens, facts.steps), (64, 32, ((64, 32),), 7, 4))
        self.assertEqual((facts.weight_format, facts.encoder_format, facts.encoder_on_cpu, facts.encoder_mode, facts.lora), ("q4", "bf16", True, "vl", False))
        self.assertFalse(scope.attach(recorder), "the recorder is the scope's one record")
