/*
File: crates/ms-download/src/resumable/ureq_tests.rs

Purpose:
Real-socket tests of the production `UreqFetcher` (the engine's other tests use an injected
fetcher): a scripted HTTP/1.1 server on a loopback `TcpListener` pins how ureq's answers and
failures map onto `FetchError` and how the engine resumes over a real connection.

Covered: a mid-body disconnect resumed with `Range` into a 206, 416 with `Content-Range`,
503 with `Retry-After` (transient), 404 (permanent with its status), connection refused and a
stalled server (transient, through the per-read timeout), a TLS failure (permanent), a
cross-origin redirect hop (identity from `X-Linked-Etag`, bearer dropped), the pure
classification of ureq errors including the non-exhaustive wildcard, and the cancel watch (a
stalled body of `fetch_part` and a stalled head of `fetch_small` end within 2 s of a cancel,
`Cancelled`, the `.part` kept; a close-delimited body woken with EOF by the cancel is
`Cancelled` too, never a short success).

Notes:
- Loopback only, no network. Every response carries `Connection: close` unless the case is
  about a cut connection, so no pooled connection leaks between scripted replies.
- `UreqFetcher` honours the proxy environment by contract; on a machine whose `HTTP_PROXY`
  does not exempt 127.0.0.1 via `NO_PROXY`, these requests would go to that proxy.
- Scratch files live in a self-removing `tempfile` directory.
*/

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::*;

/// One scripted answer of the loopback server, sent to one connection.
enum Reply {
    /// Write these bytes, then close the connection.
    Raw(Vec<u8>),
    /// Write these bytes, keep the connection open for the duration, then close it.
    Stall(Vec<u8>, Duration),
}

/// Serves `replies` to consecutive connections (one reply each) and returns the base URL and a
/// handle yielding every received request head (request line and headers, lowercased names).
fn serve(replies: Vec<Reply>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|err| panic!("bind loopback: {err}"));
    let address = listener.local_addr().unwrap_or_else(|err| panic!("local addr: {err}"));
    let server = std::thread::spawn(move || {
        let mut heads = Vec::new();
        let mut holders = Vec::new();
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap_or_else(|err| panic!("accept: {err}"));
            heads.push(read_head(&mut stream));
            match reply {
                Reply::Raw(bytes) => write_reply(&mut stream, &bytes),
                Reply::Stall(bytes, hold) => {
                    write_reply(&mut stream, &bytes);
                    // Held on its own thread, so the next connection is served meanwhile.
                    holders.push(std::thread::spawn(move || {
                        std::thread::sleep(hold);
                        drop(stream);
                    }));
                }
            }
        }
        for holder in holders {
            holder.join().unwrap_or_else(|_| panic!("a stalled connection holder panicked"));
        }
        heads
    });
    (format!("http://{address}"), server)
}

/// Writes `bytes` to `stream`. The client may already have hung up (a refused TLS answer); a
/// failed write changes nothing a test asserts, so it is only reported.
fn write_reply(stream: &mut TcpStream, bytes: &[u8]) {
    if let Err(err) = stream.write_all(bytes) {
        eprintln!("loopback server: write failed: {err}");
    }
}

/// Reads one request head from `stream`: the request line, then `name: value` lines with the
/// name lowercased, joined by `\n`. A TLS ClientHello (first byte 0x16, a handshake record) is
/// not HTTP: its first read is consumed and `<tls>` returned.
fn read_head(stream: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).unwrap_or_else(|err| panic!("read request: {err}"));
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..read]);
        if raw.first() == Some(&0x16) {
            return "<tls>".to_owned();
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines: Vec<String> = Vec::new();
    for line in text.split("\r\n").take_while(|line| !line.is_empty()) {
        let normalized = match line.split_once(':') {
            Some((name, value)) if !lines.is_empty() => format!("{}:{}", name.to_ascii_lowercase(), value),
            _ => line.to_owned(),
        };
        lines.push(normalized);
    }
    lines.join("\n")
}

fn join(server: JoinHandle<Vec<String>>) -> Vec<String> {
    server.join().unwrap_or_else(|_| panic!("the loopback server thread panicked"))
}

