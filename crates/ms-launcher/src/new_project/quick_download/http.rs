/*
File: crates/ms-launcher/src/new_project/quick_download/http.rs

Purpose:
Site-agnostic HTTP primitives of the quick downloader: one browser-like request with a shared
timeout/User-Agent, plus text/bytes/JSON readers on top of it, and the classified image fetch
the controller's retry/fallback loop is built on.

Key structures:
- HttpSession - one download run's HTTP client (connection pool + cookie jar), shut down by cancel
- FetchFailureKind, ImageFetchFailure - transient-vs-permanent verdict of a failed image fetch
- FetchedPage, PageFetchFailureKind, PageFetchFailure - a text page with its final URL, and why
  fetching it failed (Cloudflare challenge vs anything else) for sites with mirror fallbacks

Key constants:
- REQUEST_TIMEOUT, DEFAULT_USER_AGENT (native only)
- DOWNLOAD_PARALLELISM

Key functions:
- HttpSession::new() / shutdown() - build a run's client; abort every request of the run
- install_on_download_pool() - runs the parallel image download on the downloader's own pool
- execute_request() - the single request builder (headers + optional JSON body) all others use
- get_text() - a text GET with the one stale-connection re-send (`is_stale_connection`)
- fetch_text(), fetch_json_value()
- fetch_text_with_headers(), fetch_json_with_headers(), post_json_value()
- fetch_page() - text GET returning the final URL and a classified failure
- fetch_image_bytes() - one image GET whose failure says whether a retry may help
- classify_status(), classify_transport() - the retry policy's transient/permanent rule
- is_cloudflare_challenge() - pure rule telling a Cloudflare bot check from an ordinary error
- classify_request_error() / request_error() - the one mapping of a `ureq` failure to messages

Notes:
The native path uses `ureq`, which is not compiled for wasm; the wasm stubs return a clear
error instead of a fake response. Keep the `cfg` pairs in sync when editing.
All requests of one download run share ONE agent (`HttpSession`), so TCP/TLS connections (and
the cookie jar) are reused across the pages of a chapter instead of being renegotiated per
image. Cancel shuts that agent down (`ureq::Agent::shutdown`), which fails every request of the
run at once, including a body read blocked on a stalled server. The agent returns 4xx / 5xx as
responses (`http_status_as_error(false)`); `send_request` turns them into
`RequestFailure::Status`, keeping headers and body for the Cloudflare check. It reads no proxy
from the environment, and ureq never re-sends a request itself: an image retry is the
controller's (`Transient`); a text GET (`get_text`: pages, JSON) is re-sent ONCE, at once, when
the connection was found closed (`is_stale_connection`), which is what ureq 2 did for a request
on a reused pooled connection. No other failure of a text GET is retried; POSTs never are.
*/

use super::plan::QuickDownloadError;
use serde_json::Value;
use std::sync::OnceLock;
#[cfg(not(target_arch = "wasm32"))]
use web_time::Duration;

#[cfg(not(target_arch = "wasm32"))]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Number of images fetched concurrently by `install_on_download_pool`. This is a network
/// fan-out, not a CPU one: it is deliberately independent of the core count, since every
/// worker spends its time waiting on a socket.
pub(crate) const DOWNLOAD_PARALLELISM: usize = 16;
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/115.0.0.0 Safari/537.36";

/// Idle pooled connections kept over all hosts (the default of `ureq` 2; ureq 3's is 10,
/// fewer than one chapter's fan-out to its image host).
#[cfg(not(target_arch = "wasm32"))]
const MAX_IDLE_CONNECTIONS: usize = 100;
/// Redirect hops followed per request (the default of `ureq` 2, kept).
#[cfg(not(target_arch = "wasm32"))]
const MAX_REDIRECTS: u32 = 5;

/// A response of a session's agent.
#[cfg(not(target_arch = "wasm32"))]
type HttpResponse = ureq::http::Response<ureq::Body>;

/// The HTTP client of ONE download run: its own `ureq` agent, i.e. connection pool and cookie
/// jar. Clones share that agent, so the run's worker, page tasks and hedge lanes all use one
/// pool, and `shutdown` through any clone (the controller keeps one) reaches all of them.
///
/// One agent per run, not per process, because shutting an agent down is final and closes
/// every connection it holds: a process-wide agent could not be aborted for one run. A new
/// run starts with an empty cookie jar, as the first run after an app start always did.
#[derive(Clone, Debug)]
pub(crate) struct HttpSession {
    #[cfg(not(target_arch = "wasm32"))]
    agent: ureq::Agent,
}

impl HttpSession {
    /// Builds a run's client. No I/O: TLS setup and connections happen at the first request,
    /// so this is cheap enough for the GUI thread.
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            agent: build_agent(),
        }
    }

    /// Aborts the run's network work: every connection of this session is closed, so a request
    /// waiting on the server (response head or body) fails at once with an I/O error instead
    /// of running into its 20 s socket timeout, and every later request of the session fails
    /// immediately. Name resolution and a TCP connect already in progress are not interrupted
    /// (bounded by their own timeouts, then they fail too). Non-blocking; idempotent.
    pub(crate) fn shutdown(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        self.agent.clone().shutdown();
    }
}

