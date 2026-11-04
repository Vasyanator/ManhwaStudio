"""
File: modules/ai_backend/ipc/events.py

Purpose:
Publish/subscribe event bus for the v2 IPC protocol. Server-initiated `event`
frames (id=0) are fanned out to every live connection. The health worker
publishes `TOPIC_HEALTH` snapshots; `TOPIC_DEVICE` is the other broadcast topic.
`TOPIC_LOG` is refused here: log records go only to the connection that asked
for them (`log_stream.py`).

Main responsibilities:
- track the set of live connections (register on connect, unregister on close);
- `publish(topic, payload)` -> encode one `event` frame and write it to every
  subscriber, best-effort (a dead/broken socket is dropped, never raised).

Notes:
Each subscriber is an `EventSink`: a `(writer, write_lock)` pair, optionally
carrying the underlying socket so the bus can bound how long a single write may
block. Writes are serialized through the connection's own `FrameWriteLock` so an
event never interleaves with a response/progress frame on the same socket. The
bus is thread-safe; publishing happens from the health worker thread while
connections register/unregister from their own dispatcher threads.

Slow/dead-client isolation (FIX-4): `publish()` writes to each sink under that
sink's write lock. A client whose kernel send-buffer is full would otherwise
block `publish()` indefinitely, stalling events to *every* other client and the
health cycle. Each event write on a socket-backed sink is therefore bounded by a
deadline (`_PUBLISH_WRITE_TIMEOUT_S`): `write_event_frame` waits for
writability with `poll` and sends with the per-call `MSG_DONTWAIT` flag. A write
that misses the deadline shuts the connection down (a partly written frame
would corrupt the stream for every later frame, and the WebSocket transport
tears a wedged connection down on the same bound) and the sink is dropped.

The deadline must never touch the socket's own timeout or blocking mode: the
connection's READER uses the same socket, and a `recv` it entered while a
write-side `settimeout` was in force inherited that timeout, so an idle client
lost its connection to a `socket.timeout` (reproduced by
`test_events.test_event_write_never_times_out_the_idle_reader`). `MSG_DONTWAIT`
is a per-call flag, so the reader is unaffected. A sink without a socket (the
WebSocket adapter, a `BytesIO` test sink) is written directly; the WebSocket
adapter bounds its own writes with its outbound-queue put timeout.

`write_event_frame` is also the write path of the per-connection log stream
(`log_stream.py`), so log frames get the same bound and the same isolation.
"""

from __future__ import annotations

import select
import socket
import threading
import time
from typing import Any

from .framing import FrameWriteLock, _write_all, encode_frame
from .protocol import (
    HEADER_ID,
    HEADER_KIND,
    HEADER_TOPIC,
    HEADER_VERSION,
    KIND_EVENT,
    PROTOCOL_VERSION,
    TOPIC_LOG,
    VALID_TOPICS,
)


# Max seconds a single event write may block before the sink is declared dead.
# A client whose send-buffer stays full this long is treated as gone so it can
# never stall the publisher (and thus every other client) indefinitely.
_PUBLISH_WRITE_TIMEOUT_S = 2.0

# Per-call non-blocking send flag (POSIX). The bounded write needs it so the
# shared socket's blocking mode, which the reader relies on, is never changed.
# Absent on Windows, where the AF_UNIX transport is not served either
# (`frame_server.run_frame_server` refuses to start without it).
_MSG_DONTWAIT: int | None = getattr(socket, "MSG_DONTWAIT", None)


class EventWriteTimeout(OSError):
    """An event write missed `_PUBLISH_WRITE_TIMEOUT_S`; the connection was shut down.

    An `OSError` so every caller that already treats a broken socket as a dead
    sink handles it the same way.
    """


class EventSink:
    """One subscriber: a writable stream plus its per-connection write lock.

    `publish` writes pre-encoded event frames through `write_lock` so they cannot
    interleave with the connection's response/progress frames.

    `sock` is the underlying connection socket, supplied so the event bus can
    bound how long a single event write may block (FIX-4). It is optional: when
    absent (e.g. a `BytesIO`-backed test sink) the timeout guard is skipped.
    """

    __slots__ = ("writer", "write_lock", "sock")

    def __init__(
        self,
        writer: Any,
        write_lock: FrameWriteLock,
        sock: Any = None,
    ) -> None:
        """Raises `RuntimeError` when `sock` is given on a platform without `MSG_DONTWAIT`.

        The bounded write cannot be made there without changing the socket's
        blocking mode under its reader, and an unbounded one would let a wedged
        client stall every publisher.
        """
        if sock is not None and _MSG_DONTWAIT is None:
            raise RuntimeError(
                "A socket-backed event sink needs socket.MSG_DONTWAIT, which this "
                "platform lacks; use the WebSocket transport here."
            )
        self.writer = writer
        self.write_lock = write_lock
        self.sock = sock


