/*
File: crates/ms-backend-ipc/src/remote_log.rs

Purpose:
The client half of backend-log forwarding (`PROTOCOL.md` §7 (`log` payload)): the typed [`RemoteLogLine`] a
`log` event carries, its parser, and the two process-global seeds the `hello` handshake reads —
the per-launch id of the backend THIS process spawned ([`set_own_backend_launch_id`]) and the
sink the forwarded records are delivered to ([`set_remote_log_sink`]).

The sink is a [`RemoteLogBuffer`], a bounded drop-oldest queue: the reader thread pushes into it
and never waits for the consumer, the supervisor's process worker drains it on its tick. A
logging storm therefore costs a bounded amount of app memory plus a reported drop count, never
unbounded growth and never a stalled reader. The reader also skips a `replay` record this
process already delivered (a reconnect replays the backend's startup ring), so `last.log` does
not gain the same lines again on every reconnect.

Why the globals live here rather than on `BackendClient`:
`establish()` re-runs the handshake on every (re)connect from inside `call()`, where there is no
caller to thread state from; the supervisors' decision ("we do have a sink", "our own backend's
launch id is X") must therefore be process-wide, exactly like `client::set_studio_version` and
`transport::seed_isolated_backend_socket_name`. Reading them belongs to this module so the
handshake builder stays a pure `protocol` function.

Contract (owner: `modules/ai_backend/ipc/PROTOCOL.md`; the Python half mirrors it):
- The client `hello` carries `log_forward: {launch_id: string|null, min_level: "info"|"warning"|
  "error"}` ONLY when a sink is installed; the server answers `log_forward: "on"|"own"|"off"`
  (`own` = the launch id is the backend's own, so its stderr already reaches us).
- A forwarded record is `event{id: 0, topic: "log"}` with `ts_unix_s` (number), `level`, `logger`,
  `message`, optional `exc_text`, `thread`, `replay` (bool) and `dropped` (int). A `dropped` frame
  reports records lost since the previous frame and may carry no record fields at all.
- Such frames go to the sink only, never to general topic subscribers, and a malformed one is
  dropped (the client logs one warning per connection; see `client::route_log_event`).
*/

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::protocol;

/// One log record the Python backend forwarded over the `log` event topic.
///
/// Produced by [`parse_log_event`] and delivered through the process-wide sink installed with
/// [`set_remote_log_sink`]. A frame that only reports lost records has an empty `level`,
/// `logger` and `message` and a non-zero [`dropped`](Self::dropped); a frame may carry both.
/// The client's own bounded buffer reports the records it had to drop through the same shape
/// (one synthetic frame produced by [`RemoteLogBuffer::drain`]).
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteLogLine {
    /// The record's creation time in Unix seconds (fractional). `0.0` on a frame that
    /// carried no timestamp (a dropped-records frame).
    pub ts_unix_s: f64,
    /// The Python logging level name exactly as sent (`INFO`, `WARNING`, `ERROR`, …); empty on
    /// a frame that carries no record.
    pub level: String,
    /// The Python logger name (`modules.ai_backend.ipc.dispatcher`); empty on a frame that
    /// carries no record.
    pub logger: String,
    /// The formatted message, already truncated by the backend; empty on a frame that carries
    /// no record.
    pub message: String,
    /// The formatted exception traceback, when the record was emitted by `log.exception` (or
    /// carried `exc_info`).
    pub exc_text: Option<String>,
    /// `true` for a record replayed from the backend's startup ring when this connection
    /// subscribed: the backend was already running, and these are the records that preceded us.
    pub replay: bool,
    /// Records lost since the previous frame of this connection: by the backend's
    /// per-connection queue (reported on the wire) or by this client's bounded
    /// [`RemoteLogBuffer`] (reported by its drain); `0` when none were lost.
    pub dropped: u64,
}

impl RemoteLogLine {
    /// Whether the frame carries an actual log record (as opposed to only a lost-record count).
    #[must_use]
    pub fn is_record(&self) -> bool {
        !self.message.is_empty() || !self.level.is_empty() || !self.logger.is_empty()
    }