/// Builds the agent of one `HttpSession`.
///
/// A per-request agent would renegotiate TCP+TLS for every page of a chapter; one agent per
/// run keeps the connections alive. The per-host idle cap is raised to the download
/// fan-out (ureq's default of 3 would defeat the reuse exactly in the parallel case) and the
/// overall cap kept above it. Error statuses come back as responses (see `send_request`).
#[cfg(not(target_arch = "wasm32"))]
fn build_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        // ureq 3 times the name lookup apart from the connect: bound both.
        .timeout_resolve(Some(REQUEST_TIMEOUT))
        .timeout_connect(Some(REQUEST_TIMEOUT))
        .timeout_per_read(Some(REQUEST_TIMEOUT))
        .timeout_per_write(Some(REQUEST_TIMEOUT))
        .max_idle_connections(MAX_IDLE_CONNECTIONS)
        .max_idle_connections_per_host(DOWNLOAD_PARALLELISM)
        .max_redirects(MAX_REDIRECTS)
        .http_status_as_error(false)
        // ureq 3 reads the proxy environment by default; this agent never did.
        .proxy(None)
        .build()
        .new_agent()
}

/// The downloader's own worker pool, or the reason it could not be built. Built once per
/// process; a failure is reported to the caller rather than silently downgraded.
#[cfg(not(target_arch = "wasm32"))]
static DOWNLOAD_POOL: OnceLock<Result<rayon::ThreadPool, String>> = OnceLock::new();

/// Runs `op` on the quick downloader's own pool of `DOWNLOAD_PARALLELISM` threads.
///
/// The pool is separate from the global rayon pool on purpose: image downloads block on
/// sockets, and blocking the global pool - sized to the CPU count and shared with the app's
/// compute work - would both stall that work and cap the fan-out at the core count.
///
/// # Errors
/// Returns `QuickDownloadError` when the pool could not be created; `op` is not run then.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn install_on_download_pool<R, F>(op: F) -> Result<R, QuickDownloadError>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    let pool = DOWNLOAD_POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(DOWNLOAD_PARALLELISM)
            .thread_name(|index| format!("quick-dl-{index}"))
            .build()
            .map_err(|err| err.to_string())
    });
    match pool {
        Ok(pool) => Ok(pool.install(op)),
        Err(err) => Err(QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.start_error").to_string(),
            log_message: format!(
                "failed to build the quick download thread pool of {DOWNLOAD_PARALLELISM} threads: {err}"
            ),
        }),
    }
}

/// Web stub twin of `install_on_download_pool`: the web build has no worker pool here, and
/// the fetch stubs fail before parallelism could matter, so `op` runs on the caller thread.
///
/// # Errors
/// Never fails; the signature matches the native twin.
#[cfg(target_arch = "wasm32")]
pub(crate) fn install_on_download_pool<R, F>(op: F) -> Result<R, QuickDownloadError>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    Ok(op())
}

/// Fetches `url` and reads the response body as text.
///
/// # Errors
/// Returns `QuickDownloadError` on a transport/HTTP failure or if the body is not readable.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fetch_text(http: &HttpSession, url: &str, referer: Option<&str>) -> Result<String, QuickDownloadError> {
    let headers: Vec<(&str, &str)> = referer.map(|value| ("Referer", value)).into_iter().collect();
    get_text(http, url, &headers).map(|page| page.body).map_err(|failure| failure.into_error(url))
}

/// Web stub: the direct downloader uses a native HTTP client (`ureq`) that is not
/// compiled for wasm. Returns a clear error instead of a fake response.
#[cfg(target_arch = "wasm32")]
pub(crate) fn fetch_text(_http: &HttpSession, _url: &str, _referer: Option<&str>) -> Result<String, QuickDownloadError> {
    Err(QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.download_web_unsupported").to_string(),
        log_message: "quick download HTTP client is not available on the web build".to_string(),
    })
}

/// A text page together with the URL that actually served it.
#[derive(Debug)]
pub(crate) struct FetchedPage {
    pub(crate) body: String,
    /// The URL the response came from after following redirects; a mirror that redirects to
    /// another domain reports that domain here, which is the origin its CDN expects in `Referer`.
    pub(crate) final_url: String,
}

/// Why a page fetch failed, as far as a site's mirror fallback cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageFetchFailureKind {
    /// The site answered with a Cloudflare bot check (`is_cloudflare_challenge`) that a plain
    /// HTTP client cannot pass; another mirror of the same site may not be behind it.
    CloudflareChallenge,
    /// Any other failure (transport, other HTTP status, unreadable body).
    Other,
}

/// Failure of `fetch_page`: its kind plus the usual user/log message pair. Converts into
/// `QuickDownloadError` with `?`, so a caller that does not care about the kind loses nothing.
#[derive(Debug)]
pub(crate) struct PageFetchFailure {
    pub(crate) kind: PageFetchFailureKind,
    pub(crate) error: QuickDownloadError,
}

impl From<PageFetchFailure> for QuickDownloadError {
    fn from(failure: PageFetchFailure) -> Self {
        failure.error
    }
}

/// Fetches `url` with the optional `Referer` and reads the body as text, like `fetch_text`, but
/// also returns the final URL after redirects and classifies a failure, so a site with mirrors
/// can tell a Cloudflare challenge (worth trying another mirror) from any other error.
///
/// # Errors
/// Returns `PageFetchFailure` with `CloudflareChallenge` when the response is a Cloudflare bot
/// check, `Other` for every other transport/HTTP failure or an unreadable body.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fetch_page(http: &HttpSession, url: &str, referer: Option<&str>) -> Result<FetchedPage, PageFetchFailure> {
    let headers: Vec<(&str, &str)> = referer.map(|value| ("Referer", value)).into_iter().collect();
    get_text(http, url, &headers).map_err(|failure| match failure {
        TextGetFailure::Request(err) => classify_request_error(url, err),
        TextGetFailure::Read(err) => PageFetchFailure { kind: PageFetchFailureKind::Other, error: read_text_error(url, &err) },
    })
}

