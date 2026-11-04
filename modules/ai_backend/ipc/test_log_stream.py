"""
File: modules/ai_backend/ipc/test_log_stream.py

Purpose:
Tests for the per-connection backend log stream (`ipc/log_stream.py`) and its
`hello` negotiation in `ipc/dispatcher.py` (PROTOCOL.md §3.1, §7 `log`).

Covers:
- negotiation: a foreign launch id gets the lines (`on`), the backend's own id
  gets none (`own`), no request gets none (`off`), a malformed request is a
  protocol error;
- isolation: a second connection never sees the first's lines;
- the stream: replay of the ring on subscribe, level filter, exception text,
  truncation, overflow reported once as `dropped`, unsubscribe on disconnect;
- the logging thread never blocks on a stalled reader, and a record emitted by
  the forwarder itself is never forwarded.

Notes:
Records are emitted on a private logger (`propagate=False`) carrying the hub, so
the process's root logger and pytest's capture are untouched. The dispatcher runs
over a `socket.socketpair()` with the real socket handed in, so log frames take
the bounded socket write path.
"""

from __future__ import annotations

import io
import logging
import socket
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from typing import Any

import pytest

from modules.ai_backend.ipc import registry
from modules.ai_backend.ipc.dispatcher import Dispatcher
from modules.ai_backend.ipc.events import EventBus, EventSink
from modules.ai_backend.ipc.framing import FrameWriteLock, read_frame, write_frame
from modules.ai_backend.ipc.log_stream import (
    LogEntry,
    LogHub,
    truncate_text,
)
from modules.ai_backend.ipc.protocol import LOG_TEXT_MAX_BYTES, PROTOCOL_VERSION
from modules.ai_backend.ipc.registry import HandlerContext

OWN_LAUNCH_ID = "own-launch-1"


class _Conn:
    """A client over a socketpair with a log-hub-aware dispatcher on the server end."""

    def __init__(self, ctx: HandlerContext, pool: ThreadPoolExecutor, hub: LogHub | None) -> None:
        self._srv_sock, self._cli_sock = socket.socketpair()
        self._cli_sock.settimeout(5.0)
        self._srv_r = self._srv_sock.makefile("rb", buffering=0)
        self._srv_w = self._srv_sock.makefile("wb", buffering=0)
        self.cli_r = self._cli_sock.makefile("rb", buffering=0)
        self.cli_w = self._cli_sock.makefile("wb", buffering=0)
        self.dispatcher = Dispatcher(
            self._srv_r,
            self._srv_w,
            ctx,
            pool,
            EventBus(),
            backend_version="test",
            sock=self._srv_sock,
            log_hub=hub,
        )
        self._thread = threading.Thread(target=self.dispatcher.serve, daemon=True)
        self._thread.start()
        self._next_id = 1

    def send(self, header: dict) -> None:
        write_frame(self.cli_w, header)

    def recv(self) -> dict:
        header, _ = read_frame(self.cli_r)
        return header

    def hello(self, log_forward: Any = None, *, send_field: bool = True) -> dict:
        header: dict[str, Any] = {"v": PROTOCOL_VERSION, "id": 0, "kind": "hello"}
        if send_field:
            header["log_forward"] = log_forward
        self.send(header)
        return self.recv()

    def frames_until_ping(self) -> list[dict]:
        """Send a `test.ping` request; return every frame received before its response."""
        request_id = self._next_id
        self._next_id += 1
        self.send({"v": PROTOCOL_VERSION, "id": request_id, "kind": "request", "method": "test.ping"})
        before: list[dict] = []
        while True:
            header = self.recv()
            if header["kind"] == "response" and header["id"] == request_id:
                return before
            before.append(header)

    def next_log(self) -> dict:
        """The next `log` event frame (no other events are published in these tests)."""
        header = self.recv()
        assert header["kind"] == "event", header
        assert header["topic"] == "log", header
        return header

    def close(self) -> None:
        for f in (self.cli_w, self.cli_r):
            f.close()
        self._cli_sock.close()
        self._thread.join(timeout=2.0)
        for f in (self._srv_r, self._srv_w):
            f.close()
        self._srv_sock.close()


@pytest.fixture(autouse=True)
def _ping_handler():
    saved = dict(registry.METHOD_HANDLERS)
    registry.register("test.ping", lambda _ctx, _header, _blob, _cancel: ({"pong": True}, b""))
    yield
    registry.METHOD_HANDLERS.clear()
    registry.METHOD_HANDLERS.update(saved)


@pytest.fixture
def ctx() -> HandlerContext:
    return HandlerContext(state=None, events=EventBus(), get_health_snapshot=lambda: {"ok": True})


@pytest.fixture
def pool():
    p = ThreadPoolExecutor(max_workers=4)
    yield p
    p.shutdown(wait=False)


@pytest.fixture
def logger():
    """A private logger at DEBUG that does not propagate to the root logger."""
    lg = logging.getLogger(f"test.log_stream.{uuid.uuid4().hex}")
    lg.setLevel(logging.DEBUG)
    lg.propagate = False
    yield lg
    for handler in list(lg.handlers):
        lg.removeHandler(handler)


@pytest.fixture
def hub(logger):
    h = LogHub(OWN_LAUNCH_ID)
    h.install(logger)
    yield h
    h.uninstall(logger)


def _wait_until(predicate, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.01)
    return predicate()


# ---------------------------------------------------------------------------
# Negotiation
# ---------------------------------------------------------------------------


def test_foreign_launch_id_receives_lines(ctx, pool, hub, logger) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        reply = conn.hello({"launch_id": "someone-else", "min_level": "info"})
        assert reply["kind"] == "hello"
        assert reply["log_forward"] == "on"
        logger.warning("disk %s is slow", "D:")
        frame = conn.next_log()
        assert frame["id"] == 0
        assert frame["v"] == PROTOCOL_VERSION
        assert frame["level"] == "WARNING"
        assert frame["logger"] == logger.name
        assert frame["message"] == "disk D: is slow"
        assert frame["replay"] is False
        assert frame["dropped"] == 0
        assert isinstance(frame["ts_unix_s"], float)
        assert frame["thread"] == threading.current_thread().name
        assert "exc_text" not in frame
    finally:
        conn.close()


def test_null_launch_id_receives_lines(ctx, pool, hub, logger) -> None:
    # A client that spawned no backend sends `launch_id: null`.
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello({"launch_id": None})["log_forward"] == "on"
        logger.info("hello from the backend")
        assert conn.next_log()["message"] == "hello from the backend"
    finally:
        conn.close()


def test_own_launch_id_receives_nothing(ctx, pool, hub, logger) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello({"launch_id": OWN_LAUNCH_ID})["log_forward"] == "own"
        assert hub.subscription_count() == 0
        logger.error("must not be forwarded")
        assert conn.frames_until_ping() == []
    finally:
        conn.close()


def test_no_request_receives_nothing(ctx, pool, hub, logger) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello(send_field=False)["log_forward"] == "off"
        assert hub.subscription_count() == 0
        logger.error("must not be forwarded")
        assert conn.frames_until_ping() == []
    finally:
        conn.close()


def test_server_without_hub_answers_off(ctx, pool) -> None:
    conn = _Conn(ctx, pool, None)
    try:
        assert conn.hello({"launch_id": "x"})["log_forward"] == "off"
    finally:
        conn.close()


@pytest.mark.parametrize(
    "bad",
    ["on", {"launch_id": 5}, {"launch_id": None, "min_level": "warn"}, {"min_level": 3}],
)
def test_malformed_request_is_a_protocol_error(ctx, pool, hub, bad) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        reply = conn.hello(bad)
        assert reply["kind"] == "error"
        assert "log_forward" in reply["error"]
        assert not conn.dispatcher._handshake_done
        assert hub.subscription_count() == 0
    finally:
        conn.close()


