/*
File: crates/ms-local-ai/src/memory_report.rs

Purpose:
The Rust consumer of the backend's per-run memory record (protocol 31, `PROTOCOL.md` §5.10):
one `progress` frame per admitted large-model run whose header carries `memory_report` instead
of the progress counters. This file parses it into a typed mirror, renders the multi-line
memory-log entry and the one-line general-log summary, and writes both.

Key items:
- `MemoryReport` (+ section types, `Severity`, `VerdictStatus`, `Outcome`): the typed mirror of
  the record (`schema: 1`); every nullable field is an `Option`, unknown extra keys are ignored.
  Its two run forecasts are `large_models::RunForecast`, read by `parse_run_forecast` (the one
  Rust mirror of `paired.RunForecast.to_wire()`, shared with the `profiles` answer's `run`).
- `is_report_frame` / `from_progress_frame`: the one owner of the frame key `memory_report`.
- `render_entry`: the `memory-last.log` entry (header line, indented section lines, the raw
  record as compact JSON on the last line so a tool can re-parse it).
- `summary_line`: the one `last.log` line of a record whose worst axis is WARN or ERROR.
- `record`: parse -> `ms_log::memory_log::write_entry` -> `runtime_log` on WARN / ERROR; a
  malformed record is written raw with one WARN line.

Contracts:
- The backend owns the verdict and its thresholds (`runtime/large_models/run_report.py`); this
  file renders `verdict.*` as received and NEVER re-judges, recomputes a delta or a severity
  beyond taking the worse of the two axes.
- The pinned shape is `../fixtures/memory_report_v31_{ok,under,failed}.json` (the record, i.e.
  the value of the frame's `memory_report` key); the backend's producer must match it.
- Every text here is English log text, never UI: excluded from i18n by
  `dev-docs/i18n_exclusions.md` §F ("if the crate ... logs it, it is data and must stay a
  literal") and §D point 2 (logs stay language-independent and grep-able).
- `record` runs on the caller's thread (an engine worker inside `stream_call`); both logs hand
  the text to their writer threads, so it never blocks on file I/O.
*/

use crate::large_models::{LargeModelStep, RunForecast, format_gib, parse_run_forecast};
use ms_log::{memory_log, runtime_log};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use web_time::{SystemTime, UNIX_EPOCH};

/// The frame-header key that marks a memory-record frame (`PROTOCOL.md` §3.2).
const FRAME_KEY: &str = "memory_report";

/// The only record schema this consumer understands.
pub const SCHEMA: u64 = 1;

/// How loud a record (or one axis of it) is. Ordered: `None < Info < Warn < Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    None,
    Info,
    Warn,
    Error,
}

impl Severity {
    /// The upper-case tag the memory log prints (`[ERROR]`, `[WARN]`, `[INFO]`, `[NONE]`).
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// One axis' verdict status, as the backend decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictStatus {
    Ok,
    Under,
    Over,
    NotJudged,
    NotApplicable,
}

impl VerdictStatus {
    /// The wire id, printed verbatim in the log.
    #[must_use]
    pub fn wire_id(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Under => "under",
            Self::Over => "over",
            Self::NotJudged => "not_judged",
            Self::NotApplicable => "not_applicable",
        }
    }
}

/// How the run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    Failed,
    Canceled,
}

impl Outcome {
    /// The wire id, printed verbatim in the log.
    #[must_use]
    pub fn wire_id(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }
}

/// A `{vram, ram}` step pair (wire ids of `runtime/large_models/tiers.py`, kept as strings: this
/// consumer only prints them).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StepPair {
    pub vram: String,
    pub ram: String,
}

/// The memory failure that ended a `failed` run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Failure {
    /// `degrade.FailureKind` wire id (`device_oom`, `device_short`, `host_short`, `sysmem_spill`).
    pub kind: String,
    /// The steps in force when it failed.
    pub step: StepPair,
    pub phase: Option<String>,
    pub deficit_bytes: Option<u64>,
}

/// The device the run used.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceInfo {
    pub name: String,
    /// The torch device string (`cuda:0`, `cpu`).
    pub label: String,
    pub gcn_arch: Option<String>,
    pub capability: Option<String>,
    pub total_bytes: Option<u64>,
    /// The run device is the host (no device axis).
    pub host_device: bool,
}

/// The torch build (a subset of the health snapshot's `torch` object).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TorchInfo {
    pub flavour: String,
    pub version: String,
    pub hip_version: Option<String>,
    pub cuda_version: Option<String>,
}

/// The cost tables the forecast was computed with.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TablesInfo {
    pub device_class: String,
    pub calibrated: bool,
    pub source: String,
}

