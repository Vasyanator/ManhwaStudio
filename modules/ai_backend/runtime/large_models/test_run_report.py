"""
File: modules/ai_backend/runtime/large_models/test_run_report.py

Purpose:
Tests of `run_report.py`: the verdict table (every threshold edge, the three
WARN downgrades, the memory-failure rule, the `not_judged` / `not_applicable`
rules), the sampler over fake readers, and `RunRecorder` over the REAL
manager and mechanics on CPU (`test_manager._Rig`: a toy model, the real
arbiter and small pool, fake probes and transports) with a fake allocator
(`DeviceStats`): a complete record on success, on a memory failure and on a
cancel; the exclusion of both run keys from "other" holdings; a concurrent
lease; `first_run_in_process` once per counter; a host run device; the
record's scope (an answer failing after the run, a cancel, no record without
an admitted run); the panel's figure for a served prompt with a resident
encoder; two interleaved recorders on one peak counter; a lease or a holding
that comes and goes inside the run; ONNX bytes kept out of the torch
subtraction. The record's shape is checked against the Rust consumer's pinned fixtures
(`crates/ms-local-ai/fixtures/memory_report_v31_*.json`, the wire contract):
the same keys at every level and compatible value types.

Notes:
The recorder tests skip without torch (the rig needs it); the verdict and
sampler tests are stdlib-only. Scratch files go to temporary directories.
"""

from __future__ import annotations

import json
import threading
import unittest
from pathlib import Path
from typing import Any

try:
    import torch
except ImportError:  # pragma: no cover - the backend may run without torch
    torch = None  # type: ignore[assignment]

from . import run_report as rr
from .manager import LargeModelRunFailed
from .paired import EncoderNeed, HandleRequest, PairPhases, plan_pair, run_forecast
from .run_report import AxisFacts, DeviceFacts, EncoderCount, JudgeFlags, MemoryReportSink, MemorySampler, PeakRegistry, RecordScope, RequestFacts, RunCounter, RunRecorder, encoder_count, judge, judge_axis
from .tiers import RamStep, Steps, VramStep

GIB = 1 << 30
MIB = 1 << 20
CALIBRATED = JudgeFlags(calibrated=True)

#: The toy model's pair: one registration, two handles (the pinned options are their own key).
PAIR = PairPhases(pipeline=("denoise", "decode"), rest="denoise", encode="encode")
MAX_KEEP = Steps(VramStep.MAX, RamStep.KEEP)

#: The Rust consumer's fixtures (repository-relative).
FIXTURES = Path(__file__).resolve().parents[4] / "crates" / "ms-local-ai" / "fixtures"
FIXTURE_NAMES = ("memory_report_v31_ok.json", "memory_report_v31_under.json", "memory_report_v31_failed.json")

#: Every record path the Rust mirror (`ms_local_ai::memory_report`) reads as an
#: `Option`: only these may be `null` (`[]` = an element of a list).
NULLABLE = frozenset({
    "encoder_key", "error", "failure", "failure.phase", "failure.deficit_bytes",
    "device.gcn_arch", "device.capability", "device.total_bytes",
    "torch.hip_version", "torch.cuda_version",
    "request.prompt_tokens", "request.encoder_format", "request.encoder_mode", "request.whole_region",
    "steps.encoder_admitted", "steps.encoder_effective",
    "forecast.final", "forecast.guarded_device_peak", "forecast.admitted.vram", "forecast.admitted.ram", "forecast.final.vram", "forecast.final.ram",
    *(f"measured.{name}" for name in ("device_torch_before", "device_torch_peak", "device_used_before", "device_used_peak", "others_device_start", "others_device_end", "device_overhead_assumed", "host_rss_before", "host_rss_peak", "host_rss_end", "others_host_start", "others_host_end")),
    "degrade.reason", "degrade.admission_degrade", "degrade.rungs[].deficit_bytes", "degrade.rungs[].steps_after",
    *(f"verdict.{axis}.{name}" for axis in ("device", "host") for name in ("forecast", "actual", "delta")),
})

