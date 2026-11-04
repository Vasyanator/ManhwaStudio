# Module: modules/ai_backend/ipc

## Purpose
Python implementation of the framed, multiplexed, bidirectional IPC protocol between the Rust
frontend (client) and the Python AI backend (server). The default byte transport is a single
AF_UNIX domain socket (`frame_server.py`); a token-authenticated WebSocket transport
(`frame_ws_server.py`) is an interchangeable fallback for environments without AF_UNIX. This is the
only application-level protocol between the two processes; there is no HTTP server.

The authoritative wire specification is `PROTOCOL.md` in this directory; the per-method surface is
documented in `handlers/MODULE_README.md`.

## Architecture
The package is layered: `framing` owns the wire codec, `events` owns server-push fan-out,
`registry` owns the handler lookup table, `dispatcher` owns the per-connection read loop, and the
listener layer has two interchangeable transports — `frame_server` (AF_UNIX, default) and
`frame_ws_server` (WebSocket fallback). Both feed the SAME `serve_connection`/`Dispatcher`/handler
stack; only the byte transport differs. Handlers live in the `handlers/` sub-package, one module
per feature group, self-registering into `registry.METHOD_HANDLERS` at import time.

```
frame_server.py          — AF_UNIX listener + worker pool + EventBus construction
frame_ws_server.py       — WebSocket (TCP) listener; token-authed handshake, same stack
    └── dispatcher.py    — per-connection read loop, hello handshake, cancel registry
        ├── framing.py   — [u32 BE header_len][header_json][u32 BE blob_len][blob] codec
        ├── events.py    — EventBus: fan-out event{id:0} frames to all live connections;
        │                  the bounded event write shared with the log stream
        ├── log_stream.py— LogHub: per-connection forwarding of logging records (opt-in at hello)
        ├── protocol.py  — shared constants (kind/topic/method/status names, version, guards)
        └── registry.py  — METHOD_HANDLERS dict + register() + HandlerContext + imports handlers/
            └── handlers/ — one module per group; each self-registers at import time
                ├── health.py      — health (pull) + TOPIC_HEALTH push via health worker
                ├── ocr.py         — ocr.manga / ocr.easy / ocr.paddle / ocr.paddle_vl / ocr.surya / ocr.paddle_onnx / ocr.baberu
                ├── textdetector.py— textdetector.{ctd,paddle,surya}.forward
                ├── inpaint.py     — inpaint.lama_v2 / .lama_mpe / .aot / .zits / .zits_pp (+ unloads)
                ├── sdxl.py        — inpaint.sdxl (+ unload); streaming via ProgressEmitter
                ├── flux_fill.py   — inpaint.flux_fill (+ unload); streaming
                ├── flux2_klein.py — inpaint.flux2_klein (+ status, unload,
                │                    component_action,
                │                    prompt_cache.build/list/export/import); streaming
                ├── flux3_klein.py — inpaint.flux3_klein (+ status, unload);
                │                    streaming, mid-run cancel
                ├── streaming.py   — shared request / progress helpers (no methods)
                ├── watermark.py   — watermark.detect / .remove / .unload; streaming
                ├── reline.py      — reline.process
                ├── device.py      — device.get / .set / .cuda_diagnostics
                ├── translate.py   — translate.deep
                └── browser.py     — browser.command
```

Tests live next to the code they cover: `test_framing.py`, `test_events.py`, `test_dispatcher.py`,
`test_log_stream.py`, `test_frame_server.py`, and `test_frame_ws_server.py` in this directory, and one
`handlers/test_<group>.py` per handler module in `handlers/`. They import the package under its
`modules.ai_backend.ipc...` dotted name (pytest puts the repo root on `sys.path`) and run without
torch or any model: every test drives the handlers with a `SimpleNamespace`/`MagicMock` stand-in for
`AppState`.

## Wire format (summary — `PROTOCOL.md` is authoritative)

Every message in either direction is a single frame:

```
[u32 BE header_len][header_json (UTF-8)][u32 BE blob_len][blob (raw bytes)]
```

- `header_json` carries all structured fields (`v`, `id`, `kind`, `method`, `topic`, `status`,
  inline request params, inline result fields).
- `blob` carries raw binary data (PNG image bytes). Never base64. May be zero-length.
- Size guards: header ≤ 1 MiB, blob ≤ 32 MiB.

## Message kinds and event topics

Seven kinds (`hello`, `request`, `progress`, `response`, `cancel`, `event`, `error`) and three event
topics (`health`, `device`, `log`; `log` only on a connection that asked for it at `hello`). Their exact directions, payload fields and
lifecycles are specified in `PROTOCOL.md` §3 and §7 — deliberately NOT restated here, because two
copies of a wire contract in one directory drift.

