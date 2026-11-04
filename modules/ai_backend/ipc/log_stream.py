"""
File: modules/ai_backend/ipc/log_stream.py

Purpose:
Per-connection forwarding of the backend's `logging` records to a client that
asked for them in its `hello` (`log_forward`, PROTOCOL.md §3.1, §7). Used when
the client did not spawn this backend, so the backend's stderr never reaches it.

Main responsibilities:
- `LogHub`: a `logging.Handler` on the root logger. `emit` only turns the record
  into a `LogEntry` (message and exception text formatted and truncated) and
  appends it to a replay ring and to every live subscription's queue; it never
  writes to a socket, never waits on one, and never logs;
- `LogHub.subscribe`: register one connection (`EventSink`) with a minimum level;
  its queue is pre-filled from the ring (`replay: true`) atomically with the
  registration, so no record is lost or duplicated at the seam;
- `LogSubscription`: a bounded drop-oldest queue plus ONE forwarder thread that
  encodes `event{topic:"log"}` frames and writes them through the connection's
  bounded event write path (`events.write_event_frame`); a failed write ends the
  subscription; `close()` (dispatcher teardown) ends it without waiting;
- `negotiate_log_forward`: the hello-time decision (`on` / `own` / `off`) from the
  client's `log_forward` request and the backend's own launch id.

Key structures:
- `LogEntry` (immutable, already formatted), `LogForwardRequest` (parsed hello
  field), `LogForwardRequestError` (malformed hello field).

Notes:
- No feedback: records emitted on a forwarder thread are dropped by the hub (a
  thread-local flag), so a log line about forwarding is never itself forwarded.
- Lock order: `LogHub._lock` -> `LogSubscription._cond`. `emit` holds each only
  for list/deque operations; the forwarder holds its condition only while
  taking a batch, never across a write.
- The hub spawns no thread until a client subscribes (the entrypoint's logging
  configuration stays thread-free).
"""

from __future__ import annotations

import collections
import logging
import threading
from dataclasses import dataclass
from typing import Any

from .events import EventSink, write_event_frame
from .framing import encode_frame
from .protocol import (
    HEADER_ID,
    HEADER_KIND,
    HEADER_TOPIC,
    HEADER_VERSION,
    KIND_EVENT,
    LOG_FIELD_DROPPED,
    LOG_FIELD_EXC_TEXT,
    LOG_FIELD_LEVEL,
    LOG_FIELD_LOGGER,
    LOG_FIELD_MESSAGE,
    LOG_FIELD_REPLAY,
    LOG_FIELD_THREAD,
    LOG_FIELD_TS_UNIX_S,
    LOG_FORWARD_LAUNCH_ID,
    LOG_FORWARD_MIN_LEVEL,
    LOG_FORWARD_OFF,
    LOG_FORWARD_ON,
    LOG_FORWARD_OWN,
    LOG_MIN_LEVEL_ERROR,
    LOG_MIN_LEVEL_INFO,
    LOG_MIN_LEVEL_WARNING,
    LOG_TEXT_MAX_BYTES,
    PROTOCOL_VERSION,
    TOPIC_LOG,
)

log = logging.getLogger(__name__)

# Records kept for replay to a client that subscribes later (an external
# backend's startup errors happen before any client connects).
DEFAULT_RING_SIZE = 300
# Per-subscription queue bound. Past it the OLDEST queued record is dropped and
# counted; the count rides on the next frame sent (`dropped`).
DEFAULT_QUEUE_SIZE = 2000

# Wire value of `min_level` -> `logging` level number.
_MIN_LEVELS: dict[str, int] = {
    LOG_MIN_LEVEL_INFO: logging.INFO,
    LOG_MIN_LEVEL_WARNING: logging.WARNING,
    LOG_MIN_LEVEL_ERROR: logging.ERROR,
}

# Appended to a field cut at `LOG_TEXT_MAX_BYTES`; the cut keeps body + marker
# within the bound.
_TRUNCATION_MARKER = " ... [truncated]"

# Set on forwarder threads: the hub ignores records they emit (no feedback).
_forwarder_flag = threading.local()


class LogForwardRequestError(ValueError):
    """The client's `log_forward` hello field is malformed (names the offending part)."""


@dataclass(frozen=True)
class LogForwardRequest:
    """A parsed `log_forward` hello field.

    `launch_id` is the id of the backend the client spawned itself (`None` when
    it spawned none); `min_levelno` is the `logging` level number of `min_level`.
    """

    launch_id: str | None
    min_levelno: int


@dataclass(frozen=True)
class LogEntry:
    """One formatted record, ready to encode. Strings are already truncated."""

    ts_unix_s: float
    levelno: int
    level: str
    logger: str
    message: str
    exc_text: str | None
    thread: str