/// The request shape and the switches that change the forecast.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RequestInfo {
    pub width: u32,
    pub height: u32,
    /// `[w, h]` of every reference image (FLUX.3 klein: the region first).
    pub references: Vec<[u32; 2]>,
    pub prompt_tokens: Option<u64>,
    /// Denoise steps.
    pub steps: u32,
    pub weight_format: String,
    pub encoder_format: Option<String>,
    pub encoder_on_cpu: bool,
    pub encoder_mode: Option<String>,
    pub lora: bool,
    pub encoder_counted: bool,
    pub encodes: bool,
    pub whole_region: Option<bool>,
}

/// The steps requested, admitted and in force at the end, per handle.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StepsInfo {
    pub requested: StepPair,
    pub pipeline_admitted: StepPair,
    pub pipeline_effective: StepPair,
    pub encoder_admitted: Option<StepPair>,
    pub encoder_effective: Option<StepPair>,
}

/// The forecasts the run was judged against. Both are `paired.RunForecast.to_wire()` objects,
/// read by the one parser of that shape (`large_models::parse_run_forecast`), so the record
/// and the `profiles` answer cannot disagree on it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ForecastInfo {
    /// The figure the user was shown and the verdict's reference.
    #[serde(deserialize_with = "admitted_run")]
    pub admitted: RunForecast,
    /// The plans in force at the end (after any degrade).
    #[serde(default, deserialize_with = "final_run")]
    pub r#final: Option<RunForecast>,
    pub guarded_device_peak: Option<u64>,
    pub relaxed: bool,
}

/// `forecast.admitted` through [`parse_run_forecast`] (its `Malformed` becomes a serde error).
fn admitted_run<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RunForecast, D::Error> {
    let value = Value::deserialize(deserializer)?;
    parse_run_forecast(&value, "forecast.admitted").map_err(serde::de::Error::custom)
}

/// `forecast.final` through [`parse_run_forecast`]; `null` (or absent, `serde(default)`) is `None`.
fn final_run<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<RunForecast>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    parse_run_forecast(&value, "forecast.final").map(Some).map_err(serde::de::Error::custom)
}

/// What the backend measured. Every byte figure is `None` where it could not be measured.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MeasuredInfo {
    pub device_torch_before: Option<u64>,
    pub device_torch_peak: Option<u64>,
    pub device_used_before: Option<u64>,
    pub device_used_peak: Option<u64>,
    pub others_device_start: Option<u64>,
    pub others_device_end: Option<u64>,
    pub device_overhead_assumed: Option<u64>,
    pub host_rss_before: Option<u64>,
    pub host_rss_peak: Option<u64>,
    pub host_rss_end: Option<u64>,
    pub others_host_start: Option<u64>,
    pub others_host_end: Option<u64>,
    pub samples: u64,
    pub sample_interval_s: f64,
    /// Other leases in use at the run's start or end (a non-empty list makes an axis
    /// `not_judged`).
    pub concurrent_keys: Vec<String>,
}

/// One degrade rung the run took.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Rung {
    /// `degrade.RungKind` wire id.
    pub kind: String,
    /// The steps in force when the failure hit.
    pub step: StepPair,
    pub failure_kind: String,
    pub deficit_bytes: Option<u64>,
    pub steps_after: Option<StepPair>,
}

/// The run's degrade history.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DegradeInfo {
    pub degraded: bool,
    pub reason: Option<String>,
    pub retries: u32,
    pub admission_degrade: Option<String>,
    pub rungs: Vec<Rung>,
    pub floor_recorded: bool,
    pub hints: Vec<String>,
}

/// One axis' verdict. `delta` is `actual - forecast` (signed), as the backend computed it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Verdict {
    pub status: VerdictStatus,
    pub severity: Severity,
    pub forecast: Option<u64>,
    pub actual: Option<u64>,
    pub delta: Option<i64>,
    pub note: String,
}

/// Both axes' verdicts.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Verdicts {
    pub device: Verdict,
    pub host: Verdict,
}

/// The typed mirror of one memory record (`schema: 1`). Unknown extra keys are tolerated;
/// a missing non-nullable field or an unknown enum id makes the record malformed.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MemoryReport {
    pub schema: u64,
    /// Unix seconds at the end of the run.
    pub ts: f64,
    /// Process-local run counter of the backend.
    pub run_id: u64,
    pub first_run_in_process: bool,
    pub method: String,
    /// The model's display name (`FLUX.3 klein`).
    pub owner: String,
    pub model: String,
    pub pipeline_key: String,
    pub encoder_key: Option<String>,
    pub outcome: Outcome,
    pub error: Option<String>,
    pub failure: Option<Failure>,
    pub device: DeviceInfo,
    pub torch: TorchInfo,
    pub platform: String,
    pub tables: TablesInfo,
    pub request: RequestInfo,
    pub steps: StepsInfo,
    pub forecast: ForecastInfo,
    pub measured: MeasuredInfo,
    pub degrade: DegradeInfo,
    pub verdict: Verdicts,
    /// The record exactly as received, compact JSON on one line (unknown keys included). Not
    /// a wire field: filled by [`from_progress_frame`].
    #[serde(skip)]
    pub raw: String,
}

