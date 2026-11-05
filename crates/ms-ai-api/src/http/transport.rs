/*
File: crates/ms-ai-api/src/http/transport.rs

Purpose:
The one native blocking HTTP transport of the crate's hand-rolled REST clients: it executes an
`HttpRequestSpec` over `ureq`, attaches an already-vetted key, applies the caller's per-request
timeout and body cap, and maps transport failures onto `HttpError`. Also the pure transport
policy every client shares: which requests may be retried, which hosts may receive the key and
the log-safe digest of a failing body.

Key structures:
- HttpTransport (the seam: `UreqTransport` in production, a scripted fake in tests)
- UreqTransport, SendOptions

Key functions:
- retry_allowed()    : only GET is ever retried (a POST is a paid request).
- auth_allowed()     : the key goes only to the origin of the call's base URL or to a host
                       the caller's data trusts (dot-boundary suffixes, https:443 only).
- log_body()         : lossy UTF-8 digest of a body with base64 runs elided, capped.

Notes:
Native only (not compiled on wasm). Blocking: worker threads only. A request already in flight
cannot be aborted. Requests that carry a key never follow redirects (a custom key header would
otherwise travel to the redirect target); unauthenticated requests do (up to 5 hops). Both
agents return every HTTP status as a response (`http_status_as_error(false)`), read no proxy
from the environment, and never re-send a request themselves (ureq 3 has no built-in retry). Timeouts, caps, the
retry loop, polling and the key-origin decision per request belong to the caller (the
image-edit executor); this file never logs and never sees a key it was not handed.
*/

use std::io::Read;
use std::time::Duration;

use super::error::HttpError;
use super::request::{AuthScheme, HttpBody, HttpMethod, HttpRequestSpec, HttpResponse};

/// Longest failing response body kept in a log line, in characters.
const LOG_BODY_CHARS: usize = 2048;
/// Shortest run of base64 characters that is elided from a logged body.
const LOG_BASE64_RUN: usize = 100;

/// Per-request options handed to the transport.
#[derive(Debug, Clone, Copy)]
pub struct SendOptions {
    /// Whole-request timeout.
    pub timeout: Duration,
    /// Body cap in bytes; a longer body is `BodyTooLarge`.
    pub cap: u64,
    /// Step name for `Timeout` errors and logs (technical text).
    pub stage: &'static str,
}

/// One blocking HTTP exchange. `auth` is the already-vetted scheme and key. Any HTTP status,
/// error statuses included, is an `Ok` response; only transport failures are errors.
pub trait HttpTransport {
    /// Sends `request` and reads its body up to `options.cap`.
    ///
    /// # Errors
    /// `Network` (connection, TLS, IO), `Timeout { stage }`, `BodyTooLarge` over the cap,
    /// `RequestBuild` when the body cannot be serialized.
    fn send(&self, request: &HttpRequestSpec, auth: Option<(AuthScheme, &str)>, options: SendOptions) -> Result<HttpResponse, HttpError>;
}

/// Redirect hops the anonymous agent follows (the default of `ureq` 2, kept).
const ANONYMOUS_REDIRECTS: u32 = 5;

/// The production transport over two `ureq` agents: one that never follows redirects (for
/// requests carrying a key) and one that does (unauthenticated downloads). Both return every
/// HTTP status as a response and read no proxy from the environment.
#[derive(Debug)]
pub struct UreqTransport {
    keyed: ureq::Agent,
    anonymous: ureq::Agent,
}

impl UreqTransport {
    /// Agents with the TCP / TLS `connect` timeout (the whole-request timeout is per request,
    /// `SendOptions::timeout`).
    #[must_use]
    pub fn new(connect: Duration) -> Self {
        // `HttpTransport` hands every status to the caller, so no status is an error here.
        // ureq 3 reads the proxy environment by default; these agents never did (a plain-http
        // user endpoint would otherwise hand its key to the proxy).
        let base = || ureq::Agent::config_builder().timeout_connect(Some(connect)).http_status_as_error(false).proxy(None);
        // The keyed agent returns a 3xx as the response (a custom key header would otherwise
        // travel to the redirect target; `max_redirects(0)` never follows and never errors).
        Self { keyed: base().max_redirects(0).build().new_agent(), anonymous: base().max_redirects(ANONYMOUS_REDIRECTS).build().new_agent() }
    }
}