/// Web stub twin of `fetch_page`; see `fetch_text`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn fetch_page(_http: &HttpSession, _url: &str, _referer: Option<&str>) -> Result<FetchedPage, PageFetchFailure> {
    Err(PageFetchFailure {
        kind: PageFetchFailureKind::Other,
        error: QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.download_web_unsupported").to_string(),
            log_message: "quick download HTTP client is not available on the web build".to_string(),
        },
    })
}

/// Fetches `url` with extra request headers and reads the response body as text.
///
/// `headers` is applied on top of the default `User-Agent`; an entry whose name matches a
/// default (case-insensitively) replaces it instead of being sent twice. A site that needs a
/// `Referer` passes it here like any other header.
///
/// # Errors
/// Returns `QuickDownloadError` on a transport/HTTP failure or if the body is not readable.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fetch_text_with_headers(
    http: &HttpSession,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<String, QuickDownloadError> {
    get_text(http, url, headers).map(|page| page.body).map_err(|failure| failure.into_error(url))
}

/// Web stub twin of `fetch_text_with_headers`; see `fetch_text`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn fetch_text_with_headers(
    _http: &HttpSession,
    _url: &str,
    _headers: &[(&str, &str)],
) -> Result<String, QuickDownloadError> {
    Err(QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.download_web_unsupported").to_string(),
        log_message: "quick download HTTP client is not available on the web build".to_string(),
    })
}

/// Whether a failed fetch may succeed when the SAME URL is requested again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchFailureKind {
    /// Network trouble or an overloaded server (transport error, body cut short, HTTP
    /// 408/429/5xx): retrying the same URL after a backoff may help.
    Transient,
    /// The server answered definitively (404, other 4xx) or the request itself is unusable
    /// (bad URL/scheme, redirect loop, proxy credentials): retrying the same URL cannot help.
    Permanent,
}

/// Failure of `fetch_image_bytes`: the retry verdict plus the usual user/log message pair.
#[derive(Debug)]
pub(crate) struct ImageFetchFailure {
    pub(crate) kind: FetchFailureKind,
    pub(crate) error: QuickDownloadError,
}

/// Retry verdict for an HTTP error status, per the project "Network downloads" rule:
/// 408, 429 and every 5xx are transient, any other status is permanent. Native only, like the
/// `ureq` fetch that is its one caller.
#[cfg(not(target_arch = "wasm32"))]
fn classify_status(status: u16) -> FetchFailureKind {
    if status == 408 || status == 429 || (500..=599).contains(&status) {
        FetchFailureKind::Transient
    } else {
        FetchFailureKind::Permanent
    }
}

/// Retry verdict for a failed `ureq` call (no HTTP answer): DNS, connect, any timeout, a
/// garbled response (`Protocol`) and socket I/O such as a reset are network weather and
/// transient. I/O of kind `InvalidData` is a TLS failure (rustls reports certificate and
/// handshake errors that way; nothing else on this agent's TCP + rustls transport does), as are
/// `Tls` / `TlsRequired`: deterministic for the network path, so permanent. Everything else —
/// a malformed URL or header, a redirect loop, a proxy setting — and any variant not named
/// here is permanent: `ureq::Error` is `#[non_exhaustive]`, and a wrong permanent verdict only
/// skips retries the user can repeat, while a wrong transient one spends the retry budget.
#[cfg(not(target_arch = "wasm32"))]
fn classify_transport(error: &ureq::Error) -> FetchFailureKind {
    match error {
        ureq::Error::StatusCode(status) => classify_status(*status),
        // Assumption (ureq 3.5.1 + rustls 0.23): TLS failures arrive as `Io(InvalidData)`, not
        // `Error::Rustls` (pinned by ms-download `ureq_tests::a_tls_failure_is_permanent`).
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::InvalidData => FetchFailureKind::Permanent,
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::Timeout(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::Io(_) => FetchFailureKind::Transient,
        _ => FetchFailureKind::Permanent,
    }
}

/// Fetches one page image whole, with the optional `Referer`, and tells the caller whether a
/// failure is worth retrying on the same URL.
///
/// No HTTP `Range` resume: a page image is small and fetched in one piece, so a transfer cut
/// short is simply retried from the start (classified `Transient`). A stalled transfer ends at
/// the per-read timeout, or at once when `http` is shut down (the run was cancelled).
///
/// # Errors
/// Returns `ImageFetchFailure` carrying the `FetchFailureKind` (see `classify_status` /
/// `classify_transport`; an interrupted body read is transient) and the same user/log messages
/// as the other fetch helpers.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fetch_image_bytes(
    http: &HttpSession,
    url: &str,
    referer: Option<&str>,
) -> Result<Vec<u8>, ImageFetchFailure> {
    let headers: Vec<(&str, &str)> = referer.map(|value| ("Referer", value)).into_iter().collect();
    let response = send_request(http, url, &headers, None).map_err(|err| {
        let kind = match &err {
            RequestFailure::Status(response) => classify_status(response.status().as_u16()),
            RequestFailure::Transport(error) => classify_transport(error),
        };
        ImageFetchFailure {
            kind,
            error: request_error(url, err),
        }
    })?;
    // Unlimited reader (ureq's 10 MB cap applies only to `read_to_vec`); the per-read timeout
    // bounds a stalled image, and `HttpSession::shutdown` closes the socket under this read.
    let mut reader = response.into_body().into_reader();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes).map_err(|err| ImageFetchFailure {
        kind: FetchFailureKind::Transient,
        error: QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.download_page_error").to_string(),
            log_message: format!("failed to read binary response from '{url}': {err}"),
        },
    })?;
    Ok(bytes)
}

