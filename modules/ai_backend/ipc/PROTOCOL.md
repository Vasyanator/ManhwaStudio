# ManhwaStudio Backend IPC Protocol v2

Authoritative specification for the framed, multiplexed, bidirectional message
protocol between the Rust frontend (client) and the Python AI backend (server)
over a pluggable transport (AF_UNIX by default, loopback WebSocket fallback on
Windows).

This document is the single source of truth. Both sides are implemented purely
from it. The Python constants live in `protocol.py`; the Rust side mirrors the
same string/number values. Any field listed here is part of the contract.

- **Protocol version:** `33` (`PROTOCOL_VERSION`). This is the ONLY compatibility
  gate between the two halves: it is compared in the `hello` handshake and lives in
  `protocol.py` mirrored by `crates/ms-backend-ipc/src/protocol.rs`. It MUST be bumped in BOTH
  files on ANY change to this contract, not only on one judged breaking — a new method,
  a new header or payload field, a new topic, a changed meaning of an existing field, a
  changed blob format. A Rust parity test asserts the two constants agree, but nothing
  can detect a bump that was never made. The program version is never compared (see
  `backend_version` in §2 and §3.1).
- **Transport:** pluggable and platform-selected — AF_UNIX by default (unix),
  loopback WebSocket fallback on Windows. A single persistent connection,
  multiplexed by correlation id. The frame codec is transport-agnostic
  (identical bytes on either carrier; see the WebSocket carrier note in §1).
- **Encoding:** UTF-8 JSON header + raw binary blob (no base64 on the wire).

---

## 1. Frame wire format

Every message — in either direction — is a single frame:

```
+------------------+----------------------------+----------------+------------------+
| u32 BE           | header_json                | u32 BE         | blob             |
| header_len       | (header_len bytes, UTF-8)  | blob_len       | (blob_len bytes) |
+------------------+----------------------------+----------------+------------------+
```

Byte layout, in order:

1. `header_len`: unsigned 32-bit, **big-endian**. Length in bytes of the
   `header_json` segment.
2. `header_json`: exactly `header_len` bytes, a UTF-8 encoded JSON **object**.
3. `blob_len`: unsigned 32-bit, **big-endian**. Length in bytes of the `blob`
   segment. **May be 0** (no blob).
4. `blob`: exactly `blob_len` bytes of raw binary data (e.g. PNG bytes). Absent
   when `blob_len == 0`.

### Size guards

Enforced before allocating or reading either segment. A frame that declares a
larger segment is a fatal protocol error (the reader closes the connection or
emits a `kind:"error"` frame; see §6):

| Guard               | Value          | Constant            |
|---------------------|----------------|---------------------|
| Max header bytes    | 1 MiB          | `MAX_HEADER_BYTES`  |
| Max blob bytes      | 32 MiB         | `MAX_BLOB_BYTES`    |

There is at most **one** blob per frame. Requests/responses that need to move
binary data put it in this blob; everything else (sizes, params, results,
strings, base64-free metadata) lives in `header_json`.

### WebSocket carrier

Over the loopback-WebSocket transport the identical frame bytes ride inside WS
BINARY messages. The receiver treats **all** binary payloads as one ordered byte
stream and delimits frames by the length prefixes above; it does **not** assume
one WS message == one frame (a frame may span several WS messages, or one WS
message may carry parts of several frames). The frame layout is unchanged — the
WebSocket is only a carrier.

---

## 2. Header field reference

`header_json` is always a JSON object. Fields by usage:

| Field             | Type   | Required on            | Meaning                                                                 |
|-------------------|--------|------------------------|-------------------------------------------------------------------------|
| `v`               | int    | `hello`                | Protocol version. `PROTOCOL_VERSION` = 31. Optional/ignored on others.  |
| `id`              | u64    | all framed messages    | Correlation id. `0` means a server-initiated frame (events, hello).     |
| `kind`            | string | all                    | One of `hello`,`request`,`response`,`progress`,`event`,`cancel`,`error`.|
| `method`          | string | `request`              | Method name, e.g. `ocr.manga`. See §5.                                  |
| `topic`           | string | `event`                | Event topic, e.g. `health`. See §7.                                     |
| `status`          | string | `response`             | `ok` \| `error` \| `interrupted`.                                       |
| `error`           | string | `response(error)`,`error` | Human-readable error message.                                        |
| `backend_version` | string | server `hello`         | Backend app version (e.g. `3.4.2`). DIAGNOSTIC ONLY — never compared.    |
| `log_forward`     | object / string | client `hello` (optional) / server `hello` (always) | Client: `{launch_id, min_level}` asks for this connection's log stream; server: `"on"` \| `"own"` \| `"off"`. See §3.1. |
| _method params_   | mixed  | `request`              | Inline request fields (see each method in §5).                          |
| _result fields_   | mixed  | `response(ok)`         | Inline result fields (see each method in §5).                           |

**id rules:**
- The **client** picks `id`: a strictly monotonically increasing `u64`, starting
  at 1. Each in-flight request owns a unique id until its terminal `response`.
- Server `progress`, `response`, and `error` frames that answer a request echo
  that request's `id`.
- `id = 0` is reserved for server-initiated `event` frames and for the `hello`
  handshake.

---

## 3. Kinds and lifecycle

### 3.1 `hello` — handshake (id = 0)

On connect, before any request, the **client** sends:

```json
{ "v": 1, "id": 0, "kind": "hello" }
```
(blob_len = 0)

The **server** replies:

```json
{ "v": 1, "id": 0, "kind": "hello", "backend_version": "3.4.2" }
```
(blob_len = 0)

If `v` does not equal the server's `PROTOCOL_VERSION`, the server replies with a
protocol `error` frame (§6) and closes the connection. The client must treat a
version mismatch as a clean, fatal handshake failure (no requests are sent). The
client applies the same rule to the server's `v` in the reply above.

`backend_version` carries the backend's PROGRAM version. It is diagnostic only: the
client logs it and never compares it with its own build version. Two halves whose
`PROTOCOL_VERSION` agrees are compatible regardless of their program versions.

**Log forwarding opt-in.** A client that wants the backend's log records on this
connection adds one optional field to its `hello`:

```json
{ "v": 1, "id": 0, "kind": "hello",
  "log_forward": { "launch_id": "4f0c…", "min_level": "info" } }
```

- `launch_id: string|null` — the id the client gave the backend it spawned itself
  (`ai_backend.py --launch-id`, env `MS_BACKEND_LAUNCH_ID`); `null` when it spawned
  none. The client's own child's stderr already reaches the client, so its log
  must not arrive twice.
- `min_level: "info"|"warning"|"error"` — optional, default `"info"`; records below
  it are not sent.

The server reply ALWAYS carries `log_forward`:

| value   | meaning                                                                                   |
|---------|-------------------------------------------------------------------------------------------|
| `"on"`  | requested, and `launch_id` is not this backend's own: `log` events follow (§7)             |
| `"own"` | `launch_id` equals this backend's own launch id: nothing is forwarded                      |
| `"off"` | not requested (or this server forwards no logs): nothing is forwarded                      |

A backend started without a launch id never answers `"own"`. A `log_forward` that
is not an object of that shape (a non-string `launch_id`, an unknown `min_level`)
is a protocol `error` frame (`id: 0`) and the connection is closed, like a version
mismatch. The opt-in is PER CONNECTION and lives exactly as long as it: the client
repeats it in the `hello` of every reconnect, and a closed connection ends its
stream. No `log` frame precedes the server's `hello` reply.

**Reachability.** A client reaches a backend it did not spawn only over the AF_UNIX
transport (the fixed or `--socket` path). On the Windows WebSocket transport the
port and token are known only to the app that spawned the backend, so there the
answer is always `"own"` in practice; the mechanism itself is transport-neutral.

### 3.2 `request` → `progress`* → `response` (correlated by `id`)

The client sends a `request`:

```json
{ "v": 1, "id": 42, "kind": "request", "method": "ocr.manga",
  "join_newlines": true, "reflect_strings": false, "manga_model": "base" }
```
(blob = input image PNG bytes, when the method takes an image)

The server MAY emit zero or more `progress` frames with the same `id` before the
terminal frame:

```json
{ "v": 1, "id": 42, "kind": "progress", "step": 7, "total": 30 }
```
(blob = optional preview PNG bytes for SDXL; otherwise blob_len = 0)

A `progress` frame MAY instead carry `memory_report: object` (v31) and then
NONE of `phase` / `step` / `total` / `label` (blob_len = 0): the memory record
of one admitted large-model run (§5.10 "Memory record"). It is not progress: a
client routes it to its memory log and never to a progress bar. A method that
sends one sends it at most once per request, always before the terminal frame
(the service emits it inside the run, on the handler thread, before the
handler returns or raises), on success, failure and cancel alike.

The server then emits exactly one terminal `response`:

```json
{ "v": 1, "id": 42, "kind": "response", "status": "ok",
  "engine": "mangaocr", "lines": ["..."], "text": "..." }
```
(blob = result PNG bytes for inpaint methods, raw u8 maps for the text-detector
forward methods; else blob_len = 0)

After the `response`, the `id` is retired and may not be reused.

### 3.3 `cancel` — real cancellation (client → server)

```json
{ "v": 1, "id": 42, "kind": "cancel" }
```
(blob_len = 0)

`cancel{id}` requests cancellation of the in-flight request with that `id`. This
**replaces** the legacy server-side "latest wins" OCR behavior: the client now
issues an explicit cancel when it abandons a request. The server:
- attempts to stop the work,
- emits a terminal `response` with `status:"interrupted"` for that `id` (it is
  still a valid terminal frame, so the `id` is then retired),
- a cancel for an unknown/already-finished `id` is a no-op.

A new request does **not** implicitly cancel an older one; the client multiplexes
or cancels explicitly.

### 3.4 `event` — unsolicited server push (id = 0)

```json
{ "v": 1, "id": 0, "kind": "event", "topic": "health", "...": "..." }
```

Events are not correlated to any request (`id = 0`). They replace health polling
and carry device changes. `health` and `device` go to every handshaken
connection; `log` goes only to a connection whose `hello` negotiated
`log_forward: "on"` (§3.1), never to every client. See §7 for per-topic
payloads. Clients that do not care about a topic ignore it.

### 3.5 `error` — protocol-level error

See §6. Used for framing/parse/version errors that are not tied to a specific
request result (a failed request uses `response{status:"error"}` instead).

---

## 4. Blob convention

- The blob carries **raw bytes**, never base64. The legacy fields
  `image_base64` / `image_b64` / `mask_base64` / `mask_b64` / `image_png_base64`
  / `preview_png_base64` are **removed** from headers; that binary moves to the
  frame blob.
- A method that takes a single image puts it in the **request** blob.
- A method that returns a single image (inpaint result) puts it in the
  **response** blob, and the corresponding `*_png_base64` result field is
  dropped.
- The text-detector forward methods (§5.3) are the one place where the blob is
  NOT encoded at all: N equal-size raw RGB u8 tiles in, raw u8 probability maps
  out, with the dimensions in the header.
- Methods needing **two** input images (inpaint: image + mask) cannot use one
  blob for both. Convention: the **image** goes in the request blob; the **mask**
  PNG bytes go in a second frame field... — see the per-method note in §5: such
  methods send `image` in the blob and keep `mask` as a sibling. Implementers:
  the agreed encoding for the two-image inpaint methods is documented inline in
  §5.4; do not invent a different one.
- The same appendix convention applies in the RESPONSE direction for the one
  method that returns two images, `watermark.remove`: response blob =
  `clean_png ++ mask_png`, split by `image_len` + `mask_len` response header
  ints (§5.9). Same rule, opposite direction — still no base64.

---

## 5. Method table

Legend:
- **blob(req)** = what binary moves into the request frame blob.
- **blob(resp)** = what binary moves into the response frame blob.
- **stream** = whether the server may emit `progress` frames.
- **cancel** = whether `cancel{id}` is honored (true for the latest-wins OCR
  methods and long inpaint/SDXL runs).
- All request header fields are inline in `header_json`.
- The `HTTP path` column is a historical cross-reference to the endpoint each
  method replaced; it is not an address the backend serves. Methods added after
  the HTTP backend was retired have no such column entry.

Total methods mapped: **56** — the full contents of `ALL_METHODS` in
`protocol.py`, which is the machine-readable source of the same list. A method
present in `protocol.py` but absent here is a documentation defect.

### 5.1 OCR

All OCR methods share the image-in-blob input and `lines`/`text` result. They
run on per-engine single-worker queues and honor `cancel` (legacy "latest wins"
becomes explicit cancel).

| HTTP path        | method            | request fields (inline)                                                                                                                                                                                 | blob(req)       | response fields (status=ok)                                 | blob(resp) | stream | cancel |
|------------------|-------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------|-------------------------------------------------------------|------------|--------|--------|
| POST /ocr/manga  | `ocr.manga`       | `join_newlines: bool=true`, `reflect_strings: bool=false`, `manga_model: string\|null`, `manga_torch_dir: string` (required for `manga_model` `base_torch`, absolute directory; ignored otherwise)          | input image PNG | `engine:"mangaocr"`, `lines: string[]`, `text: string`      | none       | no     | yes    |
| POST /ocr/easy   | `ocr.easy`        | `easyocr_model_dir: string` (required, absolute directory), `join_newlines: bool=true`, `reflect_strings: bool=false`, `easy_langs: string="ko"` (canonical EasyOCR codes, comma-separated, used verbatim) | input image PNG | `engine:"easyocr"`, `lines: string[]`, `text: string`       | none       | no     | yes    |
| POST /ocr/paddle | `ocr.paddle`      | `join_newlines: bool=true`, `reflect_strings: bool=false`, `paddle_lang: string="korean_v5"`                                                                                                             | input image PNG | `engine:"paddleocr"`, `lines: string[]`, `text: string`     | none       | no     | yes    |
| POST /ocr/paddle_vl | `ocr.paddle_vl`| `paddle_vl_model: string` (required, `^[a-z0-9_]{1,64}$`), `paddle_vl_model_dir: string` (required, absolute directory), `join_newlines: bool=true`, `reflect_strings: bool=false`, `paddle_vl_script: string\|null` (lowercased) | input image PNG | `engine:"paddleocrvl"`, `lines: string[]`, `text: string`   | none       | no     | yes    |
| POST /ocr/surya  | `ocr.surya`       | `surya_recognition_dir: string` (required, absolute directory), `surya_detection_dir: string` (required, absolute directory), `join_newlines: bool=true`, `reflect_strings: bool=false`, `surya_task_name: string="ocr_without_boxes"`, `surya_recognize_math: bool=false`, `surya_sort_lines: bool=false`, `surya_drop_repeated_text: bool=false`, `surya_max_sliding_window: int>0\|null`, `surya_max_tokens: int>0\|null` | input image PNG | `engine:"suryaocr"`, `task_name: string`, `lines: string[]`, `text: string` | none | no | yes |
| POST /ocr/paddle_onnx | `ocr.paddle_onnx` | `join_newlines: bool=true`, `reflect_strings: bool=false`, `paddle_onnx_model: string="korean_v5"` (lowercased), `paddle_onnx_device: string="cpu"` (lowercased)                                    | input image PNG | `engine:"paddleocr_onnx"`, `model: string`, `device: string`, `lines: string[]`, `text: string` | none | no | yes |
|                  | `ocr.baberu`      | `baberu_model_files: {vision, prefill, step, vocab}` (required; each an absolute file path), `join_newlines: bool=true`, `reflect_strings: bool=false`                                                    | input image PNG | `engine:"baberuocr"`, `lines: string[]`, `text: string`     | none       | no     | yes    |

Notes:
- `manga_model` value `base_torch` requires Torch (see §6 Torch gate) and `manga_torch_dir`
  (v26), the directory of Rust's pinned download of `kha-white/manga-ocr-base`, loaded with
  `local_files_only=True`; the Hugging Face cache is not read. Absent, empty or relative: a
  `ValueError` naming the field; a missing directory: a "not downloaded" error naming the path.
- `easy`, `paddle_vl`, `surya` require Torch. `paddle`, `paddle_onnx` and `baberu`
  run on the ONNX runtime and do not require Torch; `baberu` runs its vision graph on
  the selected ONNX provider (TensorRT -> CUDA; CPU when the provider is unusable) and
  its two int8 decoders on the CPU execution provider.