/// Deterministic body of `len` bytes.
fn body(len: usize) -> Vec<u8> {
    (0..len).map(|index| u8::try_from(index % 251).unwrap_or(0)).collect()
}

fn response(head: &str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = head.as_bytes().to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

fn fetcher() -> UreqFetcher {
    UreqFetcher::with_config(FetcherConfig { read_timeout: Duration::from_secs(10), ..FetcherConfig::default() })
}

fn no_sleep(_: Duration) {}

#[test]
fn a_mid_body_disconnect_is_resumed_with_a_range_request() {
    let file = body(1000);
    let (base, server) = serve(vec![
        // Announces 1000 bytes, sends 400, closes: the body read fails mid-stream.
        Reply::Raw(response("HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nETag: \"v1\"\r\n\r\n", &file[..400])),
        Reply::Raw(response(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 400-999/1000\r\nContent-Length: 600\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
            &file[400..],
        )),
    ]);
    let root = tempfile::Builder::new().prefix("ms-download-ureq-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("temp dir: {err}"));
    let part = root.path().join("model.bin.part");
    let fetcher = fetcher();
    let policy = RetryPolicy { sleep: &no_sleep, ..RetryPolicy::standard() };
    let cancel = AtomicBool::new(false);
    let engine = ResumableFetch { fetcher: &fetcher, retry: &policy, cancel: &cancel, log_tag: "[test]", log_context: "file=model.bin" };
    let url = format!("{base}/model.bin");
    let request = PartRequest { url: &url, part: &part, offset: 0, expected_size: None };
    let staged = engine.fetch_part(&request, None, &mut |_| {}).unwrap_or_else(|err| panic!("the resumed download completes: {err:?}"));
    let heads = join(server);
    assert_eq!(staged, 1000);
    assert_eq!(std::fs::read(&part).unwrap_or_else(|err| panic!("read part: {err}")), file);
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert!(!heads[0].contains("\nrange:"), "{heads:?}");
    assert!(heads[1].contains("\nrange: bytes=400-"), "{heads:?}");
    // Identity encoding is asked for on every request, exactly once.
    assert!(heads.iter().all(|head| head.matches("\naccept-encoding:").count() == 1 && head.contains("\naccept-encoding: identity")), "{heads:?}");
}

#[test]
fn a_416_reports_the_content_range_total() {
    let (base, server) = serve(vec![Reply::Raw(response(
        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */1000\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        b"",
    ))]);
    let result = fetcher().fetch(&format!("{base}/model.bin"), 1000);
    join(server);
    assert!(matches!(result, Err(FetchError::RangeNotSatisfiable { total: Some(1000) })), "{:?}", result.err());
}

#[test]
fn error_statuses_are_classified_from_their_headers() {
    let (base, server) = serve(vec![
        Reply::Raw(response("HTTP/1.1 503 Service Unavailable\r\nRetry-After: 7\r\nContent-Length: 4\r\nConnection: close\r\n\r\n", b"busy")),
        Reply::Raw(response("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", b"")),
        // A 416 to a request from offset 0 is an ordinary permanent status.
        Reply::Raw(response("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", b"")),
    ]);
    let fetcher = fetcher();
    let busy = fetcher.fetch(&format!("{base}/a"), 0).err();
    let missing = fetcher.fetch(&format!("{base}/b"), 0).err();
    let range = fetcher.fetch(&format!("{base}/c"), 0).err();
    join(server);
    assert_eq!(busy, Some(FetchError::Transient { detail: "HTTP status 503".to_owned(), retry_after: Some(Duration::from_secs(7)) }));
    assert_eq!(missing, Some(FetchError::Permanent { detail: "HTTP status 404".to_owned(), status: Some(404) }));
    assert_eq!(range, Some(FetchError::Permanent { detail: "HTTP status 416".to_owned(), status: Some(416) }));
}

#[test]
fn a_refused_connection_is_transient() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|err| panic!("bind loopback: {err}"));
    let address = listener.local_addr().unwrap_or_else(|err| panic!("local addr: {err}"));
    drop(listener);
    let result = fetcher().fetch(&format!("http://{address}/model.bin"), 0);
    assert!(matches!(result, Err(FetchError::Transient { retry_after: None, .. })), "{:?}", result.err());
}

