"""
File: modules/ai_backend/runtime/large_models/test_paired.py

Purpose:
Contracts of `paired`, the two-handle memory rule (pipeline + text encoder),
on synthetic forecasts and a scripted manager: the combined device peak (the
encode moment of an encoder off the device included) and
the encoder's cap for both `PairPhases` in use (FLUX.2: the encoder beside the
denoise state; FLUX.3: beside the reference encode), the run forecast
(`run_forecast`: a retained encoder beside every pipeline phase, the encode
moment only of an encoding run, the host baseline counted once, times and
flags), the ceiling chain (the pair's share of the card under «Не больше
половины» included: S-104, on a 12 GiB card), the reservation / baseline
arithmetic, `EncoderNeed.counted`, the `plan_pair` call sequence (no pipeline
re-plan with the encoder's claim), the picker rows (each the run of its cell,
the highlighted one the run itself: S-131), the wire answer
(`PairedReport.to_wire`, the refusal merge and the `run` object included),
`refused_on`, the cap of an admitted session and the run as admitted.

Notes:
- Pure: no files, no torch. The FLUX.2 composition over a REAL manager is
  pinned by `inpaint/flux2_klein/test_characterization.ProfilesGoldenTests`.
"""

from __future__ import annotations

import copy
import types
import unittest
from dataclasses import dataclass, field, replace
from types import MappingProxyType
from typing import Any

from . import paired
from .forecast import Forecast, PhaseForecast, TimeForecast
from .paired import (
    EncoderNeed,
    HandleRequest,
    PairCell,
    PairCells,
    PairedReport,
    PairPhases,
    RunForecast,
    combined_ceilings,
    combined_device_peak,
    encoder_cap_beside,
    encoder_device_cap,
    host_baseline,
    plan_pair,
    reservation_of,
    run_forecast,
    step_share_ceiling,
    with_host_baseline,
)
from .planner import FitKind, PlanFit, Planned, PlanRefusal
from .tiers import IDLE_PHASE, RamStep, Steps, VramStep

FLUX2 = PairPhases(pipeline=("denoise", "decode"), rest="denoise", encode="encode")
FLUX3 = PairPhases(pipeline=("ref_encode", "denoise", "decode"), rest="ref_encode", encode="encode")

BASELINE = 1000
GIB = 1 << 30

#: Picker rows of a report built by hand (no rows to answer with).
NO_ROWS = PairCells(MappingProxyType({}), MappingProxyType({}))


def _phase(device_peak: int = 0, device_weights: int = 0, host_peak: int = BASELINE, host_weights: int = 0) -> PhaseForecast:
    return PhaseForecast(device_peak=device_peak, host_peak=host_peak, seconds=0.0, device_weights=device_weights, device_activation=device_peak - device_weights, host_weights=host_weights, host_activation=0)


def _forecast(phases: dict[str, PhaseForecast], *, idle_host_weights: int = 0, idle_device_weights: int = 0, time: TimeForecast = TimeForecast(0.0, 0.0, 0.0, 0.0)) -> Forecast:
    """A forecast of `phases` plus an idle state: host peak the baseline plus `idle_host_weights`, `idle_device_weights` kept on the card between runs."""
    idle = _phase(idle_device_weights, idle_device_weights, host_peak=BASELINE + idle_host_weights, host_weights=idle_host_weights)
    every = {**phases, IDLE_PHASE: idle}
    return Forecast(phases=every, transitions={}, device_peak=max(entry.device_peak for entry in every.values()), host_peak=max(entry.host_peak for entry in every.values()), peak_phase="", time=time, plan_summary=(), calibrated=True, device_calibrated=True)


def _pipeline(*, denoise: tuple[int, int] = (100, 60), decode: tuple[int, int] = (80, 20), ref_encode: tuple[int, int] | None = None, host_peak: int = BASELINE + 50) -> Forecast:
    """A pipeline forecast: each phase `(device peak, device weights)`; `ref_encode` only for the FLUX.3 shape."""
    phases = {"denoise": _phase(*denoise, host_peak=host_peak), "decode": _phase(*decode)}
    if ref_encode is not None:
        phases["ref_encode"] = _phase(*ref_encode)
    return _forecast(phases)


def _encoder(peak: int = 30, *, host_peak: int = BASELINE + 70, retained: int = 0) -> Forecast:
    """An encoder forecast: `encode` at `peak` device bytes, `retained` of them kept on the card between runs (its idle state)."""
    return _forecast({"encode": _phase(peak, peak, host_peak=host_peak)}, idle_device_weights=retained)


def _planned(forecast: Forecast, steps: Steps, *, full: Forecast | None = None) -> Planned:
    # `plan_pair` / `live_ceilings` read only `plan.steps` of a plan.
    return Planned(plan=types.SimpleNamespace(steps=steps), forecast=forecast, fit=PlanFit(FitKind.FREE), full_forecast=full or forecast)  # type: ignore[arg-type]


def _refusal(forecast: Forecast | None = None, *, reason: str = "host_short", resource: str = "host") -> PlanRefusal:
    return PlanRefusal(reason=reason, shortest_resource=resource, best_steps_tried=None, forecast=forecast)


def _shown(result: Any) -> Forecast | None:
    return result.full_forecast if isinstance(result, Planned) else result.forecast


@dataclass
class _Report:
    """A `ProfilesReport` stand-in: `selected`, the two picker columns and a fixed wire dict."""

    selected: Any
    name: str
    vram_rows: dict[VramStep, Any] = field(default_factory=dict)
    vram_applicable: bool = True
    ram_rows: dict[RamStep, Any] = field(default_factory=dict)
    device_usable: int | None = None
    vram_rows_ram: RamStep = RamStep.KEEP
    ram_rows_vram: VramStep = VramStep.MAX
    steps_requested: Steps = Steps(VramStep.PHASE, RamStep.KEEP)

    def to_dict(self) -> dict[str, Any]:
        shown = _shown(self.selected)
        fits = isinstance(self.selected, Planned)
        steps = self.selected.plan.steps if fits else None

        def row(step: Any, result: Any, peak: str) -> dict[str, Any]:
            figure = _shown(result)
            return {"id": step.value, "fits": isinstance(result, Planned), "same_as": None, "below_floor": False, peak: getattr(figure, peak) if figure is not None else None, "total_s": 0.0}

        return copy.deepcopy({
            "vram": {"applicable": self.vram_applicable, "steps": [row(step, result, "device_peak") for step, result in self.vram_rows.items()], "recommended": None, "floor": None},
            "ram": {"applicable": True, "steps": [row(step, result, "host_peak") for step, result in self.ram_rows.items()], "recommended": None, "floor": None},
            "model": self.name,
            "selected": {
                "fits": fits,
                "vram": steps.vram.value if steps else None,
                "ram": steps.ram.value if steps else None,
                "needs_reclaim": None,
                "reason": None if fits else self.selected.reason,
                "shortest_resource": None if fits else self.selected.shortest_resource,
                "forecast": {"device_peak": shown.device_peak, "host_peak": shown.host_peak} if shown is not None else None,
            },
            "formats": [{"id": f"{self.name}-format"}],
        })


class _Manager:
    """A scripted manager: `profiles` records its call and answers `answer(model, kwargs)`."""

    def __init__(self, answer: Any) -> None:
        self.answer = answer
        self.calls: list[tuple[str, dict[str, Any]]] = []

    def profiles(self, model: str, options: Any, shape: Any, **kwargs: Any) -> Any:
        self.calls.append((model, kwargs))
        return self.answer(model, kwargs)


PIPELINE = HandleRequest("pipe", "pipe-options", "bf16")
ENCODER = HandleRequest("enc", "enc-options", "q8")


class CombinedPeakTests(unittest.TestCase):
    def test_flux2_the_encode_moment_sits_beside_the_denoise_weights(self) -> None:
        pipeline = _pipeline(denoise=(100, 60), decode=(80, 20))
        self.assertEqual(combined_device_peak(pipeline, None, FLUX2), 100)
        self.assertEqual(combined_device_peak(pipeline, _encoder(30), FLUX2), 100, "60 + 30 stays under the denoise peak")
        self.assertEqual(combined_device_peak(pipeline, _encoder(70), FLUX2), 130)

    def test_flux3_the_encode_moment_sits_beside_the_reference_encode_weights(self) -> None:
        pipeline = _pipeline(denoise=(100, 60), decode=(80, 20), ref_encode=(90, 10))
        self.assertEqual(combined_device_peak(pipeline, None, FLUX3), 100)
        self.assertEqual(combined_device_peak(pipeline, _encoder(95), FLUX3), 105, "10 (ref_encode weights) + 95")
        self.assertEqual(combined_device_peak(pipeline, _encoder(95), FLUX2), 155, "the FLUX.2 binding reads the denoise weights")

    def test_a_pipeline_phase_bounds_the_peak(self) -> None:
        pipeline = _pipeline(denoise=(10, 5), decode=(10, 5), ref_encode=(200, 5))
        self.assertEqual(combined_device_peak(pipeline, None, FLUX3), 200)
        self.assertEqual(combined_device_peak(pipeline, None, FLUX2), 10, "FLUX.2 has no ref_encode phase")

    def test_an_encoder_forecast_without_its_phase_is_a_caller_bug(self) -> None:
        with self.assertRaises(ValueError):
            combined_device_peak(_pipeline(), _forecast({"other": _phase(500, 500)}), FLUX2)

    def test_an_encoder_off_the_device_adds_only_the_pipelines_context(self) -> None:
        """A CPU-pinned encoder forecasts device peak 0: the encode moment is the resting weights plus the pipeline's `device_overhead`, counted once."""
        from dataclasses import replace

        pipeline = replace(_pipeline(denoise=(100, 60), decode=(80, 20)), device_overhead=7)
        on_cpu = _encoder(0)
        self.assertEqual(paired.encode_moment_device(pipeline, on_cpu, FLUX2), 67)
        self.assertEqual(paired.encode_moment_device(pipeline, _encoder(30), FLUX2), 90, "an encoder on the device carries its own overhead")
        self.assertEqual(paired.encode_moment_device(pipeline, None, FLUX2), 0)
        self.assertEqual(combined_device_peak(pipeline, on_cpu, FLUX2), 100, "the pipeline's own phases still bound the run")


class RunForecastTests(unittest.TestCase):
    """`run_forecast`, THE run figure (S-104: a retained encoder counted beside every pipeline phase)."""

    def test_a_retained_encoder_sits_beside_every_pipeline_phase(self) -> None:
        for phases, pipeline in ((FLUX2, _pipeline(denoise=(100, 60), decode=(80, 20))), (FLUX3, _pipeline(denoise=(100, 60), decode=(80, 20), ref_encode=(130, 10)))):
            with self.subTest(binding=phases.rest):
                bound = max(int(pipeline.phases[name].device_peak) for name in phases.pipeline)
                kept = run_forecast(pipeline, _encoder(30, retained=30), phases, encodes=False)
                self.assertEqual(kept.device_peak, bound + 30)
                self.assertEqual(kept.peak_phase, "ref_encode" if phases is FLUX3 else "denoise")
                # The retained bytes are added to EACH phase: a phase below the
                # bound stays below it (decode 80 + 30 < denoise 100 + 30).
                self.assertEqual(run_forecast(pipeline, _encoder(30, retained=30), phases, encodes=True).device_peak, bound + 30, "the encode moment (rest weights + 30) stays under")

    def test_a_parked_or_dropped_encoder_adds_nothing(self) -> None:
        pipeline = _pipeline(denoise=(100, 60), decode=(80, 20))
        self.assertEqual(run_forecast(pipeline, _encoder(30, retained=0), FLUX2, encodes=False).device_peak, 100)
        self.assertEqual(run_forecast(pipeline, _encoder(30, retained=0), FLUX2, encodes=True).device_peak, 100)

    def test_the_encode_moment_counts_only_when_the_run_encodes(self) -> None:
        pipeline = _pipeline(denoise=(100, 60), decode=(80, 20))
        encoding = run_forecast(pipeline, _encoder(70), FLUX2, encodes=True)
        self.assertEqual((encoding.device_peak, encoding.peak_phase, encoding.encodes), (130, paired.ENCODE_MOMENT, True))
        resident_only = run_forecast(pipeline, _encoder(70), FLUX2, encodes=False)
        self.assertEqual((resident_only.device_peak, resident_only.peak_phase, resident_only.encodes, resident_only.encoder_counted), (100, "denoise", False, True))

    def test_an_encoding_run_without_an_encode_phase_is_refused(self) -> None:
        for encoder in (None, _forecast({"other": _phase(500, 500)})):
            with self.subTest(encoder=encoder is not None), self.assertRaises(ValueError):
                run_forecast(_pipeline(), encoder, FLUX2, encodes=True)

    def test_without_an_encoder_the_figure_is_the_pipelines(self) -> None:
        pipeline = replace(_pipeline(host_peak=BASELINE + 50), time=TimeForecast(1.0, 2.0, 3.0, 4.0), device_overhead=7)
        run = run_forecast(pipeline, None, FLUX2, encodes=False)
        self.assertEqual(run, RunForecast(device_peak=100, host_peak=BASELINE + 50, host_baseline=BASELINE, peak_phase="denoise", device_overhead=7, calibrated=True, device_calibrated=True, time=TimeForecast(1.0, 2.0, 3.0, 4.0), encoder_counted=False, encodes=False))

    def test_host_times_flags_and_overhead_combine_once(self) -> None:
        pipeline = replace(_pipeline(host_peak=BASELINE + 50), time=TimeForecast(1.0, 2.0, 3.0, 4.0), device_overhead=7)
        encoder = replace(_forecast({"encode": _phase(30, 30, host_peak=BASELINE + 70)}, idle_host_weights=40, time=TimeForecast(10.0, 20.0, 30.0, 40.0)), calibrated=False, device_overhead=0)
        run = run_forecast(pipeline, encoder, FLUX2, encodes=True)
        self.assertEqual(run.host_peak, BASELINE + 50 + 70, "the encoder's growth above its baseline; the baseline counted once")
        self.assertEqual(run.host_baseline, BASELINE)
        self.assertEqual(run.time, TimeForecast(11.0, 22.0, 3.0, 44.0), "loads and totals add, a step is the pipeline's")
        self.assertEqual((run.calibrated, run.device_calibrated), (False, True))
        self.assertEqual(run.device_overhead, 7, "a CPU encoder's 0 never hides the pipeline's context")

    def test_to_wire_carries_every_field(self) -> None:
        run = run_forecast(_pipeline(), _encoder(70), FLUX2, encodes=True)
        self.assertEqual(run.to_wire(), {"device_peak": 130, "host_peak": BASELINE + 50 + 70, "host_baseline": BASELINE, "peak_phase": "encode", "device_overhead": 0, "calibrated": True, "device_calibrated": True, "time": {"load_cold_s": 0.0, "load_warm_s": 0.0, "per_step_s": 0.0, "total_s": 0.0}, "encoder_counted": True, "encodes": True})

    def test_combined_device_peak_is_the_encoding_runs_figure(self) -> None:
        pipeline = _pipeline(denoise=(100, 60), decode=(80, 20))
        self.assertEqual(combined_device_peak(pipeline, _encoder(30, retained=30), FLUX2), run_forecast(pipeline, _encoder(30, retained=30), FLUX2, encodes=True).device_peak)
        self.assertEqual(combined_device_peak(pipeline, None, FLUX2), run_forecast(pipeline, None, FLUX2, encodes=False).device_peak)