def test_second_connection_never_sees_the_first_ones_lines(ctx, pool, hub, logger) -> None:
    first = _Conn(ctx, pool, hub)
    second = _Conn(ctx, pool, hub)
    try:
        assert first.hello({"launch_id": "foreign"})["log_forward"] == "on"
        assert second.hello(send_field=False)["log_forward"] == "off"
        logger.info("for the first connection only")
        assert first.next_log()["message"] == "for the first connection only"
        assert second.frames_until_ping() == []
    finally:
        first.close()
        second.close()


# ---------------------------------------------------------------------------
# Stream contents
# ---------------------------------------------------------------------------


def test_ring_is_replayed_on_subscribe_then_live(ctx, pool, hub, logger) -> None:
    logger.error("startup failure")
    logger.debug("below every min level")
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello({"launch_id": "foreign"})["log_forward"] == "on"
        replayed = conn.next_log()
        assert replayed["message"] == "startup failure"
        assert replayed["replay"] is True
        logger.info("after subscribe")
        live = conn.next_log()
        assert live["message"] == "after subscribe"
        assert live["replay"] is False
    finally:
        conn.close()


def test_min_level_filters_records(ctx, pool, hub, logger) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello({"launch_id": "foreign", "min_level": "warning"})["log_forward"] == "on"
        logger.info("too quiet")
        logger.error("loud enough")
        assert conn.next_log()["message"] == "loud enough"
    finally:
        conn.close()


def test_exception_text_is_forwarded(ctx, pool, hub, logger) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello({"launch_id": "foreign"})["log_forward"] == "on"
        try:
            raise RuntimeError("the raw failure")
        except RuntimeError:
            logger.exception("request failed")
        frame = conn.next_log()
        assert frame["level"] == "ERROR"
        assert frame["message"] == "request failed"
        assert "Traceback (most recent call last)" in frame["exc_text"]
        assert "RuntimeError: the raw failure" in frame["exc_text"]
    finally:
        conn.close()


def test_long_message_and_traceback_are_truncated(ctx, pool, hub, logger) -> None:
    conn = _Conn(ctx, pool, hub)
    try:
        assert conn.hello({"launch_id": "foreign"})["log_forward"] == "on"
        huge = "я" * (LOG_TEXT_MAX_BYTES * 2)
        try:
            raise ValueError(huge)
        except ValueError:
            logger.exception(huge)
        frame = conn.next_log()
        for field in ("message", "exc_text"):
            text = frame[field]
            assert len(text.encode("utf-8")) <= LOG_TEXT_MAX_BYTES
            assert text.endswith("[truncated]")
    finally:
        conn.close()


def test_truncate_text_keeps_short_text_and_never_splits_a_character() -> None:
    assert truncate_text("short", 64) == "short"
    cut = truncate_text("я" * 100, 41)
    assert len(cut.encode("utf-8")) <= 41
    assert cut.endswith("[truncated]")
    assert set(cut[: -len(" ... [truncated]")]) == {"я"}


def test_unsubscribe_on_disconnect(ctx, pool, hub) -> None:
    conn = _Conn(ctx, pool, hub)
    assert conn.hello({"launch_id": "foreign"})["log_forward"] == "on"
    assert hub.subscription_count() == 1
    conn.close()
    assert _wait_until(lambda: hub.subscription_count() == 0)


# ---------------------------------------------------------------------------
# Back-pressure and feedback (hub level, with a controllable sink)
# ---------------------------------------------------------------------------


class _GatedWriter:
    """A sink writer whose first write blocks until released; records every frame."""

    def __init__(self) -> None:
        self.entered = threading.Event()
        self.release = threading.Event()
        self.buffer = bytearray()
        self._first = True

    def write(self, data: bytes) -> None:
        if self._first:
            self._first = False
            self.entered.set()
            self.release.wait(10.0)
        self.buffer += data

    def flush(self) -> None:
        return None

    def frames(self) -> list[dict]:
        stream = io.BytesIO(bytes(self.buffer))
        out: list[dict] = []
        while stream.tell() < len(self.buffer):
            header, _ = read_frame(stream)
            out.append(header)
        return out