/// Web stub twin of `fetch_image_bytes`; see `fetch_text`. The missing client is `Permanent`,
/// so the controller neither retries nor sleeps on the web build.
#[cfg(target_arch = "wasm32")]
pub(crate) fn fetch_image_bytes(
    _http: &HttpSession,
    _url: &str,
    _referer: Option<&str>,
) -> Result<Vec<u8>, ImageFetchFailure> {
    Err(ImageFetchFailure {
        kind: FetchFailureKind::Permanent,
        error: QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.download_web_unsupported").to_string(),
            log_message: "quick download HTTP client is not available on the web build".to_string(),
        },
    })
}

/// Fetches `url` and parses the body as JSON.
///
/// # Errors
/// Returns `QuickDownloadError` if the fetch failed or the body is not valid JSON; the log
/// message then carries the raw body for diagnosis.
pub(crate) fn fetch_json_value(
    http: &HttpSession,
    url: &str,
    referer: Option<&str>,
) -> Result<Value, QuickDownloadError> {
    let text = fetch_text(http, url, referer)?;
    serde_json::from_str::<Value>(&text).map_err(|err| QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.unexpected_json_error").to_string(),
        log_message: format!("failed to parse json from '{url}': {err}; body={text}"),
    })
}

/// Fetches `url` with extra request headers and parses the body as JSON.
///
/// Header semantics are those of `fetch_text_with_headers`. Like `fetch_json_value`, this is a
/// thin parser over the text fetch and therefore needs no `cfg` pair of its own: on wasm the
/// underlying `fetch_text_with_headers` stub already returns the "unsupported on web" error.
///
/// # Errors
/// Returns `QuickDownloadError` if the fetch failed or the body is not valid JSON; the log
/// message then carries the raw body for diagnosis.
pub(crate) fn fetch_json_with_headers(
    http: &HttpSession,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<Value, QuickDownloadError> {
    let text = fetch_text_with_headers(http, url, headers)?;
    serde_json::from_str::<Value>(&text).map_err(|err| QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.unexpected_json_error").to_string(),
        log_message: format!("failed to parse json from '{url}': {err}; body={text}"),
    })
}

/// POSTs `body` as JSON to `url` and parses the response as JSON.
///
/// The request carries `Content-Type: application/json` and the default `User-Agent`; `headers`
/// is applied on top of both, so a caller entry with the same name (case-insensitively) wins.
///
/// # Errors
/// Returns `QuickDownloadError` on a transport/HTTP failure, if the body is not readable, or if
/// the response is not valid JSON; the log message then carries the raw body for diagnosis.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn post_json_value(
    http: &HttpSession,
    url: &str,
    body: &Value,
    headers: &[(&str, &str)],
) -> Result<Value, QuickDownloadError> {
    let text = execute_request(http, url, headers, Some(body))?
        .body_mut()
        .read_to_string()
        .map_err(|err| QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.read_response_error").to_string(),
            log_message: format!("failed to read text response from '{url}': {err}"),
        })?;
    serde_json::from_str::<Value>(&text).map_err(|err| QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.unexpected_json_error").to_string(),
        log_message: format!("failed to parse json from '{url}': {err}; body={text}"),
    })
}

/// Web stub twin of `post_json_value`; see `fetch_text`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn post_json_value(
    _http: &HttpSession,
    _url: &str,
    _body: &Value,
    _headers: &[(&str, &str)],
) -> Result<Value, QuickDownloadError> {
    Err(QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.download_web_unsupported").to_string(),
        log_message: "quick download HTTP client is not available on the web build".to_string(),
    })
}

/// Why `get_text` produced no text.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
enum TextGetFailure {
    /// The request failed (status or transport), see `RequestFailure`.
    Request(RequestFailure),
    /// The response arrived but its body could not be read as text.
    Read(ureq::Error),
}

#[cfg(not(target_arch = "wasm32"))]
impl TextGetFailure {
    /// The error when the failure is a closed connection (`is_stale_connection`): the request
    /// or the body read died because the peer had dropped the (typically pooled) connection.
    fn stale_connection_error(&self) -> Option<&ureq::Error> {
        match self {
            Self::Request(RequestFailure::Transport(err)) | Self::Read(err) => Some(err).filter(|err| is_stale_connection(err)),
            Self::Request(RequestFailure::Status(_)) => None,
        }
    }

    /// The module's user/log message pair for this failure of a GET of `url`.
    fn into_error(self, url: &str) -> QuickDownloadError {
        match self {
            Self::Request(err) => request_error(url, err),
            Self::Read(err) => read_text_error(url, &err),
        }
    }
}

/// The message pair of a text body of `url` that could not be read.
#[cfg(not(target_arch = "wasm32"))]
fn read_text_error(url: &str, err: &ureq::Error) -> QuickDownloadError {
    QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.read_response_error").to_string(),
        log_message: format!("failed to read text response from '{url}': {err}"),
    }
}

/// Whether `err` means the peer closed the connection under the request (reset, abort, broken
/// pipe, or an end of stream before the answer / body was complete). On a session's agent that is
/// typically a pooled connection the server dropped between ureq 3's pre-reuse probe and the
/// send — the case ureq 2 re-sent once by itself. Timeouts, DNS / connect failures, TLS and
/// protocol errors are not this case.
#[cfg(not(target_arch = "wasm32"))]
fn is_stale_connection(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::Io(io) if matches!(
            io.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
        )
    )
}

/// One text GET of `url` with the caller's `headers`: the body as text and the URL that served
/// it after redirects.
#[cfg(not(target_arch = "wasm32"))]
fn get_text_once(http: &HttpSession, url: &str, headers: &[(&str, &str)]) -> Result<FetchedPage, TextGetFailure> {
    let mut response = send_request(http, url, headers, None).map_err(TextGetFailure::Request)?;
    let final_url = ureq::ResponseExt::get_uri(&response).to_string();
    let body = response.body_mut().read_to_string().map_err(TextGetFailure::Read)?;
    Ok(FetchedPage { body, final_url })
}