impl MemoryReport {
    /// The worse of the two axes' severities: the record's severity.
    #[must_use]
    pub fn severity(&self) -> Severity {
        self.verdict.device.severity.max(self.verdict.host.severity)
    }
}

/// Why a memory-record frame could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryReportError {
    /// The record carries a `schema` other than [`SCHEMA`] (or none).
    #[error("unsupported memory record schema {} (expected {SCHEMA})", found.map_or_else(|| "missing".to_string(), |schema| schema.to_string()))]
    UnsupportedSchema { found: Option<u64> },
    /// The record does not match the schema-1 shape (missing field, wrong type, unknown id).
    #[error("malformed memory record: {0}")]
    Malformed(String),
}

/// True when `header` is a memory-record frame (carries `memory_report`), which must never be
/// read as a progress frame.
#[must_use]
pub fn is_report_frame(header: &Value) -> bool {
    header.get(FRAME_KEY).is_some()
}

/// Parses the memory record of a progress-frame header.
///
/// Returns `None` when `header` is not a memory-record frame, else the parsed record or the
/// reason it is unreadable.
///
/// # Errors
/// (inside the `Some`) `UnsupportedSchema` for a `schema` other than 1, `Malformed` for any
/// other shape mismatch.
#[must_use]
pub fn from_progress_frame(header: &Value) -> Option<Result<MemoryReport, MemoryReportError>> {
    let record = header.get(FRAME_KEY)?;
    Some(parse_record(record))
}

/// Parses one record value (the frame's `memory_report`).
fn parse_record(record: &Value) -> Result<MemoryReport, MemoryReportError> {
    let schema = record.get("schema").and_then(Value::as_u64);
    if schema != Some(SCHEMA) {
        return Err(MemoryReportError::UnsupportedSchema { found: schema });
    }
    let mut report = MemoryReport::deserialize(record).map_err(|err| MemoryReportError::Malformed(err.to_string()))?;
    // `Value`'s Display is its compact JSON serialization and cannot fail.
    report.raw = record.to_string();
    Ok(report)
}

// ---------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------

/// `"<x.y> GiB"`, or `n/a` for an unmeasured figure.
fn gib(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "n/a".to_string(), |bytes| format!("{} GiB", format_gib(bytes)))
}