def _entry(message: str, level: int = logging.INFO) -> LogEntry:
    return LogEntry(
        ts_unix_s=time.time(),
        levelno=level,
        level=logging.getLevelName(level),
        logger="test",
        message=message,
        exc_text=None,
        thread="MainThread",
    )


def test_overflow_is_reported_once_as_dropped(logger) -> None:
    hub = LogHub(None, queue_size=5)
    hub.install(logger)
    writer = _GatedWriter()
    sub = hub.subscribe(EventSink(writer, FrameWriteLock(), None), logging.INFO)
    try:
        logger.info("r0")
        assert writer.entered.wait(5.0), "the forwarder never started writing"
        # r0 is being written (stalled); r1..r19 overflow the 5-slot queue.
        for i in range(1, 20):
            logger.info("r%d", i)
        writer.release.set()
        assert _wait_until(lambda: len(writer.frames()) == 6)
        frames = writer.frames()
        assert [f["message"] for f in frames] == ["r0", "r15", "r16", "r17", "r18", "r19"]
        assert [f["dropped"] for f in frames] == [0, 14, 0, 0, 0, 0]
    finally:
        writer.release.set()
        sub.close()
        hub.uninstall(logger)


def test_logging_thread_never_blocks_on_a_stalled_reader(logger) -> None:
    hub = LogHub(None, queue_size=100)
    hub.install(logger)
    writer = _GatedWriter()
    sub = hub.subscribe(EventSink(writer, FrameWriteLock(), None), logging.INFO)
    try:
        logger.info("first")
        assert writer.entered.wait(5.0)
        started = time.monotonic()
        for i in range(5000):
            logger.info("line %d", i)
        elapsed = time.monotonic() - started
        # The writer is still stalled; emitting must not have waited for it.
        assert not writer.release.is_set()
        assert elapsed < 2.0, f"emitting 5000 records took {elapsed:.2f} s"
    finally:
        writer.release.set()
        sub.close()
        hub.uninstall(logger)


def test_forwarder_records_are_never_forwarded(logger) -> None:
    hub = LogHub(None)
    hub.install(logger)

    class _LoggingWriter:
        """Logs from inside the write, as a transport diagnostic would."""

        def __init__(self) -> None:
            self.buffer = bytearray()

        def write(self, data: bytes) -> None:
            logger.warning("written %d bytes", len(data))
            self.buffer += data

        def flush(self) -> None:
            return None

    writer = _LoggingWriter()
    sub = hub.subscribe(EventSink(writer, FrameWriteLock(), None), logging.INFO)
    try:
        logger.info("one record")
        assert _wait_until(lambda: len(writer.buffer) > 0)
        # Give a forwarded feedback record time to arrive, if one were queued.
        time.sleep(0.2)
        stream = io.BytesIO(bytes(writer.buffer))
        header, _ = read_frame(stream)
        assert header["message"] == "one record"
        # Exactly one frame: the warning logged inside the write was not forwarded.
        assert stream.tell() == len(writer.buffer)
    finally:
        sub.close()
        hub.uninstall(logger)


def test_failed_write_ends_the_subscription(logger) -> None:
    hub = LogHub(None)
    hub.install(logger)

    class _BrokenWriter:
        def write(self, data: bytes) -> None:
            raise BrokenPipeError("peer gone")

        def flush(self) -> None:
            return None

    sub = hub.subscribe(EventSink(_BrokenWriter(), FrameWriteLock(), None), logging.INFO)
    try:
        logger.info("cannot be delivered")
        assert _wait_until(lambda: sub.closed and hub.subscription_count() == 0)
    finally:
        sub.close()
        hub.uninstall(logger)