#: Paths the Rust mirror reads as `f64` (an integer is a valid JSON number there too).
FLOATS = frozenset({"ts", "measured.sample_interval_s", *(f"forecast.{which}.time.{name}" for which in ("admitted", "final") for name in ("load_cold_s", "load_warm_s", "per_step_s", "total_s"))})


class JudgeTests(unittest.TestCase):
    def test_the_under_edge_is_256_mib_above_the_forecast(self) -> None:
        forecast = 10 * GIB
        self.assertEqual(judge(forecast, forecast + 256 * MIB, CALIBRATED).status, rr.OK)
        verdict = judge(forecast, forecast + 256 * MIB + 1, CALIBRATED)
        self.assertEqual((verdict.status, verdict.severity, verdict.delta), (rr.UNDER, rr.ERROR, 256 * MIB + 1))

    def test_the_over_edge_is_the_larger_of_2_gib_and_half_the_actual(self) -> None:
        # Small actual: the 2 GiB floor binds.
        self.assertEqual(judge(4 * GIB, 2 * GIB, CALIBRATED).status, rr.OK)
        self.assertEqual(judge(4 * GIB + 1, 2 * GIB, CALIBRATED).status, rr.OVER)
        # Large actual: half of it binds.
        self.assertEqual(judge(12 * GIB, 8 * GIB, CALIBRATED).status, rr.OK)
        verdict = judge(12 * GIB + 1, 8 * GIB, CALIBRATED)
        self.assertEqual((verdict.status, verdict.severity, verdict.delta), (rr.OVER, rr.ERROR, -(4 * GIB + 1)))

    def test_a_hit_is_info(self) -> None:
        verdict = judge(GIB, GIB, CALIBRATED)
        self.assertEqual((verdict.status, verdict.severity, verdict.note), (rr.OK, rr.INFO, "within tolerance"))

    def test_each_downgrade_makes_a_miss_a_warning_and_says_why(self) -> None:
        cases = {
            "uncalibrated axis": JudgeFlags(calibrated=False),
            "first run of the backend process": JudgeFlags(calibrated=True, first_run=True),
            "degraded run": JudgeFlags(calibrated=True, degraded=True),
        }
        for reason, flags in cases.items():
            with self.subTest(reason):
                for verdict in (judge(GIB, 2 * GIB, flags), judge(8 * GIB, GIB, flags)):
                    self.assertEqual(verdict.severity, rr.WARN)
                    self.assertIn(reason, verdict.note)
                self.assertEqual(judge(GIB, GIB, flags).severity, rr.INFO)

    def test_the_axis_rules_in_order(self) -> None:
        flags = JudgeFlags(calibrated=False, first_run=True, degraded=True)
        self.assertEqual(judge_axis(AxisFacts(GIB, 9 * GIB, CALIBRATED, applicable=False)), rr.Verdict(rr.NOT_APPLICABLE, rr.NONE, None, None, None, "host run device: no device axis"))
        blocked = judge_axis(AxisFacts(GIB, 9 * GIB, CALIBRATED, blocked="the run was canceled", failure="device_oom ..."))
        self.assertEqual((blocked.status, blocked.severity, blocked.delta, blocked.note), (rr.NOT_JUDGED, rr.INFO, 8 * GIB, "the run was canceled"))
        # A memory failure is an ERROR whatever downgrades the flags carry: an admitted run died.
        failed = judge_axis(AxisFacts(GIB, None, flags, failure="device_oom at phase/keep in denoise after 2 retries"))
        self.assertEqual((failed.status, failed.severity, failed.actual, failed.delta), (rr.UNDER, rr.ERROR, None, None))
        unmeasured = judge_axis(AxisFacts(GIB, None, CALIBRATED, unmeasured="torch peak reset not readable (RuntimeError)"))
        self.assertEqual((unmeasured.status, unmeasured.note), (rr.NOT_JUDGED, "torch peak reset not readable (RuntimeError)"))
        self.assertEqual(judge_axis(AxisFacts(GIB, 9 * GIB, CALIBRATED)).status, rr.UNDER)


class SamplerTests(unittest.TestCase):
    def test_the_peaks_cover_both_ends_and_the_samples_between(self) -> None:
        host = iter([5, 9, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 3])
        lock = threading.Lock()

        def read_host() -> int | None:
            with lock:
                return next(host, 3)

        sampler = MemorySampler(read_host, lambda: 100, interval_s=0.001)
        sampler.start()
        deadline = threading.Event()
        deadline.wait(0.05)
        peaks = sampler.stop()
        self.assertEqual((peaks.host_rss_before, peaks.host_rss_peak, peaks.host_rss_end), (5, 9, 3))
        self.assertEqual((peaks.device_used_before, peaks.device_used_peak), (100, 100))
        self.assertGreaterEqual(peaks.samples, 2)

    def test_a_failing_reader_reads_as_unknown(self) -> None:
        def broken() -> int | None:
            raise OSError("no /proc")

        sampler = MemorySampler(broken, None, interval_s=0.001)
        sampler.start()
        peaks = sampler.stop()
        self.assertEqual((peaks.host_rss_before, peaks.host_rss_peak, peaks.device_used_peak), (None, None, None))
        self.assertGreaterEqual(peaks.samples, 2)


class FakeStats:
    """A scripted allocator: `peak` is what `peak_reserved` answers after a reset."""

    def __init__(self, peak: int, *, broken: bool = False) -> None:
        self.peak = peak
        self.broken = broken
        self.resets = 0

    def reset_peak(self, device: str) -> None:
        if self.broken:
            raise RuntimeError("no device")
        self.resets += 1

    def reserved(self, device: str) -> int:
        return 0

    def peak_reserved(self, device: str) -> int:
        return self.peak

    def facts(self, device: str) -> DeviceFacts:
        return DeviceFacts(name="Toy GPU", gcn_arch="gfx1201", capability="12.0")


class Canceled(Exception):
    pass


def _value_kind(value: Any) -> str:
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "bool"
    if isinstance(value, int):
        return "int"
    if isinstance(value, float):
        return "float"
    if isinstance(value, str):
        return "str"
    if isinstance(value, list):
        return "list"
    return "object"


def _check_shape(test: unittest.TestCase, produced: Any, reference: Any, path: str) -> None:
    """`produced` has `reference`'s keys at every object level and a compatible value type at every leaf (module docstring)."""
    kind = _value_kind(produced)
    if kind == "null" or _value_kind(reference) == "null":
        if kind == "null":
            test.assertIn(path, NULLABLE, f"{path} is null but the Rust mirror requires it")
        return
    if path in FLOATS:
        test.assertIn(kind, ("int", "float"), path)
        return
    test.assertEqual(kind, _value_kind(reference), path)
    if kind == "object":
        test.assertEqual(sorted(produced), sorted(reference), path)
        for key in reference:
            _check_shape(test, produced[key], reference[key], f"{path}.{key}" if path else key)
    elif kind == "list" and produced and reference:
        for item in produced:
            _check_shape(test, item, reference[0], f"{path}[]")


@unittest.skipIf(torch is None, "torch is not installed")
class RecorderTests(unittest.TestCase):
    def setUp(self) -> None:
        from .test_manager import SHAPE, _Rig

        self.shape = SHAPE
        self.rig = _Rig(self, max_retries=0)
        self.stats = FakeStats(peak=3 * MIB)
        self.records: list[dict[str, Any]] = []
        self.counter = RunCounter()
        self.peaks = PeakRegistry()

    def _recorder(self, *, device: str = "cuda:0", stats: Any = None, encoder: EncoderCount | None = None) -> RunRecorder:
        sink = MemoryReportSink(method="inpaint.toy", emit=self.records.append, whole_region=False)
        request = RequestFacts.of(self.shape, steps=4, weight_format="f32", encoder_format="f32", encoder_on_cpu=True, encoder_mode="text", lora=False)
        return RunRecorder(self.rig.manager, sink, owner="Toy", model="toy", device=device, pair=PAIR, request=request, encoder=encoder, stats=stats if stats is not None else self.stats, peaks=self.peaks, counter=self.counter, interval_s=0.001)

    def _acquire_pair(self) -> tuple[Any, Any]:
        pipeline = self.rig.acquire(MAX_KEEP)
        encoder = self.rig.acquire(MAX_KEEP, options={"pin": True})
        return pipeline, encoder

    def _run(self, recorder: RunRecorder, *, denoise: Any = None) -> tuple[Any, Any, BaseException | None]:
        """One run of both handles in the service order (encode, then denoise and decode), finishing the sessions and then the recorder."""
        pipeline, encoder = self._acquire_pair()
        recorder.begin(pipeline, encoder)
        error: BaseException | None = None
        try:
            encoder.run_phase("encode", self.rig.phase_fn("encode", "enc"))
            encoder.finish()
            pipeline.run_phase("denoise", self.rig.phase_fn("denoise", "dit", before=denoise))
            pipeline.run_phase("decode", self.rig.phase_fn("decode", "ae"))
        except BaseException as exc:  # noqa: BLE001 - handed to the recorder like the service does
            error = exc
        encoder.finish(error)
        pipeline.finish(error)
        recorder.finish(error=error, canceled=isinstance(error, Canceled))
        return pipeline, encoder, error

    def test_a_successful_run_records_the_admitted_forecast_and_the_measured_figures(self) -> None:
        recorder = self._recorder()
        pipeline, encoder, error = self._run(recorder)
        self.assertIsNone(error)
        (record,) = self.records
        admitted = run_forecast(pipeline.full_forecast, encoder.full_forecast, PAIR, encodes=True)
        self.assertEqual(record["forecast"]["admitted"], {**admitted.to_wire(), "vram": "max", "ram": "keep"})
        self.assertEqual((record["outcome"], record["method"], record["owner"], record["pipeline_key"], record["encoder_key"]), ("ok", "inpaint.toy", "Toy", pipeline.key, encoder.key))
        self.assertEqual((record["request"]["encodes"], record["request"]["encoder_counted"], record["request"]["whole_region"]), (True, True, False))
        measured = record["measured"]
        self.assertEqual((measured["others_device_start"], measured["others_device_end"], measured["concurrent_keys"]), (0, 0, []))
        self.assertEqual(measured["device_torch_peak"], 3 * MIB)
        device = record["verdict"]["device"]
        self.assertEqual((device["forecast"], device["actual"]), (admitted.device_peak, 3 * MIB - 0 + admitted.device_overhead))
        host = record["verdict"]["host"]
        self.assertEqual((host["forecast"], host["actual"]), (admitted.host_peak, measured["host_rss_peak"] - measured["others_host_start"]))
        self.assertTrue(record["first_run_in_process"])
        self.assertEqual(self.stats.resets, 1)

    def test_the_record_matches_the_rust_fixtures_shape(self) -> None:
        """The wire contract: every pinned fixture's key set and value types (the Rust consumer parses exactly these)."""
        if not FIXTURES.is_dir():
            self.skipTest(f"the Rust fixtures are not in this checkout ({FIXTURES})")
        self._run(self._recorder())
        (record,) = self.records
        json.dumps(record)  # JSON-ready, as the frame writer needs
        for name in FIXTURE_NAMES:
            with self.subTest(name):
                reference = json.loads((FIXTURES / name).read_text(encoding="utf-8"))
                _check_shape(self, record, reference, "")

    def test_a_failed_run_matches_the_failed_fixture_and_judges_the_failing_axis(self) -> None:
        def always(ctx: Any) -> None:
            raise self.rig.oom(64 * MIB)

        _pipeline, _encoder, error = self._run(self._recorder(), denoise=always)
        self.assertIsInstance(error, LargeModelRunFailed)
        (record,) = self.records
        self.assertEqual(record["outcome"], "failed")
        self.assertEqual((record["failure"]["kind"], record["failure"]["phase"], record["failure"]["step"]), ("device_oom", "denoise", {"vram": "max", "ram": "keep"}))
        self.assertEqual((record["verdict"]["device"]["status"], record["verdict"]["device"]["severity"], record["verdict"]["device"]["actual"]), (rr.UNDER, rr.ERROR, None))
        self.assertEqual((record["verdict"]["host"]["status"], record["verdict"]["host"]["note"]), (rr.NOT_JUDGED, "memory failure on the device axis"))
        if FIXTURES.is_dir():
            reference = json.loads((FIXTURES / "memory_report_v31_failed.json").read_text(encoding="utf-8"))
            _check_shape(self, record, reference, "")

    def test_a_cancel_is_recorded_and_judged_on_neither_axis(self) -> None:
        def cancel(ctx: Any) -> None:
            raise Canceled("стоп")

        self._run(self._recorder(), denoise=cancel)
        (record,) = self.records
        self.assertEqual((record["outcome"], record["error"], record["failure"]), ("canceled", "стоп", None))
        for axis in ("device", "host"):
            self.assertEqual(record["verdict"][axis]["status"], rr.NOT_JUDGED)

    def test_other_holdings_exclude_both_run_keys_and_count_an_idle_small_model(self) -> None:
        small = 5 * MIB
        self.stats.peak = 20 * MIB
        self.rig.load_small("ocr", small)
        # A first run leaves both handles resident; the second must not count them as "other".
        self._run(self._recorder())
        self._run(self._recorder())
        first, second = self.records[:2]
        self.assertEqual(first["measured"]["others_device_start"], small)
        self.assertEqual(second["measured"]["others_device_start"], small)
        self.assertEqual(second["verdict"]["device"]["actual"], 20 * MIB - small + second["forecast"]["admitted"]["device_overhead"])
        # A torch peak below the other holdings is an inconsistent reading: null, never a negative byte figure.
        self.stats.peak = MIB
        self._run(self._recorder())
        third = self.records[-1]
        self.assertEqual((third["verdict"]["device"]["status"], third["verdict"]["device"]["actual"]), (rr.NOT_JUDGED, None))
        self.assertIn("inconsistent ledger", third["verdict"]["device"]["note"])
        self.assertEqual(second["measured"]["others_host_start"], 0)
        self.assertEqual((first["run_id"], first["first_run_in_process"], second["run_id"], second["first_run_in_process"]), (1, True, 2, False))

    def test_a_concurrent_lease_makes_both_axes_not_judged(self) -> None:
        lease = self.rig.small.begin_model_use("ocr", None, owner="ocr")
        self.addCleanup(lease.release)
        self._run(self._recorder())
        (record,) = self.records
        self.assertEqual(record["measured"]["concurrent_keys"], ["ocr"])
        for axis in ("device", "host"):
            self.assertEqual(record["verdict"][axis]["status"], rr.NOT_JUDGED)
            self.assertIn("other leases in use", record["verdict"][axis]["note"])

    def test_an_unreadable_allocator_is_null_and_not_judged_never_a_broken_run(self) -> None:
        _pipeline, _encoder, error = self._run(self._recorder(stats=FakeStats(0, broken=True)))
        self.assertIsNone(error)
        (record,) = self.records
        self.assertIsNone(record["measured"]["device_torch_peak"])
        device = record["verdict"]["device"]
        self.assertEqual((device["status"], device["actual"]), (rr.NOT_JUDGED, None))
        self.assertIn("torch peak reset not readable", device["note"])

    def test_a_raising_sink_never_reaches_the_run(self) -> None:
        def broken(record: dict[str, Any]) -> None:
            raise BrokenPipeError("gone")

        recorder = RunRecorder(self.rig.manager, MemoryReportSink(method="inpaint.toy", emit=broken), owner="Toy", model="toy", device="cuda:0", pair=PAIR, request=RequestFacts.of(self.shape, steps=4, weight_format="f32", encoder_format=None, encoder_on_cpu=False, encoder_mode=None, lora=False), stats=self.stats, peaks=self.peaks, counter=self.counter, interval_s=0.001)
        with self.assertLogs(rr.log, "WARNING"):
            self._run(recorder)

    def test_finish_without_begin_and_a_second_finish_record_nothing(self) -> None:
        recorder = self._recorder()
        self.assertIsNone(recorder.finish(error=None, canceled=False))
        self._run(recorder)
        self.assertIsNone(recorder.finish(error=None, canceled=False))
        self.assertEqual(len(self.records), 1)

    def _pipeline_run(self, recorder: RunRecorder) -> Any:
        """A run of the pipeline alone (denoise, decode), sessions finished, end readings taken (the scope finishes the record)."""
        pipeline = self.rig.acquire(MAX_KEEP)
        recorder.begin(pipeline, None)
        for phase, component in (("denoise", "dit"), ("decode", "ae")):
            pipeline.run_phase(phase, self.rig.phase_fn(phase, component))
        pipeline.finish()
        recorder.end_measure()
        return pipeline

    def test_a_served_prompt_is_judged_on_the_panels_figure_with_its_resident_encoder(self) -> None:
        """A run that opens no encoder session but whose need counts the resident encoder: `forecast.admitted` equals the profiles answer's `run`, and the encoder's handle is not an "other" holding."""
        _pipeline, encoder, _error = self._run(self._recorder())
        need = EncoderNeed(encodes=False, resident=True)
        pipeline_request, encoder_request = HandleRequest("toy", {}, "f32"), HandleRequest("toy", {"pin": True}, "f32")
        shown = plan_pair(self.rig.manager, pipeline_request, encoder_request, self.shape, "cuda:0", MAX_KEEP, PAIR, encodes=need.encodes).to_wire()["run"]
        count = encoder_count(self.rig.manager, pipeline_request, encoder_request, self.shape, "cuda:0", MAX_KEEP, PAIR, need, key=encoder.key, opens_session=False, owner="Toy")
        self.assertIsNotNone(count.forecast)
        recorder = self._recorder(encoder=count)
        with RecordScope(MemoryReportSink(method="inpaint.toy", emit=self.records.append)) as scope:
            scope.attach(recorder)
            self._pipeline_run(recorder)
        record = self.records[-1]
        self.assertEqual(record["forecast"]["admitted"], shown)
        self.assertEqual((record["request"]["encoder_counted"], record["request"]["encodes"], record["encoder_key"]), (True, False, None))
        # The pinned encoder's bytes stay in RAM between runs: counted by the forecast, so never "other".
        self.assertGreater(sum(placement.host_bytes for placement in self.rig.manager.placements(encoder.key).values()), 0)
        self.assertEqual(record["measured"]["others_host_start"], 0)

    def test_an_answer_that_fails_after_the_run_is_one_failed_record(self) -> None:
        recorder = self._recorder()
        with self.assertRaisesRegex(ValueError, "bad size"), RecordScope(MemoryReportSink(method="inpaint.toy", emit=self.records.append), canceled=(Canceled,)) as scope:
            scope.attach(recorder)
            self._pipeline_run(recorder)
            self.assertEqual(self.records, [], "nothing is emitted before the answer exists")
            raise ValueError("bad size")
        (record,) = self.records
        self.assertEqual((record["outcome"], record["error"]), ("failed", "bad size"))
        self.assertEqual(record["verdict"]["device"]["note"], "the run failed for a reason other than memory")

    def test_a_scope_cancels_by_type_and_emits_nothing_without_a_begun_run(self) -> None:
        with RecordScope(MemoryReportSink(method="inpaint.toy", emit=self.records.append)) as scope:
            self.assertTrue(scope.attach(self._recorder()))
            with self.assertLogs(rr.log, "WARNING"):
                self.assertFalse(scope.attach(self._recorder()), "one record per request")
        self.assertEqual(self.records, [], "an admission refusal (no begin) writes no record")
        recorder = self._recorder()
        with self.assertRaises(Canceled), RecordScope(MemoryReportSink(method="inpaint.toy", emit=self.records.append), canceled=(Canceled,)) as scope:
            scope.attach(recorder)
            self._pipeline_run(recorder)
            raise Canceled("стоп")
        self.assertEqual(self.records[-1]["outcome"], "canceled")

    def test_two_interleaved_recorders_share_one_peak_counter_and_neither_is_judged_on_the_device(self) -> None:
        first, second = self._recorder(), self._recorder()
        one = self.rig.acquire(MAX_KEEP)
        first.begin(one, None)
        two = self.rig.acquire(MAX_KEEP, options={"pin": True})
        second.begin(two, None)
        self.assertEqual(self.stats.resets, 1, "the second run must not erase the first one's peak")
        for session in (two, one):
            session.finish()
        second.finish(error=None, canceled=False)
        first.finish(error=None, canceled=False)
        self.assertEqual(len(self.records), 2)
        for record in self.records:
            self.assertEqual(record["verdict"]["device"]["status"], rr.NOT_JUDGED)
            self.assertIn("another large run overlapped", record["verdict"]["device"]["note"])
        # Afterwards the device is free again: the next run resets and is judged.
        self._run(self._recorder())
        self.assertEqual(self.stats.resets, 2)
        self.assertNotIn("overlapped", self.records[-1]["verdict"]["device"]["note"])

    def test_a_lease_that_comes_and_goes_inside_the_run_is_seen(self) -> None:
        recorder = self._recorder()
        pipeline = self.rig.acquire(MAX_KEEP)
        recorder.begin(pipeline, None)
        lease = self.rig.small.begin_model_use("ocr", None, owner="ocr")
        threading.Event().wait(0.05)  # several sampler periods (`interval_s` 1 ms) with the lease in use
        lease.release()
        pipeline.finish()
        record = recorder.finish(error=None, canceled=False)
        assert record is not None
        self.assertIn("ocr", record["measured"]["concurrent_keys"])
        for axis in ("device", "host"):
            self.assertEqual(record["verdict"][axis]["status"], rr.NOT_JUDGED)

    def test_a_holding_that_loads_and_unloads_inside_the_run_moves_the_ledger(self) -> None:
        recorder = self._recorder()
        pipeline = self.rig.acquire(MAX_KEEP)
        recorder.begin(pipeline, None)
        self.rig.load_small("ocr", MIB)
        threading.Event().wait(0.05)  # several sampler periods with the holding resident
        self.rig.probes.small_bytes -= MIB
        self.rig.small.mark_unloaded("ocr")
        pipeline.finish()
        record = recorder.finish(error=None, canceled=False)
        assert record is not None
        self.assertEqual(record["measured"]["others_device_start"], record["measured"]["others_device_end"], "the start and end snapshots alone cannot see it")
        self.assertEqual(record["measured"]["concurrent_keys"], [])
        self.assertEqual(record["verdict"]["device"]["note"], "other holdings changed during the run")

    def test_onnx_device_bytes_are_never_subtracted_from_a_torch_peak(self) -> None:
        from ..residency.holdings import FootprintHint, Runtime

        lease = self.rig.small.begin_model_use("paddle", None, owner="paddle", hint=FootprintHint(device="cuda:0", device_bytes=4 * MIB, host_bytes=0, runtime=Runtime.ONNX))
        lease.mark_loaded(lambda: True)
        lease.release()
        self.rig.load_small("ocr", MIB)
        self._run(self._recorder())
        self.assertEqual(self.records[-1]["measured"]["others_device_start"], MIB)

    def test_a_host_run_device_has_no_device_axis(self) -> None:
        recorder = self._recorder(device="cpu")
        session = self.rig.manager.acquire("toy", {}, self.shape, device="cpu", format="f32", steps=MAX_KEEP)
        recorder.begin(session, None)
        for phase, component in (("denoise", "dit"), ("decode", "ae")):
            session.run_phase(phase, self.rig.phase_fn(phase, component))
        session.finish()
        record = recorder.finish(error=None, canceled=False)
        assert record is not None
        self.assertTrue(record["device"]["host_device"])
        self.assertEqual(record["verdict"]["device"]["status"], rr.NOT_APPLICABLE)
        self.assertIsNone(record["measured"]["device_torch_peak"])
        self.assertEqual(self.stats.resets, 0)
        self.assertEqual((record["request"]["encoder_counted"], record["encoder_key"]), (False, None))


if __name__ == "__main__":
    unittest.main()