def parse_log_forward(value: Any) -> LogForwardRequest | None:
    """Parse the hello `log_forward` field; `None` when the client did not send it.

    Raises `LogForwardRequestError` when the field is present but not
    `{launch_id: string|null, min_level?: "info"|"warning"|"error"}`.
    """
    if value is None:
        return None
    if not isinstance(value, dict):
        raise LogForwardRequestError("log_forward must be an object")
    launch_id = value.get(LOG_FORWARD_LAUNCH_ID)
    if launch_id is not None and not isinstance(launch_id, str):
        raise LogForwardRequestError("log_forward.launch_id must be a string or null")
    min_level = value.get(LOG_FORWARD_MIN_LEVEL, LOG_MIN_LEVEL_INFO)
    levelno = _MIN_LEVELS.get(min_level) if isinstance(min_level, str) else None
    if levelno is None:
        raise LogForwardRequestError(
            f"log_forward.min_level must be one of {sorted(_MIN_LEVELS)}, got {min_level!r}"
        )
    return LogForwardRequest(launch_id=launch_id, min_levelno=levelno)


def negotiate_log_forward(
    request: LogForwardRequest | None, own_launch_id: str | None, hub_available: bool
) -> str:
    """Return the hello reply value: `on`, `own` or `off`.

    `off` when nothing was requested or this server has no hub; `own` when the
    client spawned THIS backend (its stderr already reaches the client), so
    nothing is forwarded; `on` otherwise. A backend started without a launch id
    never answers `own`.
    """
    if request is None or not hub_available:
        return LOG_FORWARD_OFF
    if own_launch_id is not None and request.launch_id == own_launch_id:
        return LOG_FORWARD_OWN
    return LOG_FORWARD_ON


def truncate_text(text: str, max_bytes: int = LOG_TEXT_MAX_BYTES) -> str:
    """Cut `text` so its UTF-8 form, marker included, fits `max_bytes`.

    Text that fits is returned unchanged. The cut never splits a character.
    """
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) <= max_bytes:
        return text
    marker = _TRUNCATION_MARKER.encode("utf-8")
    body = encoded[: max(0, max_bytes - len(marker))]
    return body.decode("utf-8", errors="ignore") + _TRUNCATION_MARKER


def _exception_text(record: logging.LogRecord, formatter: logging.Formatter) -> str | None:
    """Formatted traceback and stack of `record`, or `None` when it carries neither."""
    parts: list[str] = []
    if record.exc_text:
        parts.append(record.exc_text)
    elif record.exc_info:
        parts.append(formatter.formatException(record.exc_info))
    if record.stack_info:
        parts.append(formatter.formatStack(record.stack_info))
    if not parts:
        return None
    return "\n".join(parts)


class LogSubscription:
    """One connection's log stream: bounded drop-oldest queue + forwarder thread.

    Created only by `LogHub.subscribe`. `offer` never blocks beyond a short
    condition lock. The forwarder writes through the connection's event write
    path, which is bounded (`events.write_event_frame`); a failed write ends the
    subscription and unregisters it from the hub.
    """

    def __init__(
        self, hub: "LogHub", sink: EventSink, min_levelno: int, queue_size: int
    ) -> None:
        self._hub = hub
        self._sink = sink
        self.min_levelno = min_levelno
        self._cond = threading.Condition(threading.Lock())
        # (entry, replay) pairs; `maxlen` makes append drop the oldest.
        self._queue: collections.deque[tuple[LogEntry, bool]] = collections.deque(
            maxlen=queue_size
        )
        self._dropped = 0
        self._closed = False
        self._thread = threading.Thread(
            target=self._run, name="ipc-log-forwarder", daemon=True
        )

    @property
    def closed(self) -> bool:
        """True once `close()` ran or a write failed."""
        with self._cond:
            return self._closed

    def offer(self, entry: LogEntry, replay: bool = False) -> None:
        """Queue `entry` if it meets the level; drop (and count) the oldest when full."""
        if entry.levelno < self.min_levelno:
            return
        with self._cond:
            if self._closed:
                return
            if len(self._queue) == self._queue.maxlen:
                self._dropped += 1
            self._queue.append((entry, replay))
            self._cond.notify()

    def close(self) -> None:
        """End the stream; returns at once (the forwarder exits on its own). Idempotent."""
        with self._cond:
            self._closed = True
            self._queue.clear()
            self._cond.notify()
        self._hub._remove(self)

    def _start(self) -> None:
        self._thread.start()

    def _take_batch(self) -> tuple[list[tuple[LogEntry, bool]], int] | None:
        """Wait for records; return them with the drop count, or `None` once closed."""
        with self._cond:
            while not self._queue and not self._closed:
                self._cond.wait()
            if self._closed:
                return None
            batch = list(self._queue)
            self._queue.clear()
            dropped = self._dropped
            self._dropped = 0
            return batch, dropped

    def _run(self) -> None:
        """Forwarder body: encode and write batches until closed or a write fails."""
        _forwarder_flag.active = True
        while True:
            taken = self._take_batch()
            if taken is None:
                return
            batch, dropped = taken
            for entry, replay in batch:
                frame = _encode_log_frame(entry, replay, dropped)
                # The count belongs to the records lost before this one only.
                dropped = 0
                try:
                    write_event_frame(self._sink, frame)
                except Exception as exc:  # noqa: BLE001 - peer gone or wedged
                    # Filtered from the hub by `_forwarder_flag`; reaches stderr only.
                    log.debug("log forwarding to a connection stopped: %s", exc)
                    self.close()
                    return