#[test]
fn a_stalled_server_fails_transiently_after_the_read_timeout() {
    let (base, server) = serve(vec![
        // Accepts the request and answers nothing.
        Reply::Stall(Vec::new(), Duration::from_secs(3)),
        // Sends the head and part of the body, then stalls.
        Reply::Stall(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789".to_vec(), Duration::from_secs(3)),
    ]);
    let fetcher = UreqFetcher::with_config(FetcherConfig { read_timeout: Duration::from_millis(300), ..FetcherConfig::default() });
    let started = Instant::now();
    let head_stall = fetcher.fetch(&format!("{base}/a"), 0);
    assert!(matches!(head_stall, Err(FetchError::Transient { .. })), "{:?}", head_stall.err());
    let mut opened = fetcher.fetch(&format!("{base}/b"), 0).unwrap_or_else(|err| panic!("the head arrives: {err:?}"));
    let mut sink = Vec::new();
    // A body read error is always transient for the engine; the test pins that it ENDS.
    let body_stall = opened.body.read_to_end(&mut sink);
    assert!(body_stall.is_err(), "a stalled body must fail, read {} bytes", sink.len());
    assert!(started.elapsed() < Duration::from_secs(3), "the per-read timeout must end both stalls, took {:?}", started.elapsed());
    join(server);
}

#[test]
fn a_tls_failure_is_permanent() {
    // A plain-HTTP answer to a TLS ClientHello: rustls rejects the record, which ureq reports
    // as an `InvalidData` I/O error.
    let (base, server) = serve(vec![Reply::Raw(response("HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", b""))]);
    let url = base.replacen("http://", "https://", 1);
    let result = fetcher().fetch(&format!("{url}/model.bin"), 0);
    join(server);
    // `io:` pins the mechanism `classify_transport_error` relies on: rustls failures reach
    // ureq's caller as `Error::Io` of kind `InvalidData`, not as `Error::Rustls`.
    assert!(matches!(&result, Err(FetchError::Permanent { status: None, detail }) if detail.starts_with("io: ")), "{:?}", result.err());
}

#[test]
fn a_cross_origin_redirect_keeps_the_linked_etag_and_drops_the_token() {
    let file = body(64);
    // The CDN hop is the same listener under another host name (`localhost`), which is another
    // origin for the bearer rule; the redirect must name the port, so the server is built here.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|err| panic!("bind loopback: {err}"));
    let port = listener.local_addr().unwrap_or_else(|err| panic!("local addr: {err}")).port();
    let sha = "a".repeat(64);
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/cdn/model.bin\r\nX-Linked-Etag: \"{sha}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let payload = response("HTTP/1.1 200 OK\r\nContent-Length: 64\r\nETag: \"cdn\"\r\nConnection: close\r\n\r\n", &file);
    let server = std::thread::spawn(move || {
        let mut heads = Vec::new();
        for reply in [redirect.into_bytes(), payload] {
            let (mut stream, _) = listener.accept().unwrap_or_else(|err| panic!("accept: {err}"));
            heads.push(read_head(&mut stream));
            write_reply(&mut stream, &reply);
        }
        heads
    });
    let fetcher = UreqFetcher::with_config(FetcherConfig { bearer: Some("secret-token".to_owned()), ..FetcherConfig::default() });
    let mut opened = fetcher.fetch(&format!("http://127.0.0.1:{port}/resolve/model.bin"), 0).unwrap_or_else(|err| panic!("the redirect is followed: {err:?}"));
    let mut received = Vec::new();
    opened.body.read_to_end(&mut received).unwrap_or_else(|err| panic!("read body: {err}"));
    let heads = join(server);
    assert_eq!(received, file);
    assert_eq!(opened.status, FetchStatus::Full);
    assert_eq!(opened.total_len, Some(64));
    assert_eq!(opened.identity, Some(RemoteIdentity { etag: sha.clone(), lfs_sha256: Some(sha) }));
    assert!(heads[0].contains("\nauthorization: Bearer secret-token"), "{heads:?}");
    assert!(heads[1].starts_with("GET /cdn/model.bin "), "{heads:?}");
    assert!(!heads[1].contains("\nauthorization:"), "the token must not reach another origin: {heads:?}");
}