    /// A frame that carries only a lost-record count: the shape [`RemoteLogBuffer::drain`] uses
    /// to report records it had to drop, identical to the one the backend sends on queue
    /// overflow.
    fn dropped_frame(dropped: u64) -> Self {
        Self {
            ts_unix_s: 0.0,
            level: String::new(),
            logger: String::new(),
            message: String::new(),
            exc_text: None,
            replay: false,
            dropped,
        }
    }
}

/// Why a `log` event could not be turned into a [`RemoteLogLine`].
///
/// Both variants describe a backend-side wire defect, not a client state: the frame is dropped
/// and logged once per connection by the caller.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteLogFrameError {
    /// The frame carried neither a record (level / logger / message) nor a lost-record count.
    #[error("the log event carries neither a record nor a dropped count")]
    Empty,
    /// A present field has the wrong JSON type; `field` is its wire name.
    #[error("the log event field `{field}` has the wrong type")]
    FieldType { field: &'static str },
}

/// Process-global id of the backend process this app spawned most recently, or `None` when it
/// spawned none. Read when a `hello` is sent, written around every spawn.
static OWN_BACKEND_LAUNCH_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// Process-global destination of the forwarded log records. Installed once by the AI-backend
/// supervisor; a later call replaces it (the test-only path).
static REMOTE_LOG_SINK: OnceLock<Mutex<Option<Arc<RemoteLogBuffer>>>> = OnceLock::new();

/// The launch-id cell; created on first use.
fn own_launch_id_cell() -> &'static Mutex<Option<String>> {
    OWN_BACKEND_LAUNCH_ID.get_or_init(|| Mutex::new(None))
}

/// The sink cell; created on first use.
fn sink_cell() -> &'static Mutex<Option<Arc<RemoteLogBuffer>>> {
    REMOTE_LOG_SINK.get_or_init(|| Mutex::new(None))
}

/// Bounded, drop-oldest hand-off between the IPC reader thread and the supervisor's process
/// worker, which drains it into `last.log`.
///
/// The reader pushes and never waits for the consumer: when the queue is full the OLDEST record
/// is evicted and counted, keeping the freshest lines (the ones a live diagnosis needs) and
/// bounding the buffer at `capacity` records no matter how fast the backend logs. Unlike a
/// bounded `mpsc::SyncSender`, [`push`](Self::push) cannot block, so a logging storm can never
/// stall the IPC reader (which would also stall every response on the same connection).
///
/// The drop count is not lost: [`drain`](Self::drain) reports it once, as the first element, in
/// the same dropped-records frame shape the backend uses for its own queue overflow.
///
/// One short lock per operation, held only for a `VecDeque` push/pop and the counters; no I/O,
/// callback or wait happens under it.
#[derive(Debug)]
pub struct RemoteLogBuffer {
    capacity: usize,
    state: Mutex<RemoteLogBufferState>,
}

/// The guarded half of [`RemoteLogBuffer`].
#[derive(Debug, Default)]
struct RemoteLogBufferState {
    /// Records waiting for the drain, oldest first.
    lines: VecDeque<RemoteLogLine>,
    /// Records evicted since the last drain report.
    dropped: u64,
}

impl RemoteLogBuffer {
    /// Creates a buffer holding at most `capacity` records. A zero capacity is clamped to one,
    /// so the buffer never silently discards everything.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(RemoteLogBufferState::default()),
        }
    }

    /// The maximum number of records the buffer retains.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The number of records currently waiting for the drain (evicted ones excluded).
    #[must_use]
    pub fn len(&self) -> usize {
        self.locked().lines.len()
    }

    /// Whether no record is waiting for the drain.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Queues one line, evicting the oldest record and counting a drop when the buffer is full.
    ///
    /// Never waits for a consumer: only a short mutex acquisition and a `VecDeque` push. The IPC
    /// reader is the production producer; this is public so a test can pre-load a buffer.
    pub fn push(&self, line: RemoteLogLine) {
        let mut state = self.locked();
        if state.lines.len() >= self.capacity {
            // `capacity >= 1` (see `new`), so there is always an oldest record to evict.
            state.lines.pop_front();
            state.dropped = state.dropped.saturating_add(1);
        }
        state.lines.push_back(line);
    }

    /// Takes up to `max` queued lines, oldest first; the pending drop count, when non-zero, is
    /// the FIRST element as a dropped-records frame and is cleared.
    ///
    /// Returned lines are removed, so a later call cannot repeat them.
    #[must_use]
    pub fn drain(&self, max: usize) -> Vec<RemoteLogLine> {
        let mut state = self.locked();
        let mut lines = Vec::with_capacity(max.saturating_add(1));
        if state.dropped > 0 {
            lines.push(RemoteLogLine::dropped_frame(state.dropped));
            state.dropped = 0;
        }
        let take = state.lines.len().min(max);
        lines.extend(state.lines.drain(..take));
        lines
    }

    /// Locks the state, recovering from a previous holder's panic (the guarded data is a
    /// self-contained queue with no cross-field invariant, so continuing is correct).
    fn locked(&self) -> std::sync::MutexGuard<'_, RemoteLogBufferState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The newest record timestamp already handed to the sink, and the connection target it