def _encode_log_frame(entry: LogEntry, replay: bool, dropped: int) -> bytes:
    """Encode one `event{topic:"log"}` frame (PROTOCOL.md §7)."""
    header: dict[str, Any] = {
        HEADER_VERSION: PROTOCOL_VERSION,
        HEADER_ID: 0,
        HEADER_KIND: KIND_EVENT,
        HEADER_TOPIC: TOPIC_LOG,
        LOG_FIELD_TS_UNIX_S: entry.ts_unix_s,
        LOG_FIELD_LEVEL: entry.level,
        LOG_FIELD_LOGGER: entry.logger,
        LOG_FIELD_MESSAGE: entry.message,
        LOG_FIELD_THREAD: entry.thread,
        LOG_FIELD_REPLAY: replay,
        LOG_FIELD_DROPPED: dropped,
    }
    if entry.exc_text is not None:
        header[LOG_FIELD_EXC_TEXT] = entry.exc_text
    return encode_frame(header)


class LogHub(logging.Handler):
    """Root-logger handler that fans formatted records out to subscribed connections.

    `own_launch_id` is this backend's `--launch-id` (`None` when started without
    one). Install once per process with `install()`; `subscribe` / the returned
    subscription's `close` are called by the dispatcher.
    """

    def __init__(
        self,
        own_launch_id: str | None,
        *,
        ring_size: int = DEFAULT_RING_SIZE,
        queue_size: int = DEFAULT_QUEUE_SIZE,
    ) -> None:
        super().__init__(level=logging.NOTSET)
        self.own_launch_id = own_launch_id
        self._queue_size = queue_size
        self._lock_subs = threading.Lock()
        self._ring: collections.deque[LogEntry] = collections.deque(maxlen=ring_size)
        self._subs: list[LogSubscription] = []
        # Formats tracebacks only; message formatting is `record.getMessage()`.
        self._exc_formatter = logging.Formatter()

    def install(self, root: logging.Logger | None = None) -> None:
        """Add this handler to `root` (the root logger by default)."""
        (root or logging.getLogger()).addHandler(self)

    def uninstall(self, root: logging.Logger | None = None) -> None:
        """Remove this handler from `root` (the root logger by default)."""
        (root or logging.getLogger()).removeHandler(self)

    def subscription_count(self) -> int:
        with self._lock_subs:
            return len(self._subs)

    def emit(self, record: logging.LogRecord) -> None:
        """Format `record` and queue it for every subscription. Never blocks, never logs."""
        if getattr(_forwarder_flag, "active", False):
            return
        try:
            exc_text = _exception_text(record, self._exc_formatter)
            entry = LogEntry(
                ts_unix_s=record.created,
                levelno=record.levelno,
                level=record.levelname,
                logger=record.name,
                message=truncate_text(record.getMessage()),
                exc_text=None if exc_text is None else truncate_text(exc_text),
                thread=record.threadName or "",
            )
        except Exception:  # noqa: BLE001 - the logging contract: report, never raise
            self.handleError(record)
            return
        with self._lock_subs:
            self._ring.append(entry)
            subs = list(self._subs)
            # Offer under the hub lock so `subscribe`'s ring snapshot and
            # registration are atomic with respect to every record.
            for sub in subs:
                sub.offer(entry)

    def subscribe(self, sink: EventSink, min_levelno: int) -> LogSubscription:
        """Start forwarding to `sink` from now on, after replaying the ring.

        Replayed records carry `replay: true`; the registration and the replay
        snapshot happen under one lock, so each record is delivered exactly once.
        Starts the subscription's forwarder thread.
        """
        sub = LogSubscription(self, sink, min_levelno, self._queue_size)
        with self._lock_subs:
            for entry in self._ring:
                sub.offer(entry, replay=True)
            self._subs.append(sub)
        sub._start()
        return sub

    def _remove(self, sub: LogSubscription) -> None:
        with self._lock_subs:
            try:
                self._subs.remove(sub)
            except ValueError:
                pass
