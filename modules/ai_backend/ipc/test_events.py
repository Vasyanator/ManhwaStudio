"""
File: modules/ai_backend/ipc/test_events.py

Purpose:
Unit tests for the v2 IPC event bus (`modules/ai_backend/ipc/events.py`),
focused on the FIX-4 guarantee: one slow/dead subscriber must never stall
`publish()` for the other (fast) subscribers, and a stuck/broken sink is dropped.

Also pins that an event write never changes the timeout of the socket the
connection's reader uses (the shared-socket timeout race), that a write past the
deadline ends the connection cleanly, and that the `log` topic is never
broadcast.

Notes:
A real `socket.socketpair()` provides a faithful blocking sink. A slow client is
simulated by never draining its receive end and filling the send-buffer so the
server-side write blocks; the bus's per-write timeout must then drop that sink
without holding up a fast sink registered alongside it.
"""

from __future__ import annotations

import socket
import threading
import time
from concurrent.futures import ThreadPoolExecutor

import pytest

from modules.ai_backend.ipc import events as events_mod
from modules.ai_backend.ipc import registry
from modules.ai_backend.ipc.dispatcher import serve_connection
from modules.ai_backend.ipc.events import EventBus, EventSink
from modules.ai_backend.ipc.framing import FrameWriteLock, read_frame, write_frame
from modules.ai_backend.ipc.protocol import PROTOCOL_VERSION
from modules.ai_backend.ipc.registry import HandlerContext


def _sink_from_socket(sock: socket.socket) -> EventSink:
    writer = sock.makefile("wb", buffering=0)
    return EventSink(writer, FrameWriteLock(), sock)


def test_slow_sink_does_not_block_fast_sink(monkeypatch) -> None:
    # Shrink the per-write timeout so the test is fast; the wedged sink should
    # be dropped after this, never blocking the fast sink's delivery.
    monkeypatch.setattr(events_mod, "_PUBLISH_WRITE_TIMEOUT_S", 0.2)

    bus = EventBus()

    # Fast sink: a live socketpair whose client end is actively drained.
    fast_srv, fast_cli = socket.socketpair()
    # Slow sink: a socketpair whose client end is NEVER read, so the server
    # send-buffer fills and the write eventually blocks -> times out -> dropped.
    slow_srv, slow_cli = socket.socketpair()
    slow_srv.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
    slow_cli.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)

    try:
        bus.register(_sink_from_socket(fast_srv))
        bus.register(_sink_from_socket(slow_srv))
        assert bus.subscriber_count() == 2

        fast_reader = fast_cli.makefile("rb", buffering=0)
        received: list[dict] = []

        def _drain_fast() -> None:
            # Read whatever the fast sink receives so its buffer never fills.
            for _ in range(20):
                try:
                    header, _blob = read_frame(fast_reader)
                except Exception:  # noqa: BLE001 - stream closed at test teardown
                    return
                received.append(header)

        drainer = threading.Thread(target=_drain_fast, daemon=True)
        drainer.start()

        # Publish a big-ish payload repeatedly: the slow sink's 4 KiB send-buffer
        # cannot absorb it, so its write blocks past the timeout and it is
        # dropped, while the fast sink keeps getting frames.
        big = "x" * 2000
        done = threading.Event()

        def _publish_many() -> None:
            for _ in range(10):
                bus.publish("health", {"ok": True, "note": big})
            done.set()

        pub = threading.Thread(target=_publish_many, daemon=True)
        pub.start()

        # If a slow sink could stall publish(), this would block far longer than
        # a handful of timeouts; bound it generously and assert it finished.
        assert done.wait(5.0), "publish() was stalled by the slow sink"

        # The slow sink must have been dropped; the fast sink survives.
        assert bus.subscriber_count() == 1
        # The fast client actually received events (delivery was not blocked).
        # Give the drain thread a moment to record at least one frame.
        for _ in range(50):
            if received:
                break
            threading.Event().wait(0.02)
        assert received, "fast sink received no events"
        assert received[0]["topic"] == "health"
    finally:
        for s in (fast_srv, fast_cli, slow_srv, slow_cli):
            try:
                s.close()
            except OSError:
                pass


def test_partial_writer_delivers_complete_frame() -> None:
    """A writer that accepts only 1 byte per call still delivers the full frame.

    This exercises the `_write_all` loop added in FIX-1: without it, a single
    `writer.write(frame)` that short-writes would silently drop the tail and
    corrupt the frame stream.
    """
    bus = EventBus()

    received_bytes = bytearray()

    class _OneBytewriterWriter:
        """Accepts exactly 1 byte per `write()` call."""

        def write(self, data: bytes) -> int:
            if data:
                received_bytes.append(data[0])
                return 1
            return 0

        def flush(self) -> None:
            pass

    sink = EventSink(_OneBytewriterWriter(), FrameWriteLock(), None)
    bus.register(sink)
    bus.publish("health", {"ok": True})
    # Sink must still be alive (no exception) and received_bytes must be non-empty.
    assert bus.subscriber_count() == 1
    assert len(received_bytes) > 0

    # The received bytes must form a valid frame decodable by read_frame.
    import io
    from modules.ai_backend.ipc.framing import read_frame
    header, blob = read_frame(io.BytesIO(bytes(received_bytes)))
    assert header["topic"] == "health"
    assert header["ok"] is True
    assert blob == b""


def test_dead_sink_is_dropped() -> None:
    # A sink whose writer raises on write is treated as dead and removed, and
    # publish() does not raise.
    bus = EventBus()

    class _BrokenWriter:
        def write(self, data):  # noqa: ANN001
            raise BrokenPipeError("peer gone")

        def flush(self) -> None:
            pass

    sink = EventSink(_BrokenWriter(), FrameWriteLock(), None)
    bus.register(sink)
    bus.publish("health", {"ok": True})
    assert bus.subscriber_count() == 0


