/*
File: crates/ms-download/src/reject_html/tests.rs

Purpose:
Unit tests of `RejectHtml`: an HTML answer stops the engine at once (permanent, no retry,
nothing staged, an existing `.part` untouched), a binary answer and a response without a
`Content-Type` pass through, and the media-type comparison.
*/

use std::sync::atomic::AtomicBool;

use super::*;
use crate::resumable::{PartRequest, ResumableFetch, StreamError};
use crate::test_fs::{SleepLog, content, len_u64, policy, read, temp_root, write};
use crate::test_support::ScriptedFetcher;

/// Runs `fetch_part` through `RejectHtml` over `inner` without a pinned size.
fn fetch(inner: &ScriptedFetcher, sleeps: &SleepLog<'_>, part: &std::path::Path, offset: u64) -> Result<u64, StreamError> {
    let cancel = AtomicBool::new(false);
    let sleep = |slice| sleeps.sleep(slice);
    let retry = policy(&sleep);
    let adapter = RejectHtml(inner);
    let engine = ResumableFetch { fetcher: &adapter, retry: &retry, cancel: &cancel, log_tag: "[test]", log_context: "id=test" };
    let request = PartRequest { url: "https://example.test/file", part, offset, expected_size: None };
    engine.fetch_part(&request, None, &mut |_| {})
}

#[test]
fn an_html_answer_is_permanent_and_stages_nothing() {
    let root = temp_root("ms-download-html-");
    let part = root.path().join("w.part");
    let fetcher = ScriptedFetcher::new(b"<html>quota exceeded</html>", &[]).with_content_type("text/html; charset=utf-8");
    let sleeps = SleepLog::new(None);
    let result = fetch(&fetcher, &sleeps, &part, 0);
    assert!(matches!(&result, Err(StreamError::Http { detail, status: None }) if detail.contains("HTML")), "{result:?}");
    assert!(!part.exists(), "an HTML body must never reach the staging file");
    assert_eq!(fetcher.offsets(), vec![0], "a permanent refusal is not retried");
    assert_eq!(sleeps.count(), 0);
}

#[test]
fn an_html_answer_to_a_resume_keeps_the_staged_prefix() {
    let root = temp_root("ms-download-html-");
    let part = root.path().join("w.part");
    let staged = content(1_000, 1);
    write(&part, &staged);
    let fetcher = ScriptedFetcher::new(&content(5_000, 1), &[]).with_content_type("TEXT/HTML");
    let result = fetch(&fetcher, &SleepLog::new(None), &part, len_u64(&staged));
    assert!(matches!(result, Err(StreamError::Http { status: None, .. })), "{result:?}");
    assert_eq!(read(&part), staged);
}

#[test]
fn a_binary_answer_passes_through() {
    let root = temp_root("ms-download-html-");
    let part = root.path().join("w.part");
    let body = content(4_000, 2);
    let fetcher = ScriptedFetcher::new(&body, &[]).with_content_type("application/octet-stream");
    let result = fetch(&fetcher, &SleepLog::new(None), &part, 0);
    assert_eq!(result.ok(), Some(len_u64(&body)));
    assert_eq!(read(&part), body);
}

#[test]
fn a_response_without_a_content_type_passes_through() {
    let root = temp_root("ms-download-html-");
    let part = root.path().join("w.part");
    let body = content(100, 3);
    let result = fetch(&ScriptedFetcher::new(&body, &[]), &SleepLog::new(None), &part, 0);
    assert_eq!(result.ok(), Some(len_u64(&body)));
}

#[test]
fn only_the_media_type_decides() {
    for html in ["text/html", "text/html;charset=UTF-8", " Text/HTML ; charset=utf-8"] {
        assert!(is_html(html), "{html}");
    }
    for other in ["application/octet-stream", "text/plain", "application/xhtml+xml", "application/x-html-archive; name=text/html", ""] {
        assert!(!is_html(other), "{other}");
    }
}