impl HttpTransport for UreqTransport {
    fn send(&self, request: &HttpRequestSpec, auth: Option<(AuthScheme, &str)>, options: SendOptions) -> Result<HttpResponse, HttpError> {
        let agent = if auth.is_some() { &self.keyed } else { &self.anonymous };
        let method = match request.method {
            HttpMethod::Get => ureq::http::Method::GET,
            HttpMethod::Post => ureq::http::Method::POST,
            HttpMethod::Put => ureq::http::Method::PUT,
            HttpMethod::Delete => ureq::http::Method::DELETE,
        };
        let mut builder = ureq::http::Request::builder().method(method).uri(request.url.as_str());
        let mut headers: Vec<(&str, String)> = request.headers.iter().map(|(name, value)| (*name, value.clone())).collect();
        match auth {
            Some((AuthScheme::Bearer, key)) => headers.push(("Authorization", format!("Bearer {key}"))),
            Some((AuthScheme::Header(name), key)) => headers.push((name, key.to_string())),
            Some((AuthScheme::KeyPrefix(prefix), key)) => headers.push(("Authorization", format!("{prefix} {key}"))),
            None => {}
        }
        let body = match &request.body {
            HttpBody::Empty => None,
            HttpBody::Json(value) => {
                let bytes = serde_json::to_vec(value).map_err(|error| HttpError::RequestBuild { detail: error.to_string() })?;
                headers.push(("Content-Type", "application/json".to_string()));
                Some(bytes)
            }
            HttpBody::Multipart(form) => {
                headers.push(("Content-Type", form.content_type.clone()));
                Some(form.bytes.clone())
            }
        };
        // An unusable URL or header is `Network`, as ureq reported it when sending (only a
        // body that cannot be serialized is `RequestBuild`).
        let invalid = |detail: String| HttpError::Network { detail };
        // A later header replaces an earlier one of the same name (any letter case), as the
        // auth and content type did over the caller's headers with ureq 2's `set`.
        // `headers_mut` is `None` only when the URL was already rejected; `body` reports that.
        if let Some(map) = builder.headers_mut() {
            for (name, value) in &headers {
                let name = ureq::http::HeaderName::try_from(*name).map_err(|error| invalid(error.to_string()))?;
                let value = ureq::http::HeaderValue::try_from(value.as_str()).map_err(|error| invalid(error.to_string()))?;
                map.insert(name, value);
            }
        }
        // `timeout_global` bounds the whole exchange, body read included (ureq 2's per-request
        // `timeout`). POST / PUT without a body still send `Content-Length: 0`.
        let result = match body {
            Some(bytes) => agent.run(agent.configure_request(builder.body(bytes).map_err(|error| invalid(error.to_string()))?).timeout_global(Some(options.timeout)).build()),
            None if matches!(request.method, HttpMethod::Post | HttpMethod::Put) => {
                agent.run(agent.configure_request(builder.body(Vec::new()).map_err(|error| invalid(error.to_string()))?).timeout_global(Some(options.timeout)).build())
            }
            None => agent.run(agent.configure_request(builder.body(()).map_err(|error| invalid(error.to_string()))?).timeout_global(Some(options.timeout)).build()),
        };
        let response = result.map_err(|error| transport_error(&error, options.stage))?;
        let status = response.status().as_u16();
        let content_type = response.headers().get("Content-Type").and_then(|value| value.to_str().ok()).map(str::to_string);
        let mut body = Vec::new();
        // `into_reader` is unlimited; the caller's cap is applied here.
        response.into_body().into_reader().take(options.cap.saturating_add(1)).read_to_end(&mut body).map_err(|error| io_error(&error, options.stage))?;
        if u64::try_from(body.len()).map_or(true, |len| len > options.cap) {
            return Err(HttpError::BodyTooLarge { limit_bytes: options.cap });
        }
        Ok(HttpResponse { status, content_type, body })
    }
}

/// Maps a failed `ureq` call: any timeout is `Timeout`, everything else `Network`.
fn transport_error(error: &ureq::Error, stage: &'static str) -> HttpError {
    match error {
        ureq::Error::Timeout(_) => HttpError::Timeout { stage: stage.to_string() },
        ureq::Error::Io(io) if is_timeout_kind(io.kind()) => HttpError::Timeout { stage: stage.to_string() },
        _ => HttpError::Network { detail: error.to_string() },
    }
}