/// A signed difference in GiB with an explicit sign (`+1.3 GiB`, `-0.4 GiB`).
fn signed_gib(delta: i64) -> String {
    let sign = if delta < 0 { '-' } else { '+' };
    format!("{sign}{} GiB", format_gib(delta.unsigned_abs()))
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn opt_str(value: Option<&str>) -> &str {
    value.unwrap_or("none")
}

fn pair(step: &StepPair) -> String {
    format!("{}/{}", step.vram, step.ram)
}

fn opt_pair(step: Option<&StepPair>) -> String {
    step.map_or_else(|| "none".to_string(), pair)
}

/// `"<axis> <status>: forecast X, actual Y (±Z)"` for the header line.
fn axis_head(axis: &str, verdict: &Verdict) -> String {
    let delta = verdict.delta.map_or_else(String::new, |delta| format!(" ({})", signed_gib(delta)));
    format!("{axis} {}: forecast {}, actual {}{delta}", verdict.status.wire_id(), gib(verdict.forecast), gib(verdict.actual))
}

fn figures_line(figures: &RunForecast) -> String {
    format!(
        "device {} (peak {}, overhead {}), host {} (baseline {}), calibrated {}, device calibrated {}, encoder counted {}, encodes {}, steps {}/{}, time load cold {:.1} s, warm {:.1} s, per step {:.2} s, total {:.1} s",
        gib(Some(figures.device_peak)),
        figures.peak_phase,
        gib(Some(figures.device_overhead)),
        gib(Some(figures.host_peak)),
        gib(Some(figures.host_baseline)),
        yes_no(figures.calibrated),
        yes_no(figures.device_calibrated),
        yes_no(figures.encoder_counted),
        yes_no(figures.encodes),
        opt_str(figures.vram.map(LargeModelStep::wire)),
        opt_str(figures.ram.map(LargeModelStep::wire)),
        figures.load_cold_s,
        figures.load_warm_s,
        figures.per_step_s,
        figures.total_s,
    )
}

fn verdict_line(verdict: &Verdict) -> String {
    let delta = verdict.delta.map_or_else(|| "n/a".to_string(), signed_gib);
    format!(
        "{} / {}, forecast {}, actual {}, delta {delta}, note: {}",
        verdict.status.wire_id(),
        verdict.severity.tag(),
        gib(verdict.forecast),
        gib(verdict.actual),
        verdict.note
    )
}

/// The `memory-last.log` entry of one record: a header line
/// `[ts] [SEVERITY] <owner> <model> <format> <WxH> <steps> steps | device ... | host ...`,
/// one indented `key: value` line per section, then the raw record as compact JSON on the last
/// line. Deterministic for a given record (no clock read).
#[must_use]
pub fn render_entry(report: &MemoryReport) -> String {
    let mut lines: Vec<String> = Vec::new();
    let request = &report.request;
    lines.push(format!(
        "[{:.3}] [{}] {} {} {} {}x{} {} steps | {} | {}",
        report.ts,
        report.severity().tag(),
        report.owner,
        report.model,
        request.weight_format,
        request.width,
        request.height,
        request.steps,
        axis_head("device", &report.verdict.device),
        axis_head("host", &report.verdict.host),
    ));
    lines.push(format!(
        "  run: id {}, method {}, outcome {}, first in process {}",
        report.run_id,
        report.method,
        report.outcome.wire_id(),
        yes_no(report.first_run_in_process)
    ));
    lines.push(format!("  keys: pipeline {}, encoder {}", report.pipeline_key, opt_str(report.encoder_key.as_deref())));
    if let Some(error) = &report.error {
        lines.push(format!("  error: {error}"));
    }
    if let Some(failure) = &report.failure {
        lines.push(format!(
            "  failure: {} at {} in {}, deficit {}",
            failure.kind,
            pair(&failure.step),
            opt_str(failure.phase.as_deref()),
            gib(failure.deficit_bytes)
        ));
    }
    let device = &report.device;
    lines.push(format!(
        "  device: {} ({}, arch {}, capability {}), total {}, host device {}",
        device.name,
        device.label,
        opt_str(device.gcn_arch.as_deref()),
        opt_str(device.capability.as_deref()),
        gib(device.total_bytes),
        yes_no(device.host_device)
    ));
    let torch = &report.torch;
    lines.push(format!(
        "  torch: {} {}, hip {}, cuda {}, platform {}",
        torch.flavour,
        torch.version,
        opt_str(torch.hip_version.as_deref()),
        opt_str(torch.cuda_version.as_deref()),
        report.platform
    ));
    let tables = &report.tables;
    lines.push(format!("  tables: {}, calibrated {}, source {}", tables.device_class, yes_no(tables.calibrated), tables.source));
    let references = if request.references.is_empty() {
        "none".to_string()
    } else {
        request.references.iter().map(|[width, height]| format!("{width}x{height}")).collect::<Vec<_>>().join(", ")
    };
    lines.push(format!(
        "  request: {}x{}, references [{references}], prompt tokens {}, steps {}, format {}, encoder format {}, encoder mode {}, encoder on cpu {}, lora {}, encoder counted {}, encodes {}, whole region {}",
        request.width,
        request.height,
        request.prompt_tokens.map_or_else(|| "n/a".to_string(), |tokens| tokens.to_string()),
        request.steps,
        request.weight_format,
        opt_str(request.encoder_format.as_deref()),
        opt_str(request.encoder_mode.as_deref()),
        yes_no(request.encoder_on_cpu),
        yes_no(request.lora),
        yes_no(request.encoder_counted),
        yes_no(request.encodes),
        request.whole_region.map_or("n/a", yes_no)
    ));
    let steps = &report.steps;
    lines.push(format!(
        "  steps: requested {}, pipeline admitted {}, effective {}, encoder admitted {}, effective {}",
        pair(&steps.requested),
        pair(&steps.pipeline_admitted),
        pair(&steps.pipeline_effective),
        opt_pair(steps.encoder_admitted.as_ref()),
        opt_pair(steps.encoder_effective.as_ref())
    ));
    let forecast = &report.forecast;
    lines.push(format!("  forecast admitted: {}", figures_line(&forecast.admitted)));
    let final_line = forecast.r#final.as_ref().map_or_else(|| "none".to_string(), figures_line);
    lines.push(format!("  forecast final: {final_line}"));
    lines.push(format!("  forecast guard: guarded device peak {}, relaxed {}", gib(forecast.guarded_device_peak), yes_no(forecast.relaxed)));
    let measured = &report.measured;
    lines.push(format!(
        "  measured device: torch before {}, torch peak {}, used before {}, used peak {}, others start {}, others end {}, overhead assumed {}",
        gib(measured.device_torch_before),
        gib(measured.device_torch_peak),
        gib(measured.device_used_before),
        gib(measured.device_used_peak),
        gib(measured.others_device_start),
        gib(measured.others_device_end),
        gib(measured.device_overhead_assumed)
    ));
    lines.push(format!(
        "  measured host: rss before {}, rss peak {}, rss end {}, others start {}, others end {}",
        gib(measured.host_rss_before),
        gib(measured.host_rss_peak),
        gib(measured.host_rss_end),
        gib(measured.others_host_start),
        gib(measured.others_host_end)
    ));
    let concurrent = if measured.concurrent_keys.is_empty() { "none".to_string() } else { measured.concurrent_keys.join(", ") };
    lines.push(format!("  sampler: {} samples every {:.3} s, concurrent {concurrent}", measured.samples, measured.sample_interval_s));
    let degrade = &report.degrade;
    lines.push(format!(
        "  degrade: degraded {}, reason {}, retries {}, admission degrade {}, floor recorded {}, hints {}",
        yes_no(degrade.degraded),
        opt_str(degrade.reason.as_deref()),
        degrade.retries,
        opt_str(degrade.admission_degrade.as_deref()),
        yes_no(degrade.floor_recorded),
        if degrade.hints.is_empty() { "none".to_string() } else { degrade.hints.join(", ") }
    ));
    for (index, rung) in degrade.rungs.iter().enumerate() {
        lines.push(format!(
            "  rung {}: {} at {}, {}, deficit {}, then {}",
            index + 1,
            rung.kind,
            pair(&rung.step),
            rung.failure_kind,
            gib(rung.deficit_bytes),
            opt_pair(rung.steps_after.as_ref())
        ));
    }
    lines.push(format!("  verdict device: {}", verdict_line(&report.verdict.device)));
    lines.push(format!("  verdict host: {}", verdict_line(&report.verdict.host)));
    lines.push(report.raw.clone());
    lines.join("\n")
}

/// `"<axis>: <status> by X GiB"` (or `(<note>)` when there is no delta) for the summary.
fn axis_summary(axis: &str, verdict: &Verdict) -> String {
    match verdict.delta {
        Some(delta) => format!("{axis}: {} by {} GiB", verdict.status.wire_id(), format_gib(delta.unsigned_abs())),
        None if verdict.note.is_empty() => format!("{axis}: {}", verdict.status.wire_id()),
        None => format!("{axis}: {} ({})", verdict.status.wire_id(), verdict.note),
    }
}

/// The one `last.log` line of a record whose worse axis is WARN or ERROR, with that severity:
/// `memory forecast missed (<owner>, device: under by 1.3 GiB) — see memory-last.log`, naming
/// every axis at WARN or above. `None` for a record below WARN (nothing goes to `last.log`).
#[must_use]
pub fn summary_line(report: &MemoryReport) -> Option<(Severity, String)> {
    let severity = report.severity();
    if severity < Severity::Warn {
        return None;
    }
    let axes: Vec<String> = [("device", &report.verdict.device), ("host", &report.verdict.host)]
        .into_iter()
        .filter(|(_, verdict)| verdict.severity >= Severity::Warn)
        .map(|(axis, verdict)| axis_summary(axis, verdict))
        .collect();
    Some((severity, format!("memory forecast missed ({}, {}) — see memory-last.log", report.owner, axes.join(", "))))
}

/// What [`record`] writes: the memory-log entry and the optional general-log line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordOutput {
    entry: String,
    general: Option<(Severity, String)>,
}