- **Model locations are Rust's (v7).** The backend never downloads PaddleOCR-VL or
  Baberu and never reads the Hugging Face cache for them: Rust downloads the pinned,
  sha256-verified files and sends their absolute locations with every request.
  `paddle_vl_model` is an opaque variant label (Rust sends `official_1_6`,
  `official_1_5` or `manga_ja`) used for the lease key, logs and the health echo;
  `paddle_vl_model_dir` is that variant's directory. `baberu_model_files` names the
  vision encoder, decoder prefill, decoder step and `vocab.json`. A missing field is
  a `ValueError` naming it; a non-absolute or missing path is an error naming the
  path. PaddleOCR-VL runs vendored model code (no `trust_remote_code`).
- **EasyOCR and Surya are Rust's too (v12).** The backend loads them offline and never
  downloads them: `easyocr_model_dir` is ONE shared directory holding the
  `craft_mlt_25k.pth` detector once and every downloaded recognizer (easyocr 1.7.2
  file names; `Reader(model_storage_directory=..., download_enabled=False)`, so a
  missing or md5-mismatched file is an error, never a fetch). `easy_langs` arrives
  canonical (Rust owns the code table and the script choice); the backend no longer
  aliases codes such as `zh`. `surya_recognition_dir` is the `text_recognition`
  checkpoint (foundation + recognition), `surya_detection_dir` the `text_detection`
  one, each a directory with Surya's `manifest.json` and every file it lists (surya-ocr
  0.17.1 layout); the detector directory is loaded only for `ocr_with_boxes`. A missing
  directory or an incomplete manifest is a "not downloaded" error naming the path.
- `paddle_onnx_model` is one of the keys in `PADDLE_ONNX_MODEL_TO_LANG`
  (`korean_v5`, `chinese_v5`, ..., `tamil_v3`).

### 5.2 Machine translation

| HTTP path          | method           | request fields (inline)                                                                                                | blob(req) | response fields (status=ok)                                                                  | blob(resp) | stream | cancel |
|--------------------|------------------|------------------------------------------------------------------------------------------------------------------------|-----------|----------------------------------------------------------------------------------------------|------------|--------|--------|
| POST /translate/deep | `translate.deep` | `service: string="google"`, `source: string="auto"`, `target: string="ru"`, `params: object={}`, `texts: string[]` (non-empty) | none      | `service: string`, `translated: int`, `errors: int`, `results: object[]` (each `{ok: bool, ...}`) | none       | no     | no     |

### 5.3 Text detection (forward-only)

The backend runs only the detector **networks**. Rust (`crates/ms-text-detect`)
decides scale and tiling, resizes and pads the page, cuts N equal-size tiles,
and after the call stitches the maps and runs every post-process step (DB
boxes, mask refinement, CRAFT components, dilation). The v3 page-level methods
`textdetector.ctd` / `.paddle` / `.surya` (page path or PNG in, blocks and a mask
PNG out) were removed in v4.

| method                        | request fields (inline)                     | blob(req)                         | response fields (status=ok)                                                                 | blob(resp)       | stream | cancel |
|-------------------------------|---------------------------------------------|-----------------------------------|---------------------------------------------------------------------------------------------|------------------|--------|--------|
| `textdetector.ctd.forward`    | `n: int`, `width: int`, `height: int`       | `n` RGB u8 tiles                  | `engine:"ctd"`, `n: int`, `map_width: int`, `map_height: int`, `channels: ["seg","shrink"]` | u8 maps          | no     | no     |
| `textdetector.paddle.forward` | `n: int`, `width: int`, `height: int`       | `n` RGB u8 tiles                  | `engine:"paddle"`, `n`, `map_width`, `map_height`, `channels: ["prob"]`                     | u8 maps          | no     | no     |
| `textdetector.surya.forward`  | `n: int`, `width: int`, `height: int`, `surya_detection_dir: string` (required, absolute directory) | `n` RGB u8 tiles                  | `engine:"surya"`, `n`, `map_width`, `map_height`, `channels: ["text"]`                      | u8 maps          | no     | no     |

`surya_detection_dir` (v12) is the same Rust-downloaded `text_detection` checkpoint
directory as in `ocr.surya`; the backend loads it offline and answers a missing
directory or incomplete `manifest.json` with a "not downloaded" error.

Engine table (both sides hold it: `FORWARD_SPECS` in `handlers/textdetector.py`,
`ForwardEngine` in `crates/ms-backend-ipc/src/textdetector.rs`):

| engine   | align (tile sides multiple of) | map size                     | channels (blob order) | input normalization (backend)                                  |
|----------|--------------------------------|------------------------------|-----------------------|----------------------------------------------------------------|
| `ctd`    | 64                             | `width x height`             | `seg`, `shrink`       | `/255`, RGB, NCHW float32                                      |
| `paddle` | 32                             | `width x height`             | `prob`                | `/255`, ImageNet mean/std, NCHW float32; MIGraphX -> CPU session |
| `surya`  | 4                              | `width/4 x height/4`         | `text`                | the library processor (`/255`, ImageNet mean/std), no resize; float32 on CUDA |

Blob layouts:
- Request: `n * height * width * 3` bytes — RGB u8, tile-major, then row-major,
  then interleaved channels (`RGBRGB...`). All tiles share one size.
- Response: `n * C * map_height * map_width` bytes — tile-major, then
  channel-major (in `channels` order), then row-major. Each value is
  `round(clip(p, 0, 1) * 255)` of the sigmoid probability `p`.

Validation (both sides; a failure is `response{status:"error"}` with a message):
- `n >= 1`; `width` and `height` are positive multiples of the engine align;
- the request blob length equals `n * height * width * 3` exactly (checked
  arithmetic on the Rust side);
- the request blob and the response it implies both fit `MAX_BLOB_BYTES`, so the
  client sizes its batches against BOTH directions;
- the response header matches the request (`engine`, `n`, map size, channel
  names) and the response blob length is exact;
- a non-finite probability anywhere is an error, never a map of zeros.

Notes:
- CTD and Surya require Torch; Paddle uses the ONNX runtime.
- Not cancellable: one bounded forward pass per request; the client bounds the
  batch instead.

### 5.4 Inpaint

All inpaint engines take **two** input images (image + mask) and return one
result image. Encoding convention (v2):
- **`image` PNG bytes go in the request frame blob.**
- **`mask` PNG bytes go in a second `mask` inline field as raw-binary-in-blob is
  single-slot**, so the mask is carried as a length-prefixed appendix: the
  request blob is `image_png` and the header carries `mask_len: int` naming how
  many trailing bytes of the blob are the mask; i.e. **blob = image_png ++
  mask_png**, and `image_len`/`mask_len` header ints split it. Implementers MUST
  use `image_len` + `mask_len` header fields with a concatenated blob; do not
  base64 either image.
- The result image PNG goes in the **response blob** (legacy
  `image_png_base64` field dropped).

| HTTP path                | method                    | request fields (inline)                                                  | blob(req)            | response fields (status=ok)                                                        | blob(resp) | stream | cancel |
|--------------------------|---------------------------|--------------------------------------------------------------------------|----------------------|------------------------------------------------------------------------------------|------------|--------|--------|
| POST /inpaint/lama_v2    | `inpaint.lama_v2`         | `image_len: int`, `mask_len: int`, `params: object` (`refine, n_iters, max_scales, px_budget, model_name`) | image PNG ++ mask PNG | `engine:"lama_v2"`, `source_size: [w,h]`, `device: string`, `refine: bool`, `model_name: string\|null` | result PNG | no     | yes    |
| POST /inpaint/lama_v2/unload | `inpaint.lama_v2.unload` | (none)                                                               | none                 | `unloaded: bool`                                                                    | none       | no     | no     |
| POST /inpaint/lama_mpe   | `inpaint.lama_mpe`        | `image_len: int`, `mask_len: int`, `params: object` (`inpaint_size`)     | image PNG ++ mask PNG | `engine:"lama_mpe"`, `source_size: [w,h]`, `device: string`, `inpaint_size: int`   | result PNG | no     | yes    |
| POST /inpaint/lama_mpe/unload | `inpaint.lama_mpe.unload` | (none)                                                             | none                 | `unloaded: bool`                                                                    | none       | no     | no     |
| POST /inpaint/aot        | `inpaint.aot`             | `image_len: int`, `mask_len: int`, `params: object` (`inpaint_size`)     | image PNG ++ mask PNG | `engine:"aot"`, `source_size: [w,h]`, `device: string`, `inpaint_size: int`        | result PNG | no     | yes    |
| POST /inpaint/aot/unload | `inpaint.aot.unload`      | (none)                                                                   | none                 | `unloaded: bool`                                                                    | none       | no     | no     |
| (none)                   | `inpaint.zits`            | `image_len: int`, `mask_len: int`, `model_files: object` (required, roles below), `params: object` (`inpaint_size`: int, absent = 1024, clamped to 256..2048) | image PNG ++ mask PNG | `engine:"zits"`, `source_size: [w,h]`, `device: string`, `inpaint_size: int` | result PNG | no | yes |
| (none)                   | `inpaint.zits.unload`     | (none)                                                                   | none                 | `unloaded: bool`                                                                    | none       | no     | no     |
| (none)                   | `inpaint.zits_pp`         | `image_len: int`, `mask_len: int`, `model_files: object` (required, roles below), `params: object` (`inpaint_size`: int, absent = 1024, 512..2048, out of range is a request error) | image PNG ++ mask PNG | `engine:"zits_pp"`, `source_size: [w,h]`, `device: string`, `inpaint_size: int` | result PNG | no | yes |
| (none)                   | `inpaint.zits_pp.unload`  | (none)                                                                   | none                 | `unloaded: bool`                                                                    | none       | no     | no     |
| POST /inpaint/sdxl       | `inpaint.sdxl`            | `image_len: int`, `mask_len: int`, `sdxl_config_dir: string` (required, absolute directory), `sdxl_model_dir: string\|null` (required iff `params.model_path` is the curated repo id), `params: object` (`mode, model_path, positive_prompt, negative_prompt, steps, cfg_scale, denoise_strength, seed, sampler, mask_blur, mask_dilation, lama_model?`) | image PNG ++ mask PNG | `engine:"sdxl"`, `source_size: [w,h]`, `device: string`, `mode: string` | result PNG | **yes** | yes |
| POST /inpaint/sdxl/unload | `inpaint.sdxl.unload`    | (none)                                                                   | none                 | `unloaded: bool`                                                                    | none       | no     | no     |

**ZITS / ZITS++ model files** (v30; the backend never downloads, Rust sends the
pinned catalog files). `model_files` maps a role to the absolute path of one weight
file: `inpaint.zits` takes exactly `ftr` (`InpaintingModel_best_gen.pth`), `tsr`
(`best_transformer_places2.pth`), `structure_upsample` (`StructureUpsampling.pth`) and
`lsm_hawp` (`best_lsm_hawp.pth`); `inpaint.zits_pp` takes exactly `model`
(`last.safetensors`) and `lsm_hawp` (`best_lsm_hawp.safetensors`). A missing or
non-object `model_files`, a missing, extra, non-string or relative role, or a missing
file is a request error naming the field, role or path, raised before any decode or
load. The mask is a strict 8-bit greyscale PNG of the image's size (non-zero =
inpaint); the answer is the FINAL image: every pixel outside the mask is the
source's. An empty mask answers the source without loading anything. A checkpoint
that `torch.load(weights_only=True)` refuses or whose keys do not match is an error
naming the file, never a partial load. Both are small-pool services (lease owners
`inpaint.zits` / `inpaint.zits_pp`).

**SDXL model sources** (v12; the backend never downloads, every load is
`local_files_only=True`):
- `params.model_path` a local `.safetensors` / `.ckpt` file -> `from_single_file(path,
  config=sdxl_config_dir)`. `sdxl_config_dir` is the pinned diffusers config repo Rust
  downloaded (configs and tokenizer files only, with `model_index.json`), chosen by
  Rust per mode: `nine_channel` -> `diffusers/stable-diffusion-xl-1.0-inpainting-0.1`,
  `four_channel` -> `stabilityai/stable-diffusion-xl-base-1.0`. Without it diffusers
  would fetch those configs from the Hub, so a missing directory or `model_index.json`
  is a "not downloaded" error. The field is required on every request and read only for
  this source.
- `params.model_path` a local diffusers folder (with `model_index.json`) ->
  `from_pretrained(path)`.
- `params.model_path == "diffusers/stable-diffusion-xl-1.0-inpainting-0.1"` (the one
  curated repo id) -> `from_pretrained(sdxl_model_dir, variant="fp16")`, where
  `sdxl_model_dir` is Rust's pinned download of that repo's fp16 files. Missing field:
  `ValueError`; missing directory or `model_index.json`: "not downloaded".
- Any other value (another repo id) is refused with a `ValueError`; a missing absolute
  path is a `FileNotFoundError` naming it.

**SDXL streaming detail** (replaces the legacy NDJSON-over-HTTP frames): the
server emits `progress` frames during diffusion:

```json
{ "v":1, "id":42, "kind":"progress", "step":7, "total":30 }
```
- `step: int`, `total: int`.
- An optional per-step latent **preview PNG** goes in that progress frame's
  **blob** (legacy `preview_png_base64`). `blob_len = 0` when no preview.

The terminal SDXL frame is a normal `response` (`status:"ok"` with the result
PNG in the response blob, or `status:"error"` with `error`).

**FLUX.1-Fill-dev** (no HTTP predecessor; same blob convention as above):

| method                       | request fields (inline)                                                                 | blob(req)             | response fields (status=ok)                                                          | blob(resp) | stream  | cancel |
|------------------------------|------------------------------------------------------------------------------------------|-----------------------|----------------------------------------------------------------------------------------|------------|---------|--------|
| `inpaint.flux_fill`          | `image_len: int`, `mask_len: int`, `gguf_path: string` (required, absolute `.gguf` file), `components_dir: string` (required, absolute directory), `params: object` (`mode, prompt, steps, guidance, seed, max_seq, max_side, dilate, feather, seamless, vae_tiling, cpu_offload, miopen_fast, dtype`) | image PNG ++ mask PNG | `engine:"flux_fill"`, `source_size: [w,h]`, `device: string`, `mode: string` | result PNG | **yes** | yes    |
| `inpaint.flux_fill.unload`   | (none)                                                                                     | none                  | `unloaded: bool`                                                                       | none       | no      | no     |
**Model files are Rust's (v26).** The backend never downloads FLUX.1 Fill, and the quant list is the
Rust catalog's: `gguf_path` is the transformer quant the user picked and `components_dir` the
diffusers components (`model_index.json`, VAE, CLIP-L, T5-XXL, scheduler, tokenizers). A missing
field is a `ValueError` naming it; a relative path or a file without the `.gguf` suffix is a
`ValueError`; a missing file or an incomplete components directory is a "not downloaded" error
naming the path. The client refuses such a run itself first, with the label of its download button.

**FLUX streaming detail**: like every streaming inpaint method FLUX carries a `phase` header field;
it never carries a preview blob, and there is one phase:

```json
{ "v":1, "id":42, "kind":"progress", "phase":"generate", "step":3, "total":28, "label":"Генерация" }
```
- `phase:"generate"` — `step`/`total` are diffusion steps.

**FLUX.2 klein 9B region editing** (no HTTP predecessor; same blob convention):

Unlike every other engine here the painted mask is a **permission to change**,
not a hole to fill: every pixel outside it must end up byte-identical. Since v17
the CLIENT enforces that: it dilates the painted mask into the LATENT mask the
request carries, and post-processes the RAW answer itself (colour match, inward
feathered composite). The request carries a REGION of the page rather than a
whole page. The three component paths
are supplied by the client, so generation itself downloads nothing and its streamed
phases are `load`/`generate`. The backend never downloads FLUX.2 klein weights: the
application's model catalog fetches every component, 4B and 9B (v22 removed
`inpaint.flux2_klein.download.check` / `.start`; the old names are unknown methods).

