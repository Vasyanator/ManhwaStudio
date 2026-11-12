/*
File: crates/ms-launcher/src/new_project/quick_download/sites/manganelo.rs

Purpose:
Chapter resolver for the manganelo mirror family, which serves interchangeable domains from one
page template, with a fallback to another mirror when one is behind a Cloudflare challenge.

Key constants:
- MIRROR_HOSTS - the family's mirrors in fallback order

Key functions:
- manganelo_plan()
- resolve_manganelo_chapter_url()
- fetch_with_mirror_fallback(), mirror_candidates()
- parse_manganelo_images()

Notes:
Hosts served: nelomanga.net, natomanga.com, manganato.gg, mangakakalot.gg and the domains two
of them redirect to, manganami.com (natomanga) and kakamanga.com (mangakakalot); each with or
without a `www.` prefix. The mirrors are switched on and off Cloudflare's JS challenge
independently, which a plain HTTP client cannot pass: a page that answers with a challenge is
requested again, same path and query, on the other mirrors (`MIRROR_HOSTS` order). Only a
challenge triggers that; any other failure is returned as is. This module supersedes the older per-host natomanga resolver: the
chapter page carries the authoritative pair `var cdns = [...]` (CDN bases) and
`var chapterImages = [...]` (paths), so banner and chrome `<img>` elements can no longer leak
into the page list and a CDN rotation is followed automatically.

The scan for the two script arrays uses the shared `find_js_array_literal` of `html.rs`; only
the marker names and the CDN join below are site-specific.
*/

use super::super::html::{collect_anchor_hrefs_containing, find_js_array_literal};
use super::super::http::{FetchedPage, HttpSession, PageFetchFailureKind, fetch_page};
use super::super::plan::{PlannedImage, QuickDownloadError, SiteDownloadPlan};
use super::super::url_util::{extract_host, normalize_network_url, path_and_query, path_contains};
use ms_log::runtime_log::{log_info, log_warn};
use serde_json::Value;

/// The family's mirrors in the order a challenged page is retried on them. The ones that
/// answered without a challenge when this list was last checked come first; a redirecting
/// mirror is listed under the domain it redirects to (`natomanga.com` -> `manganami.com`,
/// `mangakakalot.gg` -> `kakamanga.com`) plus its own name, so either spelling of the input is
/// recognized as the same mirror and skipped.
const MIRROR_HOSTS: [&str; 6] = [
    "www.manganato.gg",
    "www.kakamanga.com",
    "www.mangakakalot.gg",
    "www.nelomanga.net",
    "www.natomanga.com",
    "www.manganami.com",
];

/// Builds the download plan for a manganelo-family chapter or series URL.
///
/// A series URL is first resolved to its last `/chapter-` anchor, i.e. the earliest chapter
/// of the newest-first list the series page renders.
///
/// # Errors
/// Returns `QuickDownloadError` when a fetch fails, when a series page exposes no chapter
/// anchors, or when the chapter page carries neither of the two expected script arrays.
pub(crate) fn manganelo_plan(http: &HttpSession, url: &str) -> Result<SiteDownloadPlan, QuickDownloadError> {
    let chapter_url = resolve_manganelo_chapter_url(http, url)?;
    let page = fetch_with_mirror_fallback(http, &chapter_url)?;
    let image_urls = parse_manganelo_images(&page.body);
    if image_urls.is_empty() {
        return Err(QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.no_chapter_images_error").to_string(),
            log_message: format!(
                "manganelo chapter '{chapter_url}' yielded no images; expected inline \
                 `var cdns = [...]` and `var chapterImages = [...]` script arrays"
            ),
        });
    }
    // The mirrors gate their CDN on a same-site Referer, and every mirror uses its own
    // origin, so it is derived from the URL that actually served the chapter (after a mirror
    // fallback and redirects) rather than hard-coded.
    let referer = normalize_network_url("/", &page.final_url);
    Ok(SiteDownloadPlan {
        images: PlannedImage::from_urls(image_urls),
        referer: Some(referer),
    })
}

/// Returns `url` itself when it already points at a chapter, otherwise walks the series page
/// and returns its last chapter anchor, resolved against the mirror that served the series page.
///
/// # Errors
/// Returns `QuickDownloadError` when the series page cannot be fetched (on any mirror, for a
/// challenge) or contains no `/chapter-` anchor.
fn resolve_manganelo_chapter_url(http: &HttpSession, url: &str) -> Result<String, QuickDownloadError> {
    if path_contains(url, "/chapter-") {
        return Ok(url.to_string());
    }
    let page = fetch_with_mirror_fallback(http, url)?;
    let chapters = collect_anchor_hrefs_containing(&page.body, &page.final_url, "/chapter-");
    chapters.last().cloned().ok_or_else(|| QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.no_chapters_error").to_string(),
        log_message: format!("manganelo series '{url}' exposes no '/chapter-' anchors"),
    })
}