#[test]
fn ureq_errors_classify_with_a_permanent_default() {
    let transient = |error: ureq::Error| matches!(classify_transport_error(&error), FetchError::Transient { retry_after: None, .. });
    assert!(transient(ureq::Error::HostNotFound));
    assert!(transient(ureq::Error::ConnectionFailed));
    assert!(transient(ureq::Error::Timeout(ureq::Timeout::PerRead)));
    assert!(transient(ureq::Error::Timeout(ureq::Timeout::Connect)));
    assert!(transient(ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset))));
    assert!(transient(ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))));
    assert!(transient(ureq::Error::ConnectProxyFailed("refused".to_owned())));
    assert!(!transient(ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid peer certificate"))));
    assert!(!transient(ureq::Error::Tls("handshake")));
    assert!(!transient(ureq::Error::BadUri("x".to_owned())));
    assert!(!transient(ureq::Error::TooManyRedirects));
    assert!(!transient(ureq::Error::InvalidProxyUrl));
    assert!(!transient(ureq::Error::Other("unknown".into())));
    assert_eq!(classify_transport_error(&ureq::Error::StatusCode(503)), FetchError::Transient { detail: "HTTP status 503".to_owned(), retry_after: None });
    assert_eq!(classify_transport_error(&ureq::Error::StatusCode(403)), FetchError::Permanent { detail: "HTTP status 403".to_owned(), status: Some(403) });
}

/// Sets `cancel` after `delay` on its own thread; the returned handle joins it.
fn cancel_after(cancel: &std::sync::Arc<AtomicBool>, delay: Duration) -> JoinHandle<()> {
    let cancel = std::sync::Arc::clone(cancel);
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    })
}