| method                          | request fields (inline)                                                                 | blob(req)              | response fields (status=ok)                                            | blob(resp) | stream  | cancel |
|---------------------------------|------------------------------------------------------------------------------------------|------------------------|--------------------------------------------------------------------------|------------|---------|--------|
| `inpaint.flux2_klein`           | `image_len: int`, `mask_len: int`, `reference_len: int?`, `params: object` (see below)     | region PNG ++ mask PNG [++ reference PNG] | `image_len: int`, `oom_recovered: bool`, `applied: {vae_tiling: bool}`, `text_attention_in_mask: bool`, `vram_step`, `ram_step`, `vram_step_effective`, `ram_step_effective`, `degraded: bool`, `degrade_reason: string\|null` (§5.10) | result PNG | **yes** | yes    |
| `inpaint.flux2_klein.status`    | `params: object={}` (the three paths and `prompt`; may be partial)                         | none                   | `available: bool`, `reason: string\|null`, `components: object`, `components_busy: bool`, `loaded: bool`, `device: string`, `prompt_cached: bool`, `prompt_cache_entry: EntryInfo\|null` (v23), `text_encoder_available: bool`, `guidance_supported: bool` | none | no | no |
| `inpaint.flux2_klein.unload`    | (none)                                                                                     | none                   | `unloaded: bool`                                                          | none       | no      | no     |
| `inpaint.flux2_klein.component_action` | `params: object`, `component: string`, `action: string`                             | none                   | `component`, `action`, `performed: bool`, `components: object`, `components_busy: false`, `device: string` | none | **yes** | yes |
| `inpaint.flux2_klein.prompt_cache.build`  | `params: object` (`prompt_library` required), `name: string?`           | none                   | `prompt: string`, `name: string`, `encoded: bool`, `written: [EntryInfo]`, `renamed: bool`, `prompt_cached: true`, `device: string` | none | **yes** | yes |
| `inpaint.flux2_klein.prompt_cache.list`   | `params: object` (`prompt_library` required; paths optional)             | none                   | `library: string`, `directory: string`, `texts: [{prompt, name, selected: EntryInfo, entries: [EntryInfo]}]`, `skipped: [{file, reason}]`, `text_encoder_available: bool`, `legacy: {migrated, deleted, not_migrated, directory}\|null` | none | no | no |
| `inpaint.flux2_klein.prompt_cache.export` | `params: object` (`prompt_library` required), `file: string`, `path: string` (`*.msprompt`) | none   | `library`, `file`, `path`, `size_bytes`                                   | none       | no      | no     |
| `inpaint.flux2_klein.prompt_cache.import` | `params: object`, `path: string` (`*.msprompt`)                          | none                   | `library`, `file`, `prompt`, `name`, `library_matches: bool`, `already_present: bool`, `origin` | none | no | no |

`params` keys (all optional except `transformer_path` and `vae_path`;
out-of-range numbers are clamped, an unknown enum or a missing/absent
transformer or VAE path is a request error — `text_encoder_path` is optional,
see "generating without a text encoder" below):
`text_encoder_path`, `transformer_path`, `vae_path`, `prompt`,
`steps` (1..50, default 4), `guidance_scale` (1.0..10.0, default 1.0 — see
"guidance and distilled checkpoints" below; on a distilled checkpoint it is
accepted and then ignored),
`strength` (0.25..1.0, default 1.0), `seed: int|null`,
`vram_step` / `ram_step` (§5.10; absent or `null` = `auto`),
`dtype` (`bfloat16` | `float16`),
`vae_tiling: bool` (default `true`), `text_encoder_fp8: bool` (default `false`),
`encoder_on_cpu: bool` (default `true`, v15: «Энкодер на CPU» — the text encoder
runs on the CPU from RAM at every VRAM step; §5.10 "Encoder on the CPU"),
`whole_region: bool` (default `false`),
`max_sequence_length` (64..512, default 512),
`text_attention_in_mask: bool` (default `false`; see below),
`transformer_format` / `transformer_formats` and `text_encoder_format` /
`text_encoder_formats` (v21; see "weight formats" below),
`prompt_library` (v23: the model's prompt library id, `^[a-z0-9_]{1,40}$`,
`flux2_klein_9b` / `flux2_klein_4b`; absent or `null` = no library, memory
only), `text_encoder_source` (v23: the selected encoder source id,
`^[a-z0-9_]{1,32}$`, e.g. `stock` / `uncensored`; absent, `null` or `""` =
unknown), `prompt_cache_precision_order` (v23: distinct precision ids, most
precise first; absent = `[]`); see "prompt library" below;
`lora_path` / `lora_scale` (v29: the transformer LoRA; see "transformer LoRA"
below).
Retired fields are refused BY NAME (a request error naming the field, the
protocol that retired it and what replaced it), even with a `null` value: a
stale client gets a clear error instead of a silently ignored choice. They are
the placement wire (v14) — `placement`, `profile`, `low_cpu_mem_usage`,
`vae_slicing`, `unload_transformer_before_vae`, `unload_text_encoder_after_encode`
— and the region post-processing (v17) — `mask_dilate_px`, `mask_feather_px`,
`color_match`, `color_match_local_pct`, `color_match_scale_px`. Any other
unknown key is ignored. This holds for every `inpaint.flux2_klein*` method that
takes `params` and normalizes it.