/// Maps a body read failure the same way. ureq's body reader reports its own errors (a
/// timeout among them) as an `io::Error` wrapping the `ureq::Error`.
fn io_error(error: &std::io::Error, stage: &'static str) -> HttpError {
    let wrapped_timeout = error.get_ref().and_then(|inner| inner.downcast_ref::<ureq::Error>()).is_some_and(|inner| matches!(inner, ureq::Error::Timeout(_)));
    if wrapped_timeout || is_timeout_kind(error.kind()) { HttpError::Timeout { stage: stage.to_string() } } else { HttpError::Network { detail: error.to_string() } }
}

/// Socket timeout kinds (unix reports `WouldBlock`, Windows `TimedOut`).
fn is_timeout_kind(kind: std::io::ErrorKind) -> bool {
    matches!(kind, std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
}

/// Whether a failed request with `method` may be sent again. Only GET (status polls,
/// downloads): a POST submit is a paid request and is NEVER retried, whatever failed.
#[must_use]
pub fn retry_allowed(method: HttpMethod) -> bool {
    match method {
        HttpMethod::Get => true,
        HttpMethod::Post | HttpMethod::Put | HttpMethod::Delete => false,
    }
}

/// The scheme, lowercase host and port of an absolute http(s) URL; `None` for anything else
/// (other schemes, userinfo, whitespace, an empty host, a bad port).
fn origin(url: &str) -> Option<(String, String, u16)> {
    if url.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    // An IPv6 literal keeps its brackets; the port follows the closing one.
    let (host, port) = if authority.starts_with('[') {
        let close = authority.find(']')?;
        let (host, tail) = authority.split_at(close + 1);
        let port = if tail.is_empty() { None } else { Some(tail.strip_prefix(':')?) };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(port) => port.parse::<u16>().ok()?,
        None => default_port,
    };
    Some((scheme, host.to_ascii_lowercase(), port))
}

/// Whether the API key may be attached to `url`: when it has exactly the origin (scheme, host,
/// port) of the call's resolved `base_url` — the provider's own API host, or the user's own
/// server — or when it is https on port 443 and its host is one of the caller's
/// `trusted_suffixes` (the provider's data, e.g. image edit's `auth_host_suffixes`) or a
/// subdomain of one (dot boundary: `api.eu1.bfl.ai` matches `bfl.ai`,
/// `evilbfl.ai` does not). Signed result URLs on CDNs and any other host never get the key.
#[must_use]
pub fn auth_allowed(url: &str, base_url: &str, trusted_suffixes: &[&str]) -> bool {
    let Some(target) = origin(url) else { return false };
    if origin(base_url).is_some_and(|base| base == target) {
        return true;
    }
    let (scheme, host, port) = target;
    scheme == "https"
        && port == 443
        && trusted_suffixes.iter().any(|suffix| {
            let suffix = suffix.to_ascii_lowercase();
            host == suffix || host.strip_suffix(&suffix).is_some_and(|prefix| prefix.ends_with('.'))
        })
}

/// A failing response body for a log line: lossy UTF-8, runs of base64 characters of at least
/// `LOG_BASE64_RUN` replaced by `<base64: N chars>`, cut to `LOG_BODY_CHARS` characters.
#[must_use]
pub fn log_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let is_b64 = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=');
    let mut out = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= LOG_BASE64_RUN {
            out.push_str("<base64: ");
            out.push_str(&run.chars().count().to_string());
            out.push_str(" chars>");
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if is_b64(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    if out.chars().count() > LOG_BODY_CHARS {
        out = out.chars().take(LOG_BODY_CHARS).collect();
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{HttpTransport, SendOptions, UreqTransport, auth_allowed, log_body};
    use crate::http::{AuthScheme, HttpBody, HttpError, HttpMethod, HttpRequestSpec};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    /// Serves `replies` (raw HTTP, one per connection, each written after the request head and
    /// any `Content-Length` body were read) on a loopback port; returns the base URL and a
    /// handle yielding each request (head and body, lossy text).
    fn serve(replies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|err| panic!("bind loopback: {err}"));
        let address = listener.local_addr().unwrap_or_else(|err| panic!("local addr: {err}"));
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap_or_else(|err| panic!("accept: {err}"));
                let mut raw = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|value| value.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if raw.len() >= end + 4 + length {
                            break;
                        }
                    }
                    let read = stream.read(&mut chunk).unwrap_or_else(|err| panic!("read request: {err}"));
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                }
                seen.push(String::from_utf8_lossy(&raw).to_string());
                if reply.is_empty() {
                    // An empty reply stalls: hold the connection past the client's timeout.
                    std::thread::sleep(Duration::from_millis(1500));
                } else {
                    stream.write_all(reply.as_bytes()).unwrap_or_else(|err| panic!("write: {err}"));
                }
            }
            seen
        });
        (format!("http://{address}"), server)
    }

    fn options(timeout: Duration, cap: u64) -> SendOptions {
        SendOptions { timeout, cap, stage: "test" }
    }

    fn spec(method: HttpMethod, url: String, body: HttpBody, auth: Option<AuthScheme>) -> HttpRequestSpec {
        HttpRequestSpec { method, url, headers: vec![("Accept", "application/json".to_string())], body, auth }
    }

    /// A keyed request never follows a redirect: the 3xx comes back as the response, so the
    /// key header can never reach the redirect target; error statuses are responses too.
    #[test]
    fn keyed_requests_return_redirects_and_error_statuses_unfollowed() {
        let (base, server) = serve(vec![
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"error\":\"no\"}".to_string(),
        ]);
        let transport = UreqTransport::new(Duration::from_secs(5));
        let body = HttpBody::Json(serde_json::json!({"prompt": "x"}));
        let redirect = transport
            .send(&spec(HttpMethod::Post, format!("{base}/v1/edit"), body, Some(AuthScheme::Header("x-api-key"))), Some((AuthScheme::Header("x-api-key"), "sk-test")), options(Duration::from_secs(5), 1024))
            .unwrap_or_else(|err| panic!("a 302 is a response: {err}"));
        let refused = transport
            .send(&spec(HttpMethod::Get, format!("{base}/v1/status"), HttpBody::Empty, Some(AuthScheme::Bearer)), Some((AuthScheme::Bearer, "sk-test")), options(Duration::from_secs(5), 1024))
            .unwrap_or_else(|err| panic!("a 401 is a response: {err}"));
        let seen = server.join().unwrap_or_else(|_| panic!("server thread panicked"));
        assert_eq!(redirect.status, 302);
        assert_eq!(refused.status, 401);
        assert_eq!(refused.content_type.as_deref(), Some("application/json"));
        assert_eq!(refused.body, br#"{"error":"no"}"#);
        assert_eq!(seen.len(), 2, "the redirect must not be followed: {seen:?}");
        let post = seen[0].to_ascii_lowercase();
        assert!(post.starts_with("post /v1/edit "), "{post}");
        assert!(post.contains("\r\nx-api-key: sk-test\r\n"), "{post}");
        assert!(post.contains("\r\ncontent-type: application/json\r\n"), "{post}");
        assert!(post.ends_with(r#"{"prompt":"x"}"#), "{post}");
        let get = seen[1].to_ascii_lowercase();
        assert!(get.contains("\r\nauthorization: bearer sk-test\r\n"), "{get}");
        assert!(!get.contains("content-length"), "a GET without a body sends none: {get}");
    }

    /// An unauthenticated download follows a redirect and is capped by the caller's limit.
    #[test]
    fn anonymous_requests_follow_redirects_and_respect_the_cap() {
        let (base, server) = serve(vec![
            "HTTP/1.1 302 Found\r\nLocation: /file.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789".to_string(),
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789".to_string(),
        ]);
        let transport = UreqTransport::new(Duration::from_secs(5));
        let followed = transport.send(&spec(HttpMethod::Get, format!("{base}/signed"), HttpBody::Empty, None), None, options(Duration::from_secs(5), 10)).unwrap_or_else(|err| panic!("the download completes: {err}"));
        let capped = transport.send(&spec(HttpMethod::Get, format!("{base}/big"), HttpBody::Empty, None), None, options(Duration::from_secs(5), 9));
        let seen = server.join().unwrap_or_else(|_| panic!("server thread panicked"));
        assert_eq!(followed.status, 200);
        assert_eq!(followed.body, b"0123456789");
        assert!(seen[1].starts_with("GET /file.png "), "{seen:?}");
        assert!(matches!(capped, Err(HttpError::BodyTooLarge { limit_bytes: 9 })), "{capped:?}");
    }

    /// The per-request timeout ends a stalled exchange as `Timeout`; a PUT without a body
    /// still announces `Content-Length: 0`.
    #[test]
    fn a_stalled_exchange_is_a_timeout_and_empty_puts_send_a_zero_length() {
        let (base, server) = serve(vec![String::new()]);
        let transport = UreqTransport::new(Duration::from_secs(5));
        let result = transport.send(&spec(HttpMethod::Put, format!("{base}/cancel"), HttpBody::Empty, None), None, options(Duration::from_millis(300), 1024));
        let seen = server.join().unwrap_or_else(|_| panic!("server thread panicked"));
        assert!(matches!(&result, Err(HttpError::Timeout { stage }) if stage == "test"), "{result:?}");
        assert!(seen[0].to_ascii_lowercase().contains("\r\ncontent-length: 0\r\n"), "{seen:?}");
    }

    #[test]
    fn the_key_goes_only_to_the_base_url_origin() {
        let base = "https://api.openai.com/v1";
        assert!(auth_allowed("https://api.openai.com/v1/images/edits", base, &[]));
        assert!(auth_allowed("HTTPS://API.OPENAI.COM:443/v1/x", base, &[]));
        assert!(!auth_allowed("http://api.openai.com/v1/images/edits", base, &[]));
        assert!(!auth_allowed("https://api.openai.com.evil.example/v1", base, &[]));
        assert!(!auth_allowed("https://api.openai.com:8443/v1", base, &[]));
        assert!(!auth_allowed("https://evil.example@api.openai.com/v1", base, &[]));
        assert!(!auth_allowed("https://cdn.aimlapi.com/generations/x.png", "https://api.aimlapi.com/v1", &[]));
        assert!(!auth_allowed("ftp://api.openai.com/v1", base, &[]));
        assert!(!auth_allowed("https://api.openai.com /v1", base, &[]));
        // The user's own server: plain http on its own port, IPv6 literals.
        assert!(auth_allowed("http://127.0.0.1:1234/v1/images/edits", "http://127.0.0.1:1234/v1", &[]));
        assert!(!auth_allowed("http://127.0.0.1:1235/v1/images/edits", "http://127.0.0.1:1234/v1", &[]));
        assert!(auth_allowed("http://[::1]:8080/v1/images/edits", "http://[::1]:8080/v1", &[]));
        assert!(!auth_allowed("http://[::1]/v1", "http://[::1]:8080/v1", &[]));
        // BFL: a regional polling host on a dot boundary, https:443 only.
        let bfl = ["bfl.ai"];
        assert!(auth_allowed("https://api.eu1.bfl.ai/v1/get_result?id=x", "https://api.bfl.ai", &bfl));
        assert!(auth_allowed("https://bfl.ai/v1/x", "https://api.bfl.ai", &bfl));
        assert!(!auth_allowed("https://evilbfl.ai/v1/x", "https://api.bfl.ai", &bfl));
        assert!(!auth_allowed("https://api.bfl.ai.evil.example/v1/x", "https://api.bfl.ai", &bfl));
        assert!(!auth_allowed("http://api.us1.bfl.ai/v1/x", "https://api.bfl.ai", &bfl));
        assert!(!auth_allowed("https://api.us1.bfl.ai:8443/v1/x", "https://api.bfl.ai", &bfl));
        assert!(!auth_allowed("https://api.us1.bfl.ai/v1/x", "https://api.bfl.ai", &[]));
    }

    #[test]
    fn logged_bodies_elide_base64_and_are_capped() {
        let body = format!("{{\"error\":\"bad\",\"b64_json\":\"{}\"}}", "A".repeat(5000));
        assert_eq!(log_body(body.as_bytes()), "{\"error\":\"bad\",\"b64_json\":\"<base64: 5000 chars>\"}");
        let long = "word ".repeat(1000);
        assert_eq!(log_body(long.as_bytes()).chars().count(), 2048 + 3);
    }
}
