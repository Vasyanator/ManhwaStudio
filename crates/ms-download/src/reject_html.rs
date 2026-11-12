/*
File: crates/ms-download/src/reject_html.rs

Purpose:
`RejectHtml`, a `RangeFetcher` adapter for sources that answer a binary download with an HTML
page and HTTP 200 (a quota notice, a virus-scan or login interstitial): such a body is never
the requested file, and without this check it would be staged as if it were.

Notes:
- The refusal is `FetchError::Permanent`: `ResumableFetch` then stops without a retry and
  without creating or touching the `.part`, because `attempt` opens the staging file only after
  the fetcher answered.
- Knows nothing about any particular host; the consumer decides which sources need it.
*/

use crate::resumable::{AbortHandle, FetchError, FetchResponse, RangeFetcher};

/// Wraps a [`RangeFetcher`] and refuses a `text/html` answer of the inner fetcher with
/// [`FetchError::Permanent`] (`status: None`: the answer itself was a success). Any other
/// `Content-Type`, and a response without one, passes through unchanged.
#[derive(Clone, Copy)]
pub struct RejectHtml<'a>(pub &'a dyn RangeFetcher);

impl RangeFetcher for RejectHtml<'_> {
    fn fetch(&self, url: &str, offset: u64) -> Result<FetchResponse, FetchError> {
        let response = self.0.fetch(url, offset)?;
        match response.content_type.as_deref() {
            Some(content_type) if is_html(content_type) => {
                Err(FetchError::Permanent { detail: format!("the server answered with an HTML page ('{content_type}') instead of the file"), status: None })
            }
            _ => Ok(response),
        }
    }

    fn abort_handle(&self) -> Option<AbortHandle> {
        self.0.abort_handle()
    }
}

/// Whether a `Content-Type` value names HTML: the media type before any `;` parameter,
/// compared without case (RFC 9110 §8.3.1).
fn is_html(content_type: &str) -> bool {
    content_type.split(';').next().is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("text/html"))
}

#[cfg(test)]
mod tests;