class RunWireTests(unittest.TestCase):
    """`PairedReport.to_wire()["run"]`: the figure the client shows verbatim."""

    STEPS = Steps(VramStep.PHASE, RamStep.KEEP)

    def test_the_wire_run_is_the_admitted_run_with_alones_steps(self) -> None:
        for phases in (FLUX2, FLUX3):
            for encodes in (False, True):
                with self.subTest(binding=phases.rest, encodes=encodes):
                    alone = _Report(_planned(_pipeline(ref_encode=(90, 10)), self.STEPS, full=_pipeline(denoise=(120, 60), ref_encode=(90, 10))), "pipe")
                    encoder = _Report(_planned(_encoder(95, retained=0), Steps(VramStep.MAX, RamStep.KEEP)), "enc")
                    report = PairedReport(alone, encoder, phases, encodes, NO_ROWS)  # type: ignore[arg-type]
                    wire = report.to_wire()["run"]
                    run = report.run()
                    assert run is not None
                    self.assertEqual({key: wire[key] for key in run.to_wire()}, run.to_wire(), "field by field")
                    self.assertEqual((wire["vram"], wire["ram"]), ("phase", "keep"), "alone's steps, never the encoder's")
                    self.assertEqual(wire["device_peak"], run_forecast(alone.selected.full_forecast, encoder.selected.full_forecast, phases, encodes=encodes).device_peak, "the full forecasts")

    def test_an_uncounted_encoder(self) -> None:
        alone = _Report(_planned(_pipeline(), self.STEPS), "pipe")
        wire = PairedReport(alone, None, FLUX2, False).to_wire()["run"]  # type: ignore[arg-type]
        self.assertEqual((wire["encoder_counted"], wire["encodes"], wire["device_peak"], wire["vram"]), (False, False, 100, "phase"))

    def test_a_refused_pipeline_shows_its_closest_attempt_without_steps(self) -> None:
        refused = _Report(_refusal(_pipeline(), reason="device_short", resource="device"), "pipe")
        encoder = _Report(_planned(_encoder(30), self.STEPS), "enc")
        report = PairedReport(refused, encoder, FLUX2, True, NO_ROWS)  # type: ignore[arg-type]
        self.assertIsNone(report.run(), "no admitted run")
        wire = report.to_wire()["run"]
        self.assertEqual((wire["device_peak"], wire["vram"], wire["ram"], wire["encoder_counted"]), (100, None, None, True))

    def test_a_refused_encoder_shows_its_closest_attempt(self) -> None:
        alone = _Report(_planned(_pipeline(), self.STEPS), "pipe")
        refused = _Report(_refusal(_encoder(70)), "enc")
        report = PairedReport(alone, refused, FLUX2, True, NO_ROWS)  # type: ignore[arg-type]
        self.assertIsNone(report.run())
        wire = report.to_wire()["run"]
        self.assertEqual((wire["device_peak"], wire["encoder_counted"], wire["vram"]), (130, True, "phase"))
        bare = PairedReport(alone, _Report(_refusal(None), "enc"), FLUX2, True, NO_ROWS).to_wire()["run"]  # type: ignore[arg-type]
        self.assertEqual((bare["device_peak"], bare["encoder_counted"], bare["encodes"]), (100, False, False), "an encoder refusal without a forecast is left out")

    def test_the_run_is_null_only_without_a_pipeline_forecast(self) -> None:
        report = PairedReport(_Report(_refusal(None), "pipe"), None, FLUX2, False)  # type: ignore[arg-type]
        self.assertIsNone(report.to_wire()["run"])

    def test_plan_pair_records_whether_the_run_encodes(self) -> None:
        answer = PlanPairTests()._answer(Steps(VramStep.MAX, RamStep.KEEP))
        for encodes, expected in ((None, True), (True, True), (False, False)):
            with self.subTest(encodes=encodes):
                report = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.MAX, RamStep.KEEP), FLUX2, encodes=encodes)  # type: ignore[arg-type]
                self.assertEqual((report.encodes, report.phases), (expected, FLUX2))
        alone = _Report(_planned(_pipeline(), Steps(VramStep.MAX, RamStep.KEEP)), "pipe")
        big = _Report(_planned(_encoder(70), Steps(VramStep.MAX, RamStep.KEEP)), "enc")
        resident = PairedReport(alone, big, FLUX2, False, NO_ROWS).to_wire()["run"]  # type: ignore[arg-type]
        self.assertEqual((resident["encoder_counted"], resident["encodes"], resident["device_peak"], resident["peak_phase"]), (True, False, 100, "denoise"), "a resident encoder that does not encode adds no encode moment")
        self.assertEqual(PairedReport(alone, big, FLUX2, True, NO_ROWS).to_wire()["run"]["device_peak"], 130, "the same encoder encoding: 60 resting + 70")  # type: ignore[arg-type]
        uncounted = plan_pair(_Manager(answer), PIPELINE, None, "shape", "cuda:0", Steps(VramStep.MAX, RamStep.KEEP), FLUX2, encodes=True)  # type: ignore[arg-type]
        self.assertFalse(uncounted.encodes, "nothing encodes without a counted encoder")