/// belongs to: the rule [`is_duplicate_replay`] enforces.
#[derive(Debug)]
struct DeliveredLogStamp {
    /// `BackendEndpoint`'s display form (socket path / loopback port, never the WS token).
    target: String,
    /// The largest `ts_unix_s` of a record already pushed into the sink for `target`.
    newest_ts_unix_s: f64,
}

/// The stamp cell; created on first use.
static DELIVERED_LOG_STAMP: OnceLock<Mutex<Option<DeliveredLogStamp>>> = OnceLock::new();

/// Records the per-launch id of the backend process this app spawned, or `None` before the first
/// spawn / after the app decided it owns no process.
///
/// The supervisor mints a FRESH random id for every spawn and passes it to the backend as
/// `--launch-id`; the client sends it with every `hello` (reconnects included), so a backend
/// that IS our child answers `log_forward: "own"` and forwards nothing — the child's stderr
/// already reaches `last.log` — while any other backend answers `"on"`.
///
/// Process-wide because `establish()` builds the `hello` on the reconnect path, where no caller
/// exists to thread the id through.
pub fn set_own_backend_launch_id(launch_id: Option<String>) {
    let mut cell = own_launch_id_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *cell = launch_id;
}

/// Installs the process-wide sink that forwarded backend log records are delivered to.
///
/// The AI-backend supervisor installs it ONCE at start, before any backend connection exists:
/// the opt-in travels in the `hello`, so a connection established before this call would only
/// ask for forwarding on its next (re)connect. A call while a sink is already installed replaces
/// it (only tests do that).
///
/// The buffer is drained by the supervisor's process worker on its regular tick, never on the
/// GUI thread. The reader only pushes: a full buffer evicts its oldest records instead of
/// blocking the reader, and the drain reports the evicted count.
pub fn set_remote_log_sink(sink: Arc<RemoteLogBuffer>) {
    let mut cell = sink_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *cell = Some(sink);
}

/// Whether a remote-log sink is installed (the handshake requests forwarding only then).
#[must_use]
fn remote_log_sink_installed() -> bool {
    sink_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

/// The `hello` header field requesting backend-log forwarding, or `None` when no sink is
/// installed. `launch_id` is our own backend's id when we spawned one.
#[must_use]
pub(crate) fn hello_log_forward() -> Option<Value> {
    if !remote_log_sink_installed() {
        return None;
    }
    let launch_id = own_launch_id_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    Some(protocol::log_forward_value(launch_id.as_deref(), protocol::LOG_MIN_LEVEL_INFO))
}

/// Parses one `log` event header into a typed line.
///
/// Every present field is type-checked (a backend defect must not be laundered into a plausible
/// looking log line); a frame with neither a record nor a dropped count is [`RemoteLogFrameError::Empty`].
/// `thread` is part of the wire contract but is not carried by [`RemoteLogLine`] — the process
/// log is a single stream and does not keep Python thread ids.
///
/// # Errors
/// [`RemoteLogFrameError::FieldType`] for a present field of the wrong type,
/// [`RemoteLogFrameError::Empty`] when the frame carries nothing to show.
pub(crate) fn parse_log_event(header: &Value) -> Result<RemoteLogLine, RemoteLogFrameError> {
    let ts_unix_s = match header.get(protocol::HEADER_TS_UNIX_S) {
        None | Some(Value::Null) => 0.0,
        Some(Value::Number(number)) => number.as_f64().ok_or(RemoteLogFrameError::FieldType {
            field: protocol::HEADER_TS_UNIX_S,
        })?,
        Some(_) => {
            return Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_TS_UNIX_S,
            })
        }
    };
    let level = optional_string(header, protocol::HEADER_LEVEL)?;
    let logger = optional_string(header, protocol::HEADER_LOGGER)?;
    let message = optional_string(header, protocol::HEADER_MESSAGE)?;
    let exc_text = match header.get(protocol::HEADER_EXC_TEXT) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => (!text.is_empty()).then(|| text.clone()),
        Some(_) => {
            return Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_EXC_TEXT,
            })
        }
    };
    let replay = match header.get(protocol::HEADER_REPLAY) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_REPLAY,
            })
        }
    };
    let dropped = match header.get(protocol::HEADER_DROPPED) {
        None | Some(Value::Null) => 0,
        Some(Value::Number(number)) => number.as_u64().ok_or(RemoteLogFrameError::FieldType {
            field: protocol::HEADER_DROPPED,
        })?,
        Some(_) => {
            return Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_DROPPED,
            })
        }
    };

    let line = RemoteLogLine {
        ts_unix_s,
        level,
        logger,
        message,
        exc_text,
        replay,
        dropped,
    };
    if !line.is_record() && line.dropped == 0 {
        return Err(RemoteLogFrameError::Empty);
    }
    Ok(line)
}