/// The text GET every page / JSON fetch of this module goes through: `get_text_once`, re-sent
/// ONCE and at once when it failed on a closed connection (`is_stale_connection`), restoring
/// ureq 2's re-send of an idempotent request on a dropped pooled connection. The re-send has no
/// wait, so there is nothing for a cancel to interrupt; any other failure (status, timeout,
/// DNS, TLS, unreadable text) is returned as is.
///
/// # Errors
/// The `TextGetFailure` of the last attempt.
#[cfg(not(target_arch = "wasm32"))]
fn get_text(http: &HttpSession, url: &str, headers: &[(&str, &str)]) -> Result<FetchedPage, TextGetFailure> {
    let failure = match get_text_once(http, url, headers) {
        Ok(page) => return Ok(page),
        Err(failure) => failure,
    };
    let Some(err) = failure.stale_connection_error() else {
        return Err(failure);
    };
    ms_log::runtime_log::log_info(format!("[quick-download] GET '{url}' lost its connection, sending it once more: {err}"));
    get_text_once(http, url, headers)
}

/// Performs a request through `send_request` and maps its failure with `request_error`.
///
/// # Errors
/// Returns `QuickDownloadError` with the HTTP status (and body excerpt in the log) for a
/// status error, or the transport error otherwise.
#[cfg(not(target_arch = "wasm32"))]
fn execute_request(
    http: &HttpSession,
    url: &str,
    headers: &[(&str, &str)],
    json_body: Option<&Value>,
) -> Result<HttpResponse, QuickDownloadError> {
    send_request(http, url, headers, json_body).map_err(|err| request_error(url, err))
}

/// Why `send_request` produced no usable response.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
enum RequestFailure {
    /// The server answered with a 4xx / 5xx status; the response is kept (boxed: it is large)
    /// so its headers and body can be classified and logged.
    Status(Box<HttpResponse>),
    /// No HTTP answer: transport, protocol, TLS or request-building failure.
    Transport(ureq::Error),
}

/// Builds and performs the single request every helper in this file goes through: shared
/// connect/read/write timeout, a desktop-browser `User-Agent`, and the caller's extra headers.
///
/// `json_body` selects the method: `None` issues a GET, `Some(body)` a POST carrying the
/// serialized value with `Content-Type: application/json`. Caller headers are applied after the
/// defaults, so a header the caller supplies (`User-Agent`, `Content-Type`, ...) wins.
///
/// # Errors
/// Returns `RequestFailure` — the 4xx / 5xx response itself, or the `ureq::Error` of a call
/// that got no answer — so a caller can classify it before mapping it.
#[cfg(not(target_arch = "wasm32"))]
fn send_request(
    http: &HttpSession,
    url: &str,
    headers: &[(&str, &str)],
    json_body: Option<&Value>,
) -> Result<HttpResponse, RequestFailure> {
    let agent = &http.agent;
    // A JSON body implies a POST; every other request in this module is a plain GET.
    // `send_json` serializes the value and sets `Content-Type: application/json` unless the
    // caller already set that header.
    let response = match json_body {
        Some(body) => with_headers(agent.post(url), headers).send_json(body),
        None => with_headers(agent.get(url), headers).call(),
    }
    .map_err(RequestFailure::Transport)?;
    if response.status().as_u16() >= 400 {
        return Err(RequestFailure::Status(Box::new(response)));
    }
    Ok(response)
}

/// `request` with the default `User-Agent` and then the caller's `headers`. `header` appends,
/// so the default is skipped when the caller brings a `User-Agent` under any spelling (it
/// would otherwise be sent twice).
#[cfg(not(target_arch = "wasm32"))]
fn with_headers<B>(mut request: ureq::RequestBuilder<B>, headers: &[(&str, &str)]) -> ureq::RequestBuilder<B> {
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("User-Agent"))
    {
        request = request.header("User-Agent", DEFAULT_USER_AGENT);
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
}

/// Longest error-response body excerpt kept in a log message, in bytes. Image retries log
/// the same error several times, and a CDN challenge page can be tens of KB.
#[cfg(not(target_arch = "wasm32"))]
const ERROR_BODY_LOG_LIMIT: usize = 512;

/// Returns `body` cut to at most `limit` bytes on a char boundary, with a note naming the
/// full length when anything was cut.
#[cfg(not(target_arch = "wasm32"))]
fn body_excerpt(body: &str, limit: usize) -> String {
    if body.len() <= limit {
        return body.to_string();
    }
    let mut end = limit;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... (truncated, {} bytes total)", &body[..end], body.len())
}

/// Body fragments only a Cloudflare challenge page carries: its interstitial title, the
/// challenge script host and path, the `cf-chl` prefix of its element ids and its
/// `_cf_chl_opt` options object.
#[cfg(not(target_arch = "wasm32"))]
const CLOUDFLARE_CHALLENGE_BODY_MARKERS: [&str; 5] =
    ["Just a moment", "challenges.cloudflare.com", "/cdn-cgi/challenge-platform/", "cf-chl", "_cf_chl_opt"];