class EncoderCapTests(unittest.TestCase):
    def test_no_ceiling_no_cap(self) -> None:
        self.assertIsNone(encoder_device_cap(None, _pipeline(), FLUX2))

    def test_the_cap_is_the_ceiling_minus_the_rest_state_weights(self) -> None:
        pipeline = _pipeline(denoise=(100, 60), ref_encode=(90, 10))
        self.assertEqual(encoder_device_cap(150, pipeline, FLUX2), 90)
        self.assertEqual(encoder_device_cap(150, pipeline, FLUX3), 140)

    def test_the_cap_never_goes_negative(self) -> None:
        self.assertEqual(encoder_device_cap(10, _pipeline(denoise=(100, 60)), FLUX2), 0)

    def test_only_an_explicit_share_step_shares(self) -> None:
        self.assertTrue(paired.share_requested(Steps(VramStep.HALF, RamStep.AUTO)))
        self.assertTrue(paired.share_requested(Steps(VramStep.HALF, RamStep.MIN)))
        for vram in (VramStep.AUTO, VramStep.MAX, VramStep.PHASE, VramStep.MIN):
            self.assertFalse(paired.share_requested(Steps(vram, RamStep.KEEP)), vram)


class CeilingChainTests(unittest.TestCase):
    def test_each_step_is_capped_by_the_nearest_fitting_higher_step(self) -> None:
        peaks = {VramStep.MAX: 500, VramStep.PHASE: None, VramStep.HALF: 300}
        seen: list[tuple[Steps, int | None]] = []

        def combined_at(cell: Steps, ceiling: int | None) -> int | None:
            seen.append((cell, ceiling))
            return peaks[cell.vram]

        ceilings = combined_ceilings(RamStep.RUN, combined_at, until=VramStep.MIN)
        self.assertEqual(ceilings, {VramStep.MAX: None, VramStep.PHASE: 500, VramStep.HALF: 500, VramStep.MIN: 300})
        self.assertEqual(seen, [(Steps(VramStep.MAX, RamStep.RUN), None), (Steps(VramStep.PHASE, RamStep.RUN), 500), (Steps(VramStep.HALF, RamStep.RUN), 500)])

    def test_the_until_step_is_never_planned(self) -> None:
        self.assertEqual(combined_ceilings(RamStep.KEEP, lambda _cell, _ceiling: self.fail("planned"), until=VramStep.MAX), {VramStep.MAX: None})


class ReservationTests(unittest.TestCase):
    def test_the_baseline_is_read_from_the_idle_state(self) -> None:
        forecast = _forecast({"encode": _phase(10, 10, host_peak=BASELINE + 70)}, idle_host_weights=40)
        self.assertEqual(host_baseline(forecast), BASELINE)
        self.assertEqual(reservation_of(forecast), (10, 70))

    def test_with_host_baseline_reads_the_shown_forecast(self) -> None:
        planned = _planned(_encoder(), Steps(VramStep.MAX, RamStep.KEEP))
        selected = {"fits": True, "forecast": {"host_peak": 1}}
        self.assertEqual(with_host_baseline(selected, planned)["forecast"], {"host_peak": 1, "host_baseline": BASELINE})
        self.assertEqual(with_host_baseline(selected, _refusal(_encoder()))["forecast"]["host_baseline"], BASELINE)
        self.assertIs(with_host_baseline(selected, _refusal(None)), selected, "a refusal without a forecast")
        bare = {"fits": False, "forecast": None}
        self.assertIs(with_host_baseline(bare, planned), bare, "a selected without a forecast")


class EncoderNeedTests(unittest.TestCase):
    def test_left_out_only_when_neither_encoding_nor_resident(self) -> None:
        for encodes in (False, True):
            for resident in (False, True):
                with self.subTest(encodes=encodes, resident=resident):
                    self.assertEqual(EncoderNeed(encodes=encodes, resident=resident).counted, encodes or resident)


_VRAMS = (VramStep.MAX, VramStep.PHASE, VramStep.HALF, VramStep.MIN)
_RAMS = (RamStep.KEEP, RamStep.RUN, RamStep.MIN)


def _no_claim(kwargs: dict[str, Any]) -> bool:
    return not kwargs.get("claimed_device_bytes") and not kwargs.get("claimed_host_bytes")