class EventBus:
    """Thread-safe fan-out of `event` frames to all live connections."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._sinks: set[EventSink] = set()

    def register(self, sink: EventSink) -> None:
        """Add a connection as an event subscriber."""
        with self._lock:
            self._sinks.add(sink)

    def unregister(self, sink: EventSink) -> None:
        """Remove a connection (on close); idempotent."""
        with self._lock:
            self._sinks.discard(sink)

    def subscriber_count(self) -> int:
        with self._lock:
            return len(self._sinks)

    def publish(self, topic: str, payload: dict[str, Any], blob: bytes = b"") -> None:
        """Fan a single `event{id:0, topic, ...payload}` frame out to all sinks.

        Best-effort: a sink whose socket is broken/closed -- or whose write
        blocks past `_PUBLISH_WRITE_TIMEOUT_S` because its send-buffer is full --
        is dropped silently and skipped, so one slow/dead client can never stall
        the publisher (and thus every other client; FIX-4). `payload` fields are
        merged inline into the event header; the reserved frame fields
        (`v`/`id`/`kind`/`topic`) always win.
        """
        if topic not in VALID_TOPICS:
            raise ValueError(f"Unknown event topic: {topic!r}")
        if topic == TOPIC_LOG:
            # Log records go only to the connection that asked for them
            # (`log_stream.LogHub`), never to every client.
            raise ValueError("The log topic is per connection; use log_stream.LogHub")

        header: dict[str, Any] = dict(payload)
        header[HEADER_VERSION] = PROTOCOL_VERSION
        header[HEADER_ID] = 0
        header[HEADER_KIND] = KIND_EVENT
        header[HEADER_TOPIC] = topic

        # Encode once; the same bytes go to every subscriber.
        frame = encode_frame(header, blob)

        with self._lock:
            sinks = list(self._sinks)

        dead: list[EventSink] = []
        for sink in sinks:
            try:
                write_event_frame(sink, frame)
            except Exception:  # noqa: BLE001 - broken/stuck socket -> drop sink
                dead.append(sink)

        if dead:
            with self._lock:
                for sink in dead:
                    self._sinks.discard(sink)


def write_event_frame(sink: EventSink, frame: bytes) -> None:
    """Write one pre-encoded server-push frame to `sink` under its write lock, bounded.

    A socket-backed sink gets at most `_PUBLISH_WRITE_TIMEOUT_S` for the whole
    frame (waiting for the write lock is not counted: a response being written
    there belongs to a reading client). On the deadline the connection is shut
    down and `EventWriteTimeout` is raised. A sink without a socket is written
    through its writer directly (the WebSocket adapter bounds its own writes).

    Raises `OSError` (including `EventWriteTimeout`) when the peer is gone or
    wedged; the caller treats any raise as a dead sink.
    """
    with sink.write_lock:
        if sink.sock is None:
            _write_all(sink.writer, frame)
            sink.writer.flush()
            return
        _send_with_deadline(sink.sock, frame, _PUBLISH_WRITE_TIMEOUT_S)


def _send_with_deadline(sock: Any, data: bytes, timeout_s: float) -> None:
    """Send all of `data` on a blocking socket within `timeout_s`, never touching its timeout.

    Waits for writability with `poll` and sends with `MSG_DONTWAIT`, so the
    socket's blocking mode and timeout — which the connection's reader runs
    under — stay exactly as they were. On the deadline the socket is shut down
    in both directions (the reader then sees EOF and the connection ends; a
    partly written frame would otherwise corrupt every later frame) and
    `EventWriteTimeout` is raised. Caller holds the connection's write lock.
    """
    flags = _MSG_DONTWAIT
    if flags is None:
        # `EventSink.__init__` refuses a socket on such a platform.
        raise RuntimeError("socket.MSG_DONTWAIT is unavailable on this platform")
    view = memoryview(data)
    total = len(view)
    sent = 0
    deadline = time.monotonic() + timeout_s
    poller = select.poll()
    poller.register(sock, select.POLLOUT)
    while sent < total:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            _shutdown_quietly(sock)
            raise EventWriteTimeout(
                f"event write missed its {timeout_s:g} s deadline after "
                f"{sent} of {total} bytes; connection shut down"
            )
        # poll takes milliseconds; round up so a sub-millisecond remainder
        # still waits instead of spinning.
        if not poller.poll(max(1, int(remaining * 1000.0 + 0.999))):
            continue
        try:
            sent += sock.send(view[sent:], flags)
        except (BlockingIOError, InterruptedError):
            continue


def _shutdown_quietly(sock: Any) -> None:
    """Shut a socket down in both directions; an already-closed socket is fine."""
    try:
        sock.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass
