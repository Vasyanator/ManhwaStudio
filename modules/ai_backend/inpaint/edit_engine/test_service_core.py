"""
File: modules/ai_backend/inpaint/edit_engine/test_service_core.py

Purpose:
Unit tests for `edit_engine/service_core.py` over a stand-in manager and sessions:
the seams, the admission order, the failure path of a run and the encode steps.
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
        for name, value in (("combined_device_peak", 0), ("host_baseline", 0), ("live_ceilings", None), ("encoder_cap_beside", 1)):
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