`TOPIC_HEALTH` replaces health polling. Rust subscribes after the hello handshake via
`BackendClient::subscribe(TOPIC_HEALTH)` and folds events into the shared health snapshot.

## Key components

### `framing.py`
Pure wire codec. `read_frame(reader)` → `(header: dict, blob: bytes)`. `write_frame(writer,
header, blob)` serializes one frame atomically. `FrameWriteLock` serializes concurrent writer
threads per connection. `encode_frame` builds the bytes without I/O (used by `EventBus` to encode
once and fan the same bytes to all subscribers).

### `events.py` — `EventBus`, `write_event_frame`
Thread-safe fan-out of `event{id:0}` frames to all registered `EventSink`s. Each sink is a
`(writer, write_lock, sock)` triple. `write_event_frame` is the one write path of every
server-push frame (broadcast events and the log stream): under the connection's write lock, a
socket-backed sink gets a 2 s deadline for the whole frame, made with `poll` + per-call
`MSG_DONTWAIT` so the socket's own timeout — which the connection's READER runs under — is never
changed. A frame that misses the deadline shuts the connection down (a partly written frame would
corrupt the stream) and the sink is dropped. A sink without a socket (the WebSocket adapter, test
sinks) is written through its writer; the adapter bounds that write itself. `publish` refuses the
`log` topic: it is never broadcast.

### `log_stream.py` — `LogHub`
A `logging.Handler` installed on the root logger by `server.run_server` before any service is
built. `emit` formats the record (message, traceback, both truncated to 64 KiB) and appends it to
a 300-record replay ring and to every subscription's bounded drop-oldest queue (2000); it never
writes, waits on a socket or logs. `LogHub.subscribe(sink, min_level)` replays the ring
(`replay: true`) atomically with the registration and starts ONE forwarder thread per connection,
which writes `event{topic:"log"}` frames through `write_event_frame`; records emitted on a
forwarder thread are dropped (no feedback). `parse_log_forward` / `negotiate_log_forward` hold the
hello-time rule (`on` / `own` / `off`, `PROTOCOL.md` §3.1).

### `registry.py` — `HandlerContext`, `METHOD_HANDLERS`, `register`
`HandlerContext` carries `state` (shared `AppState`), `events` (`EventBus`), `get_health_snapshot`,
and a per-request `progress_emitter` (injected by the dispatcher; `None` for non-streaming
handlers). `register(method, handler)` populates `METHOD_HANDLERS`; the decorator form
`@register(METHOD_X)` is equivalent. Importing this module also imports the `handlers/` package,
triggering all self-registrations.