**FLUX.2 klein: transformer LoRA** (v29). An optional LoRA of the transformer
(the app's FLUX.2 klein 4B object-removal LoRA), applied at run time as a side
path `y += lora_scale * B(A(x))` on every linear it targets — never merged —,
so it works with the bf16 safetensors transformer AND a GGUF one:

- `lora_path: string` — the ABSOLUTE path of a safetensors LoRA file Rust
  downloaded; absent, `null` or `""` = no LoRA. A relative path, a missing file
  or a non-string is a request error naming `lora_path`.
- `lora_scale: number` — the multiplier, `0 < lora_scale <= 4` and finite;
  REQUIRED with a `lora_path` (a request error naming `lora_scale` otherwise;
  a bool or a string is refused). Sent without a path it is validated and
  unused. The file must carry no `.alpha` tensors: the scale is the whole
  multiplier.
- Accepted file: `lora_A` / `lora_B` (or `lora_down` / `lora_up`) pairs with the
  `diffusion_model.` (ComfyUI / BFL names) or `base_model.model.` (PEFT) prefix,
  converted by diffusers' own FLUX.2 LoRA converter. A file with alpha keys, a
  foreign prefix, a truncated body, a layer the transformer lacks or a shape
  that does not match it (e.g. a 4B LoRA with a 9B transformer) is refused
  BEFORE admission, naming the file and the layer; a run never proceeds without
  the LoRA it asked for.
- Memory: the LoRA's tensors are units of the pipeline handle (block by block,
  like the transformer's own weights), and the denoise forecast adds the side
  path's transient bytes. The pipeline's residency key gains `|lora=<path>`
  when a LoRA is requested, so turning it on or off re-keys the transformer
  (a different handle); the LoRA-less key is unchanged.
- The text encoder, the prompt cache and the prompt library never see the
  LoRA: no cache key or `.status` `prompt_cached` changes with it. `.status`
  reports the residency of the handle of the request's `lora_path`.

**FLUX.2 klein: weight formats and GGUF components** (v21). `transformer_path`
and `text_encoder_path` may each name a `.gguf` file (the container is sniffed
from the file's magic, never from the extension): the unsloth FLUX.2 klein 4B
transformer quants and a Qwen3 4B GGUF text encoder. GGUF weights stay quantized
in memory and are dequantized per forward. Per component, an optional selected
format id and its candidates travel beside the path:

- `transformer_format: string` and `transformer_formats: [{id: string, path:
  string}]` (best first); `text_encoder_format` / `text_encoder_formats` likewise.
  Ids match `^[a-z0-9_]{1,32}$` and are OPAQUE to the backend (the client's list,
  e.g. `bf16`, `q8_0`, `q4_k_m`); a malformed id, a duplicate id, an empty list
  or an entry that is not exactly `{id, path}` with a non-empty `path` is a
  request error naming the field. A candidate's file need not exist: its row
  then reports it unavailable.
- When a `*_formats` list is present it MUST contain the selected id, and that
  entry's `path` must equal the component's `*_path` exactly as strings;
  otherwise a request error.
- When absent, the backend derives the id from the container: `bf16` for a
  safetensors file or a folder, `gguf` for a GGUF file, and there is one
  candidate. A client that sends neither field behaves exactly as before v21.
- The candidates become the `formats[]` rows of `large_models.profiles` (the
  transformer's) and its additive `encoder_formats` (the encoder's); a GGUF row
  reports `compute_path: "gguf"`. The selected format is the one the run uses;
  the backend never switches to another candidate on its own.
- `text_encoder_fp8: true` together with a GGUF text encoder is a request error
  naming both fields (the two quantizations exclude each other; no fallback).
- **Config, tokenizer and scheduler of a GGUF component.** A GGUF file carries
  none of them. The component's `config.json` is probed beside the file (its
  directory and that directory's parent, as for a folder), then in the INSTALLED
  4B package `<side_models>/FLUX.2-klein-4B/` (`transformer/` or `text_encoder/`);
  a candidate is accepted only when it matches the GGUF header (the package
  fallback must declare every compared field and agree on all of them). While a
  component is a GGUF file, that package root also joins the tokenizer /
  scheduler search, LAST. A GGUF component with no matching config anywhere is a
  request error naming the file and the directories probed. Safetensors and
  folder paths never use the package fallback, so 9B and bf16 discovery is
  unchanged.
- The prompt cache keys a GGUF encoder by its own identity (a new encoder
  family), so a bf16-encoded entry is never served to a GGUF encoder.

**The mask is the LATENT mask; the answer is RAW** (v17). The mask segment is
the painted mask already dilated by the client (L8, binarized by the backend,
non-zero = "may be repainted"); the backend applies no morphology and uses it
unchanged as the pipeline's `mask_image` and as the `text_attention_in_mask`
target. The response blob is the RGB PNG of the decoded region, exactly the
region's size, with no colour match and no composite: outside the mask the
pipeline's own latent blend keeps the region, but the answer there is a VAE
round trip of it, NOT byte-identical. The client keeps the run's inputs and
does every post-processing step itself.

Region constraints, enforced by the backend and never fixed up silently: both
sides a multiple of **16** and at least **128 px**, area at most **1048576 px²**,
aspect ratio at most **8:1**. The mask must be an L8 PNG of exactly the region's
size — mode `L` is checked and any other mode (`RGB`, `RGBA`, `P`, …) is a
request error, never converted: guessing which channel carries the permission to
edit would turn a client bug into an edit of the wrong pixels. A violation is a
`status:"error"` naming the offending numbers or the mode that arrived.

**`reference_len` — the user's marks as a separate reference.** Optional; absent
or `0` means the request carries no reference. When present, the blob carries a
THIRD segment after the mask: the user's marks composited over a copy of the
region, an RGB(A) PNG (alpha is dropped) of EXACTLY the region's size —
any other size is a request error. The three lengths must sum to the blob length
exactly, like the two without it. The backend hands it to diffusers'
`Flux2KleinInpaintPipeline` as `image_reference` (one PIL image), a condition
image beside the region the pipeline already conditions on; the region itself
stays the clean image the model edits, and the reference never enters the
composite. The pipeline preprocesses a reference with the region's own rules (the
1 MP cap and the floor to a multiple of 16), so a reference of the region's size
stays pixel-aligned with it — and for a valid region both rules are no-ops. The
large-model manager's admission counts the reference's condition tokens in the
denoise phase (`large_models.profiles` counts them through `shape.references`).

**`whole_region` — editing without a painted mask.** The request format does not
fork: the blob still carries a mask, and under `whole_region: true` it must be
SOLID (every pixel non-zero). The backend verifies that instead of trusting the
flag and answers `status:"error"` naming how many pixels are empty, because a
flag that disagrees with the data would otherwise surface as a partial edit the
user was told not to expect. The mode forces `text_attention_in_mask` to
`false` (see below); what it means for the post-processing is the client's rule.

**`text_attention_in_mask` — the prompt acts only inside the mask.** Opt-in;
absent means `false`, so an older client's request runs unchanged. When `true`
the backend passes the pipeline ONE additive attention mask over the joint
sequence `[text | noisy region tokens | the region's clean condition copy |
reference]` (one token = 16x16 px; a token is "inside" when any of its pixels is
set in the latent mask the request carries, which the pipeline receives as is). Blocked: image tokens outside the
mask reading the text, and the text reading them — for the noisy tokens, the
clean copy and the reference alike, since a reference must have the region's
size and is therefore spatially aligned with it (its token (i, j) shows the
region's pixels). Open: text <-> text, text <-> inside tokens, every image <->
image pair. Why: the region's clean copy shows the model the whole region, so an
instruction can be grounded on a matching object OUTSIDE the mask and edited
there — an edit the latent blend and the client's composite then discard, leaving nothing
changed under the mask. Costs: one `S x S` mask on the compute device (about
150-330 MB at 1 MP; counted in the denoise phase of `large_models.profiles` and
of the manager's admission) and
the flash attention kernel. It is a no-op under `whole_region` (every token is
inside), so that mode forces it to `false`. A mask with no set pixel (refused
before any model loads), or a negative prompt whose text length differs from
the prompt's (guidance), is a
`status:"error"`. The response reports the EFFECTIVE value as the top-level
`text_attention_in_mask: bool` — beside `applied`, never inside it, because the
client persists `applied` into the user's settings and a `whole_region` run
must not switch the user's choice off.

Response detail — `applied` is `{vae_tiling: bool}`: whether the decode ran with
tiling requested or engaged by the degrade ladder, the one setting the client
persists after a run. Where the weights sat is the effective step pair
(`vram_step_effective` / `ram_step_effective`, §5.10), never a flag. The
backend splits denoising from the VAE decode, so an out-of-memory failure in the
decode is recovered from without repeating the denoise — every retry starts from
the same host copy of the latents. The rungs, in order (the large-model manager's
degrade ladder): VAE tiling, but only when tiling would ACTUALLY engage for this
region (diffusers takes the tiled branch only above the VAE's own threshold —
1024 output px on the shipped klein VAE — so below it the flag changes nothing
and `applied.vae_tiling` must not claim a saving that never happened); then the
VAE's tile itself shrunk for ONE decode, lowering the latent and the sample
threshold together, so that tiling engages on a region the shipped threshold
ignores; then the next more economical «Видеопамять» step (which takes the
transformer off the device: `vram_step_effective` below `vram_step`,
`degraded: true`). The lowered tile is an emergency, not a setting: both
thresholds are restored before the answer is sent and neither appears in
`applied`, and its output is not bit-identical to an untiled decode because the
tiles are blended. When a retry was needed `oom_recovered` is `true` and `applied`
names the tiling the client should persist so the next run takes the cheap path
immediately; the step floor the run learned is the backend's (`learned_floor`,
§5.10), and the user's chosen steps are never rewritten.

**FLUX.2 klein per-component residency.** The three WEIGHT-BEARING entries of
`status.components` (`text_encoder`, `transformer`, `vae` — not `tokenizer` /
`scheduler`, which carry none) also carry two fields beside their disk facts:

- `residency`: `"not_loaded"` (the large pool holds no byte of it) | `"ram"` (all
  its bytes on the host) | `"gpu"` (all of them on the compute device) |
  `"mixed"` (genuinely split: a block-juggled component partly parked) |
  `"offloaded"` (kept in the vocabulary for the client; never answered since the
  large-model manager replaced the accelerate hooks). Read from the manager's
  per-component ledger. `"mixed"` is REPORTED, never rounded to a neighbouring
  state.
- `actions`: which of `load` / `unload` / `to_ram` / `to_gpu` / `warmup` are
  possible RIGHT NOW. This list is the AUTHORITY — the client renders it and must
  never re-derive it, or the matrix would exist twice and drift on the first
  edit. Invariants the backend holds: the text encoder offers only `load` /
  `unload` (where it computes is the plan's decision under the request's step
  pair, §5.10 — never a button); the transformer never offers `warmup`
  (the warm-up forwards the VAE only, and no transformer path exists); `load`
  and `unload` appear on BOTH the transformer and the VAE, always together,
  because they act on the pipeline as a whole — the two are ONE large-model
  handle, so one of them alone can neither be dropped nor loaded. The VAE is never moved by hand: no helper exists
  and a host-resident VAE would silently make the next decode run on the CPU.

Both fields are ABSENT — and `components_busy` is `true` — when the backend could
not take its service lock without waiting. A generation holds that lock for its
entire run, so a blocking probe would hang the handler for minutes. **An absent
field means "not known", never "not loaded"**: the same three-state rule the
client already applies to `prompt_cached` and `text_encoder_available`. The rest
of `status` is answered regardless; nothing else in it takes the lock.

`inpaint.flux2_klein.component_action` performs ONE of those actions. It is
STREAMING (`phase:"load"`, the same 0..9 scale) because reading the encoder takes
tens of seconds and the transformer 18 GB, and it claims the same single progress bar a
generation does — so an action and a generation can never run at once. `params`
is the same normalized object every other FLUX.2 call takes. Refusals are
`status:"error"` with an actionable message, never a silent no-op: the action is
not in that component's current `actions`, the service is busy, or the
large-model manager refuses the admission — every action is a manager session,
so a user-pressed load of the 16 GB encoder or a 9B restore to the card goes
through the SAME admission (reserves, limits, reclaim) that a generation does.

**FLUX.2 klein streaming detail**: same frame shape as FLUX.1, two phases:

```json
{ "v":1, "id":42, "kind":"progress", "phase":"load", "step":3, "total":9, "label":"Загрузка VAE" }
```
- `phase:"load"` — `step`/`total` (0..9) follow the run's preparation in order:
  the transformer, tokenizer, VAE and scheduler are loaded and placed (1-5), the
  placed weights are warmed up (6), and only then is the text encoder read and
  the prompt encoded (7-9). That order is a memory contract, not a cosmetic
  choice: the encoder handle is admitted only after the pipeline's, on what the
  pipeline's reservation left, and never above a device ceiling that keeps a
  lower «Видеопамять» step at or below a higher one for both handles together. A warm pipeline reports steps 0 and 9 only (plus
  7-8 when the prompt has to be encoded). The warm-up is a `load` step and never
  a `generate` one.
- **Byte level of a component read** (any phase; normally `load`): while a
  component is read from disk, the current frame (its `phase` / `step` /
  `total` / `label`) is re-emitted with the optional
  fields `file_step` (bytes read so far), `file_total` (bytes of the
  whole component: every shard of a folder, or the one file), `file_label`
  (the file's name for a single file / GGUF, the folder's name for a diffusers
  / transformers folder) and `file_component` (`"transformer"` or
  `"text_encoder"`: WHICH component is read; a client reads an absent field as
  the transformer). `step`, `total` and `label` stay exactly those of the
  step frame, so the overall bar does not move: a byte frame always carries
  the CURRENT step frame. A load rides on its own step — the transformer's
  bytes on step `1`, the text encoder's on step `7`. A read the backend makes
  inside a later step (a component planned on the disk tier read when its
  phase starts, a reload after an out-of-memory retry, weights brought back
  from disk) rides on the step current at that moment: `8` («Кодирование
  промпта») for the encoder, or a `phase:"generate"` frame (same `step` /
  `total` / `label` as the last diffusion-step frame) for a read during the
  denoise — the client shows a disk read there without moving either bar. The
  VAE sends no byte frames. The read's last byte frame has `file_step ==
  file_total`; frames come at most ~5 per second per read plus the final one
  (not one per tensor), and a frame without the fields ends the byte level.
  `file_total` counts THIS read: the whole component for a load, only the
  weights brought back for a re-read. The encoder's byte frames normally come
  after its step-7 frame and before step 8, in a
  generation that encodes, in `prompt_cache.build` and in the encoder's
  `component_action` `load`; a cached prompt reads no encoder and sends none.
  The transformer's come after step 1 on a cold pipeline. Both since v21 (the
  transformer's single-file bytes predate it).

  ```json
  { "v":1, "id":42, "kind":"progress", "phase":"load", "step":7, "total":9,
    "label":"Загрузка текстового энкодера",
    "file_step": 2147483648, "file_total": 8044936192, "file_label": "text_encoder",
    "file_component": "text_encoder" }
  ```
- `phase:"generate"` — `step`/`total` are diffusion steps (`total` already
  accounts for the steps `strength` drops).
- A progress frame that cannot be written (the client is gone) never stops the
  work: the backend logs the first failure of the request at WARNING and keeps
  going, so a disconnect does NOT cancel a FLUX.2 run, a component action or a
  prompt-cache build. `cancel` is observed before the work starts and after it
  returns; cancelling a FLUX.2 run mid-way is not supported yet.

**FLUX.2 klein prompt library** (v23). Encoding a prompt costs an encoder read of
up to ~16 GB (tens of seconds) and yields ~12.6 MB (9B) / ~7.9 MB (4B) of
embeddings, so embeddings are kept in memory (LRU of 8) and as NAMED PRESETS in
one library per MODEL: `<program root>/prompt_cache/<prompt_library>/`. Any
encoder variant of the model may serve its entries.

- **Selection (one owner, the backend).** For every text a run needs — the
  prompt, plus `""` under effective classifier-free guidance — the candidates
  are the memory and library embeddings of the EXACT text (the stripped prompt;
  case and inner whitespace count) at the request's `max_sequence_length`, minus
  those whose width the transformer does not accept. They are ranked: the
  request's `text_encoder_source` first (only when non-empty), then
  `prompt_cache_precision_order` (an entry's precision id is `fp8` when its
  encoder ran with `text_encoder_fp8`, else its format id; unknown ids last),
  memory before a file, newer, file name. The client never re-derives this; it
  renders `prompt_cache_entry` / `selected`.
- `.status` `prompt_cached` is `true` only when EVERY needed text is served;
  `prompt_cache_entry` is the `EntryInfo` of the prompt's choice (`null` when
  none). An empty prompt, an unset path or an invalid field answers
  `false` / `null` without an error — the UI polls this while the user types.
  `.status` never migrates.
- **`EntryInfo`** = `{file, name, encoder_source, encoder_format, encoder_fp8,
  encoder_label, current_encoder, created_at, size_bytes, origin}`. `origin` is
  `built` | `imported` | `migrated_v1` | `migrated_v1_unverified` for a library
  file, `memory` for an embedding encoded in this process and not saved (then
  `file` and `name` are `""`, `size_bytes` 0; an embedding read from a file
  reports that file). `current_encoder` = made by the request's encoder (same
  fingerprint AND `text_encoder_fp8`; `false` without an encoder).
  `encoder_source` is `""` when unknown (manual mode, unverified migration);
  `encoder_label` is then the encoder's folder or file name.
- **`.prompt_cache.build`** («Кэшировать») writes, for every needed text, an
  entry of the CURRENT encoder unless one exists, reusing an embedding the
  backend already encoded with that encoder, else encoding through the encoder
  handle alone (no transformer, no VAE, no image; frames 0, then 7-9 of the
  0..9 `load` scale; the encoder is released afterwards unless it was resident).
  It requires an encoder (an entry names the encoder that made it).
  `encoded: false` = nothing was read; `written` = the entries actually written
  (`[]` when all existed). `name` (optional): absent or empty keeps the preset's
  name (a new preset gets the first ~40 characters of the text); a different
  name RENAMES the preset — every entry of that text, a header rewrite, no
  encode, `renamed: true`. The empty negative prompt's entry is never named.
- **`.prompt_cache.list`** reconciles the library with its files and answers its
  presets, newest first; `""` is never listed, nor a text without an entry at
  the request's length. Each row: `prompt`, `name` (the newest non-empty entry
  name), `entries` ranked by the selection rule, `selected` = the first.
  `skipped` lists files that are not valid entries (never fatal, never deleted).
  `legacy` reports this process's v1 migration (`null` when there was nothing
  to migrate).
- **`.prompt_cache.export`** copies the entry `file` (a bare file name from a
  listing) to `path`, atomically; an existing destination is replaced (the
  save dialog asked).
- **`.prompt_cache.import`** copies `path` into the library IT belongs to (a v2
  file's `library`; a non-FLUX.2 library is refused) — `library_matches` says
  whether that is the requested one; `already_present: true` when the same
  entry was there (nothing written). A v1 file is converted by the migration
  rules below; one that would be deleted or kept is refused naming the reason.
- **Container v2** (`.msprompt`): a safetensors file with one `prompt_embeds`
  bf16 tensor and a string `__metadata__`: `format`
  (`manhwastudio.prompt_cache`), `format_version` (`2`), `library`, `name`,
  `prompt`, `max_sequence_length`, `dtype`, `encoder_source`, `encoder_format`,
  `encoder_fp8`, `encoder_id`, `encoder_label`, `created_at`, `origin`, plus
  informational `text_encoder_path` / `migrated_from`. File names are
  deterministic (`<slug>-<text hash>-<encoder id>[-fp8].msprompt`); the file is
  the truth, `index.json` beside it a rebuildable cache. `encoder_id` is a
  SHA-256 of the encoder's `config.json` plus the sorted `(file name, size)` of
  its weight files (a GGUF file: config + name + size), salted with the RoPE
  base when the loader normalizes it — cheap on purpose.
- **v1 migration** (once per process, on the first `.list` / `.build` /
  `.import` / run naming a library). The v22 layout
  `prompt_cache/<encoder family>/<name>.msprompt` (format
  `manhwastudio.flux2_klein.prompt_cache` v1) is classified against every
  locally findable encoder: an entry recorded under the pre-RoPE-fix identity
  of a RoPE-normalized encoder, or under an unknown uncensored encoder, is
  DELETED (its embeddings are, or may be, wrong); every other one is written as
  a v2 entry (name = its file name, library by tensor width), verified, and only
  then is its v1 file deleted; an emptied family directory is removed; a file
  that cannot be migrated (float16, unknown width, unreadable) stays in place
  and is counted in `not_migrated`.
- The blob is always empty; these methods never stream a preview.
- v22's `.prompt_cache.save` / `.load` are gone (unknown methods): a preset is
  saved by `.build` and read by the run itself.

**Generating without a text encoder.** `text_encoder_path` is OPTIONAL: an
embedding is all a run needs, and the four denoising steps and the VAE decode
never touch the encoder. A machine where the Qwen3 encoder was never downloaded
therefore generates every prompt its library serves — the client sends no
encoder path (or one that no longer exists, which is what a settings file
carried over from another machine looks like; both mean the same thing).

- The absence is an error only where a prompt actually has to be ENCODED: a run
  with a text no embedding serves, and `prompt_cache.build`. Both answer
  `status:"error"` before anything is loaded. A path that exists but carries no
  `config.json` stays a hard error rather than degrading into "no encoder". A
  run whose chosen file vanished after the plan re-plans; with no encoder to
  fall back on it is refused naming the file.
- `.status` reports `text_encoder_available` next to `available`. `available` is
  not `false` merely because the encoder is missing when `prompt_cached` is
  `true`; the client is expected to warn from `text_encoder_available: false`
  that only cached prompts will work. Only the encoder is optional — the
  `tokenizer/` and `scheduler/` directories are pipeline components and are still
  required.
- `large_models.profiles` answers `encoder: null` when nothing will be encoded
  and the encoder is not resident, so the forecast is the pipeline's alone. It
  is advice; the manager's admission of the run is the guard.

**FLUX.2 klein: guidance and distilled checkpoints.** `.status` answers
`guidance_supported: bool` — whether `guidance_scale` can do anything at all on
the configured checkpoint. It is `false` exactly when the checkpoint's own
`model_index.json` declares `"is_distilled": true`, which the shipped klein
builds do: guidance was distilled into such a model, so diffusers computes
`do_classifier_free_guidance = guidance_scale > 1 and not is_distilled` as
`false` and a raised slider buys nothing while costing twice the compute per
denoise step. The backend therefore pins the scale to `1.0` and encodes no
negative prompt on such a checkpoint, however the request was filled in; the
request is NOT refused, and `guidance_scale` stays a valid param. A checkpoint
that declares nothing — a hand-assembled folder of components, which carries no
`model_index.json` — reports `guidance_supported: true` and behaves exactly as
before: the slider is live and classifier-free guidance really runs. The field is
a plain boolean, never a third "unknown" value: it says what the run will do, and
the run treats an undeclared checkpoint as guided. Clients should use it to
disable the control, not to decide whether to send the param.

**FLUX.3 klein region editing** (v15; `ipc/handlers/flux3_klein.py`, service
`inpaint/flux3_klein/`, region semantics `inpaint/flux3_klein/region.py`).
FLUX.3 has no mask input: the REGION is reference #0 and the output is exactly
the region's size. The painted mask is a **permission to change** that the
CLIENT enforces (v17): the response blob is the RAW generated region as an RGB
PNG (the decode clamped and ROUNDED half to even to 8 bits), with no colour
match and no composite, and the client colour-matches and composites it inside
the mask. Here the mask travels for validation only. The
package (DiT of the chosen format, AE, Qwen3-VL text encoder) is a directory the
client names (`source_root`); GGUF DiT / encoder files are named by absolute path
(v24, `dit_formats` / `text_encoder_formats` below). The backend downloads none of
it: the application's model catalog does (v24; the former
`inpaint.flux3_klein.download.check` / `.start` are unknown methods).

| method                               | request fields (inline)                                                                 | blob(req)                         | response fields (status=ok)                                                                 | blob(resp) | stream  | cancel |
|--------------------------------------|------------------------------------------------------------------------------------------|-----------------------------------|----------------------------------------------------------------------------------------------|------------|---------|--------|
| `inpaint.flux3_klein`                | `image_len: int`, `mask_len: int`, `reference_lens: int[]` (0..9 entries, each > 0; absent = `[]`), `params: object` (below) | region PNG ++ mask PNG ++ reference PNGs | `image_len`, `seed: int`, `steps: int`, `width`, `height`, `text_tokens: int`, `applied: {format, fp8_compute: string\|null, compute_path, encoder_mode, ae_dtype}` (`format` the DiT id that ran, a GGUF id since v24; `compute_path` `native` / `scaled_mm` / `dequant` / `gguf`; `encoder_mode` the encoder build that ran, `text` or `vl_refs`, since v28 derived from the image switches after the presence rule), `vram_step`, `ram_step`, `vram_step_effective`, `ram_step_effective`, `degraded: bool`, `degrade_reason: string\|null` (§5.10) | result PNG | **yes** | **mid-run** |
| `inpaint.flux3_klein.status`         | `params: object={}` (may be partial; without `source_root` nothing is available)        | none                              | `available: bool`, `reason: string\|null` (the selected format), `formats: {<dit id>: {available: bool, reason: string\|null, dit_bytes: int}}` (v24: keyed by every OFFERED `dit_formats` id, natives and GGUF; `dit_bytes` the DiT file's size, 0 when absent), `ae_present: bool`, `text_encoder_formats: {<id>: {available: bool, reason: string\|null, bytes: int}}` (v24; `bf16` plus one row per `text_encoder_formats` candidate; available = the weights AND `<source_root>/text_encoder/` exist, `bytes` the weight files' total, 0 when unavailable), `text_encoder_present: bool` (v24: the SELECTED `text_encoder_format`'s row is available; before v24 it meant the bf16 shards), `prompt_cached: bool` and `prompt_cache_entry: EntryInfo\|null` (v24, prompt library below: `params.prompt` served by memory or the library; always `false` / `null` for an empty prompt, while `region_to_encoder` / `references_to_encoder` is on as sent (v28; before: in `vl_refs` mode) and without `source_root`), plus the `health()` fields (`loaded`, `ready`, `device`, `model_key`, `variant` (a GGUF id when a GGUF DiT ran, v24), `fp8_compute`, `compute_path` (`gguf` for a GGUF DiT), `vram_step`, `ram_step`, `degraded`, `last_error`, `dit_device`, `encoder_resident`). Without `source_root` the answer is unavailable with rows for the three native ids and `bf16` only; every OTHER supplied field is validated first, and any other invalid `params` is a request error naming the field, with or without `source_root` | none | no | no |
| `inpaint.flux3_klein.unload`         | (none)                                                                                   | none                              | `unloaded: bool`                                                                              | none       | no      | no     |
| `inpaint.flux3_klein.prompt_cache.build`  | `params: object` (`prompt_library` required, both image switches off), `name: string?` | none                   | `prompt: string`, `name: string`, `encoded: bool`, `written: [EntryInfo]`, `renamed: bool`, `prompt_cached: true`, `device: string` | none | **yes** | yes |
| `inpaint.flux3_klein.prompt_cache.list`   | `params: object` (`prompt_library` required; `source_root` optional)     | none                   | `library: string`, `directory: string`, `texts: [{prompt, name, selected: EntryInfo, entries: [EntryInfo]}]`, `skipped: [{file, reason}]`, `text_encoder_available: bool`, `legacy: null` | none | no | no |
| `inpaint.flux3_klein.prompt_cache.export` | `params: object` (`prompt_library` required), `file: string`, `path: string` (`*.msprompt`) | none   | `library`, `file`, `path`, `size_bytes`                                   | none       | no      | no     |
| `inpaint.flux3_klein.prompt_cache.import` | `params: object`, `path: string` (`*.msprompt`)                          | none                   | `library`, `file`, `prompt`, `name`, `library_matches: bool`, `already_present: bool`, `origin` | none | no | no |

`params` (one mapping, `inpaint/flux3_klein/wire.py`; read by the run, `.status`
and `large_models.profiles`). An UNKNOWN key, a wrong type or an out-of-range
value is a request error naming the field — never clamped:
- `source_root: string` (REQUIRED, the package root);
- `dit_formats: [{id: string, path?: string}]` (v24; the full DiT format order the
  client offers, best first; absent = `[{id:"bf16"},{id:"fp8r"},{id:"nvfp4"}]`). An id
  matches `^[a-z0-9_]{1,32}$` and is owned by the client; the backend reads only
  the three NATIVE ids `bf16` / `fp8r` / `nvfp4`, which carry NO `path` (their
  files are found under `source_root` by the package layout). Every other id is
  a GGUF DiT file and MUST carry an absolute `path`. A native id with a `path`, a
  GGUF id without one, a relative or empty path, an id outside the pattern, an
  unknown entry key (only `id` / `path`), an empty list or a duplicate id is a
  request error naming the entry (`dit_formats[<i>].path`, `dit_formats[<i>].id`; a duplicate is named at its second occurrence). The client sends every offered GGUF candidate, installed or
  not; `.status` reports which are present;
- `format: string` (default `fp8r`) — the selected DiT id, which must be one of
  the OFFERED `dit_formats` ids (else a request error naming `format`; a
  `dit_formats` without `fp8r` therefore needs an explicit `format`); never
  changed by the backend. A GGUF file whose header does not fit the package is
  refused before the admission, naming `format`. A GGUF DiT reads the
  package's root `config.json` and computes through the dequantizing path
  (`compute_path: "gguf"`; `fp8_compute` does not apply);
- `text_encoder_format: string` (v24; default `bf16`) — `bf16` = the
  `text_encoder/` shards under `source_root`; any other value must be a
  `text_encoder_formats` id (a GGUF text-only Qwen3-VL encoder; the tokenizer and
  configs still come from `<source_root>/text_encoder/`), else a request error
  naming `text_encoder_format`; a GGUF encoder whose header does not fit is
  refused before the admission, naming `text_encoder_format`;
- `text_encoder_formats: [{id: string, path: string}]` (v24; GGUF encoder
  candidates only, each with an absolute `path`; absent = none; same id rule and
  refusals as `dit_formats`; `bf16` is reserved for the package shards and is a
  request error here, naming `text_encoder_formats[<i>].id`);
- `region_to_encoder: bool` / `references_to_encoder: bool` (v28; absent or `null` = `false` each):
  the region (reference #0), resp. the user references after it, go to the encoder's vision
  tower beside the caption; every reference goes to the AE either way. Any of them on runs the
  `vl_refs` encoder build, both off the `text` one. A references switch with no reference after
  the region counts as off (the presence rule), so such a run is a `text` run that the prompt
  library may serve. Any of them on (as sent) with a non-`bf16` `text_encoder_format` is a
  request error naming both fields and `text_encoder_format` — the GGUF encoder is the text half
  only, so the client turns both off while one is selected. The v15-v27 `encoder_mode`
  (`text` / `vl_refs`) is an unknown key since v28 and refused like any other;
- `ae_dtype`: `float32` | `bfloat16` (default `float32`);
- `fp8_compute`: `auto` | `scaled_mm` | `dequant` (default `auto`; fp8r only);
- `reference_max_pixels: int|null` (`null` = the model's caps; else 4096..4194304);
- `prompt: string` (required non-empty for a run; stripped);
- `steps: int|null` (1..64; `null` = the package default, 16);
- `seed: int|null` (`null` = a random 32-bit seed, echoed in the answer; else 0..2^64-1);
- `vram_step` / `ram_step` (§5.10; absent or `null` = `auto`);
- `encoder_on_cpu: bool` (default `true`: «Энкодер на CPU», §5.10);
- `whole_region: bool` (default `false`: the mask must be solid and the whole region is regenerated);
- `prompt_library: string|null` (v24; absent or `null` = no library, the in-memory
  cache only; otherwise exactly `flux3_klein`, else a request error naming the field);
- `prompt_cache_precision_order: string[]` (v24; distinct precision ids, most
  precise first — the client sends `["bf16","q8_0","q4_k_m"]`; absent = none).
  FLUX.3 has no `text_encoder_source` (an unknown key): its source is always `stock`.
The post-processing fields of v15-v16 (`mask_feather_px`, `color_match`,
`color_match_local_pct`, `color_match_scale_px`) are unknown keys since v17 and
refused like any other.
There is no guidance and no negative prompt (the model is distilled).

Region constraints (mirrored by the client's frame rule, re-checked here, never
resized): both sides a multiple of **16** and at least **128 px**, area at most
**4194304 px²** (4 MP), aspect ratio at most **4:1**. The mask is an L8 PNG of
exactly the region's size and must not be empty (unless `whole_region`, where it
must be solid). Up to **9** user references (RGB(A) PNGs of any size) follow it;
they become references #1 and up after the region (with two or more references
in total each is capped at 1 MP by the model's own rule; the output stays the
region's size).

**FLUX.3 klein prompt library** (v24; `inpaint/flux3_klein/prompt_cache.py`,
the FLUX.2 library rules above, one library `flux3_klein` for every encoder
format). Text-only encodes only: while an image goes to the encoder (v28:
`region_to_encoder` / `references_to_encoder`; before: `vl_refs` mode) the
caption is encoded with the pixels, so nothing is read from or written to the
library or the prompt memory, `.status` answers `prompt_cached: false` and
`.prompt_cache.build` is refused naming both fields. Such a run is served by
the in-memory encode cache instead (v28, below).
- An entry is the caption's DiT text tokens: tensor `text_tokens`, `[L, 20480]`
  bf16 (`L` the padded token count, a multiple of 80, at most 4096), keyed by
  the exact stripped `prompt`, `max_sequence_length` 4096 and the encoder
  provenance (`encoder_source` `stock`, `encoder_format` the
  `text_encoder_format` id, `encoder_fp8` false; identity = SHA-256 of
  `text_encoder/config.json`, `chat_template.json` and the weight files' names
  and sizes). An entry of another DiT text width is ignored.
- A run whose caption is served (memory, or the library ranked by
  `prompt_cache_precision_order`) does not open the text encoder: the encoder
  may be absent on disk (the whole `<source_root>/text_encoder/` directory
  included: no DiT `formats` row depends on it), the `encoder_load` / `encode` / `encoder_release`
  stages still stream (nothing is read; `text_real_tokens` in the backend log is
  then the padded length), and `large_models.profiles` answers
  `encoder: null` unless the encoder is resident. Every fresh `text` encode is
  kept in memory (also without `prompt_library`). A library file that vanished
  between the plan and the read is replaced by an encode, or the run is refused
  naming the file when no encoder is installed. A run that must encode without
  the selected encoder's weights is refused before any load, naming
  `text_encoder_format`.
- `.prompt_cache.build {params, name?}` encodes through the encoder alone (no
  DiT is loaded; the encoder is released afterwards unless it was resident),
  streaming `phase:"load"` frames of the stages `prepare`, `encoder_load`
  (with its disk-read frames), `encode`, `encoder_release` (same `step` /
  `total` numbering as a run); refused without the encoder. A cancel is
  checked before the call, at every stage begin and after it.
- `.prompt_cache.import` accepts a v2 file of the `flux3_klein` library only
  (a FLUX.2 library's file or a v1 file is refused); `.list` answers
  `legacy: null`.

**FLUX.3 klein encode cache** (v28; `inpaint/edit_engine/encode_cache.py`). A run
with images for the encoder keeps its encoded caption in the backend's memory
(a few entries, byte-capped, never on disk), keyed by the pixel digests of
exactly the images the encoder saw (as it receives them), the caption, which
switches were on and the encoder files' identity (names, sizes, mtimes). The
next run with the same key (the variants of one frame, an unchanged re-run)
admits only the pipeline handle; the `encoder_load` / `encode` /
`encoder_release` stages still stream. A hit still requires the selected
encoder's files on disk. `large_models.profiles` cannot see pixels, so it
always counts the encoder of such a run.

**FLUX.3 klein streaming detail.** Frames carry `phase`, `step`, `total`, `label`
(Russian log text) and a stable `stage` id the client localizes:
- `phase:"load"` — `stage` one of `prepare`, `dit_load`, `ae_load`,
  `dit_offload`, `encoder_load`, `encode`, `encoder_release`, `ref_encode`,
  `dit_restore`, `dit_offload_decode`, `decode`; `step` is its position in the
  full order `prepare, dit_load, ae_load, dit_offload, encoder_load, encode,
  encoder_release, ref_encode, dit_restore, denoise, dit_offload_decode, decode`
  (0..11) and `total` is `11`;
- `phase:"generate"` — `stage:"denoise"`, `step` / `total` are flow-map steps
  (a `0/total` frame when the denoise begins). A degrade retry may repeat steps.
- Disk reads (v21): every checkpoint read of the run adds a byte level to the
  `phase:"load"` frame of the stage in force (same `step` / `total` / `label` /
  `stage`; a reload during the denoise is a `load` frame of stage `denoise`):
  `file_step` / `file_total` (bytes of this read of the component), `file_label`
  (the file name; the folder name for a sharded component) and `file_component`
  (`transformer` = DiT, `text_encoder` = Qwen3-VL encoder, `vae` = AE). Re-reads
  of units brought back from disk are labelled the same. At most one frame per
  0.2 s per read, plus one 100% frame.
- Frames never carry the service's phase-observer info: its keys (since v24 also
  `text_encoder_format`, the encoder id in force) go to the backend log only.

**Cancellation is mid-run**: the backend checks the request's `cancel` at every
`stage` begin and after every denoise step and answers `Interrupted`; the weights
stay wherever the manager's run end leaves them (nothing is unloaded for a cancel)
and the next run starts normally. A cancel is not a memory failure (no degrade).

**Fibo 2.0 Edit Turbo region editing** (v27; `ipc/handlers/fibo2_edit.py`, service
`inpaint/fibo2_edit/`). The mask IS a model input here: the region's pixels with
mask >= 128 are replaced by grey (128,128,128) before the AE and the vision tower
(never with `whole_region`), and the prompt describes the final state of the masked area. The
output is exactly the region's size. The response blob is the RAW generated region
as an RGB PNG (no colour match, no composite); the client finishes it as for FLUX.3
(v17). There is no reference image. The sampling is a fixed 4 steps. The package is
a directory the client names (`source_root`) and the application's model catalog
fills; the backend downloads none of it.

| method                     | request fields (inline)                                                                 | blob(req)                         | response fields (status=ok)                                                                 | blob(resp) | stream  | cancel |
|----------------------------|------------------------------------------------------------------------------------------|-----------------------------------|----------------------------------------------------------------------------------------------|------------|---------|--------|
| `inpaint.fibo2_edit`        | `image_len: int`, `mask_len: int`, `reference_lens: int[]` (must be empty; absent = `[]`; a reference is a request error naming `reference_lens`), `params: object` (below) | region PNG ++ mask PNG | `image_len`, `seed: int`, `steps: int` (4), `width`, `height`, `text_tokens: int`, `applied: {format, fp8_compute: null, compute_path, encoder_mode: "vl", ae_dtype}` (`format` the DiT id that ran; `compute_path` `native` for `bf16`, `gguf` for a GGUF id; `fp8_compute` always present and `null`; `encoder_mode` `vl` when the region went to the encoder, `text` with `region_to_encoder` off (v28), whatever the weight format; `ae_dtype` `float32`), `vram_step`, `ram_step`, `vram_step_effective`, `ram_step_effective`, `degraded: bool`, `degrade_reason: string\|null` (§5.10) | result PNG | **yes** | **mid-run** |
| `inpaint.fibo2_edit.status` | `params: object={}` (may be partial; without `source_root` nothing is available)         | none                              | `available: bool`, `reason: string\|null` (the selected format), `formats: {<dit id>: {available: bool, reason: string\|null, dit_bytes: int}}` (keyed by every offered `dit_formats` id), `ae_present: bool`, `text_encoder_formats: {<id>: {available: bool, reason: string\|null, bytes: int}}` (`bf16` plus one row per `text_encoder_formats` candidate; available = the weights AND `<source_root>/text_encoder/` exist, and for a GGUF id, while an image switch is on as sent, also its `vision_path`: a missing mmproj is then `available: false`, the `reason` naming the file (v28: with every switch off the mmproj is no input); `bytes` the weight files' total, 0 when unavailable), `text_encoder_present: bool` (the SELECTED `text_encoder_format`'s row is available), `prompt_cached: false`, `prompt_cache_entry: null` (both constant: the model has no prompt library), plus the `health()` fields (`loaded`, `ready`, `device`, `model_key`, `variant`, `fp8_compute` (always `null`), `compute_path`, `vram_step`, `ram_step`, `degraded`, `last_error`, `dit_device`, `encoder_resident`). Without `source_root` the answer is unavailable with rows for the supplied `dit_formats` ids (none when absent), `bf16` and the supplied encoder candidates; every OTHER supplied field is validated first, and any other invalid `params` is a request error naming the field, with or without `source_root` | none | no | no |
| `inpaint.fibo2_edit.unload` | (none)                                                                                   | none                              | `unloaded: bool`                                                                              | none       | no      | no     |

`params` (one mapping, `inpaint/fibo2_edit/wire.py`; read by the run, `.status` and
`large_models.profiles`). The accepted keys are exactly `source_root, dit_formats,
format, text_encoder_format, text_encoder_formats, prompt, seed, vram_step, ram_step,
encoder_on_cpu, whole_region, region_to_encoder` (the last since v28); an UNKNOWN key (`steps`, `encoder_mode`, `ae_dtype`,
`fp8_compute`, `reference_max_pixels`, `prompt_library`, `references_to_encoder` among them), a wrong type or
an out-of-range value is a request error naming the field, never clamped:
- `source_root: string` (REQUIRED, the package root);
- `dit_formats: [{id: string, path: string}]` (REQUIRED for a run, non-empty; the DiT
  formats the client offers, best first). EVERY id, `bf16` included, carries an
  absolute `path` (`bf16` is one file in `diffusion_models/`); there are no native ids
  found by layout. An id matches `^[a-z0-9_]{1,32}$`. A missing, relative or empty
  path, an id outside the pattern, an unknown entry key, an empty list or a duplicate
  id is a request error naming the entry (`dit_formats[<i>].path`,
  `dit_formats[<i>].id`). The client sends every offered candidate, installed or not;
- `format: string` (REQUIRED for a run): the selected DiT id, one of the offered
  `dit_formats` ids, else a request error naming `format`; never changed by the
  backend. A file whose header does not fit is refused before the admission, naming
  `format`;
- `text_encoder_format: string` (default `bf16`): `bf16` is implicit, the shards in
  `<source_root>/text_encoder/`, and is never listed; any other value must be a
  `text_encoder_formats` id, else a request error naming `text_encoder_format`;
- `text_encoder_formats: [{id: string, path: string, vision_path?: string}]` (GGUF
  encoder candidates only; absent = none). `path` is the Qwen3-VL text half, and
  `vision_path` its mmproj, both absolute. `vision_path` is required on every
  candidate while `region_to_encoder` is on as sent (the vision tower reads it); with
  the switch off it is optional, validated when sent and never read (v28; before: always
  required). The tokenizer and configs still come from `<source_root>/text_encoder/`.
  Same id rule and refusals as `dit_formats`; `bf16` here is a request error naming
  `text_encoder_formats[<i>].id`. A selected GGUF encoder whose `vision_path` is
  unreadable while the region goes to the encoder is refused at admission, naming the
  field and the file;
- `region_to_encoder: bool` (v28; absent or `null` = `true`): the (greyed) region goes
  to the encoder's vision tower as well as to the AE, the layout the model was trained
  with. `false` encodes the prompt alone (the encoder's prompt is then
  `{"edit_instruction": …}` without the image) with a text build of the encoder that has
  no vision tower and reads no mmproj; the region still reaches the DiT through the AE.
  The model takes no reference, so it has no `references_to_encoder`;
- `prompt: string` (required non-empty for a run; stripped);
- `seed: int|null` (`null` = a random 32-bit seed, echoed in the answer; else 0..2^64-1);
- `vram_step` / `ram_step` (§5.10; absent or `null` = `auto`);
- `encoder_on_cpu: bool` (default `false`: «Энкодер на CPU», §5.10);
- `whole_region: bool` (default `false`: the mask must be solid and the whole region
  is regenerated, with no grey-out).

Region constraints (mirrored by the client's frame rule, re-checked here, never
resized): both sides a multiple of **16** and at least **128 px**, area at most
**2097152 px²**, aspect ratio at most **4:1**. The mask is an L8 PNG of exactly the
region's size and must not be empty (unless `whole_region`, where it must be solid).

**Streaming and cancellation** are FLUX.3's exactly: the frame keys (`phase`, `step`,
`total`, `label`, `stage`, and `file_step` / `file_total` / `file_label` /
`file_component` on a checkpoint read), the `stage` ids and their order, `total` 11
for `phase:"load"`, `phase:"generate"` with `stage:"denoise"` (`total` 4), the mid-run
cancel. The encode stages are also reported when the backend's in-memory encode cache
serves the encode and no encoder session runs; its key is the prompt, the pixels of the
image the encoder saw (none with `region_to_encoder` off), the switch and the encoder
files' identity.

**Qwen Image 2.1 Turbo region editing** (v27; `ipc/handlers/qwen_image21.py`, service
`inpaint/qwen_image21/`). The region is the first reference (`<image1>`) and the
output is exactly the region's size. The painted mask is a permission to change that
the CLIENT enforces. The model has no mask input: unless `whole_region` is set, the
backend draws a red ring (255,0,0) around the mask's bounding box on reference #0, on
top of any marks already in the PNG, for the VAE and (with `region_to_encoder` on) the
vision tower alike. The ring
lies wholly outside the box and a side that does not fit the frame is not drawn; when
no side fits, the run behaves as a whole-region one. The mask also travels for
validation. The response blob is the RAW generated region as an RGB PNG (no colour
match, no composite), so it may still show the ring; the client's composite, which
takes only pixels inside the mask, keeps it off the page. The answer's `ring_box`
says where the ring lies, so the client can keep it out of the colour match. Up to 9
user references follow the region. The sampling is a fixed 8
steps. The package is a directory the client names (`source_root`) and the
application's model catalog fills; the backend downloads none of it.

| method                       | request fields (inline)                                                                 | blob(req)                         | response fields (status=ok)                                                                 | blob(resp) | stream  | cancel |
|------------------------------|------------------------------------------------------------------------------------------|-----------------------------------|----------------------------------------------------------------------------------------------|------------|---------|--------|
| `inpaint.qwen_image21`        | `image_len: int`, `mask_len: int`, `reference_lens: int[]` (0..9 entries, each > 0; absent = `[]`), `params: object` (below) | region PNG ++ mask PNG ++ reference PNGs | `image_len`, `seed: int`, `steps: int` (8), `width`, `height`, `text_tokens: int`, `applied: {format, fp8_compute: null, compute_path, encoder_mode: "vl", ae_dtype}` (`format` the DiT id that ran; `compute_path` `native` for `bf16`, `gguf` for a GGUF id; `fp8_compute` always present and `null`; `encoder_mode` `vl` when any image went to the encoder, `text` when none did (v28), whatever the weight format; `ae_dtype` the dtype the AE ran in, `float32` or `bfloat16`, a model fact no param selects), `vram_step`, `ram_step`, `vram_step_effective`, `ram_step_effective`, `degraded: bool`, `degrade_reason: string\|null` (§5.10), `ring_box: [x0, y0, x1, y1]\|null` (the ring's outer box in region pixels, clamped to the frame, ends exclusive; `null` for a whole-region run or when no side fit) | result PNG | **yes** | **mid-run** |
| `inpaint.qwen_image21.status` | `params: object={}` (may be partial; without `source_root` nothing is available)         | none                              | `available: bool`, `reason: string\|null` (the selected format), `formats: {<dit id>: {available: bool, reason: string\|null, dit_bytes: int}}` (keyed by every offered `dit_formats` id), `ae_present: bool`, `text_encoder_formats: {<id>: {available: bool, reason: string\|null, bytes: int}}` (`bf16` plus one row per `text_encoder_formats` candidate; available = the weights AND `<source_root>/text_encoder/` exist, and for a GGUF id, while an image switch is on as sent, also its `vision_path`: a missing mmproj is then `available: false`, the `reason` naming the file (v28: with every switch off the mmproj is no input); `bytes` the weight files' total, 0 when unavailable), `text_encoder_present: bool` (the SELECTED `text_encoder_format`'s row is available), `prompt_cached: false`, `prompt_cache_entry: null` (both constant: the model has no prompt library), plus the `health()` fields (`loaded`, `ready`, `device`, `model_key`, `variant`, `fp8_compute` (always `null`), `compute_path`, `vram_step`, `ram_step`, `degraded`, `last_error`, `dit_device`, `encoder_resident`). Without `source_root` the answer is unavailable with rows for the supplied `dit_formats` ids (none when absent), `bf16` and the supplied encoder candidates; every OTHER supplied field is validated first, and any other invalid `params` is a request error naming the field, with or without `source_root` | none | no | no |
| `inpaint.qwen_image21.unload` | (none)                                                                                   | none                              | `unloaded: bool`                                                                              | none       | no      | no     |

`params` (one mapping, `inpaint/qwen_image21/wire.py`; read by the run, `.status` and
`large_models.profiles`). The accepted keys are exactly `source_root, dit_formats,
format, text_encoder_format, text_encoder_formats, prompt, seed, vram_step, ram_step,
encoder_on_cpu, whole_region, region_to_encoder, references_to_encoder` (the last two since
v28); an UNKNOWN key (`steps`, `encoder_mode`, `ae_dtype`,
`fp8_compute`, `reference_max_pixels`, `prompt_library` among them), a wrong type or
an out-of-range value is a request error naming the field, never clamped:
- `source_root: string` (REQUIRED, the package root);
- `dit_formats: [{id: string, path: string}]` (REQUIRED for a run, non-empty; the DiT
  formats the client offers, best first). EVERY id, `bf16` included, carries an
  absolute `path` (`bf16` is one file in `diffusion_models/`); there are no native ids
  found by layout. An id matches `^[a-z0-9_]{1,32}$`. A missing, relative or empty
  path, an id outside the pattern, an unknown entry key, an empty list or a duplicate
  id is a request error naming the entry (`dit_formats[<i>].path`,
  `dit_formats[<i>].id`). The client sends every offered candidate, installed or not;
- `format: string` (REQUIRED for a run): the selected DiT id, one of the offered
  `dit_formats` ids, else a request error naming `format`; never changed by the
  backend. A file whose header does not fit is refused before the admission, naming
  `format`;
- `text_encoder_format: string` (default `bf16`): `bf16` is implicit, the shards in
  `<source_root>/text_encoder/`, and is never listed; any other value must be a
  `text_encoder_formats` id, else a request error naming `text_encoder_format`;
- `text_encoder_formats: [{id: string, path: string, vision_path?: string}]` (GGUF
  encoder candidates only; absent = none). `path` is the Qwen3-VL text half, and
  `vision_path` its mmproj, both absolute. `vision_path` is required on every
  candidate while either image switch below is on as sent (the vision tower reads it);
  with both off it is optional, validated when sent and never read (v28; before: always
  required). The tokenizer and configs still come from `<source_root>/text_encoder/`.
  Same id rule and refusals as `dit_formats`; `bf16` here is a request error naming
  `text_encoder_formats[<i>].id`. A selected GGUF encoder whose `vision_path` is
  unreadable while an image goes to the encoder is refused at admission, naming the
  field and the file;
- `prompt: string` (required non-empty for a run; stripped);
- `seed: int|null` (`null` = a random 32-bit seed, echoed in the answer; else 0..2^64-1);
- `vram_step` / `ram_step` (§5.10; absent or `null` = `auto`);
- `encoder_on_cpu: bool` (default `false`: «Энкодер на CPU», §5.10);
- `whole_region: bool` (default `false`: the mask must be solid and the whole region
  is regenerated);
- `region_to_encoder: bool` / `references_to_encoder: bool` (v28; absent or `null` =
  `true` each, the layout the model was trained with): the region (with its ring),
  resp. every user reference after it, goes to the encoder's vision tower as well as
  to the AE. Every image reaches the DiT through the AE either way. An image the encoder
  does not see keeps no vision slot in the encoder's prompt; its AE tokens sit inside
  the user's turn of the joint sequence (before the seen images, or at the end of the
  instruction), never after the whole turn. A references switch with no reference after the region
  counts as off (the presence rule). With no image for the encoder the prompt is
  encoded by a text build of the encoder that has no vision tower and reads no mmproj.
  The red ring is drawn whatever the switches say.

Region constraints (mirrored by the client's frame rule, re-checked here, never
resized): both sides a multiple of **32** and at least **128 px**, area at most
**2097152 px²** (the VAE has no tiling), aspect ratio at most **4:1**. The mask is an L8 PNG of exactly the
region's size and must not be empty (unless `whole_region`, where it must be solid).
Each extra reference (an RGB(A) PNG of any size) is scaled by the backend to at most
min(region pixels, 1048576) px², keeping its aspect, rounded down to the 32 grid and
never upscaled; the output stays the region's size.

**Streaming and cancellation** are FLUX.3's exactly: the frame keys (`phase`, `step`,
`total`, `label`, `stage`, and `file_step` / `file_total` / `file_label` /
`file_component` on a checkpoint read), the `stage` ids and their order, `total` 11
for `phase:"load"`, `phase:"generate"` with `stage:"denoise"` (`total` 8), the mid-run
cancel. The encode stages are also reported when the backend's in-memory encode cache
serves the encode and no encoder session runs; its key is the prompt, the pixels of
exactly the images the encoder saw, which switches were on (after the presence rule) and
the encoder files' identity.

All inpaint engines require Torch.

### 5.5 Device

| HTTP path                    | method                     | request fields (inline)                                                            | blob(req) | response fields (status=ok)                                                                                                                                                                                                                                                                                 | blob(resp) | stream | cancel |
|------------------------------|----------------------------|------------------------------------------------------------------------------------|-----------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|------------|--------|--------|
| GET /device                  | `device.get`               | (none)                                                                              | none      | `selected_device: string`, `available_devices: string[]`, `available_device_options: object[]`, `torch_device_needs_selection: bool`, `max_loaded_models: int`, `selected_onnx_provider: string`, `available_onnx_providers: string[]`, `selected_onnx_device_id: string`, `available_onnx_device_options: object[]`, `available_onnx_devices_by_provider: object`, `onnx_device_needs_selection: bool` | none | no | no |
| POST /device/set             | `device.set`               | `device: string\|null`, `onnx_provider: string\|null`, `onnx_device_id: string\|null`, `max_loaded_models: int\|null` | none | same fields as `device.get` (status=ok)                                                                                                                                                                                                                                                                    | none       | no     | no     |
| GET /device/cuda_diagnostics | `device.cuda_diagnostics`  | (none)                                                                              | none      | `diagnostics: object`                                                                                                                                                                                                                                                                                        | none       | no     | no     |

Notes:
- `device.set` accepts any subset of the four fields; absent/`null` fields are
  left unchanged. Returns the full new device state (identical shape to
  `device.get`).
- Device state changes SHOULD also be pushed via the `device` event topic (§7).

### 5.6 Reline

| HTTP path           | method            | request fields (inline)                                                                 | blob(req) | response fields (status=ok)                                                                  | blob(resp) | stream | cancel |
|---------------------|-------------------|-----------------------------------------------------------------------------------------|-----------|----------------------------------------------------------------------------------------------|------------|--------|--------|
| POST /reline/process | `reline.process` | `image_path: string` (required, on-disk), `output_path: string\|null`, `params: object` (RelineOptions) | none | full Reline service result object passed through verbatim (includes at least `ok`); output written to `output_path` on disk | none | no | no |

Notes:
- Reline operates on **on-disk paths**, not blobs: `image_path` in, processed PNG
  written to `output_path`. No image bytes cross the socket.
- `params` mirrors the Rust `RelineOptions` (`reader_mode`, `upscale`, `sharp`,
  `halftone`, `resize`, `level`, `cvt_color`); `upscale.enabled == true`
  requires Torch and `upscale.model_path`.
- **Model files are Rust's (v26).** Rust reads the Reline model catalog, downloads and extracts the
  chosen model before processing, and sends the checkpoint's absolute path as
  `params.upscale.model_path` (`.pt`, `.pth`, `.ckpt` or `.safetensors`). The backend never fetches
  one: absent, relative or another suffix is a `ValueError`, a missing file a "not downloaded"
  error naming it.
- `reline.process` returns the backend service result object verbatim (the HTTP
  endpoint forwards `result` unchanged).

### 5.7 Health (pull form)

| HTTP path   | method   | request fields | blob(req) | response fields (status=ok)                                                                                                                                                  | blob(resp) | stream | cancel |
|-------------|----------|----------------|-----------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|------------|--------|--------|
| GET /health | `health` | (none)         | none      | the health snapshot object (see §7 `health` topic for the shape)                                                                                                            | none       | no     | no     |

Health is primarily delivered via the `health` event topic; this request/response
form lets a freshly connected client pull the current snapshot once.

### 5.8 Browser (advanced web scraping)

| method            | request fields (inline)      | blob(req) | response fields (status=ok)                 | blob(resp) | stream  | cancel |
|-------------------|------------------------------|-----------|-----------------------------------------------|------------|---------|--------|
| `browser.command` | `payload: object` (required) | none      | the daemon's terminal event dict, inline      | none       | **yes** | partial |

Notes:
- `payload` is the advanced-download command object, e.g.
  `{"command":"open_url","browser":"chrome","url":"https://..."}`. The set of
  commands and their fields is owned by the daemon classes under
  `modules/new_project/`, not by this protocol: `browser.command` is one method
  that tunnels all of them.
- The response header is the daemon's single terminal event
  (`opened` / `result` / `auto_result` / `link_collect_started` /
  `intercept_count` / …) with fields such as `current_url`, `output_dir`,
  `downloaded_images`, `found_links`, `found_pages`, `items`.
- Daemon `progress` events are relayed as `progress{id}` frames. There is never
  a response blob: downloaded images stay on disk and are handed over as
  `output_dir` + a count.
- Cancellation is partial: only commands whose long work polls a cancel file
  (auto-fetch / deep-intercept) honor `cancel{id}`; the rest run to completion.

### 5.9 Visible watermark removal

Domain `watermark.*`, backed by `AppState.watermark`
(`modules/ai_backend/watermark/service.py`). `watermark.detect` is the primary
flow — the predicted mask is handed to the existing inpaint engines — and
`watermark.remove` is the experimental direct network pass.

| method              | request fields (inline)                                                  | blob(req)       | response fields (status=ok)                                                                                                             | blob(resp)             | stream  | cancel |
|---------------------|--------------------------------------------------------------------------|-----------------|-------------------------------------------------------------------------------------------------------------------------------------------|------------------------|---------|--------|
| `watermark.detect`  | `model_dir: string` (required, absolute directory), `params: object={}` (`model, downscale_to, threshold, dilate_px`) | input image PNG | `model: string`, `device: string`, `source_size: [w,h]`, `mask_coverage: float`                                                              | L8 mask PNG            | **yes** | yes    |
| `watermark.remove`  | `model_dir: string` (required, absolute directory), `params: object={}` (`model, tile, overlap, …`) | input image PNG | `model: string`, `device: string`, `source_size: [w,h]`, `image_len: int`, `mask_len: int`                                                   | clean PNG ++ mask PNG  | **yes** | yes    |
| `watermark.unload`  | (none)                                                                    | none            | `unloaded: bool`                                                                                                                            | none                   | no      | no     |

Notes:
- The request blob must be non-empty: unlike the text detectors (§5.3) there is
  no on-disk `page_path` alternative for these methods.
- `watermark.remove` is the one method that returns **two** images. It reuses the
  §5.4 length-prefixed-appendix convention on the RESPONSE side: the response
  blob is `clean_png ++ mask_png` and `image_len` + `mask_len` split it, with
  `image_len + mask_len == blob_len` enforced by strict equality. Neither image
  is base64-encoded, and neither travels in the header.
- `params` is optional; `null` means "absent" and any non-object value is a
  request error. Its keys are owned by the service, not by this protocol.
- `watermark.detect` and `watermark.remove` require Torch. `watermark.unload` does
  not.
- **Model files are Rust's (v26).** The backend never downloads a checkpoint or the
  network code. `model_dir` is the selected model's directory, holding its checkpoint
  and the code checkout `src/`; it is the directory of `params.model` (or of the
  default model when that is absent). A missing field is a `ValueError` naming it; a
  relative path is a `ValueError`; a missing directory, a code file that does not
  match `watermark/code_manifest.json` (the pin table Rust shares) or a checkpoint at
  another size is a "not downloaded" error naming the path.

**Watermark streaming detail**: a `phase` header field, `step`/`total`, a human
`label`, and never a blob:

```json
{ "v":1, "id":42, "kind":"progress", "phase":"generate", "step":1, "total":12, "label":"Плитка 1/12" }
```
- `phase:"generate"` — `step`/`total` are tiles (or detection passes) processed.

### 5.10 Large-model pool (v13)

Domain `large_models.*`, backed by `AppState.large_models`
(`runtime/large_models/manager.py` `LargeModelManager`): the byte-budgeted pool of
the large models (FLUX.2 / FLUX.3 klein) beside the small-model count pool, both
under one residency arbiter. All five are plain request/response, no blob in
either direction, no streaming, no cancel, and none requires Torch to answer (a
`profiles` call on a GPU device reads its memory through Torch when Torch is
present).

| method                       | request fields (inline)                                                                                         | response fields (status=ok) |
|------------------------------|------------------------------------------------------------------------------------------------------------------|-----------------------------|
| `large_models.profiles`      | `model: string` (required), `params: object={}`, `shape: object` (required), `format: string\|null`, `vram_step: string\|null`, `ram_step: string\|null` | `model`, `format`, `selected: object`, `vram: object`, `ram: object`, `learned_floor: object\|null`, `limits: object`, `formats: object[]`, `suggestions: object[]`; a two-handle model adds `encoder`, `encoder_formats`, `run` (below) |
| `large_models.limits.set`    | `vram_cap_bytes: int\|null`, `ram_cap_bytes: int\|null` (each optional)                                          | `limits: {vram_cap, ram_cap}` |
| `large_models.status`        | (none)                                                                                                           | `large_models: object[]`, `limits: {vram_cap, ram_cap}` |
| `large_models.unload`        | `model: string\|null`                                                                                            | `unloaded: string[]` (residency keys) |
| `large_models.learned.reset` | `model: string\|null`                                                                                            | `cleared: int` |

Notes:
- **Two step axes.** «Видеопамять» `vram_step`:
  `max` (the whole model on the card, kept between runs), `phase` (only the
  current stage on the card), `half` (at most half of the usable card for the
  whole model — v33: requested explicitly, a two-handle model's pipeline and
  text encoder TOGETHER, their run's `device_peak` included (before, each
  handle on its own half); `auto` resolving to `half` limits only the
  pipeline —
  the rest copied in per step), `min` (almost nothing kept on the card). «Оперативная
  память» `ram_step`: `keep` (parts not on the card stay in RAM, also between
  runs), `run` (in RAM during the run only), `min` (read from disk on every use).
  Each also takes `auto` (the default when absent or `null`): the first step
  that fits, fastest first; with both on `auto` the walk is RAM-major (VRAM is
  given up before RAM). Along one axis, with the other fixed, a more economical
  step never forecasts more of that axis' memory. Step semantics owner:
  `runtime/large_models/tiers.py` (`VramStep`, `RamStep`, `template_for`).
- `profiles` is READ-ONLY: it probes the budgets and plans, never loads, reserves
  or reclaims. `model` names a model registered with the manager AND served
  through `AppState.large_model_adapters` (the model's service turns `params` —
  its paths and options, same object as its own inpaint method — into the
  manager's options and the torch device; `flux2_klein` and, since v15,
  `flux3_klein`, since v27 `fibo2_edit` and `qwen_image21`); any other name is a request error. An unknown step id is a request error; the retired
  `profile` field is refused by name.
- `shape`: `region_width`, `region_height` (required, > 0, pixels of the generated
  region), `references: [{w, h}]` (optional, pixels before any model-side
  resize), `prompt_tokens` (optional, >= 0), `steps` (optional, > 0). Unknown keys
  are ignored.
- `format` absent/`null` = the best available weight format; the backend NEVER
  changes the format on its own, other formats only appear in `formats` and
  `suggestions`.
- `selected`: what the requested pair resolves to, exactly as an admission would
  plan it (learned floor and reclaim rules applied): `{vram_requested,
  ram_requested, vram: string|null, ram: string|null, fits: bool, needs_reclaim:
  {device_bytes, host_bytes}|null (bytes other idle models must give up),
  reason: string|null, shortest_resource: string|null (refused only), forecast:
  {device_peak, host_peak, peak_phase, time: {load_cold_s, load_warm_s,
  per_step_s, total_s}, calibrated: bool, device_calibrated: bool}|null,
  plan_summary: [{component, tier, exec_device, blocks_device, blocks_host,
  blocks_disk}]}`. A refusal carries the closest attempt's forecast.
- `run: object|null` (v31, two-handle models: FLUX.2 / FLUX.3 klein, Fibo,
  Qwen Image): THE forecast of one run of both handles, computed by the backend
  alone (`runtime/large_models/paired.py` `run_forecast`; the client shows it
  verbatim and never combines `selected` and `encoder` itself): `{device_peak,
  host_peak, host_baseline, peak_phase, device_overhead, calibrated,
  device_calibrated, time: {load_cold_s, load_warm_s, per_step_s, total_s},
  encoder_counted: bool, encodes: bool, vram: string|null, ram: string|null}`.
  Over the plans a run ADMITS (the pipeline planned alone, the encoder beside its
  reservation; full forecasts, a refusal's closest attempt): `device_peak` = the
  maximum of every pipeline phase's device peak plus the encoder's between-runs
  device weights (an encoder kept on the card under `max` stays beside them; `0`
  when it parks or drops), and, when `encodes`, the encode moment (the
  pipeline's resting weights + the encoder's encode peak); `peak_phase` names
  the bounding pipeline phase or `encode`; `host_peak` = the pipeline's host peak
  plus the encoder's growth above `host_baseline` (the baseline counted once);
  `device_overhead` the device context inside `device_peak` (`0` on a host run
  device); `calibrated` / `device_calibrated` both handles'; `time` loads and
  totals of the two handles added, `per_step_s` the pipeline's;
  `encoder_counted` whether the encoder's forecast is inside (`false` when
  `encoder` is `null`, or refused without a forecast); `vram` / `ram` the
  pipeline's admitted steps (`null` when refused). `null` only when the pipeline
  has no forecast at all.
- `vram: {steps: [{id, fits, same_as: string|null, below_floor: bool,
  device_peak: int|null, total_s: float|null}], recommended: string|null,
  floor: string|null}` — the four VRAM steps planned with the selected RAM step
  (the requested one; `keep` when it is `auto` and nothing fits). `ram: {steps:
  [{id, fits, same_as, below_floor, host_peak, total_s}], recommended, floor}` —
  the three RAM steps planned with the selected VRAM step (`max` likewise).
  `same_as` names the step above whose plan this one repeats on this card (the
  UI shows "= «…»"); `below_floor` marks a step faster than the learned floor;
  `recommended` is what `auto` on that axis resolves to with the other axis
  fixed. Forecasts here are the full ones (every activation counted). For a
  two-handle model (v33) every row is the RUN of its cell (the pipeline planned
  for that step pair, the text encoder beside it under the device ceiling a run
  gives it): `fits` is both handles', `device_peak` / `host_peak` / `total_s`
  that run's `run`-style figure, so the row of the selected pair shows `run`;
  a row's `same_as` is kept only when the named row shows the same `fits` and
  figures; `selected`, the `recommended` steps and `formats[].fits_best` are the
  pipeline's own (a run admits the pipeline first), and an axis' `recommended`
  is `null` when its row's run does not fit. Before v33 the rows,
  `selected` and `recommended` came from a re-plan of the pipeline with the
  encoder's admission claimed, which a run never does.
- Meaning of a forecast's `host_peak` (v24): the backend's RSS with NO
  large-pool model loaded (every large handle's bytes taken out: other models',
  this model's own and, for a two-handle model, the other handle's; small-pool
  models and the runtime stay in) plus this plan's own host peak — what the
  process would hold if the loaded large models were unloaded and this one
  loaded. Before v24 the baseline took out only the planned handle's own bytes,
  so other resident large models, and a resident encoder in the pipeline's
  figure, were counted in. Whether the plan fits is judged on its growth above
  that baseline against the probed free RAM (other models' bytes are not free
  unless they could be reclaimed: `needs_reclaim`), which this does not change.
  A forecast whose plan puts nothing on the device in any state (an encoder
  handle under «Энкодер на CPU») has `device_peak` `0` (v24; before, the device
  runtime overhead).
- `limits` here also carries the probed figures: `vram_total`, `vram_free`,
  `vram_reserve`, `ram_total`, `ram_free`, `ram_cgroup_limit`, `ram_reserve`.
  `formats[]`: `{id, available, reason, dit_bytes, compute_path, quality_rank,
  fits_best: {vram, ram}|null}` (what `auto` on both axes resolves to in that
  format); `suggestions[]`: `{kind: "format"|"limits"|"steps", text_key,
  payload}` (every payload names the pair that fits, `{vram, ram}`; a `format`
  one adds `format`); `learned_floor`: `{model,
  format, device_class, vram: string|null, ram: string|null, reason, step,
  recorded_at}`. Shape owner: `ProfilesReport.to_dict()`.
- `limits.set`: an ABSENT field keeps its value, `null` clears it (no cap). Caps
  are bytes, `>= 0`, HARD over every step; `vram_cap` bounds the whole device
  usage, `ram_cap` this process's anonymous memory. What stays resident between
  runs is decided by the steps (the card only under `max`, RAM only under
  `keep`), so the retired `keep_policy` field is refused by name. Persisted in
  `user_config` `General` as `large_models_vram_cap_bytes`,
  `large_models_ram_cap_bytes` (a cleared value removes its key) by
  `runtime/device_service.py`; a stored `General.large_models_keep_policy` from an
  earlier build is ignored (one INFO log) and left in place. A store failure is a
  request error and leaves the limits unchanged. No `device` event is pushed (no
  topic carries the limits).
- `status` entries: `{model, key, format, device, vram_step: string|null,
  ram_step: string|null (effective steps of the last finished run), device_bytes,
  host_bytes, in_use, degraded, degrade_reason, components: {name: {tier:
  "device"|"host"|"disk"|null, exec_device: string|null, blocks_device,
  blocks_host, blocks_disk, device_bytes, host_bytes}}}` (`components` from the
  ledger, no probe). `unload` skips a handle that is in a run (not an error);
  `learned.reset` forgets the learned floor entries (each holds both axes' floors),
  which are kept per device class, model, format and host pin in
  `ManhwaStudio_AI_Models/.cache/large_models/limits.json` (a backend cache, not a
  user document; entries of the retired profile scale are skipped on read); the
  user's chosen steps are never rewritten.
- `General.large_models_oom_score_adj` (bool, default `true`) is read once at
  backend start: on Linux the backend sets its own `oom_score_adj` to `1000`.
- The FLUX.2 / FLUX.3 klein methods (§5.4) take the pair as `params.vram_step` /
  `params.ram_step` (same ids as above; absent or `null` = `auto`). Four step keys
  come back at the top level of the `inpaint.flux2_klein` / `inpaint.flux3_klein` answer, never inside
  `applied`: `vram_step`, `ram_step` (requested), `vram_step_effective`,
  `ram_step_effective` (what ran), plus `degraded` / `degrade_reason`. Since v14
  the placement wire is refused by name (§5.4) and the text encoder may compute
  on the GPU under every step pair whose plan puts it there (`max` / `phase`)
  — unless `encoder_on_cpu` (v15, default `true`) pins it to the CPU.
- **Encoder on the CPU** (v15; `params.encoder_on_cpu`, default `true`, in the
  FLUX.2 and FLUX.3 params and therefore in their `large_models.profiles`
  params): the text encoder is pinned to host execution
  (`LargeModelSpec.host_pin`): it runs on the CPU from RAM at EVERY VRAM step —
  no VRAM row's device forecast or placement includes it, and «Авто» or a
  degrade never moves it to the card — while the RAM step alone keeps it in RAM
  between runs (`keep`), only during the run (`run`), or reads it from its
  files for its own phase and drops it right after (`min`). Its CPU run is on
  the host side of the forecast (`selected.plan_summary` shows its
  `exec_device: "cpu"`). A pinned request is its own manager handle (residency
  key suffix `|host_pin=<component>`) with its own learned floors; toggling the
  flag leaves the other handle idle, reclaimed like any idle holding. With
  `false` the steps place the encoder as before.
- **`large_models.profiles` with `model: "flux3_klein"`** (v24: two handles,
  FLUX.2's answer shape) plans the PIPELINE registration
  `flux3_klein.ae_<ae_dtype>` the params select (DiT + AE; the answer's
  `model`) and its text encoder as a run admits them, exactly as FLUX.2 below:
  the encoder (`flux3_klein_text_encoder.<encoder_mode>`, in the selected
  `text_encoder_format`; v28: `vl_refs` when `region_to_encoder` /
  `references_to_encoder` leaves an image for the encoder after the presence rule over
  `shape.references`, else `text`) is planned on what the pipeline leaves, under the same
  device ceiling a run gives it; `selected` stays the pipeline's plan, the
  run's total is `run` (v31; before, the client summed `selected` + `encoder`),
  and both forecasts carry `host_baseline`. `encoder` is the encoder's `selected`, `null`
  exactly when the encoder is neither needed nor resident (a `text` caption
  served by the prompt library or memory, or no installed encoder; the
  params' `prompt` and prompt-library fields decide, so the client sends them;
  a run with images for the encoder always counts it, since the encode cache
  depends on pixels a forecast does not see); `encoder_formats` are its
  `formats[]` rows, one per offered encoder (`bf16` plus every
  `text_encoder_formats` candidate; in `vl_refs` a GGUF row is unavailable,
  the GGUF holds no vision tower); an encoder that does not fit makes
  `selected.fits` `false` with its `reason` / `shortest_resource`. `params` is
  the FLUX.3 run's (`source_root` required, `prompt` not needed) and
  `shape.references` should list the region itself plus the user references.
  The `formats[]` rows are the request's `dit_formats` (v24; the package's
  three native formats when absent), `quality_rank` following that order; a
  GGUF row has `compute_path: "gguf"` and an uncalibrated forecast
  (`calibrated: false`). «Энкодер на CPU» pins the encoder handle only (its
  key gains `|host_pin=encoder`). The FLUX.3 registrations are
  `flux3_klein.ae_float32`, `flux3_klein.ae_bfloat16` (pipelines) and
  `flux3_klein_text_encoder.text`, `flux3_klein_text_encoder.vl_refs`
  (encoders); learned floors stored for the single-handle registrations of
  earlier builds (`flux3_klein.<mode>.ae_<dtype>`) stay in the floors cache
  unused until a `learned.reset`. The `.status` `model_key` is the pipeline
  handle's key, and `encoder_resident` reads the encoder handle.
- **`large_models.profiles` with `model: "fibo2_edit"` or `"qwen_image21"`** (v27:
  FLUX.3's two-handle answer shape). `model` in the answer is the pipeline
  registration `fibo2_edit.pipeline` / `qwen_image21.pipeline` (DiT + AE); the
  encoder registrations are `fibo2_edit_text_encoder.vl`, `.vl_gguf`, `.text`,
  `.text_gguf` and `qwen_image21_text_encoder.vl`, `.vl_gguf`, `.text`, `.text_gguf`
  (the `text*` two since v28), picked by `text_encoder_format` (bf16 or GGUF) and by
  the image switches after the presence rule over `shape.references` (`vl*` while an
  image goes to the encoder, `text*` the build without the vision tower, whose
  residency key ends `|text`).
  `params` is the model's own run mapping (§5.4; `source_root` required, `prompt` not
  needed) and `shape.references` lists the region itself plus the user references.
  `formats[]` are the request's `dit_formats` in order, `encoder_formats` one row per
  offered encoder (`bf16` plus every candidate; a GGUF row without its `vision_path`
  is unavailable in a `vl*` build). `encoder` is `null` only when no encoder is installed: the encode
  cache depends on the pixels, which a forecast does not see, so a cache hit is not
  predicted. Both take `params.vram_step` / `params.ram_step` and answer the step keys
  like the FLUX klein methods, and `encoder_on_cpu` (default `false` here) pins the
  encoder handle the same way. Qwen's denoise holds a host KV cache in its forecast;
  when admission is refused on host memory the run retries once with that cache off,
  on the same wire (`degraded` / `degrade_reason` report it like any degrade), and
  `large_models.profiles` models that retry: its answer is what a run would do.
- **A host run device** (`cpu` / `mps`): FLUX.2 runs and `large_models.profiles`
  are planned on the host alone (`vram.applicable: false`).
- **`large_models.profiles` with `model: "flux2_klein"`** plans the registration
  the request's `dtype` selects: the answer's `model` is `flux2_klein` for
  `bfloat16` and `flux2_klein.float16` for `float16`. The pickers are the
  PIPELINE's (transformer + VAE), each row the run of its cell (the encoder
  planned on what the pipeline leaves, under the same device ceiling, as a run
  admits it; v33, see `vram` / `ram` above); `selected` stays the PIPELINE's
  plan alone; the run's total memory is `run` (v31;
  before, the client summed `selected` + `encoder`). The answer adds `encoder: object|null` — the
  encoder's `selected`; since v21 `null` means "the encoder is not needed AND not
  resident": every prompt the run needs (the prompt, plus `""` under
  classifier-free guidance) is in the in-memory cache and the encoder handle of
  these params holds no byte in RAM or VRAM, or no encoder is installed. A
  resident encoder is counted even over a cached prompt (before v21 a cached
  prompt alone made it `null`). Both `selected.forecast` and `encoder.forecast`
  carry the additive `host_baseline: int` (v21; bytes): the backend's baseline
  RSS that each `host_peak` already includes, so a client summing the two host
  peaks subtracts it once (`host_peak` + `encoder.host_peak` - `host_baseline`).
  Since v24 that baseline holds no large-pool bytes (§5.10 `host_peak`), so the
  sum counts a resident encoder once. The residency is read without waiting for the
  service lock, so the answer comes during a running generation — and an encoder
  that does not fit makes `selected.fits` `false` with the encoder's `reason` /
  `shortest_resource`. Since v21 the answer also carries the additive
  `encoder_formats: object[]` — the encoder report's `formats[]` rows, one per
  `text_encoder_formats` candidate (`[]` when `encoder` is `null`); the
  `formats[]` rows are the `transformer_formats` candidates. A `format` absent or
  `null` here plans the request's SELECTED transformer format
  (`transformer_format`, or the derived one), not the best available one, so the
  forecast describes the run the same params would start. The FLUX.2
  registrations are `flux2_klein`, `flux2_klein.float16` (pipelines) and
  `flux2_klein_text_encoder`, `flux2_klein_text_encoder.fp8` (encoders); a learned
  floor stored for a registration an earlier build had (the retired `….cpu`
  encoder twins) stays in the floors cache unused until a `learned.reset`;
  `large_models.unload` / `learned.reset` with a
  `model` act on that one registration only (`inpaint.flux2_klein.unload` drops
  every FLUX.2 handle).
- Key owner: the module docstring of `ipc/handlers/flux2_klein.py`; the request's
  step pair: `inpaint/flux2_klein/memory.py` (`requested_steps`). The migration of
  a client's saved settings from the retired placement wire is the client's
  (`ms-tab-cleaning` `flux2_klein/settings.rs`, `legacy_memory_steps`).

#### Memory record (v31)

Every ADMITTED run of `inpaint.flux2_klein`, `inpaint.flux3_klein`,
`inpaint.fibo2_edit` and `inpaint.qwen_image21` (PyTorch) streams ONE
`progress` frame `{memory_report: <record>}` (§3.2) before its terminal frame:
on success, on a memory failure, on any other failure and on a cancel. The
record's `outcome` is the REQUEST's terminal result: an answer that fails after
the run (size check, encoding) makes it `failed`. An
admission refusal sends none (no run happened; the refusal is the terminal
error). Owner of the measurement, the record and the verdict:
`runtime/large_models/run_report.py`; the client renders the verdict as received
and never re-judges. Record (`schema: 1`; every byte figure an int, `null`
where it could not be measured; the Rust consumer's pinned examples are
`crates/ms-local-ai/fixtures/memory_report_v31_{ok,under,failed}.json`):

```
schema: 1, ts: float (unix s, end of the run), run_id: int (backend process counter, from 1),
first_run_in_process: bool, method: string, owner: string ("FLUX.3 klein"), model: string,
pipeline_key: string, encoder_key: string|null (the encoder session the run opened),
outcome: "ok"|"failed"|"canceled", error: string|null,
failure: {kind, step: {vram, ram}, phase: string|null, deficit_bytes}|null   (memory failures only),
device: {name, label, gcn_arch: string|null, capability: string|null, total_bytes: int|null, host_device: bool},
torch: {flavour, version, hip_version: string|null, cuda_version: string|null}, platform: string,
tables: {device_class, calibrated: bool, source},
request: {width, height, references: [[w, h]], prompt_tokens: int|null, steps, weight_format,
          encoder_format: string|null, encoder_on_cpu: bool, encoder_mode: string|null, lora: bool,
          encoder_counted: bool, encodes: bool, whole_region: bool|null},
steps: {requested: {vram, ram}, pipeline_admitted, pipeline_effective, encoder_admitted|null, encoder_effective|null},
forecast: {admitted: <run>, final: <run>|null, guarded_device_peak: int, relaxed: bool},
measured: {device_torch_before, device_torch_peak, device_used_before, device_used_peak,
           others_device_start, others_device_end, device_overhead_assumed,
           host_rss_before, host_rss_peak, host_rss_end, others_host_start, others_host_end,
           samples: int, sample_interval_s: float, concurrent_keys: [string]},
degrade: {degraded: bool, reason: string|null, retries: int, admission_degrade: string|null,
          rungs: [{kind, step: {vram, ram}, failure_kind, deficit_bytes, steps_after: {vram, ram}|null}],
          floor_recorded: bool, hints: [string]},
verdict: {device: <verdict>, host: <verdict>}
<verdict> = {status: "ok"|"under"|"over"|"not_judged"|"not_applicable",
             severity: "error"|"warn"|"info"|"none", forecast: int|null, actual: int|null,
             delta: int|null (actual - forecast), note: string}
```

- `<run>` is the `run` object of `large_models.profiles` (above) over the run's
  sessions: `admitted` over the plans as admitted (the figure the user was
  shown and the verdict's reference), `final` over the plans in force at the end
  (after any degrade); `vram` / `ram` the pipeline's steps. `admitted` is the
  profiles answer's `run` for the same request: the encoder is counted
  (`request.encoder_counted`) and encodes (`request.encodes`) exactly as that
  answer decides from the request (installed and needed, or resident), whether
  or not the run then opened an encoder session (a served prompt opens none);
  the counted encoder's handle is never an "other" holding. `guarded_device_peak` is the same
  figure over the guarded forecasts; `relaxed` that a plan was admitted without
  its estimated device activations.
- Actual, device: `max_memory_reserved` since the run's start (`device_torch_peak`,
  this process, allocator cache included) − `others_device_start` (ledger device
  bytes of every other TORCH-runtime holding of both pools; an onnxruntime arena
  is outside torch's allocator) + `device_overhead_assumed` (the
  forecast's own context constant: the context is not measurable in production).
  `device_used_*` (`mem_get_info`, sampled) is information only.
- Actual, host: `host_rss_peak` (sampled `RssAnon + RssShmem` every
  `sample_interval_s`) − `others_host_start` (ledger host bytes of every other
  LARGE holding; small-pool bytes are inside the baseline on both sides).
- Rules per axis, in order: `not_applicable` (`severity` `none`) for the device
  axis of a host run device; `not_judged` (`info`) when another large run
  overlapped this one on the device (the peak counter is process-wide: it is
  reset only on an idle device), another lease was in use at the start, at the
  end or at any sample (`concurrent_keys`), the other holdings' ledger moved at
  any point of the run, the run was canceled, it failed for a non-memory reason, a memory
  failure hit the OTHER axis, or the figure could not be measured (the `note`
  names which); a memory failure on this axis is `under` + `error` with `actual`
  `null` (an admitted run that died of memory was predicted wrong); else
  `under` iff actual > forecast + 256 MiB, `over` iff forecast − actual >
  max(2 GiB, 50 % of actual), otherwise `ok` (`info`). `under` / `over` are
  `error`, or `warn` on an uncalibrated axis (device: not `device_calibrated` or
  `relaxed`; host: not `calibrated`), on the host axis of the first run of the
  backend process, and on a degraded run (either session, or lowered at the
  admission); the `note` says why.

---

## 6. Error model

There are two distinct failure channels:

1. **Request failure** (the method ran but failed, or input was invalid): the
   server sends a terminal `response` with `status:"error"` and an `error`
   string, echoing the request `id`:

   ```json
   { "v":1, "id":42, "kind":"response", "status":"error",
     "error": "Field 'texts' must not be empty." }
   ```

   Cancellation is a request outcome too: `status:"interrupted"` (with an
   optional `error` describing the interruption). This maps the legacy
   HTTP 400/500 + `{"ok":false,"error":...}` and the OCR 409-interrupt payload.

2. **Protocol error** (framing/parse/version/size-guard violation, unknown
   `kind`/`method`): the server sends a `kind:"error"` frame. If it can be
   attributed to a request it echoes that `id`; otherwise `id` is 0 and the
   connection is typically closed:

   ```json
   { "v":1, "id":0, "kind":"error", "error": "Unknown method: ocr.bogus" }
   ```

**Torch gate:** methods marked "requires Torch" (manga `base_torch`, easy,
paddle_vl, surya, all inpaint, `watermark.detect`/`watermark.remove`,
ctd/surya detectors, reline upscale) fail with a
`response{status:"error"}` whose `error` is the Torch-unavailable message when
Torch is absent or disabled. This replaces the legacy HTTP 503.

**Version mismatch:** during `hello`, if the client's `v` != server
`PROTOCOL_VERSION`, the server replies with a `kind:"error"` frame (id 0) and
closes the connection. The client treats it as a fatal, clean handshake failure
and does not send requests.

---

## 7. Event topics

Events are `kind:"event"`, `id:0`, with a `topic`. Payload fields are inline in
`header_json` unless noted.

| topic        | trigger                                    | payload (inline header fields)                                                                                                                                                                                                  | blob              |
|--------------|--------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------|
| `health`     | periodic (~1s) snapshot push               | `ok: bool`, `service: "mf_ai_backend"`, `backend_version: string`, `snapshot_unix_s: float`, `is_torch_available: bool`, `ocr: {easyocr, mangaocr, paddleocr, paddleocrvl, suryaocr, baberuocr}` (each that service's own `health()` object with at least `ready: bool`; `paddleocrvl` is `{ready, device, model, last_error}` where `model` is the resident variant label or `null`, and `baberuocr` is `{ready, device, last_error}` where `device` is the effective vision device, e.g. `"CUDAExecutionProvider:0"` or `"CPUExecutionProvider"`, or `null` when nothing is resident; its decoders always run on the CPU), `text_detector: {ctd, paddle, surya}`, `inpaint: {lama_v2, lama_mpe, aot, zits, zits_pp, flux_fill, flux2_klein, flux3_klein, fibo2_edit, qwen_image21}` (`flux3_klein` since v15: `Flux3KleinService.health()`; `fibo2_edit` and `qwen_image21` since v27: each service's `health()`, the key set of `.status` above; `zits` since v30: `{ready, model: "zits", device, last_error}`; `zits_pp` since v30: `{ready, model: "zits_pp", device, model_files: {model, lsm_hawp}\|null, last_error}`, `model_files` the files of the last load, `null` before one), `watermark: object`, `image_processing: {reline}`, `machine_translation: object`, `model_manager: object` (see "`model_manager` payload" below), `torch: object|null` (since v18, see "`torch` payload" below). (Warming-up form: `snapshot_state:"warming_up"` plus `ok/service/backend_version/snapshot_unix_s/is_torch_available`.) | none              |
| `device`     | device/provider selection changed          | the full `device.get` result shape (selected/available torch + onnx fields)                                                                                                                                                    | none              |
| `log`        | one backend `logging` record, only on a connection that negotiated `log_forward: "on"` (§3.1) | see "`log` payload" below                                                                                                                                                                                       | none              |

The `health` snapshot payload mirrors `_build_health_snapshot` /
`_get_health_snapshot` in `server.py` exactly (each nested service value is that
service's own `.health()` object, passed through). The `health` event replaces
the Rust client polling `GET /health`.

**`log` payload** (`ipc/log_stream.py`). One frame per record of the backend's
root logger at or above the connection's `min_level`:
- `ts_unix_s: float` — record creation time, unix seconds;
- `level: string` — the Python level name (`"INFO"`, `"WARNING"`, `"ERROR"`,
  `"CRITICAL"`, or a custom level's name), not mapped to client severities;
- `logger: string` — the logger name (e.g. `modules.ai_backend.ipc.dispatcher`);
- `message: string` — the formatted message (`record.getMessage()`);
- `exc_text: string` — OPTIONAL, present only when the record carries a traceback
  and/or a stack (`log.exception`, `exc_info=`, `stack_info=`);
- `thread: string` — the emitting thread's name;
- `replay: bool` — `true` for a record that was logged BEFORE this connection
  subscribed and is replayed from the backend's ring of its last 300 records (so an
  external backend's startup errors are not lost); `false` for a live record;
- `dropped: int` — records lost to overflow of this connection's queue (2000
  records, drop-oldest) immediately before this one; `0` normally. After an
  overflow exactly one frame carries the count.

`message` and `exc_text` are each cut to at most 64 KiB of UTF-8
(`LOG_TEXT_MAX_BYTES`), the marker ` ... [truncated]` included, never splitting a
character. Only records that go through Python `logging` are forwarded: `print`
output, tracebacks printed directly and native library output still reach only
the backend's stderr. The backend never blocks its logging thread on a client: a
slow client loses the oldest queued records (counted in `dropped`), and a client
that stops reading entirely loses the connection after the 2 s event write bound.

**`model_manager` payload** (`server._model_manager_health`). The small pool's
four counters keep their names and meaning: `max_loaded_models`,
`resident_model_count`, `active_model_count`, `loading_model_count`. Since v13 it
also carries, each built in isolation (a failing part becomes
`{"status":"error","error":string}` in place of its value, the rest survive):
- `small_models: [{key, owner, device: string|null, device_bytes, host_bytes,
  size_source: "declared"|"measured"|"learned"|"default", resident, in_use, loading}]`
  — one entry per small-pool holding;
- `large_models: [{model, key, format, device, vram_step: string|null,
  ram_step: string|null, device_bytes, host_bytes, in_use, degraded,
  degrade_reason: string|null, components: {...}}]` and
  `limits: {vram_cap, ram_cap}` — `LargeModelManager.health()`, the
  same objects `large_models.status` answers (§5.10);
- `budget: {host: {total, available, headroom, reserve, cgroup_limit: int|null},
  devices: [{device, total, free, headroom, reserve}], reservations: {count,
  device_bytes: {device: int}, host_bytes}}` — bytes; `devices` lists only the
  `cuda*` devices a holding or a reservation names, so the snapshot never
  initializes a GPU, and it is probed without the arbiter's warm-up matmul.
Clients must ignore keys they do not know (the Rust health parser reads
`serde_json::Value` fields by name).

**`torch` payload** (since v18, `runtime/torch_flavour.torch_health_payload`).
`null` when torch is unavailable or a build fact could not be read (logged by the
backend); absent from the warming-up form. Otherwise:
`{flavour: "cpu"|"cuda"|"rocm", version: string, hip_version: string|null,
cuda_version: string|null, devices: [{index: int, name: string,
gcn_arch: string|null, integrated: bool}], rocm_device_archs: [string],
rocm_split_kernels: bool}` —
`version` is `torch.__version__`; `devices` are the visible CUDA/ROCm devices in
index order, `gcn_arch` the lower-cased base AMD arch (`gfx1201`, no `:feature`
suffix; `null` on CUDA); `rocm_device_archs` the sorted gfx archs of the installed
`amd-torch-device-gfxN` wheels (family wheels excluded; empty for a CPU/CUDA
build and for a pytorch.org ROCm build, which bundles its kernels);
`rocm_split_kernels` is true when the `rocm-sdk-core` distribution is installed
(the AMD whl-next layout: torch ships without GPU kernels, each arch's kernels come
from its `amd-torch-device-gfxN` wheel), false otherwise (also for CPU/CUDA).
Diagnostic only: the Rust client shows it in the AI backend pane and, on a
split-kernel ROCm build, warns when the main GPU's arch is not among
`rocm_device_archs` (an empty list included); nothing gates on it.

**Installer `user_config` keys** (since v18, shared on disk, not on the wire):
`General.torch_flavour` (`"cpu"|"cuda"|"rocm"`) and `General.torch_rocm_gfx`
(`"gfxNNNN"`, present only with `"rocm"`) record the torch build the installer
chose (`ms_config::torch_choice`). Written by the installer after a successful
torch install, absent for installs that predate the record; the backend never
reads them.

**Stable-Diffusion.cpp `user_config` keys** (since v24, shared on disk, not on the
wire; `ms_config::sdcpp_choice`): `General.sdcpp_build` (string, the build slug of
the app's sd.cpp package catalog; absent = the catalog's default build, not in the
defaults tree), `General.sdcpp_device` (`"auto"` (default) or
`{"name": string, "description": string}`, a device sd.cpp reported by name) and
`General.sdcpp_threads` (integer >= 0, default `0` = automatic). They configure the
app's own sd.cpp worker process; a malformed value reads as its default with a
warning. The backend never reads them.

---

## 8. Historical note

The framed IPC (this protocol) was introduced alongside the legacy HTTP backend
during a migration phase. That migration is complete: the HTTP backend and the
dual-socket arrangement have been removed. This framed protocol is now the only
application-level protocol between the Rust frontend and the Python AI backend.
It rides over a pluggable transport — AF_UNIX by default, with a loopback
WebSocket carrier added as a fallback on Windows (where CPython lacks
`socket.AF_UNIX`).