/// Reads an optional string field, mapping a present non-string value to a typed error; an
/// absent or `null` field is the empty string (a dropped-records frame omits the record fields).
fn optional_string(header: &Value, field: &'static str) -> Result<String, RemoteLogFrameError> {
    match header.get(field) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(RemoteLogFrameError::FieldType { field }),
    }
}

/// Whether `line` was already handed to the sink on this connection target, updating the
/// "newest delivered" stamp otherwise.
///
/// A reconnect re-runs the `hello`, and the backend replays the records logged before the
/// subscription (its last 300, `replay: true`). Without this rule every reconnect appends the
/// already-seen startup lines to `last.log` once more. The wire carries no sequence number, so
/// the timestamp is the identity: a replayed record not NEWER than the newest record already
/// delivered for the same target was seen before and is skipped. Equal timestamps count as
/// already delivered — the backend stamps `record.created`, and the ring preserves order, so
/// an equal stamp is the same record far more often than a distinct one.
///
/// Only records are stamped; a dropped-records frame carries no timestamp. The stamp is
/// process-wide and keyed by [`DeliveredLogStamp::target`]: a different endpoint (another
/// runtime root, a backend that moved ports) starts from scratch, so its ring is never
/// suppressed. Wall-clock stamps make a backend restart on the same endpoint safe too — its
/// new records are newer than the previous process' newest.
fn is_duplicate_replay(target: &str, line: &RemoteLogLine) -> bool {
    let mut cell = DELIVERED_LOG_STAMP
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    replay_is_duplicate(&mut cell, target, line)
}

/// The state-free half of [`is_duplicate_replay`]: applies the rule to one stamp cell, so the
/// rule is unit-testable without the process-global.
fn replay_is_duplicate(
    cell: &mut Option<DeliveredLogStamp>,
    target: &str,
    line: &RemoteLogLine,
) -> bool {
    if let Some(stamp) = cell.as_mut()
        && stamp.target == target
    {
        if line.replay && line.ts_unix_s <= stamp.newest_ts_unix_s {
            return true;
        }
        if line.ts_unix_s > stamp.newest_ts_unix_s {
            stamp.newest_ts_unix_s = line.ts_unix_s;
        }
        return false;
    }
    *cell = Some(DeliveredLogStamp {
        target: target.to_string(),
        newest_ts_unix_s: line.ts_unix_s,
    });
    false
}