/// Decides whether an HTTP error response is a Cloudflare bot check (the "Just a moment..." JS
/// challenge) rather than an ordinary error of the site. Pure, so it is tested without a server.
///
/// Only a 403 or 503 can be a challenge. The primary signal is Cloudflare's own
/// `cf-mitigated: challenge` header (value compared case-insensitively); when a proxy dropped
/// it, a `server: cloudflare` header together with a challenge-page body marker
/// (`CLOUDFLARE_CHALLENGE_BODY_MARKERS`) counts too. `cf_mitigated` / `server` are the raw
/// header values, `None` when absent.
#[cfg(not(target_arch = "wasm32"))]
fn is_cloudflare_challenge(status: u16, cf_mitigated: Option<&str>, server: Option<&str>, body: &str) -> bool {
    if status != 403 && status != 503 {
        return false;
    }
    if cf_mitigated.is_some_and(|value| value.trim().eq_ignore_ascii_case("challenge")) {
        return true;
    }
    let served_by_cloudflare = server.is_some_and(|value| value.trim().eq_ignore_ascii_case("cloudflare"));
    served_by_cloudflare && CLOUDFLARE_CHALLENGE_BODY_MARKERS.iter().any(|marker| body.contains(marker))
}

/// Maps a `ureq` failure of a request to `url` onto the module's user/log message pair and
/// says whether it was a Cloudflare challenge:
/// - a status error that `is_cloudflare_challenge` recognizes -> `cloudflare_challenge_error`,
///   kind `CloudflareChallenge`, the log marking it as such;
/// - any other status error -> `site_error_status`;
/// - a transport error -> `connect_error`.
///
/// Status logs carry a body excerpt cut to `ERROR_BODY_LOG_LIMIT` (or the error that kept the
/// body from being read). The headers are read before
/// the body is consumed, since reading the body takes the response.
#[cfg(not(target_arch = "wasm32"))]
fn classify_request_error(url: &str, err: RequestFailure) -> PageFetchFailure {
    match err {
        RequestFailure::Status(mut response) => {
            let status = response.status().as_u16();
            let header = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_string);
            let cf_mitigated = header("cf-mitigated");
            let server = header("server");
            // A body that cannot be read only weakens the secondary signal; the log names the
            // status and the read error.
            let (full_body, body) = match response.body_mut().read_to_string() {
                Ok(full_body) => {
                    let body = body_excerpt(&full_body, ERROR_BODY_LOG_LIMIT);
                    (full_body, body)
                }
                // The Cloudflare check then rests on the headers alone; the log says the body
                // was not seen, so a missed challenge is explainable.
                Err(err) => (String::new(), format!("<unreadable: {err}>")),
            };
            if is_cloudflare_challenge(status, cf_mitigated.as_deref(), server.as_deref(), &full_body) {
                PageFetchFailure {
                    kind: PageFetchFailureKind::CloudflareChallenge,
                    error: QuickDownloadError {
                        user_message: tf!(
                            "launcher.new_project.quick_dl.cloudflare_challenge_error",
                            downloader = t!("launcher.new_project.section_advanced_dl")
                        ),
                        log_message: format!(
                            "request '{url}' failed with status {status}: Cloudflare challenge \
                             (cf-mitigated={}, server={}); body={body}",
                            cf_mitigated.as_deref().unwrap_or("-"),
                            server.as_deref().unwrap_or("-")
                        ),
                    },
                }
            } else {
                PageFetchFailure {
                    kind: PageFetchFailureKind::Other,
                    error: QuickDownloadError {
                        user_message: tf!("launcher.new_project.quick_dl.site_error_status", status = status),
                        log_message: format!("request '{url}' failed with status {status}; body={body}"),
                    },
                }
            }
        }
        RequestFailure::Transport(error) => PageFetchFailure {
            kind: PageFetchFailureKind::Other,
            error: QuickDownloadError {
                user_message: t!("launcher.new_project.quick_dl.connect_error").to_string(),
                log_message: format!("request '{url}' failed: {error}"),
            },
        },
    }
}