### `dispatcher.py` — `Dispatcher`
Per-connection read loop. Performs the `hello` handshake (including the `log_forward`
negotiation: the subscription is registered under the write lock of the hello reply, so no log
frame precedes it and every later record is live; it is closed in `serve`'s `finally`), routes
`request` frames to a shared
`ThreadPoolExecutor`, tracks per-id `cancel` events, and serializes all outbound frames through
`FrameWriteLock`. `ProgressEmitter` (one per in-flight request, injected via `dataclasses.replace`
on a per-request context copy) lets streaming handlers push `progress{id}` frames safely under
concurrent load. Per-connection in-flight cap is 32 requests.

### `frame_server.py` — `FrameUnixServer`, `run_frame_server`
`FrameUnixServer` (`ThreadingMixIn + UnixStreamServer`) binds the base backend socket path with
single-instance safety (live peer → `FrameBackendInstanceError`, stale file → unlink), `chmod
0o600`, and unlink-on-close. `run_frame_server(state, socket_path, stop_event, ...)` builds the
shared `EventBus`, worker pool, and `HandlerContext`, then serves until `stop_event` is set.

### `frame_ws_server.py` — `FrameWsServer`, `run_frame_ws_server`
WebSocket fallback transport (Python is the WS server, Rust the WS client). `FrameWsServer`
(`ThreadingMixIn + TCPServer`) binds `(ws_host, ws_port)` (port 0 → ephemeral). Requires `wsproto`
(pure-Python; pulls `h11`). Per connection, `_WsStreamAdapter` drives a `wsproto` SERVER handshake:
it extracts the `token` query param from the handshake target and `hmac.compare_digest`s it against
`ws_token` — mismatch/missing → `RejectConnection` (HTTP 401), match → `AcceptConnection`. After the
upgrade the adapter exposes the `read(n)`/`write(data)`/`flush()` duck-typed stream `framing.py`
needs: inbound WS BINARY payloads are concatenated into ONE ordered byte stream (length prefixes
delimit frames; one WS message == one frame is NOT assumed), PING→PONG, CLOSE/EOF → `read` returns
`b""`. `serve_connection(..., sock=None)` is used (the raw TCP socket must not reach the event bus:
a per-write `settimeout` would corrupt WS framing). `run_frame_ws_server(...)` mirrors
`run_frame_server` but prints `MS_BACKEND_WS_PORT=<bound_port>` (flushed) for the Rust supervisor
and has no AF_UNIX/unlink/chmod handling.

Outbound concurrency model: each connection runs ONE dedicated writer thread that is the sole
caller of `WSConnection.send` + `socket.sendall` after the handshake; response/progress/event
frames (`write`), PONG replies, and the CLOSE echo are all ENQUEUED onto a bounded per-connection
queue instead of being sent inline. This keeps the socket single-writer (no interleaved WS frames).
The read thread's `receive_data`/`events` still shares the one non-thread-safe `WSConnection` with
the writer's `send`, so a small `_ws_lock` guards every `WSConnection` access; it is held only
around the non-blocking encode/parse, never across a blocking `recv`/`sendall`. Slow/dead-client
isolation (the AF_UNIX path gets from `EventSink`'s socket timeout) is provided here by the bounded
queue: a `write`/enqueue that stays blocked on a full queue past `_OUTBOUND_PUT_TIMEOUT_S` (2 s,
matching `events._PUBLISH_WRITE_TIMEOUT_S`) tears the connection down and raises `BrokenPipeError`,
so a wedged peer can never stall the publisher for everyone else.

### `handlers/`
One module per feature group; each calls `registry.register(METHOD_X, handler_fn)` at module level
so the act of importing the package wires everything. The shared touch-point for adding a new group
is a single import line in `handlers/__init__.py`. Handler-layer rules and the group-to-method map
live in `handlers/MODULE_README.md`.

## Contracts and invariants
- **Transport selection and endpoint rules** (`run_server(transport=...)`, driven by
  `ai_backend.py --transport`, default `unix`):
  - The default AF_UNIX socket path is per-platform — `/tmp/manhwastudio_backend_socket` on posix,
    `tempfile.gettempdir()/manhwastudio_backend_socket` on Windows (`ai_backend.py
    default_socket_path()`). It is a cross-process contract and must match the Rust side
    (`backend_ipc::backend_socket_path()`) BYTE-FOR-BYTE. `--socket PATH` overrides it and is
    optional; both sides must be given the same override.
  - AF_UNIX is required for the `unix` transport: on a Python build without `socket.AF_UNIX`,
    `server.run_server` raises a `RuntimeError` naming the missing support rather than falling back
    to another transport.
  - `--ws-token` (or the `WS_TOKEN` environment variable) is REQUIRED for the `ws` transport:
    `run_server` raises `ValueError` rather than serve an unauthenticated WebSocket. `--ws-port 0`
    binds an ephemeral port, and the bound port is printed once as `MS_BACKEND_WS_PORT=<port>` for
    the Rust supervisor to parse. Each transport option also has an environment fallback
    (`MS_BACKEND_TRANSPORT` / `WS_HOST` / `WS_PORT` / `WS_TOKEN`); the CLI flag wins.
  - An unknown `transport` value is a `ValueError`, never a silent fall back to `unix`.
- The frame protocol version is `PROTOCOL_VERSION` in `protocol.py` (mirrored in `crates/ms-backend-ipc/src/protocol.rs`; it also covers the shared on-disk `user_config` storage semantics of `docstore.py`). A client with a different `v` is rejected
  at handshake with a `kind:"error"` frame before any request.
- Image bytes are never base64-encoded on the wire. Request blobs carry raw PNG input; response
  blobs carry raw PNG output (masks, inpaint results, SDXL previews). The text-detector forward
  methods are the exception that carries NO encoding at all: raw RGB u8 tiles in, raw u8
  probability maps out, dimensions in the header (`PROTOCOL.md` §5.3).
- Inpaint methods that need two images (image + mask) use a concatenated blob: `blob = image_png ++
  mask_png` with `image_len`/`mask_len` header fields splitting them. `watermark.remove` applies the
  same convention to its RESPONSE (`clean_png ++ mask_png`); it is the only method that does.
  `inpaint.flux2_klein` extends it with an optional third segment (`reference_len`, absent = none);
  every declared length still has to sum to the blob exactly.
- A `cancel{id}` sets that id's `threading.Event`; the handler observes it and raises `Interrupted`
  to emit `response{status:"interrupted"}`.
- **Outbound error text is sanitized; the log keeps the original.** `_run_handler` calls
  `log.exception` first — that puts the UNTOUCHED exception text and traceback in the process log and
  in the on-disk `backend-errors.log`, which is the detailed technical half of the error contract;
  the record names the method and the id, never a request field — and only then passes `str(exc)`
  through `runtime.error_text.sanitize_torch_error` for the `HEADER_ERROR` field. The one thing it
  currently removes is Torch's out-of-memory advice to set
  `PYTORCH_{CUDA,HIP}_ALLOC_CONF=expandable_segments:True`, which corrupts computation on this
  project's ROCm build and yields black images (`runtime/MODULE_README.md`). Do not "restore" the raw
  text on the wire, and do not widen the sanitizer into a general error-message filter here: it is a
  targeted rewrite that leaves everything else byte-identical, because the user may have to forward
  the message as a diagnostic. The import is deliberate and cheap — `runtime/error_text.py` is
  stdlib-only, so `ipc/` stays torch-free at import time.
  - **The call is unconditional; WHEN it rewrites anything is not this layer's decision.**
    `error_text` is ROCm-gated and defaults to a pass-through, so a dispatcher in a process that
    never ran `configure_rocm_runtime()` — a unit test, a CPU or CUDA install — forwards Torch's
    text byte for byte, and on NVIDIA Torch's advice reaches the user intact because it is correct
    there. Do not add a platform test here: that would put the same rule in two places, and this
    layer is torch-free and cannot ask the question anyway.
- Event fan-out is best-effort. A broken or slow sink is dropped silently; the publisher never
  raises. Slow-client isolation is a 2 s per-frame write deadline (`_PUBLISH_WRITE_TIMEOUT_S`);
  on the AF_UNIX transport a missed deadline shuts the connection down, on the WebSocket transport
  the adapter's full-queue put timeout tears it down — the same bound on both.
- **Never set a timeout or the blocking mode on a connection socket from a write path.** The
  reader shares the socket: a `recv` it enters while such a timeout is in force inherits it, and an
  idle client then loses its connection (`test_events.test_event_write_never_times_out_the_idle_reader`).
  Bound a write with `poll` + `MSG_DONTWAIT` (`events._send_with_deadline`); `socket.dup()` is no
  way out either, since `O_NONBLOCK` belongs to the shared open file description. The AF_UNIX
  transport therefore requires `socket.MSG_DONTWAIT` (`run_frame_server` refuses to start
  without it).
- **Log records are per connection.** Only a connection whose hello negotiated `log_forward: "on"`
  gets `log` events, written by its own forwarder thread; `LogHub.emit` runs on whatever thread
  logs (handlers, the health worker, a library) and must stay non-blocking and log-free. The hub's
  own launch id (`ai_backend.py --launch-id`) decides `own`.
- Handlers must not import `server.py` directly; they receive `AppState` via `HandlerContext.state`.
  ONE documented exception, a stateless function module with no `AppState` counterpart, imported
  INSIDE a function so the handler module remains torch-free at import time:
  `handlers/sdxl.py` -> `_encode_png_bytes_rgb` from `../../inpaint/sdxl.py` (a pure byte helper).
  The FLUX.3 run handler also imports `inpaint/flux3_klein/region.py` lazily: a function module over the
  `AppState.flux3_klein` service it is handed, holding no state of its own. Do not grow this list:
  any NEW access to something that HOLDS state goes through `HandlerContext.state`.
- A `progress{id}` frame's field set is OPEN for additive optional fields, and the klein models'
  load-phase byte level is the precedent: `inpaint.flux2_klein` / `inpaint.flux3_klein` add
  `file_step` / `file_total` / `file_label` / `file_component` while `phase`/`step`/`total`/`label`
  keep their meaning, so a consumer that does not know the new names stays correct.
  `inpaint.flux3_klein` adds a stable `stage` id the same way. An additive field must be OMITTED when absent, never sent as
  `null`, and must never re-purpose one of the four existing names.
- Do not add imports directly to `registry.py`. Add one line to `handlers/__init__.py` only.

## Editing map
- Wire format or protocol constants: `framing.py` and `protocol.py`; update `PROTOCOL.md` first.
- Event bus fan-out behavior or slow-client isolation: `events.py`.
- Log forwarding (record format, queue/ring sizes, truncation, the on/own/off rule): `log_stream.py`;
  the hello field handling: `dispatcher.py`; wire: `PROTOCOL.md` §3.1, §7.
- Handshake, cancel registry, in-flight cap, progress emitter wiring, or outbound error-text
  sanitizing: `dispatcher.py` (the rewrite itself lives in `../runtime/error_text.py`).
- AF_UNIX listener, single-instance safety, or worker pool: `frame_server.py`.
- WebSocket transport, handshake token check, or WS byte-stream adapter: `frame_ws_server.py`.
- Handler for an existing feature group: the matching `handlers/<group>.py`.
- New feature group: create `handlers/<group>.py`, add one import line to `handlers/__init__.py`,
  and add the new method to `PROTOCOL.md §5`.