/// Fetches `url`; when it answers with a Cloudflare challenge, retries the same path and query
/// on each of `mirror_candidates(url)` in order and returns the first page that loads.
///
/// A mirror that fails in any way (challenge or not) is skipped and the next one is tried; the
/// failure of `url` itself other than a challenge is returned at once, untouched.
///
/// # Errors
/// Returns the non-challenge failure of `url`, or, when `url` was challenged and no mirror
/// served the page, the challenge error of `url` (its user message says so) with a log listing
/// every mirror tried and why it failed.
fn fetch_with_mirror_fallback(http: &HttpSession, url: &str) -> Result<FetchedPage, QuickDownloadError> {
    let challenge = match fetch_page(http, url, None) {
        Ok(page) => return Ok(page),
        Err(failure) => match failure.kind {
            PageFetchFailureKind::CloudflareChallenge => failure.error,
            PageFetchFailureKind::Other => return Err(failure.error),
        },
    };
    log_warn(format!(
        "[new-project] manganelo '{url}' is behind a Cloudflare challenge; trying the other mirrors"
    ));
    let mut tried = Vec::new();
    for candidate in mirror_candidates(url) {
        match fetch_page(http, &candidate, None) {
            Ok(page) => {
                log_info(format!(
                    "[new-project] manganelo '{url}' served by mirror '{}' (requested '{candidate}')",
                    page.final_url
                ));
                return Ok(page);
            }
            Err(failure) => {
                let reason = match failure.kind {
                    PageFetchFailureKind::CloudflareChallenge => "Cloudflare challenge",
                    PageFetchFailureKind::Other => "failed",
                };
                tried.push(format!("{candidate} ({reason}: {})", failure.error.log_message));
            }
        }
    }
    Err(QuickDownloadError {
        user_message: challenge.user_message,
        log_message: format!(
            "{}; no manganelo mirror served the page either, tried: [{}]",
            challenge.log_message,
            tried.join("; ")
        ),
    })
}

/// The URLs to retry a challenged manganelo URL on: the same path and query on every
/// `MIRROR_HOSTS` entry, in that order, over https, minus the mirror `url` itself is on (matched
/// by domain, so `nelomanga.net`, `www.nelomanga.net` and any other subdomain of it count as
/// that mirror). An unparsable `url` yields no candidates.
fn mirror_candidates(url: &str) -> Vec<String> {
    let Some(host) = extract_host(url) else {
        return Vec::new();
    };
    let tail = path_and_query(url);
    MIRROR_HOSTS
        .iter()
        .filter(|mirror| {
            let domain = mirror.strip_prefix("www.").unwrap_or(mirror);
            host != domain && !host.ends_with(&format!(".{domain}"))
        })
        .map(|mirror| format!("https://{mirror}{tail}"))
        .collect()
}

/// Reads the ordered page URLs out of a manganelo chapter page.
///
/// Joins the first entry of the `var cdns` array to every entry of the `var chapterImages`
/// array, in array order. Returns an empty vector when either array is missing, is not valid
/// JSON, or holds no usable entry — the caller turns that into the user-facing error.
fn parse_manganelo_images(html: &str) -> Vec<String> {
    let Some(cdn_literal) = find_js_array_literal(html, "var cdns") else {
        return Vec::new();
    };
    let Ok(cdns) = serde_json::from_str::<Value>(cdn_literal) else {
        return Vec::new();
    };
    let Some(cdn) = cdns
        .as_array()
        .and_then(|entries| entries.first())
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    let Some(images_literal) = find_js_array_literal(html, "var chapterImages") else {
        return Vec::new();
    };
    let Ok(images) = serde_json::from_str::<Value>(images_literal) else {
        return Vec::new();
    };
    let Some(images) = images.as_array() else {
        return Vec::new();
    };
    images
        .iter()
        .filter_map(Value::as_str)
        .map(|path| join_cdn_path(cdn, path))
        .collect()
}