/// Parses one `log` event header and hands it to the installed sink; a frame that is malformed
/// is reported to the caller and never forwarded, and a replayed record already delivered on
/// `target` is skipped (see [`is_duplicate_replay`]).
///
/// `target` identifies the backend endpoint the frame arrived from (`BackendEndpoint`'s display
/// form); it is the key of the replay-dedup stamp.
///
/// # Errors
/// The parser's [`RemoteLogFrameError`]. A missing sink is not an error: it only means this
/// process never requested forwarding (and the next `hello` will not request it either).
pub(crate) fn deliver_log_event(header: &Value, target: &str) -> Result<(), RemoteLogFrameError> {
    let line = parse_log_event(header)?;
    let sink = sink_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(sink) = sink else {
        return Ok(());
    };
    if line.is_record() && is_duplicate_replay(target, &line) {
        return Ok(());
    }
    sink.push(line);
    Ok(())
}

/// Clears the process-wide sink, own launch id and replay stamp (test-only door: the supervisor
/// installs the sink exactly once, while the crate's tests share one process and must control it
/// per test).
///
/// Unix-only like the client's socket tests, the only caller: the Windows targets build the
/// lib's test target too, and an unused `cfg(test)` helper is a dead-code warning there.
#[cfg(all(test, unix))]
pub(crate) fn clear_for_tests() {
    let mut sink = sink_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *sink = None;
    drop(sink);
    let mut launch_id = own_launch_id_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *launch_id = None;
    drop(launch_id);
    let mut stamp = DELIVERED_LOG_STAMP
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *stamp = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A full record parses field by field, including the traceback and the replay flag.
    #[test]
    fn parses_a_complete_record() {
        // Literal wire names: this test must fail if the `HEADER_*` constants drift, not just
        // follow them (`protocol::remote_log_wire_names` pins the values themselves).
        let header = json!({
            "kind": "event",
            "id": 0,
            "topic": "log",
            "ts_unix_s": 1_700_000_000.25,
            "level": "WARNING",
            "logger": "modules.ai_backend.ipc.dispatcher",
            "message": "slow reader",
            "exc_text": "Traceback (most recent call last):\nValueError: bad",
            "thread": "MainThread",
            "replay": true,
            "dropped": 3,
        });
        let line = parse_log_event(&header).expect("a complete record parses");
        assert_eq!(
            line,
            RemoteLogLine {
                ts_unix_s: 1_700_000_000.25,
                level: "WARNING".to_string(),
                logger: "modules.ai_backend.ipc.dispatcher".to_string(),
                message: "slow reader".to_string(),
                exc_text: Some("Traceback (most recent call last):\nValueError: bad".to_string()),
                replay: true,
                dropped: 3,
            }
        );
        assert!(line.is_record());
    }

    /// A dropped-records frame carries no record fields and parses as a line with `dropped` set.
    #[test]
    fn parses_a_dropped_records_frame() {
        let header = json!({ "topic": "log", "ts_unix_s": 12.0, "dropped": 17 });
        let line = parse_log_event(&header).expect("a dropped frame parses");
        assert_eq!(line.dropped, 17);
        assert_eq!(line.level, "");
        assert_eq!(line.logger, "");
        assert_eq!(line.message, "");
        assert!(!line.is_record());
    }

    /// An absent timestamp defaults to `0.0`, and absent optional fields to their empty forms.
    #[test]
    fn missing_optional_fields_default() {
        let line = parse_log_event(&json!({ "level": "INFO" }))
            .expect("a level-only record parses");
        assert_eq!(line.ts_unix_s, 0.0);
        assert_eq!(line.exc_text, None);
        assert!(!line.replay);
        assert_eq!(line.dropped, 0);
        assert!(line.is_record());
    }

    /// A frame with nothing to show is malformed, and so is any present field of the wrong type.
    #[test]
    fn rejects_empty_and_mistyped_frames() {
        assert_eq!(parse_log_event(&json!({})), Err(RemoteLogFrameError::Empty));
        assert_eq!(
            parse_log_event(&json!({ "message": 42 })),
            Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_MESSAGE
            })
        );
        assert_eq!(
            parse_log_event(&json!({ "level": "INFO", "dropped": -1 })),
            Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_DROPPED
            })
        );
        assert_eq!(
            parse_log_event(&json!({ "level": "INFO", "replay": "yes" })),
            Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_REPLAY
            })
        );
        assert_eq!(
            parse_log_event(&json!({ "level": "INFO", "ts_unix_s": "now" })),
            Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_TS_UNIX_S
            })
        );
        assert_eq!(
            parse_log_event(&json!({ "level": "INFO", "exc_text": 7 })),
            Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_EXC_TEXT
            })
        );
        assert_eq!(
            parse_log_event(&json!({ "level": "INFO", "logger": ["x"] })),
            Err(RemoteLogFrameError::FieldType {
                field: protocol::HEADER_LOGGER
            })
        );
    }

    /// A record line at `ts`, used by the buffer and replay tests.
    fn record(ts_unix_s: f64, replay: bool) -> RemoteLogLine {
        RemoteLogLine {
            ts_unix_s,
            level: "INFO".to_string(),
            logger: "root".to_string(),
            message: format!("record at {ts_unix_s}"),
            exc_text: None,
            replay,
            dropped: 0,
        }
    }

    /// The buffer keeps the newest records, counts evictions, and reports them exactly once in
    /// the same dropped-records frame the backend uses for its own queue overflow.
    #[test]
    fn buffer_keeps_the_newest_records_and_reports_drops() {
        let buffer = RemoteLogBuffer::new(3);
        for i in 0..10 {
            buffer.push(record(f64::from(i), false));
        }
        assert_eq!(buffer.capacity(), 3);
        assert_eq!(buffer.len(), 3, "storage stays bounded by the capacity");

        let lines = buffer.drain(512);
        assert_eq!(lines.len(), 4, "one dropped-records frame plus the retained records");
        assert_eq!(lines[0].dropped, 7);
        assert!(!lines[0].is_record());
        let kept: Vec<f64> = lines[1..].iter().map(|line| line.ts_unix_s).collect();
        assert_eq!(kept, vec![7.0, 8.0, 9.0], "drop-oldest keeps the freshest lines");

        // The drop count is reported once, and drained records never come back.
        assert!(buffer.is_empty());
        assert!(buffer.drain(512).is_empty());
    }

    /// A producer far faster than the consumer completes without ever waiting: a blocking
    /// bounded channel would deadlock this test, while the queue stays bounded.
    #[test]
    fn buffer_push_never_waits_for_the_consumer() {
        let buffer = RemoteLogBuffer::new(8);
        for i in 0..100_000 {
            buffer.push(record(f64::from(i), false));
        }
        assert_eq!(buffer.len(), 8);
        let lines = buffer.drain(4);
        assert_eq!(lines[0].dropped, 99_992, "every evicted record is counted");
        assert_eq!(lines.len(), 5, "the drop report plus at most `max` records");
    }

    /// A zero capacity is clamped to one instead of discarding everything.
    #[test]
    fn buffer_capacity_is_never_zero() {
        let buffer = RemoteLogBuffer::new(0);
        assert_eq!(buffer.capacity(), 1);
        buffer.push(record(1.0, false));
        buffer.push(record(2.0, false));
        let lines = buffer.drain(4);
        assert_eq!(lines[0].dropped, 1);
        assert_eq!(lines[1].ts_unix_s, 2.0);
    }

    /// A replay of a record already delivered on the same target is skipped; a replayed record
    /// newer than anything delivered, and every live record, still pass. Another target starts
    /// from scratch, so its ring is never suppressed. The rule is applied to a local cell here,
    /// so this test cannot interleave with the process-global used by the client tests.
    #[test]
    fn replay_of_a_delivered_record_is_skipped() {
        let target = "dedup-target";
        let mut stamp = None;
        assert!(!replay_is_duplicate(&mut stamp, target, &record(100.0, false)), "first live record");
        assert!(!replay_is_duplicate(&mut stamp, target, &record(100.5, false)), "newer live record");
        assert!(replay_is_duplicate(&mut stamp, target, &record(100.0, true)), "old replay");
        assert!(
            replay_is_duplicate(&mut stamp, target, &record(100.5, true)),
            "the newest already-delivered record"
        );
        assert!(
            !replay_is_duplicate(&mut stamp, target, &record(101.0, true)),
            "a record logged while disconnected is replayed but is new to us"
        );
        assert!(replay_is_duplicate(&mut stamp, target, &record(100.9, true)));
        assert!(!replay_is_duplicate(&mut stamp, target, &record(99.0, false)), "live records always pass");
        assert!(
            !replay_is_duplicate(&mut stamp, "another-target", &record(1.0, true)),
            "a different endpoint starts from scratch"
        );
    }
}