class _TimeoutWindowSocket:
    """A real socket whose non-None `settimeout` holds the timeout in force for a while.

    Stands in for the accepted connection socket handed to `serve_connection`.
    Every attribute delegates to the real socket; only `settimeout(<seconds>)`
    additionally keeps the new timeout in force for `hold_s` before returning, so
    the "write-side timeout is set on the shared socket" window — if the write path
    opens one at all — is long enough for the reader to enter `recv` inside it.
    """

    def __init__(self, sock: socket.socket, hold_s: float) -> None:
        self._sock = sock
        self._hold_s = hold_s
        self.window_opened = threading.Event()

    def settimeout(self, value: float | None) -> None:
        self._sock.settimeout(value)
        if value is not None:
            self.window_opened.set()
            time.sleep(self._hold_s)

    def __getattr__(self, name: str):  # noqa: ANN204 - plain delegation
        return getattr(self._sock, name)


def test_event_write_never_times_out_the_idle_reader(monkeypatch) -> None:
    """An event write must never change the timeout the connection's reader runs under.

    The reader of a connection and the event bus share one socket. If an event
    write sets a send timeout on that socket, a `recv` the reader enters during the
    write inherits it, and an idle client then ends the connection with
    `socket.timeout`. Here the reader re-enters `recv` while an event is being
    written (a cancel frame wakes it), the client then stays idle longer than the
    write timeout, and the connection must still answer a request afterwards.
    """
    monkeypatch.setattr(events_mod, "_PUBLISH_WRITE_TIMEOUT_S", 0.05)
    saved_handlers = dict(registry.METHOD_HANDLERS)
    registry.register("test.ping", lambda _ctx, _header, _blob, _cancel: ({"pong": True}, b""))
    srv_sock, cli_sock = socket.socketpair()
    cli_sock.settimeout(5.0)
    wrapped = _TimeoutWindowSocket(srv_sock, hold_s=0.4)
    bus = EventBus()
    pool = ThreadPoolExecutor(max_workers=2)
    ctx = HandlerContext(state=None, events=bus, get_health_snapshot=lambda: {"ok": True})
    srv_r = srv_sock.makefile("rb", buffering=0)
    srv_w = srv_sock.makefile("wb", buffering=0)
    cli_r = cli_sock.makefile("rb", buffering=0)
    cli_w = cli_sock.makefile("wb", buffering=0)
    server = threading.Thread(
        target=serve_connection,
        args=(srv_r, srv_w, ctx, pool, bus),
        kwargs={"backend_version": "test", "sock": wrapped},
        daemon=True,
    )
    server.start()
    try:
        write_frame(cli_w, {"v": PROTOCOL_VERSION, "id": 0, "kind": "hello"})
        header, _ = read_frame(cli_r)
        assert header["kind"] == "hello"
        assert bus.subscriber_count() == 1

        publisher = threading.Thread(target=bus.publish, args=("health", {"ok": True}), daemon=True)
        publisher.start()
        # Wait for the write window, if the write path opens one; the fixed code
        # never does, and the test then simply runs the same sequence without it.
        wrapped.window_opened.wait(1.0)
        # Wake the reader: a cancel for an unknown id is a no-op with no answer,
        # so the reader immediately re-enters `recv`, now inside the window.
        write_frame(cli_w, {"v": PROTOCOL_VERSION, "id": 999, "kind": "cancel"})
        publisher.join(timeout=5.0)
        assert not publisher.is_alive()
        # Stay idle well past the write timeout.
        time.sleep(0.3)

        assert server.is_alive(), "the reader ended the connection on a write-side timeout"
        write_frame(cli_w, {"v": PROTOCOL_VERSION, "id": 1, "kind": "request", "method": "test.ping"})
        while True:
            header, _ = read_frame(cli_r)
            if header["kind"] != "event":
                break
        assert header["kind"] == "response"
        assert header["status"] == "ok"
        assert header["pong"] is True
        # The bus still serves the connection.
        assert bus.subscriber_count() == 1
    finally:
        registry.METHOD_HANDLERS.clear()
        registry.METHOD_HANDLERS.update(saved_handlers)
        for f in (cli_w, cli_r):
            f.close()
        cli_sock.close()
        server.join(timeout=2.0)
        for f in (srv_r, srv_w):
            f.close()
        srv_sock.close()
        pool.shutdown(wait=False)


def test_write_timeout_shuts_the_connection_down_cleanly(monkeypatch) -> None:
    """A wedged client costs its connection, and the reader sees a clean end, not an error.

    The bounded write must not leave a partly written frame on a live
    connection: on the deadline the socket is shut down, so the connection's
    reader gets EOF and the sink is dropped.
    """
    monkeypatch.setattr(events_mod, "_PUBLISH_WRITE_TIMEOUT_S", 0.2)
    srv, cli = socket.socketpair()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
    cli.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    try:
        bus = EventBus()
        bus.register(_sink_from_socket(srv))
        big = "x" * 4000
        started = time.monotonic()
        for _ in range(200):
            bus.publish("health", {"ok": True, "note": big})
            if bus.subscriber_count() == 0:
                break
        assert bus.subscriber_count() == 0, "the wedged sink was never dropped"
        assert time.monotonic() - started < 5.0
        # The socket's own timeout (the reader's) was never changed.
        assert srv.gettimeout() is None
        # The reader end of the server socket now reads EOF.
        assert srv.recv(1) == b""
    finally:
        srv.close()
        cli.close()


def test_the_log_topic_is_never_broadcast() -> None:
    bus = EventBus()
    with pytest.raises(ValueError, match="per connection"):
        bus.publish("log", {"message": "x"})