/// `classify_request_error` for callers that need only the user/log message pair.
#[cfg(not(target_arch = "wasm32"))]
fn request_error(url: &str, err: RequestFailure) -> QuickDownloadError {
    classify_request_error(url, err).error
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{
        FetchFailureKind, HttpSession, PageFetchFailureKind, REQUEST_TIMEOUT, body_excerpt, classify_status, classify_transport,
        fetch_image_bytes, fetch_page, fetch_text, is_cloudflare_challenge,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn classify_transport_retries_network_weather_only() {
        for error in [
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
            ureq::Error::ConnectProxyFailed("refused".to_string()),
            ureq::Error::Timeout(ureq::Timeout::PerRead),
            ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
            ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            ureq::Error::StatusCode(503),
        ] {
            assert_eq!(classify_transport(&error), FetchFailureKind::Transient, "{error:?}");
        }
        for error in [
            ureq::Error::BadUri("x".to_string()),
            ureq::Error::RequireHttpsOnly("x".to_string()),
            ureq::Error::TooManyRedirects,
            ureq::Error::InvalidProxyUrl,
            ureq::Error::Tls("handshake"),
            // How rustls certificate / handshake failures reach the caller.
            ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid peer certificate")),
            ureq::Error::Other("unknown".into()),
            ureq::Error::StatusCode(404),
        ] {
            assert_eq!(classify_transport(&error), FetchFailureKind::Permanent, "{error:?}");
        }
    }

    #[test]
    fn body_excerpt_cuts_on_a_char_boundary_and_names_the_length() {
        assert_eq!(body_excerpt("short", 512), "short");
        // "é" is two bytes: a 3-byte limit must not split the second one.
        assert_eq!(body_excerpt("éé", 3), "é... (truncated, 4 bytes total)");
        let long = "x".repeat(2000);
        let excerpt = body_excerpt(&long, 512);
        assert!(excerpt.starts_with(&"x".repeat(512)));
        assert!(excerpt.ends_with("(truncated, 2000 bytes total)"), "{excerpt}");
    }

    /// A loopback server that announces a 1000-byte body, sends 10 bytes and closes: the body
    /// read fails, which must be classified transient (a cut transfer is worth a retry).
    #[test]
    fn body_cut_short_is_a_transient_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let address = listener.local_addr().expect("loopback listener has an address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the test client connects");
            let mut request = [0_u8; 1024];
            // Only consume the request; its content is irrelevant to the test.
            let _read = stream.read(&mut request).expect("read the request");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n0123456789")
                .expect("write the truncated response");
        });
        let Err(failure) = fetch_image_bytes(&HttpSession::new(), &format!("http://{address}/page.png"), None) else {
            panic!("a body shorter than Content-Length must fail");
        };
        server.join().expect("the loopback server thread finishes");
        assert_eq!(failure.kind, FetchFailureKind::Transient, "{}", failure.error.log_message);
        assert!(failure.error.log_message.contains("failed to read binary response"), "{}", failure.error.log_message);
    }

    /// Serves one response head announcing a 1000-byte body plus its first 10 bytes, then holds
    /// the connection open without sending more (a stalled transfer) until the returned sender
    /// is used or dropped. The first receiver fires once the stalled part was written.
    fn serve_stalled_body() -> (String, mpsc::Receiver<()>, mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let address = listener.local_addr().expect("loopback listener has an address");
        let (stalled_tx, stalled_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the test client connects");
            let mut request = [0_u8; 1024];
            // Only consume the request; its content is irrelevant to the test.
            let _read = stream.read(&mut request).expect("read the request");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n0123456789")
                .expect("write the stalled response start");
            stalled_tx.send(()).expect("the test waits for the stall");
            // Holds the connection open: `Err` (sender dropped) is the release as well.
            let _released = release_rx.recv_timeout(Duration::from_secs(60));
        });
        (format!("http://{address}"), stalled_rx, release_tx, server)
    }

    /// A body read blocked on a stalled server ends as soon as the session is shut down (the
    /// run's cancel), far below the 20 s per-read timeout, and a later request of the shut
    /// session fails at once.
    #[test]
    fn shutting_the_session_down_interrupts_a_stalled_body_read() {
        let (base, stalled_rx, release_tx, server) = serve_stalled_body();
        let http = HttpSession::new();
        let (done_tx, done_rx) = mpsc::channel();
        let client = {
            let http = http.clone();
            let url = format!("{base}/page.png");
            std::thread::spawn(move || {
                let outcome = fetch_image_bytes(&http, &url, None);
                done_tx.send(outcome).expect("the test waits for the fetch");
            })
        };
        stalled_rx.recv_timeout(Duration::from_secs(10)).expect("the server reached the stall");
        // Gives the client time to block in the body read after the 10 bytes it got.
        std::thread::sleep(Duration::from_millis(200));
        assert!(done_rx.try_recv().is_err(), "the fetch must still be blocked on the stalled body");
        let shut_at = Instant::now();
        http.shutdown();
        let outcome = done_rx.recv_timeout(Duration::from_secs(2)).expect("the fetch returns promptly after the shutdown");
        assert!(shut_at.elapsed() < Duration::from_secs(2), "took {:?}", shut_at.elapsed());
        let Err(failure) = outcome else {
            panic!("a shut-down transfer cannot deliver the whole body");
        };
        assert!(failure.error.log_message.contains("/page.png"), "{}", failure.error.log_message);
        client.join().expect("the client thread finishes");
        drop(release_tx);
        server.join().expect("the loopback server thread finishes");

        let started = Instant::now();
        assert!(fetch_image_bytes(&http, &format!("{base}/next.png"), None).is_err(), "a shut session sends nothing");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
    }

    #[test]
    fn cloudflare_header_marks_a_challenge_on_403_and_503_only() {
        for status in [403, 503] {
            assert!(is_cloudflare_challenge(status, Some("challenge"), None, ""), "{status}");
            assert!(is_cloudflare_challenge(status, Some("Challenge"), Some("cloudflare"), ""), "{status}");
        }
        for status in [200, 404, 429, 500, 502] {
            assert!(!is_cloudflare_challenge(status, Some("challenge"), Some("cloudflare"), "Just a moment..."), "{status}");
        }
        // Another mitigation value (e.g. a plain block) is not a challenge by itself.
        assert!(!is_cloudflare_challenge(403, Some("block"), None, ""));
    }

    #[test]
    fn cloudflare_server_needs_a_challenge_body_marker() {
        for body in [
            "<title>Just a moment...</title>",
            "<script src=\"https://challenges.cloudflare.com/turnstile/v0/api.js\"></script>",
            "<div id=\"cf-chl-widget-a1\"></div>",
            "<script>window._cf_chl_opt = {cType: 'managed'};</script>",
            "<script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1\"></script>",
        ] {
            assert!(is_cloudflare_challenge(403, None, Some("cloudflare"), body), "{body}");
            assert!(is_cloudflare_challenge(503, None, Some("Cloudflare"), body), "{body}");
        }
        // A Cloudflare-fronted site's own 403 page and a non-Cloudflare challenge-looking page.
        assert!(!is_cloudflare_challenge(403, None, Some("cloudflare"), "<h1>Forbidden</h1>"));
        assert!(!is_cloudflare_challenge(403, None, Some("nginx"), "<title>Just a moment...</title>"));
        assert!(!is_cloudflare_challenge(403, None, None, "<title>Just a moment...</title>"));
    }

    /// Serves one canned HTTP response on a loopback port and returns its base URL; the server
    /// thread ends after the single request.
    fn serve_once(response: &'static str) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let address = listener.local_addr().expect("loopback listener has an address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the test client connects");
            let mut request = [0_u8; 1024];
            // Only consume the request; its content is irrelevant to the test.
            let _read = stream.read(&mut request).expect("read the request");
            stream.write_all(response.as_bytes()).expect("write the canned response");
        });
        (format!("http://{address}"), server)
    }

    #[test]
    fn challenge_response_is_classified_and_logged_as_such() {
        let (base, server) = serve_once(
            "HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nCf-Mitigated: challenge\r\n\
             Content-Length: 31\r\nConnection: close\r\n\r\n<title>Just a moment...</title>",
        );
        let Err(failure) = fetch_page(&HttpSession::new(), &format!("{base}/manga/x/chapter-1"), None) else {
            panic!("a 403 challenge must fail");
        };
        server.join().expect("the loopback server thread finishes");
        assert_eq!(failure.kind, PageFetchFailureKind::CloudflareChallenge, "{}", failure.error.log_message);
        assert!(failure.error.log_message.contains("Cloudflare challenge"), "{}", failure.error.log_message);
        assert!(failure.error.log_message.contains("status 403"), "{}", failure.error.log_message);
    }

    #[test]
    fn plain_403_is_not_a_challenge() {
        let (base, server) = serve_once(
            "HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
        );
        let Err(failure) = fetch_page(&HttpSession::new(), &format!("{base}/page"), None) else {
            panic!("a 403 must fail");
        };
        server.join().expect("the loopback server thread finishes");
        assert_eq!(failure.kind, PageFetchFailureKind::Other, "{}", failure.error.log_message);
        assert!(failure.error.log_message.contains("status 403"), "{}", failure.error.log_message);
    }

    #[test]
    fn fetched_page_reports_the_url_that_served_it() {
        let (base, server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let url = format!("{base}/manga/x/chapter-1?x=1");
        let page = fetch_page(&HttpSession::new(), &url, None).expect("a 200 response is a page");
        server.join().expect("the loopback server thread finishes");
        assert_eq!(page.body, "ok");
        assert_eq!(page.final_url, url);
    }

    /// Serves `replies` to consecutive connections, one each, after reading that connection's
    /// request head (an empty reply closes the connection without an answer). Returns the base
    /// URL, the listener address and a handle yielding how many connections were served.
    fn serve_each(replies: Vec<&'static str>) -> (String, std::net::SocketAddr, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let address = listener.local_addr().expect("loopback listener has an address");
        let server = std::thread::spawn(move || {
            let mut served = 0;
            for reply in replies {
                let (mut stream, _) = listener.accept().expect("a client connects");
                let mut request = [0_u8; 2048];
                // A release connection (see the tests) sends nothing; its read returns 0.
                if stream.read(&mut request).expect("read the request") == 0 {
                    break;
                }
                served += 1;
                stream.write_all(reply.as_bytes()).expect("write the canned response");
            }
            served
        });
        (format!("http://{address}"), address, server)
    }

    #[test]
    fn a_session_agent_bounds_the_name_lookup() {
        let http = HttpSession::new();
        assert_eq!(http.agent.config().timeouts().resolve, Some(REQUEST_TIMEOUT));
        assert_eq!(http.agent.config().timeouts().connect, Some(REQUEST_TIMEOUT));
    }

    /// The first connection is dropped after the request (no answer), as a server does with a
    /// stale pooled connection: the GET is sent once more and succeeds.
    #[test]
    fn a_text_get_is_resent_once_after_a_dropped_connection() {
        let (base, _, server) = serve_each(vec!["", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"]);
        let text = fetch_text(&HttpSession::new(), &format!("{base}/chapter"), None).expect("the re-sent GET succeeds");
        assert_eq!(text, "ok");
        assert_eq!(server.join().expect("the loopback server thread finishes"), 2);
    }

    /// A body cut short is the same closed-connection case: the GET is sent once more.
    #[test]
    fn a_text_body_cut_short_is_resent_once() {
        let (base, _, server) = serve_each(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfull",
        ]);
        assert_eq!(fetch_text(&HttpSession::new(), &format!("{base}/chapter"), None).expect("the re-sent GET succeeds"), "full");
        assert_eq!(server.join().expect("the loopback server thread finishes"), 2);
    }

    /// An error status is an answer, never re-sent; two dropped connections in a row fail (one
    /// re-send only).
    #[test]
    fn statuses_are_not_resent_and_the_resend_happens_once() {
        let (base, address, server) =
            serve_each(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"]);
        let err = fetch_text(&HttpSession::new(), &format!("{base}/missing"), None).expect_err("a 404 fails");
        assert!(err.log_message.contains("status 404"), "{}", err.log_message);
        // Releases the server's wait for a second connection the client never made.
        drop(std::net::TcpStream::connect(address).expect("connect the release connection"));
        assert_eq!(server.join().expect("the loopback server thread finishes"), 1);

        let (base, address, server) = serve_each(vec!["", "", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"]);
        let err = fetch_text(&HttpSession::new(), &format!("{base}/flaky"), None).expect_err("two dropped connections fail");
        assert!(err.log_message.contains("/flaky"), "{}", err.log_message);
        drop(std::net::TcpStream::connect(address).expect("connect the release connection"));
        assert_eq!(server.join().expect("the loopback server thread finishes"), 2);
    }

    #[test]
    fn classify_status_retries_only_timeouts_throttling_and_server_errors() {
        for status in [408, 429, 500, 502, 503, 504, 599] {
            assert_eq!(classify_status(status), FetchFailureKind::Transient, "{status}");
        }
        for status in [400, 401, 403, 404, 410, 418, 451, 301, 600] {
            assert_eq!(classify_status(status), FetchFailureKind::Permanent, "{status}");
        }
    }
}