class PlanPairTests(unittest.TestCase):
    def _answer(self, selected_steps: Steps, *, encoder_fits: bool = True, usable: int | None = None) -> Any:
        """A pipeline whose plan of a concrete cell is that cell (peak 100 + VRAM index), «Авто» resolving to `selected_steps`; an encoder planned at what it is asked."""

        def pipeline_at(cell: Steps) -> Planned:
            return _planned(_pipeline(denoise=(100 + _VRAMS.index(cell.vram), 60), ref_encode=(90, 10), host_peak=BASELINE + 50 + _RAMS.index(cell.ram)), cell)

        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            requested = kwargs["steps"]
            if model == "pipe":
                cell = requested if requested.concrete else selected_steps
                return _Report(pipeline_at(cell), "pipe", vram_rows={vram: pipeline_at(Steps(vram, cell.ram)) for vram in _VRAMS}, ram_rows={ram: pipeline_at(Steps(cell.vram, ram)) for ram in _RAMS}, device_usable=usable, vram_rows_ram=cell.ram, ram_rows_vram=cell.vram, steps_requested=requested)
            if encoder_fits:
                return _Report(_planned(_encoder(30), requested if requested.concrete else Steps(VramStep.MAX, RamStep.KEEP)), "enc")
            return _Report(_refusal(_encoder(30)), "enc")

        return answer

    def test_an_uncounted_encoder_plans_the_pipeline_alone(self) -> None:
        manager = _Manager(self._answer(Steps(VramStep.MAX, RamStep.KEEP)))
        report = plan_pair(manager, PIPELINE, None, "shape", "cuda:0", Steps(VramStep.MAX, RamStep.KEEP), FLUX2)  # type: ignore[arg-type]
        self.assertEqual([model for model, _kwargs in manager.calls], ["pipe"])
        self.assertEqual(manager.calls[0][1], {"device": "cuda:0", "format": "bf16", "steps": Steps(VramStep.MAX, RamStep.KEEP)})
        wire = report.to_wire()
        self.assertIsNone(wire["encoder"])
        self.assertEqual(wire["encoder_formats"], [])
        self.assertEqual(wire["selected"]["forecast"]["host_baseline"], BASELINE)

    def test_the_top_step_admits_the_encoder_uncapped_and_never_replans_the_pipeline(self) -> None:
        steps = Steps(VramStep.MAX, RamStep.KEEP)
        manager = _Manager(self._answer(steps))
        report = plan_pair(manager, PIPELINE, ENCODER, "shape", "cuda:0", steps, FLUX2)  # type: ignore[arg-type]
        self.assertEqual(manager.calls[0], ("pipe", {"device": "cuda:0", "format": "bf16", "steps": steps}))
        self.assertTrue(all(_no_claim(kwargs) for model, kwargs in manager.calls if model == "pipe"), "the pipeline is never planned with the encoder's claim")
        beside = [kwargs for model, kwargs in manager.calls if model == "enc" and kwargs["steps"] == steps]
        self.assertEqual(len(beside), 1, "one planning call per (steps, claim, cap)")
        self.assertEqual((beside[0]["format"], beside[0]["claimed_device_bytes"], beside[0]["claimed_host_bytes"], beside[0]["device_cap_bytes"]), ("q8", 100, 50, None))
        wire = report.to_wire()
        self.assertEqual(wire["encoder_formats"], [{"id": "enc-format"}])
        self.assertTrue(wire["selected"]["fits"])
        self.assertEqual(wire["encoder"]["forecast"]["host_baseline"], BASELINE)

    def test_selection_only_plans_the_runs_two_admissions(self) -> None:
        steps = Steps(VramStep.PHASE, RamStep.KEEP)
        manager = _Manager(self._answer(steps))
        report = plan_pair(manager, PIPELINE, ENCODER, "shape", "cuda:0", steps, FLUX2, pickers=False)  # type: ignore[arg-type]
        self.assertEqual([(model, kwargs["steps"]) for model, kwargs in manager.calls], [("pipe", steps), ("enc", Steps(VramStep.MAX, RamStep.KEEP)), ("enc", steps)], "the chain down to the selection, then the encoder")
        self.assertIsNone(report.cells)
        self.assertIsNotNone(report.run())
        with self.assertRaises(ValueError):
            report.to_wire()

    def test_a_lower_step_caps_the_encoder_by_the_higher_steps_combined_peak(self) -> None:
        steps = Steps(VramStep.PHASE, RamStep.KEEP)
        for phases, rest_weights in ((FLUX2, 60), (FLUX3, 10)):
            with self.subTest(phases=phases.rest):
                rows_ref = {vram: _planned(_pipeline(denoise=(100 + index, 60), ref_encode=(90, 10)), Steps(vram, RamStep.KEEP)) for index, vram in enumerate(_VRAMS)}

                def answer(model: str, kwargs: dict[str, Any], _rows: dict[VramStep, Planned] = rows_ref) -> Any:
                    if model == "pipe":
                        return _Report(_rows[VramStep.PHASE], "pipe", vram_rows=_rows)
                    return _Report(_planned(_encoder(30), kwargs["steps"]), "enc")

                manager = _Manager(answer)
                plan_pair(manager, PIPELINE, ENCODER, "shape", "cuda:0", steps, phases, pickers=False)  # type: ignore[arg-type]
                encoder_calls = [kwargs for model, kwargs in manager.calls if model == "enc"]
                self.assertEqual([kwargs["steps"] for kwargs in encoder_calls], [Steps(VramStep.MAX, RamStep.KEEP), steps])
                self.assertIsNone(encoder_calls[0]["device_cap_bytes"])
                # MAX's combined peak: max(100, 80, [90 for FLUX.3], rest weights + 30); the PHASE cap subtracts PHASE's rest weights.
                max_peak = max(100, 80, rest_weights + 30, *((90,) if phases is FLUX3 else ()))
                self.assertEqual(encoder_calls[1]["device_cap_bytes"], max_peak - rest_weights)

    def test_a_refused_encoder_merges_its_refusal_into_the_selection(self) -> None:
        steps = Steps(VramStep.MAX, RamStep.KEEP)
        manager = _Manager(self._answer(steps, encoder_fits=False))
        report = plan_pair(manager, PIPELINE, ENCODER, "shape", "cuda:0", steps, FLUX2)  # type: ignore[arg-type]
        self.assertTrue(all(_no_claim(kwargs) for model, kwargs in manager.calls if model == "pipe"), "no combined replan")
        self.assertTrue(report.refused_on("host"))
        self.assertFalse(report.refused_on("device"))
        wire = report.to_wire()
        self.assertEqual(wire["model"], "pipe")
        self.assertEqual({key: wire["selected"][key] for key in ("fits", "vram", "ram", "needs_reclaim", "reason", "shortest_resource")}, {"fits": False, "vram": None, "ram": None, "needs_reclaim": None, "reason": "host_short", "shortest_resource": "host"})
        self.assertEqual(wire["selected"]["forecast"]["host_baseline"], BASELINE)
        self.assertFalse(wire["encoder"]["fits"])
        self.assertEqual(wire["encoder_formats"], [{"id": "enc-format"}])
        self.assertTrue(all(not row["fits"] for axis in ("vram", "ram") for row in wire[axis]["steps"]), "no row admits a run without its encoder")
        self.assertTrue(all(row["device_peak"] is not None for row in wire["vram"]["steps"]), "a refused encoder's closest attempt still shows")

    def test_a_refused_pipeline_gives_the_encoder_no_claim_and_no_cap(self) -> None:
        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            if model == "pipe":
                return _Report(_refusal(_pipeline(), reason="device_short", resource="device"), "pipe")
            return _Report(_planned(_encoder(30), Steps(VramStep.MAX, RamStep.KEEP)), "enc")

        manager = _Manager(answer)
        report = plan_pair(manager, PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.PHASE, RamStep.KEEP), FLUX2)  # type: ignore[arg-type]
        encoder = manager.calls[1][1]
        self.assertEqual((encoder["claimed_device_bytes"], encoder["claimed_host_bytes"], encoder["device_cap_bytes"]), (0, 0, None))
        self.assertTrue(report.refused_on("device"))
        self.assertFalse(report.refused_on("host"))

    def test_a_host_run_device_has_no_ceiling(self) -> None:
        steps = Steps(VramStep.PHASE, RamStep.KEEP)
        rows = {VramStep.PHASE: _planned(_pipeline(), steps)}

        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            if model == "pipe":
                return _Report(rows[VramStep.PHASE], "pipe", vram_rows={}, vram_applicable=False, ram_rows={RamStep.KEEP: rows[VramStep.PHASE]}, ram_rows_vram=VramStep.PHASE)
            return _Report(_planned(_encoder(30), steps), "enc")

        manager = _Manager(answer)
        report = plan_pair(manager, PIPELINE, ENCODER, "shape", "cpu", steps, FLUX2)  # type: ignore[arg-type]
        self.assertEqual([model for model, _kwargs in manager.calls], ["pipe", "enc"], "the one RAM row is the selection")
        self.assertIsNone(manager.calls[1][1]["device_cap_bytes"])
        assert report.cells is not None
        self.assertEqual(list(report.cells.ram), [RamStep.KEEP])
        self.assertEqual(dict(report.cells.vram), {})


