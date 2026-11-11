/*
File: crates/ms-telemetry/src/transport.rs

Purpose:
The HTTP seam of the launch counter and the meaning of the server's answers: one POST of a JSON
body returns a status code or a transport error, and `classify` decides whether the event was
counted, should be retried at the next hourly check, or reveals a client bug that stops the
counter for this process.

Key items:
- PING_URL              : the counting endpoint
- Transport             : the seam (`post_json`); tests inject a scripted one, never the network
- UreqTransport         : production client (ureq, rustls with bundled roots, 5 s connect / 10 s
                          overall timeouts, error statuses returned as statuses, no retry; a
                          fresh agent per ping, so no cookie survives between pings)
- TransportError        : a request that got no HTTP answer
- PingAnswer / classify() : status -> counted / retry later / permanent

Notes:
No extra headers or identifiers: only `Content-Type: application/json` and ureq's default
user agent. Proxy handling is ureq's default (environment variables).
*/

use std::fmt;
use std::time::Duration;

/// The counting endpoint (`204` = counted).
pub const PING_URL: &str = "https://telemetry.vasyanator.com/v1/ping";

/// Time to resolve and connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound of one whole request (connect, send, answer).
const OVERALL_TIMEOUT: Duration = Duration::from_secs(10);

/// One HTTP POST of a JSON body. Blocking; called only from the telemetry worker.
pub trait Transport {
    /// POSTs `body` (a JSON document) to `url` with `Content-Type: application/json` and
    /// returns the HTTP status of the answer, whatever it is.
    ///
    /// # Errors
    /// [`TransportError`] when no HTTP answer arrived (resolve, connect, TLS, timeout, I/O).
    fn post_json(&self, url: &str, body: &str) -> Result<u16, TransportError>;
}

/// A request that got no HTTP answer. The message is the client's own error text (the URL
/// carries no query, so it holds nothing private).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    /// Human-readable cause, for the log line.
    pub message: String,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// The production transport. Holds no state: every ping gets a fresh `ureq` agent.
///
/// Why per ping: the workspace enables ureq's `cookies` feature, and an agent keeps a cookie
/// jar it replays on every later request (ureq 3.5.1 offers no switch to turn it off). A cookie
/// set by the server or a CDN in front of it would then link the pings of one process, which
/// the "no identifiers" promise forbids. Connection reuse is worthless at hourly pings anyway.
#[derive(Debug, Default)]
pub struct UreqTransport;

impl UreqTransport {
    /// The production transport (stateless).
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// A fresh agent with an empty cookie jar: 5 s resolve and connect timeouts, a 10 s overall
    /// timeout, error statuses returned as responses (so `classify` sees them), default proxy
    /// and user agent.
    fn fresh_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(OVERALL_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .new_agent()
    }
}

impl Transport for UreqTransport {
    fn post_json(&self, url: &str, body: &str) -> Result<u16, TransportError> {
        // The answer body (empty on 204) is not read: dropping the response closes the request,
        // and dropping the agent drops whatever cookie the answer set.
        Self::fresh_agent()
            .post(url)
            .content_type("application/json")
            .send(body)
            .map(|response| response.status().as_u16())
            .map_err(|err| TransportError { message: err.to_string() })
    }
}

/// What one answer means for the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingAnswer {
    /// `204`: the server counted the event; record it.
    Counted,
    /// Rate limit (`429`), service down (`503`) or an unexpected status: stop this check and
    /// try again at the next hourly check, nothing recorded.
    RetryLater,
    /// `400`, `413`, `415`: the server rejects what this client sends, so every later ping
    /// would be rejected too; stop the counter for this process.
    Permanent,
}

/// Maps an HTTP status to a [`PingAnswer`]. Only `204` counts: the server answers nothing else
/// on success, and treating an unexpected 2xx as counted could hide a contract change.
#[must_use]
pub const fn classify(status: u16) -> PingAnswer {
    match status {
        204 => PingAnswer::Counted,
        400 | 413 | 415 => PingAnswer::Permanent,
        _ => PingAnswer::RetryLater,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_the_contract() {
        assert_eq!(classify(204), PingAnswer::Counted);
        for status in [400, 413, 415] {
            assert_eq!(classify(status), PingAnswer::Permanent, "{status}");
        }
        for status in [200, 201, 301, 404, 429, 500, 502, 503] {
            assert_eq!(classify(status), PingAnswer::RetryLater, "{status}");
        }
    }

    #[test]
    fn the_endpoint_carries_no_query() {
        assert!(PING_URL.starts_with("https://"));
        assert!(!PING_URL.contains('?'));
    }
}