/// The pure half of [`record`]. `now_unix_s` stamps only a malformed record's entry (a parsed
/// one carries its own `ts`).
fn record_output(method: &str, header: &Value, now_unix_s: f64) -> Option<RecordOutput> {
    match from_progress_frame(header)? {
        Ok(report) => Some(RecordOutput { entry: render_entry(&report), general: summary_line(&report) }),
        Err(err) => {
            // The raw record is still worth keeping: the backend measured something.
            let raw = header.get(FRAME_KEY).map(Value::to_string).unwrap_or_default();
            Some(RecordOutput {
                entry: format!("[{now_unix_s:.3}] [WARN] unreadable memory record from {method}: {err}\n{raw}"),
                general: Some((Severity::Warn, format!("memory record from {method} is unreadable ({err}) — raw record in memory-last.log"))),
            })
        }
    }
}

/// Consumes one memory-record frame of `method`'s streaming call: writes the rendered entry to
/// `memory-last.log` and, when the record's worse axis is WARN or ERROR, one line at that level
/// to `last.log`. A malformed record goes to the memory log raw, with one WARN line naming the
/// defect. A header that is not a memory-record frame is ignored.
///
/// Runs on the caller's (worker) thread; both logs are best effort and never block on I/O.
pub fn record(method: &str, header: &Value) {
    let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs_f64(),
        // A clock before the epoch only mis-stamps a malformed record's entry.
        Err(_) => 0.0,
    };
    let Some(output) = record_output(method, header, now) else {
        return;
    };
    memory_log::write_entry(&output.entry);
    match output.general {
        Some((Severity::Error, line)) => runtime_log::log_error(line),
        Some((Severity::Warn, line)) => runtime_log::log_warn(line),
        Some((Severity::None | Severity::Info, _)) | None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OK: &str = include_str!("../fixtures/memory_report_v31_ok.json");
    const UNDER: &str = include_str!("../fixtures/memory_report_v31_under.json");
    const FAILED: &str = include_str!("../fixtures/memory_report_v31_failed.json");

    fn record_value(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|err| panic!("fixture: {err}"))
    }

    fn frame(record: Value) -> Value {
        json!({ "memory_report": record })
    }

    fn parse(text: &str) -> MemoryReport {
        match from_progress_frame(&frame(record_value(text))) {
            Some(Ok(report)) => report,
            other => panic!("expected a parsed record, got {other:?}"),
        }
    }

    #[test]
    fn a_progress_frame_is_not_a_report_frame() {
        let progress = json!({ "phase": "generate", "step": 1, "total": 4 });
        assert!(!is_report_frame(&progress));
        assert_eq!(from_progress_frame(&progress), None);
        assert_eq!(record_output("inpaint.flux3_klein", &progress, 1.0), None);
        assert!(is_report_frame(&frame(record_value(OK))));
    }

    #[test]
    fn the_three_fixtures_parse_completely() {
        let ok = parse(OK);
        assert_eq!(ok.outcome, Outcome::Ok);
        assert_eq!(ok.owner, "FLUX.3 klein");
        assert_eq!(ok.device.gcn_arch.as_deref(), Some("gfx1201"));
        assert_eq!(ok.request.references, vec![[768, 768]]);
        assert_eq!(ok.forecast.admitted.device_peak, 13_421_772_800);
        assert_eq!(ok.severity(), Severity::Info);
        let under = parse(UNDER);
        assert_eq!(under.verdict.device.status, VerdictStatus::Under);
        assert_eq!(under.severity(), Severity::Error);
        let failed = parse(FAILED);
        assert_eq!(failed.outcome, Outcome::Failed);
        assert_eq!(failed.failure.as_ref().map(|failure| failure.kind.as_str()), Some("device_oom"));
        assert_eq!(failed.degrade.rungs.len(), 2);
        assert_eq!(failed.verdict.device.actual, None);
        assert_eq!(failed.verdict.host.status, VerdictStatus::NotJudged);
    }

    #[test]
    fn the_ok_entry_is_pinned() {
        let report = parse(OK);
        let entry = render_entry(&report);
        let expected = [
            "[1793712345.120] [INFO] FLUX.3 klein flux3_klein bf16 768x768 4 steps | device ok: forecast 12.5 GiB, actual 12.1 GiB (-0.4 GiB) | host ok: forecast 21.0 GiB, actual 20.0 GiB (-1.0 GiB)",
            "  run: id 1, method inpaint.flux3_klein, outcome ok, first in process yes",
            "  keys: pipeline flux3_klein:bf16|cuda:0|auto|float32|/models/flux3_klein, encoder flux3_klein_text_encoder:bf16|cuda:0|text|/models/flux3_klein|host_pin=encoder",
            "  device: AMD Radeon AI PRO R9700 (cuda:0, arch gfx1201, capability 12.0), total 31.9 GiB, host device no",
            "  torch: rocm 2.13.0+rocm10.1.0, hip 10.1.0, cuda none, platform Linux-7.0.0-38-generic-x86_64-with-glibc2.42",
            "  tables: rocm_gfx1201, calibrated yes, source fitted by tools/large_model_calibration fit from 2 report(s) (fibo2, qwen), AMD Radeon AI PRO R9700, torch 2.13.0+rocm10.1.0",
            "  request: 768x768, references [768x768], prompt tokens 41, steps 4, format bf16, encoder format bf16, encoder mode text, encoder on cpu yes, lora no, encoder counted yes, encodes yes, whole region no",
            "  steps: requested auto/auto, pipeline admitted phase/keep, effective phase/keep, encoder admitted min/keep, effective min/keep",
            "  forecast admitted: device 12.5 GiB (peak denoise, overhead 0.6 GiB), host 21.0 GiB (baseline 3.1 GiB), calibrated yes, device calibrated yes, encoder counted yes, encodes yes, steps phase/keep, time load cold 44.6 s, warm 6.2 s, per step 1.35 s, total 54.1 s",
            "  forecast final: device 12.5 GiB (peak denoise, overhead 0.6 GiB), host 21.0 GiB (baseline 3.1 GiB), calibrated yes, device calibrated yes, encoder counted yes, encodes yes, steps phase/keep, time load cold 44.6 s, warm 6.2 s, per step 1.35 s, total 54.1 s",
            "  forecast guard: guarded device peak 12.9 GiB, relaxed no",
            "  measured device: torch before 0.0 GiB, torch peak 11.5 GiB, used before 1.0 GiB, used peak 13.0 GiB, others start 0.0 GiB, others end 0.0 GiB, overhead assumed 0.6 GiB",
            "  measured host: rss before 3.0 GiB, rss peak 20.0 GiB, rss end 19.0 GiB, others start 0.0 GiB, others end 0.0 GiB",
            "  sampler: 1082 samples every 0.050 s, concurrent none",
            "  degrade: degraded no, reason none, retries 0, admission degrade none, floor recorded no, hints none",
            "  verdict device: ok / INFO, forecast 12.5 GiB, actual 12.1 GiB, delta -0.4 GiB, note: within tolerance",
            "  verdict host: ok / INFO, forecast 21.0 GiB, actual 20.0 GiB, delta -1.0 GiB, note: within tolerance",
        ];
        let lines: Vec<&str> = entry.lines().collect();
        assert_eq!(lines.len(), expected.len() + 1, "{entry}");
        for (line, want) in lines.iter().zip(expected) {
            assert_eq!(*line, want);
        }
        // The last line is the record itself, re-parseable to the same value.
        let raw = lines.last().copied().unwrap_or_default();
        assert_eq!(serde_json::from_str::<Value>(raw).ok(), Some(record_value(OK)));
        assert!(!entry.ends_with('\n'), "the writer adds the one trailing newline");
        assert_eq!(render_entry(&report), entry, "rendering is deterministic");
    }

    #[test]
    fn the_under_and_failed_entries_pin_their_headers_and_sections() {
        let under = render_entry(&parse(UNDER));
        assert_eq!(
            under.lines().next(),
            Some("[1793712611.874] [ERROR] FLUX.3 klein flux3_klein q8_0 1024x1024 4 steps | device under: forecast 10.0 GiB, actual 11.6 GiB (+1.6 GiB) | host ok: forecast 18.0 GiB, actual 17.5 GiB (-0.5 GiB)")
        );
        assert!(under.contains("\n  request: 1024x1024, references [1024x1024, 896x1152], prompt tokens 57,"), "{under}");
        assert!(under.contains("\n  verdict device: under / ERROR, forecast 10.0 GiB, actual 11.6 GiB, delta +1.6 GiB, note: actual exceeds the forecast by more than 256 MiB\n"), "{under}");

        let failed = render_entry(&parse(FAILED));
        assert_eq!(
            failed.lines().next(),
            Some("[1793712902.403] [ERROR] FLUX.3 klein flux3_klein bf16 1536x1024 4 steps | device under: forecast 26.0 GiB, actual n/a | host not_judged: forecast 12.0 GiB, actual n/a")
        );
        for want in [
            "\n  run: id 3, method inpaint.flux3_klein, outcome failed, first in process no\n",
            "\n  error: HIP out of memory. Tried to allocate 1.25 GiB. GPU 0 has a total capacity of 31.86 GiB of which 1.02 GiB is free.\n",
            "\n  failure: device_oom at phase/keep in denoise, deficit 1.2 GiB\n",
            "\n  steps: requested max/keep, pipeline admitted max/keep, effective phase/keep, encoder admitted min/keep, effective min/keep\n",
            "\n  degrade: degraded yes, reason device_oom, retries 2, admission degrade none, floor recorded yes, hints vram_step_lower\n",
            "\n  rung 1: tighter_device at max/keep, device_oom, deficit 0.9 GiB, then max/keep\n",
            "\n  rung 2: next_vram_step at max/keep, device_oom, deficit 1.0 GiB, then phase/keep\n",
            "\n  verdict device: under / ERROR, forecast 26.0 GiB, actual n/a, delta n/a, note: device_oom at phase/keep in denoise after 2 retries\n",
        ] {
            assert!(failed.contains(want), "missing {want:?} in\n{failed}");
        }
    }

    #[test]
    fn severity_routes_to_the_general_log() {
        assert_eq!(summary_line(&parse(OK)), None, "an ok record writes nothing to last.log");

        let under = parse(UNDER);
        assert_eq!(
            summary_line(&under),
            Some((Severity::Error, "memory forecast missed (FLUX.3 klein, device: under by 1.6 GiB) — see memory-last.log".to_string()))
        );
        let failed = parse(FAILED);
        assert_eq!(
            summary_line(&failed),
            Some((Severity::Error, "memory forecast missed (FLUX.3 klein, device: under (device_oom at phase/keep in denoise after 2 retries)) — see memory-last.log".to_string()))
        );

        // A WARN record (the backend downgraded the miss) is a WARN line naming both axes at
        // WARN or above; the consumer takes the backend's severity as is.
        let mut warn = record_value(UNDER);
        warn["verdict"]["device"]["severity"] = json!("warn");
        warn["verdict"]["host"] = json!({ "status": "over", "severity": "warn", "forecast": 19_327_352_832_u64, "actual": 12_884_901_888_u64, "delta": -6_442_450_944_i64, "note": "first run in process" });
        let output = record_output("inpaint.flux3_klein", &frame(warn), 1.0).unwrap_or_else(|| panic!("a report frame"));
        assert_eq!(
            output.general,
            Some((Severity::Warn, "memory forecast missed (FLUX.3 klein, device: under by 1.6 GiB, host: over by 6.0 GiB) — see memory-last.log".to_string()))
        );
        assert!(output.entry.starts_with("[1793712611.874] [WARN] "), "{}", output.entry);

        let ok = record_output("inpaint.flux3_klein", &frame(record_value(OK)), 1.0).unwrap_or_else(|| panic!("a report frame"));
        assert_eq!(ok.general, None);
        assert_eq!(ok.entry, render_entry(&parse(OK)));
    }

    #[test]
    fn unknown_extra_keys_are_tolerated_and_kept_in_the_raw_line() {
        let mut record = record_value(OK);
        record["future_section"] = json!({ "anything": [1, 2] });
        record["measured"]["extra_probe"] = json!(7);
        let report = match from_progress_frame(&frame(record.clone())) {
            Some(Ok(report)) => report,
            other => panic!("{other:?}"),
        };
        assert!(render_entry(&report).ends_with(&record.to_string()));
    }

    #[test]
    fn a_malformed_record_is_dumped_raw_with_one_warn_line() {
        let mut missing = record_value(OK);
        if let Some(object) = missing.as_object_mut() {
            object.remove("verdict");
        }
        let output = record_output("inpaint.flux3_klein", &frame(missing.clone()), 1_793_712_999.5).unwrap_or_else(|| panic!("a report frame"));
        let (head, raw) = output.entry.split_once('\n').unwrap_or_else(|| panic!("two lines: {}", output.entry));
        assert!(head.starts_with("[1793712999.500] [WARN] unreadable memory record from inpaint.flux3_klein: malformed memory record: missing field `verdict`"), "{head}");
        assert_eq!(raw, missing.to_string());
        let (severity, line) = output.general.unwrap_or_else(|| panic!("a WARN line"));
        assert_eq!(severity, Severity::Warn);
        assert!(line.starts_with("memory record from inpaint.flux3_klein is unreadable (malformed memory record: missing field `verdict`"), "{line}");

        let mut bad_enum = record_value(OK);
        bad_enum["verdict"]["device"]["status"] = json!("sideways");
        assert!(matches!(from_progress_frame(&frame(bad_enum)), Some(Err(MemoryReportError::Malformed(_)))));

        // The run forecasts go through `large_models::parse_run_forecast`: its strictness and
        // field path reach the record's error; a `null` final forecast is none.
        let mut bad_run = record_value(OK);
        bad_run["forecast"]["admitted"]["vram"] = json!("turbo");
        match from_progress_frame(&frame(bad_run)) {
            Some(Err(MemoryReportError::Malformed(message))) => assert!(message.contains("forecast.admitted.vram"), "{message}"),
            other => panic!("expected Malformed, got {other:?}"),
        }
        let mut no_final = record_value(OK);
        no_final["forecast"]["final"] = Value::Null;
        assert_eq!(from_progress_frame(&frame(no_final)).and_then(Result::ok).map(|report| report.forecast.r#final), Some(None));

        let mut wrong_schema = record_value(OK);
        wrong_schema["schema"] = json!(2);
        assert_eq!(from_progress_frame(&frame(wrong_schema)), Some(Err(MemoryReportError::UnsupportedSchema { found: Some(2) })));
        assert_eq!(from_progress_frame(&frame(json!("not an object"))), Some(Err(MemoryReportError::UnsupportedSchema { found: None })));
        let output = record_output("inpaint.flux3_klein", &frame(json!(null)), 0.0).unwrap_or_else(|| panic!("a report frame"));
        assert_eq!(output.entry, "[0.000] [WARN] unreadable memory record from inpaint.flux3_klein: unsupported memory record schema missing (expected 1)\nnull");
    }
}