/// Joins a CDN base to a page path with exactly one separating slash, whichever side already
/// carries one.
fn join_cdn_path(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-written stand-in for a chapter page: two CDN bases, three paths in a deliberately
    /// unsorted order.
    const CHAPTER_HTML: &str = r#"<html><body>
<div class="reader"><img src="https://www.natomanga.com/logo.png"></div>
<script>
    var comic_id = 42;
    var cdns = ["https://cdn1.example.net","https://cdn2.example.net"];
    var chapterImages = ["images/ch1/03.jpg","images/ch1/01.jpg","images/ch1/02.jpg"];
</script>
</body></html>"#;

    #[test]
    fn mirror_candidates_keep_the_order_skip_the_origin_and_keep_path_and_query() {
        assert_eq!(
            mirror_candidates("https://www.nelomanga.net/manga/genius-archers-streaming/chapter-116?page=2#x"),
            vec![
                "https://www.manganato.gg/manga/genius-archers-streaming/chapter-116?page=2".to_string(),
                "https://www.kakamanga.com/manga/genius-archers-streaming/chapter-116?page=2".to_string(),
                "https://www.mangakakalot.gg/manga/genius-archers-streaming/chapter-116?page=2".to_string(),
                "https://www.natomanga.com/manga/genius-archers-streaming/chapter-116?page=2".to_string(),
                "https://www.manganami.com/manga/genius-archers-streaming/chapter-116?page=2".to_string(),
            ]
        );
    }

    #[test]
    fn mirror_candidates_match_the_origin_with_or_without_www() {
        let bare = mirror_candidates("https://manganato.gg/manga/x/chapter-1");
        assert_eq!(bare.len(), MIRROR_HOSTS.len() - 1);
        assert!(bare.iter().all(|candidate| !candidate.contains("manganato.gg")), "{bare:?}");
        assert_eq!(bare.first().map(String::as_str), Some("https://www.kakamanga.com/manga/x/chapter-1"));
        let other_subdomain = mirror_candidates("http://m.kakamanga.com/manga/x");
        assert!(other_subdomain.iter().all(|candidate| !candidate.contains("kakamanga.com")), "{other_subdomain:?}");
        assert_eq!(other_subdomain.len(), MIRROR_HOSTS.len() - 1);
        assert!(mirror_candidates("not a url").is_empty());
    }

    #[test]
    fn parses_images_joining_first_cdn_and_keeping_order() {
        assert_eq!(
            parse_manganelo_images(CHAPTER_HTML),
            vec![
                "https://cdn1.example.net/images/ch1/03.jpg".to_string(),
                "https://cdn1.example.net/images/ch1/01.jpg".to_string(),
                "https://cdn1.example.net/images/ch1/02.jpg".to_string(),
            ]
        );
    }

    #[test]
    fn cdn_join_never_doubles_or_drops_the_slash() {
        let html = r#"<script>
            var cdns = ["https://cdn.example.net/"];
            var chapterImages = ["/a.jpg","b.jpg"];
        </script>"#;
        assert_eq!(
            parse_manganelo_images(html),
            vec![
                "https://cdn.example.net/a.jpg".to_string(),
                "https://cdn.example.net/b.jpg".to_string(),
            ]
        );
    }

    #[test]
    fn missing_chapter_images_array_yields_nothing() {
        let html = r#"<script>var cdns = ["https://cdn.example.net"];</script>"#;
        assert!(parse_manganelo_images(html).is_empty());
    }

    #[test]
    fn missing_cdns_array_yields_nothing() {
        let html = r#"<script>var chapterImages = ["a.jpg"];</script>"#;
        assert!(parse_manganelo_images(html).is_empty());
    }

    #[test]
    fn empty_chapter_images_array_yields_nothing() {
        let html = r#"<script>
            var cdns = ["https://cdn.example.net"];
            var chapterImages = [];
        </script>"#;
        assert!(parse_manganelo_images(html).is_empty());
    }

    #[test]
    fn a_distant_array_is_not_mistaken_for_the_marked_one() {
        // `var cdns` exists but holds no array, so the later unrelated array must be ignored
        // instead of being adopted as the CDN list.
        let html = r#"<script>
            var cdns = null;
            var unrelated = ["https://ads.example.net"];
            var chapterImages = ["a.jpg"];
        </script>"#;
        assert!(parse_manganelo_images(html).is_empty());
    }

    #[test]
    fn bracket_inside_a_quoted_path_does_not_end_the_array() {
        let html = r#"<script>
            var cdns = ["https://cdn.example.net"];
            var chapterImages = ["a]b.jpg","c.jpg"];
        </script>"#;
        assert_eq!(
            parse_manganelo_images(html),
            vec![
                "https://cdn.example.net/a]b.jpg".to_string(),
                "https://cdn.example.net/c.jpg".to_string(),
            ]
        );
    }
}