#[test]
fn a_cancel_interrupts_a_stalled_body_read_and_keeps_the_part() {
    let (base, server) = serve(vec![
        // The head and 10 of 100 bytes, then nothing for 4 s: only the cancel can end the read.
        Reply::Stall(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789".to_vec(), Duration::from_secs(4)),
    ]);
    let root = tempfile::Builder::new().prefix("ms-download-ureq-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("temp dir: {err}"));
    let part = root.path().join("model.bin.part");
    // The production read timeout: the test proves the cancel, not the timeout, ends the read.
    let fetcher = UreqFetcher::with_config(FetcherConfig::default());
    let policy = RetryPolicy { sleep: &no_sleep, ..RetryPolicy::standard() };
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let engine = ResumableFetch { fetcher: &fetcher, retry: &policy, cancel: &cancel, log_tag: "[test]", log_context: "file=model.bin" };
    let url = format!("{base}/model.bin");
    let request = PartRequest { url: &url, part: &part, offset: 0, expected_size: Some(100) };
    let setter = cancel_after(&cancel, Duration::from_millis(300));
    let started = Instant::now();
    let result = engine.fetch_part(&request, None, &mut |_| {});
    let elapsed = started.elapsed();
    setter.join().unwrap_or_else(|_| panic!("the cancel thread panicked"));
    assert!(matches!(result, Err(StreamError::Cancelled)), "{result:?}");
    assert!(elapsed < Duration::from_secs(2), "the cancel must end the stalled read, took {elapsed:?}");
    assert_eq!(std::fs::read(&part).unwrap_or_else(|err| panic!("read part: {err}")), b"0123456789", "the staged bytes stay");
    join(server);
}

#[test]
fn a_cancel_interrupts_a_stalled_head_of_a_small_fetch() {
    // Accepts the request and answers nothing.
    let (base, server) = serve(vec![Reply::Stall(Vec::new(), Duration::from_secs(4))]);
    let fetcher = UreqFetcher::with_config(FetcherConfig::default());
    let policy = RetryPolicy { sleep: &no_sleep, ..RetryPolicy::standard() };
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let url = format!("{base}/manifest.json");
    let request = crate::SmallRequest { url: &url, max_bytes: 1024 };
    let setter = cancel_after(&cancel, Duration::from_millis(300));
    let started = Instant::now();
    let result = crate::fetch_small(&fetcher, &policy, &cancel, &request, "[test]", "file=manifest.json");
    let elapsed = started.elapsed();
    setter.join().unwrap_or_else(|_| panic!("the cancel thread panicked"));
    assert!(matches!(result, Err(crate::DownloadError::Cancelled)), "{result:?}");
    assert!(elapsed < Duration::from_secs(2), "the cancel must end the stalled request, took {elapsed:?}");
    join(server);
}

#[test]
fn an_uncancelled_download_is_not_slowed_by_the_watch() {
    let file = body(500);
    let (base, server) = serve(vec![Reply::Raw(response("HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n", &file))]);
    let root = tempfile::Builder::new().prefix("ms-download-ureq-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("temp dir: {err}"));
    let part = root.path().join("model.bin.part");
    let fetcher = fetcher();
    let policy = RetryPolicy { sleep: &no_sleep, ..RetryPolicy::standard() };
    let cancel = AtomicBool::new(false);
    let engine = ResumableFetch { fetcher: &fetcher, retry: &policy, cancel: &cancel, log_tag: "[test]", log_context: "file=model.bin" };
    let url = format!("{base}/model.bin");
    let request = PartRequest { url: &url, part: &part, offset: 0, expected_size: Some(500) };
    let started = Instant::now();
    let staged = engine.fetch_part(&request, None, &mut |_| {}).unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(staged, 500);
    // The watcher is woken at the end, not waited out for a whole poll period.
    assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
    join(server);
}

/// ureq's shutdown may wake a blocked read with EOF, which a close-delimited body (no
/// `Content-Length`, no chunking) cannot tell from its end: a cancel must still be `Cancelled`,
/// never the partial body as a success.
#[test]
fn a_cancel_during_a_close_delimited_body_is_cancelled_not_a_short_success() {
    let close_delimited = || Reply::Stall(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"partial\":".to_vec(), Duration::from_secs(4));
    let (base, server) = serve(vec![close_delimited(), close_delimited()]);
    let policy = RetryPolicy { sleep: &no_sleep, ..RetryPolicy::standard() };

    let fetcher = UreqFetcher::with_config(FetcherConfig::default());
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let url = format!("{base}/api.json");
    let request = crate::SmallRequest { url: &url, max_bytes: 1024 };
    let setter = cancel_after(&cancel, Duration::from_millis(300));
    let started = Instant::now();
    let small = crate::fetch_small(&fetcher, &policy, &cancel, &request, "[test]", "file=api.json");
    setter.join().unwrap_or_else(|_| panic!("the cancel thread panicked"));
    assert!(matches!(small, Err(crate::DownloadError::Cancelled)), "{small:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());

    // The file engine without a size: also `Cancelled`, the staged bytes kept.
    let root = tempfile::Builder::new().prefix("ms-download-ureq-").tempdir_in(std::env::temp_dir()).unwrap_or_else(|err| panic!("temp dir: {err}"));
    let part = root.path().join("api.json.part");
    let fetcher = UreqFetcher::with_config(FetcherConfig::default());
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let engine = ResumableFetch { fetcher: &fetcher, retry: &policy, cancel: &cancel, log_tag: "[test]", log_context: "file=api.json" };
    let part_request = PartRequest { url: &url, part: &part, offset: 0, expected_size: None };
    let setter = cancel_after(&cancel, Duration::from_millis(300));
    let started = Instant::now();
    let staged = engine.fetch_part(&part_request, None, &mut |_| {});
    setter.join().unwrap_or_else(|_| panic!("the cancel thread panicked"));
    assert!(matches!(staged, Err(StreamError::Cancelled)), "{staged:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
    assert_eq!(std::fs::read(&part).unwrap_or_else(|err| panic!("read part: {err}")), b"{\"partial\":");
    join(server);
}