class PickerRowTests(unittest.TestCase):
    """S-131: every picker row is the run of its cell; the highlighted one is the run itself."""

    def test_same_as_stays_only_between_equal_pair_rows(self) -> None:
        """The pipeline's `same_as` is a statement about ITS plans; a pair row keeps it only when the named row shows the same verdict and figures."""
        def row(step: str, fits: bool, peak: int, same_as: str | None = None) -> dict[str, Any]:
            return {"id": step, "fits": fits, "same_as": same_as, "below_floor": False, "host_peak": peak, "total_s": 1.0}

        rows = [row("keep", True, 400), row("run", True, 400, "keep"), row("min", True, 260, "keep")]
        axis = paired._pair_axis({"steps": [], "recommended": "keep", "floor": None}, rows, "host_peak")
        self.assertEqual([entry["same_as"] for entry in axis["steps"]], [None, "keep", None], "MIN's own run differs: its figure shows")
        self.assertEqual(axis["recommended"], "keep")

    def test_recommended_never_names_a_refused_row(self) -> None:
        rows = [{"id": "max", "fits": False, "same_as": None, "below_floor": False, "device_peak": 9, "total_s": 1.0}, {"id": "half", "fits": True, "same_as": None, "below_floor": False, "device_peak": 5, "total_s": 2.0}]
        self.assertIsNone(paired._pair_axis({"steps": [], "recommended": "max"}, rows, "device_peak")["recommended"])
        self.assertEqual(paired._pair_axis({"steps": [], "recommended": "half"}, rows, "device_peak")["recommended"], "half")
        self.assertIsNone(paired._pair_axis({"steps": [], "recommended": None}, rows, "device_peak")["recommended"])

    def test_a_cell_fits_only_with_both_handles(self) -> None:
        steps = Steps(VramStep.PHASE, RamStep.KEEP)
        pipeline, encoder = _planned(_pipeline(), steps), _planned(_encoder(70), steps)
        self.assertTrue(PairCell(pipeline, encoder).fits)
        self.assertTrue(PairCell(pipeline, None).fits, "an uncounted encoder")
        self.assertFalse(PairCell(pipeline, _refusal(_encoder(70))).fits)
        self.assertFalse(PairCell(_refusal(_pipeline()), encoder).fits)
        shown = PairCell(pipeline, _refusal(_encoder(70))).shown_run(FLUX2, encodes=True)
        assert shown is not None
        self.assertEqual(shown.device_peak, 130, "a refused encoder's closest attempt is in the figure")
        self.assertIsNone(PairCell(_refusal(None), encoder).shown_run(FLUX2, encodes=True))

    def test_the_highlighted_rows_are_the_run(self) -> None:
        for selected in (Steps(VramStep.MAX, RamStep.KEEP), Steps(VramStep.HALF, RamStep.RUN), Steps(VramStep.MIN, RamStep.MIN)):
            for phases in (FLUX2, FLUX3):
                with self.subTest(selected=selected.label, binding=phases.rest):
                    report = plan_pair(_Manager(PlanPairTests()._answer(selected, usable=1000)), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.AUTO, RamStep.AUTO), phases)  # type: ignore[arg-type]
                    wire = report.to_wire()
                    run = wire["run"]
                    self.assertEqual((run["vram"], run["ram"]), (selected.vram.value, selected.ram.value))
                    self.assertEqual((wire["selected"]["vram"], wire["selected"]["ram"]), (run["vram"], run["ram"]), "the highlighted pair is the run's")
                    vram_row = next(row for row in wire["vram"]["steps"] if row["id"] == run["vram"])
                    ram_row = next(row for row in wire["ram"]["steps"] if row["id"] == run["ram"])
                    self.assertEqual((vram_row["device_peak"], vram_row["total_s"]), (run["device_peak"], run["time"]["total_s"]))
                    self.assertEqual((ram_row["host_peak"], ram_row["total_s"]), (run["host_peak"], run["time"]["total_s"]))
                    self.assertTrue(vram_row["fits"] and ram_row["fits"])

    def test_every_row_is_the_run_of_its_cell(self) -> None:
        answer = PlanPairTests()._answer(Steps(VramStep.PHASE, RamStep.KEEP), usable=1000)
        wire = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.AUTO, RamStep.AUTO), FLUX2).to_wire()  # type: ignore[arg-type]
        for axis, peak, cells in (("vram", "device_peak", [Steps(vram, RamStep.KEEP) for vram in _VRAMS]), ("ram", "host_peak", [Steps(VramStep.PHASE, ram) for ram in _RAMS])):
            for row, cell in zip(wire[axis]["steps"], cells, strict=True):
                with self.subTest(axis=axis, cell=cell.label):
                    explicit = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", cell, FLUX2, pickers=False).run()  # type: ignore[arg-type]
                    assert explicit is not None
                    self.assertEqual(row[peak], getattr(explicit, peak), "the row a run of that cell would admit")
                    self.assertTrue(row["fits"])

    def test_every_row_counts_the_encoder(self) -> None:
        """A row's figure holds the encoder (the claim the old re-plan carried): a big encoder moves every VRAM row above the pipeline alone."""

        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            base = PlanPairTests()._answer(Steps(VramStep.MAX, RamStep.KEEP))
            if model == "enc":
                return _Report(_planned(_encoder(300, host_peak=BASELINE + 500), kwargs["steps"] if kwargs["steps"].concrete else Steps(VramStep.MAX, RamStep.KEEP)), "enc")
            return base(model, kwargs)

        wire = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.AUTO, RamStep.AUTO), FLUX2).to_wire()  # type: ignore[arg-type]
        for row in wire["vram"]["steps"]:
            self.assertEqual(row["device_peak"], 360, f"{row['id']}: 60 resting + 300 encoding")
        for row in wire["ram"]["steps"]:
            self.assertGreaterEqual(row["host_peak"], BASELINE + 50 + 500, f"{row['id']}: the encoder's growth is in")

    def test_a_cell_the_encoder_does_not_fit_beside_is_refused(self) -> None:
        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            base = PlanPairTests()._answer(Steps(VramStep.MAX, RamStep.KEEP))
            if model == "enc" and kwargs["steps"] == Steps(VramStep.MIN, RamStep.KEEP):
                return _Report(_refusal(_encoder(30)), "enc")
            return base(model, kwargs)

        wire = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.AUTO, RamStep.AUTO), FLUX2).to_wire()  # type: ignore[arg-type]
        self.assertEqual({row["id"]: row["fits"] for row in wire["vram"]["steps"]}, {"max": True, "phase": True, "half": True, "min": False})


class PairShareTests(unittest.TestCase):
    """S-104: «Не больше половины» bounds the pair (pipeline + encoder) together, not each handle (a 12 GiB card)."""

    USABLE = 12 * GIB
    HALF = 6 * GIB

    def test_the_share_ceiling_is_the_half_step_only(self) -> None:
        for ram in _RAMS:
            self.assertEqual(step_share_ceiling(self.USABLE, Steps(VramStep.HALF, ram)), self.HALF)
            for vram in (VramStep.MAX, VramStep.PHASE, VramStep.MIN):
                self.assertIsNone(step_share_ceiling(self.USABLE, Steps(vram, ram)))
        self.assertIsNone(step_share_ceiling(None, Steps(VramStep.HALF, RamStep.KEEP)), "an unknown card has no share")

    def test_the_chain_caps_half_at_its_share_and_min_below_it(self) -> None:
        peaks = {VramStep.MAX: 11 * GIB, VramStep.PHASE: 9 * GIB, VramStep.HALF: 5 * GIB}
        seen: list[int | None] = []

        def combined_at(cell: Steps, ceiling: int | None) -> int | None:
            seen.append(ceiling)
            return peaks[cell.vram]

        ceilings = combined_ceilings(RamStep.KEEP, combined_at, until=VramStep.MIN, share_at=lambda cell: step_share_ceiling(self.USABLE, cell))
        self.assertEqual(ceilings, {VramStep.MAX: None, VramStep.PHASE: 11 * GIB, VramStep.HALF: self.HALF, VramStep.MIN: 5 * GIB})
        self.assertEqual(seen, [None, 11 * GIB, self.HALF], "the HALF cell is planned under its share")
        self.assertEqual(combined_ceilings(RamStep.KEEP, combined_at, until=VramStep.MIN)[VramStep.HALF], 9 * GIB, "without `share_at` (a caller that does not pass it) only the chain applies")

    def test_the_encoder_beside_a_half_pipeline_shares_its_half(self) -> None:
        """A 12 GiB card: the HALF pipeline rests 5.5 GiB on the card; the encoder (4 GiB on its own half) is capped at 0.5 GiB, so the pair stays under 6 GiB."""
        steps = Steps(VramStep.HALF, RamStep.KEEP)
        rest = 5 * GIB + GIB // 2

        def pipeline_at(cell: Steps) -> Planned:
            # MAX / PHASE keep the whole 10 GiB DiT; HALF / MIN juggle it.
            weights = {VramStep.MAX: 10 * GIB, VramStep.PHASE: 10 * GIB, VramStep.HALF: rest, VramStep.MIN: GIB}[cell.vram]
            return _planned(_pipeline(denoise=(weights + GIB // 4, weights), decode=(GIB, GIB // 2), ref_encode=(GIB, GIB // 4)), cell)

        caps: dict[Steps, int | None] = {}

        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            requested = kwargs["steps"]
            cell = requested if requested.concrete else steps
            if model == "pipe":
                return _Report(pipeline_at(cell), "pipe", vram_rows={vram: pipeline_at(Steps(vram, cell.ram)) for vram in _VRAMS}, ram_rows={ram: pipeline_at(Steps(cell.vram, ram)) for ram in _RAMS}, device_usable=self.USABLE, vram_rows_ram=cell.ram, ram_rows_vram=cell.vram, steps_requested=requested)
            cap = kwargs["device_cap_bytes"]
            # The run's own chain plans first; later rows (another request each) plan theirs.
            caps.setdefault(cell, cap)
            # The encoder takes 4 GiB on the card when its room allows, else runs on the CPU (device peak 0).
            return _Report(_planned(_encoder(4 * GIB if cap is None or cap >= 4 * GIB else 0), cell), "enc")

        report = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", steps, FLUX2)  # type: ignore[arg-type]
        self.assertEqual(caps[steps], self.HALF - rest, "the half less the pipeline's resting weights")
        run = report.run()
        assert run is not None
        self.assertLessEqual(run.device_peak, self.HALF, "the pair together within half the card")
        per_handle = run_forecast(pipeline_at(steps).full_forecast, _encoder(4 * GIB), FLUX2, encodes=True).device_peak
        self.assertGreater(per_handle, self.HALF, "each handle on its own half would overrun it (the rule before S-104)")
        half_row = next(row for row in report.to_wire()["vram"]["steps"] if row["id"] == "half")
        self.assertLessEqual(half_row["device_peak"], self.HALF)

    def test_auto_imposes_no_pair_share(self) -> None:
        """«Авто» that resolves the pipeline to HALF keeps the encoder's room as before the pair rule (the half is a user limit): no share cap, the pair may exceed half."""
        selected = Steps(VramStep.HALF, RamStep.KEEP)
        rest = 5 * GIB + GIB // 2
        caps: list[int | None] = []

        def pipeline_at(cell: Steps) -> Planned:
            weights = {VramStep.MAX: 10 * GIB, VramStep.PHASE: 10 * GIB, VramStep.HALF: rest, VramStep.MIN: GIB}[cell.vram]
            return _planned(_pipeline(denoise=(weights + GIB // 4, weights), decode=(GIB, GIB // 2)), cell)

        def answer(model: str, kwargs: dict[str, Any]) -> Any:
            requested = kwargs["steps"]
            cell = requested if requested.concrete else selected
            if model == "pipe":
                # MAX / PHASE do not fit this card: «Авто» resolves to HALF.
                rows = {vram: (pipeline_at(Steps(vram, cell.ram)) if vram in (VramStep.HALF, VramStep.MIN) else _refusal(_pipeline(), reason="device_short", resource="device")) for vram in _VRAMS}
                return _Report(pipeline_at(cell), "pipe", vram_rows=rows, ram_rows={ram: pipeline_at(Steps(cell.vram, ram)) for ram in _RAMS}, device_usable=self.USABLE, vram_rows_ram=cell.ram, ram_rows_vram=cell.vram, steps_requested=requested)
            if not requested.concrete:
                caps.append(kwargs["device_cap_bytes"])
            cap = kwargs["device_cap_bytes"]
            # 4 GiB on the card when its room allows, else on the CPU (device peak 0).
            return _Report(_planned(_encoder(4 * GIB if cap is None or cap >= 4 * GIB else 0), Steps(VramStep.MAX, RamStep.KEEP) if not requested.concrete else cell), "enc")

        auto = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.AUTO, RamStep.AUTO), FLUX2)  # type: ignore[arg-type]
        self.assertEqual(caps, [None], "no ceiling: nothing above HALF fits and «Авто» takes no share")
        run = auto.run()
        assert run is not None
        self.assertGreater(run.device_peak, self.HALF, "the encoder on the card beside the HALF pipeline, as before the pair rule")
        explicit = plan_pair(_Manager(answer), PIPELINE, ENCODER, "shape", "cuda:0", Steps(VramStep.HALF, RamStep.AUTO), FLUX2, pickers=False)  # type: ignore[arg-type]
        explicit_run = explicit.run()
        assert explicit_run is not None
        self.assertLessEqual(explicit_run.device_peak, self.HALF, "the explicit step keeps the pair within half")

    def test_a_single_handle_model_is_unchanged(self) -> None:
        steps = Steps(VramStep.HALF, RamStep.KEEP)
        manager = _Manager(PlanPairTests()._answer(steps, usable=self.USABLE))
        plan_pair(manager, PIPELINE, None, "shape", "cuda:0", steps, FLUX2)  # type: ignore[arg-type]
        self.assertEqual(manager.calls, [("pipe", {"device": "cuda:0", "format": "bf16", "steps": steps})], "no cap, no claim: the planner's own share alone")


class RunPeakTests(unittest.TestCase):
    def test_the_run_peaks_are_the_admitted_plans(self) -> None:
        steps = Steps(VramStep.MAX, RamStep.KEEP)
        alone = _Report(_planned(_pipeline(denoise=(100, 60), ref_encode=(90, 10)), steps), "pipe")
        encoder = _Report(_planned(_encoder(95), steps), "enc")
        flux3 = PairedReport(alone, encoder, FLUX3, True, NO_ROWS)  # type: ignore[arg-type]
        self.assertEqual(flux3.run(), run_forecast(alone.selected.full_forecast, encoder.selected.full_forecast, FLUX3, encodes=True))
        self.assertEqual(flux3.run().device_peak, 105)
        self.assertEqual(PairedReport(alone, encoder, FLUX2, True, NO_ROWS).run().device_peak, 155)  # type: ignore[arg-type]
        self.assertEqual(flux3.run().host_peak, BASELINE + 50 + 70, "the baseline counted once")
        self.assertEqual(PairedReport(alone, encoder, FLUX3, False, NO_ROWS).run().device_peak, 100, "a run that does not encode has no encode moment")  # type: ignore[arg-type]
        alone_only = PairedReport(alone, None, FLUX3, False)  # type: ignore[arg-type]
        self.assertEqual((alone_only.run().host_peak, alone_only.run().device_peak, alone_only.run().encoder_counted), (BASELINE + 50, 100, False))

    def test_a_refused_handle_has_no_run_peak(self) -> None:
        steps = Steps(VramStep.MAX, RamStep.KEEP)
        alone = _Report(_planned(_pipeline(), steps), "pipe")
        refused = _Report(_refusal(_encoder()), "enc")
        for report in (PairedReport(alone, refused, FLUX2, True, NO_ROWS), PairedReport(refused, None, FLUX2, False)):  # type: ignore[arg-type]
            self.assertIsNone(report.run())


class EncoderCapBesideTests(unittest.TestCase):
    def _session(self, steps: Steps) -> Any:
        return types.SimpleNamespace(steps_effective=steps, forecast=_pipeline(denoise=(100, 60), ref_encode=(90, 10)))

    def test_the_cap_of_the_admitted_step(self) -> None:
        ceilings = (RamStep.KEEP, {VramStep.MAX: None, VramStep.PHASE: 150})
        self.assertEqual(encoder_cap_beside(ceilings, self._session(Steps(VramStep.PHASE, RamStep.KEEP)), FLUX2, owner="X"), 90)
        self.assertEqual(encoder_cap_beside(ceilings, self._session(Steps(VramStep.PHASE, RamStep.KEEP)), FLUX3, owner="X"), 140)
        self.assertIsNone(encoder_cap_beside(ceilings, self._session(Steps(VramStep.MAX, RamStep.KEEP)), FLUX2, owner="X"))
        self.assertIsNone(encoder_cap_beside(None, self._session(Steps(VramStep.PHASE, RamStep.KEEP)), FLUX2, owner="X"))

    def test_another_ram_step_gets_no_ceiling_and_says_so(self) -> None:
        ceilings = (RamStep.KEEP, {VramStep.MAX: None, VramStep.PHASE: 150})
        with self.assertLogs(paired.log, level="INFO") as logs:
            self.assertIsNone(encoder_cap_beside(ceilings, self._session(Steps(VramStep.PHASE, RamStep.RUN)), FLUX2, owner="FLUX.2 klein"))
        self.assertIn("FLUX.2 klein: пайплайн принят на шаге ОЗУ «run»", logs.output[0])


if __name__ == "__main__":
    unittest.main()
