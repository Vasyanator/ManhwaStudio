/*
File: crates/ms-launcher/src/new_project/quick_download/sites/nhentai.rs

Purpose:
Gallery resolver for nhentai.net (adult site).

Key functions:
- nhentai_plan() - the I/O half: gallery id, the two v2 API requests
- nhentai_gallery_id() - pure: gallery id out of a gallery or page URL
- parse_nhentai_page_paths() - pure: gallery JSON -> full-size page paths in reading order
- parse_nhentai_image_servers() - pure: CDN JSON -> image server origins
- nhentai_planned_images() - pure: paths x servers -> pages with rotated primaries

Notes:
Hosts served: nhentai.net (with or without a `www.` prefix). A gallery lives at `/g/{id}/`
and each of its pages at `/g/{id}/{page}/`; both download the WHOLE gallery. The old
`/api/gallery/{id}` endpoint answers 403 ("Use new API"), so this uses the public v2 API
(anonymous, rate-limited per IP; one plan costs two requests):
- `GET /api/v2/galleries/{id}`: `pages[]` with `number` and `path` (the full-size image,
  relative to an image server); `thumbnail` is the small preview and is never used;
- `GET /api/v2/cdn`: `image_servers`, the origins serving those paths.
Every image server serves the same bytes, so a page's primary URL is on one server and its
fallbacks are the others; the primary rotates with the page index to spread the load. The
gallery JSON is checked strictly: page numbers must be exactly 1..=N and match `num_pages`,
so a partial or reordered answer is an error rather than a silently incomplete download. No
`Referer` is needed for the images.
*/

use super::super::http::{HttpSession, fetch_json_value};
use super::super::plan::{PlannedImage, QuickDownloadError, SiteDownloadPlan};
use super::super::url_util::path_segments;
use serde_json::Value;

/// Root of nhentai's public v2 API.
const NHENTAI_API_ROOT: &str = "https://nhentai.net/api/v2";

/// Builds the download plan for a nhentai.net gallery or gallery-page URL: every page of the
/// gallery, full size, in reading order.
///
/// # Errors
/// Returns `QuickDownloadError` when the URL is not a gallery or page URL, when either API
/// request fails (an unknown gallery answers 404), or when an API answer does not have the
/// expected shape (see `parse_nhentai_page_paths`, `parse_nhentai_image_servers`).
pub(crate) fn nhentai_plan(http: &HttpSession, url: &str) -> Result<SiteDownloadPlan, QuickDownloadError> {
    let gallery_id = nhentai_gallery_id(url).ok_or_else(|| QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.invalid_url_error").to_string(),
        log_message: format!(
            "nhentai url '{url}' is not a gallery url; expected https://nhentai.net/g/<id>/ \
             or https://nhentai.net/g/<id>/<page>/"
        ),
    })?;
    let gallery_url = format!("{NHENTAI_API_ROOT}/galleries/{gallery_id}");
    let gallery = fetch_json_value(http, &gallery_url, None)?;
    let paths = parse_nhentai_page_paths(&gallery_url, &gallery)?;
    let cdn_url = format!("{NHENTAI_API_ROOT}/cdn");
    let cdn = fetch_json_value(http, &cdn_url, None)?;
    let servers = parse_nhentai_image_servers(&cdn_url, &cdn)?;
    Ok(SiteDownloadPlan {
        images: nhentai_planned_images(&servers, &paths),
        referer: None,
    })
}

/// Extracts the numeric gallery id from `/g/{id}/` or `/g/{id}/{page}/` (query and fragment
/// ignored). Returns `None` for any other path shape or a non-numeric id or page.
fn nhentai_gallery_id(url: &str) -> Option<String> {
    let without_fragment = url.split_once('#').map_or(url, |(before, _)| before);
    let segments = path_segments(without_fragment);
    match segments.as_slice() {
        [g, id] if g == "g" && is_ascii_number(id) => Some(id.clone()),
        [g, id, page] if g == "g" && is_ascii_number(id) && is_ascii_number(page) => Some(id.clone()),
        _ => None,
    }
}

/// `true` for a non-empty run of ASCII digits.
fn is_ascii_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Reads the full-size page paths of a `galleries/{id}` answer, sorted by page `number`.
///
/// Each entry's `path` (never its `thumbnail`) must be a relative path without a scheme, a
/// leading slash, a query, a fragment, a backslash or a `..` segment. The sorted numbers must
/// be exactly 1..=N and N must equal `num_pages`. `api_url` only names the source in log
/// messages.
///
/// # Errors
/// `no_chapter_images_error` when `pages` is empty; `unexpected_json_error` when `pages` or
/// `num_pages` is missing, an entry lacks `number`/`path`, a path is not relative, the numbers
/// are not 1..=N, or their count differs from `num_pages`.
fn parse_nhentai_page_paths(api_url: &str, json: &Value) -> Result<Vec<String>, QuickDownloadError> {
    let pages = json
        .get("pages")
        .and_then(Value::as_array)
        .ok_or_else(|| unexpected_json(format!("nhentai gallery '{api_url}' has no pages array")))?;
    if pages.is_empty() {
        return Err(QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.no_chapter_images_error").to_string(),
            log_message: format!("nhentai gallery '{api_url}' has an empty pages array"),
        });
    }
    let mut entries = Vec::with_capacity(pages.len());
    for (index, page) in pages.iter().enumerate() {
        let number = page.get("number").and_then(Value::as_u64);
        let path = page.get("path").and_then(Value::as_str);
        let (Some(number), Some(path)) = (number, path) else {
            return Err(unexpected_json(format!(
                "nhentai gallery '{api_url}' pages[{index}] lacks a numeric number or a string path: {page}"
            )));
        };
        if !is_safe_relative_path(path) {
            return Err(unexpected_json(format!(
                "nhentai gallery '{api_url}' pages[{index}] path '{path}' is not a relative image path"
            )));
        }
        entries.push((number, path));
    }
    entries.sort_by_key(|(number, _)| *number);
    for ((number, _), expected) in entries.iter().zip(1_u64..) {
        if *number != expected {
            return Err(unexpected_json(format!(
                "nhentai gallery '{api_url}' page numbers are not 1..={}: found {number} where {expected} was expected",
                entries.len()
            )));
        }
    }
    let num_pages = json.get("num_pages").and_then(Value::as_u64).ok_or_else(|| {
        unexpected_json(format!("nhentai gallery '{api_url}' has no numeric num_pages"))
    })?;
    if usize::try_from(num_pages).ok() != Some(entries.len()) {
        return Err(unexpected_json(format!(
            "nhentai gallery '{api_url}' num_pages is {num_pages} but pages lists {}",
            entries.len()
        )));
    }
    Ok(entries.into_iter().map(|(_, path)| path.to_string()).collect())
}

/// `true` when `path` can be appended to an image server origin without leaving it: non-empty,
/// no scheme, no leading slash, no query/fragment/backslash, no empty or `.`/`..` segment.
fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains("://")
        && !path.contains(['?', '#', '\\'])
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Reads the image server origins of a `cdn` answer, in the order given, each without a
/// trailing slash.
///
/// Every entry must be an `https://` origin with a host and nothing after it. `api_url` only
/// names the source in log messages.
///
/// # Errors
/// `unexpected_json_error` when `image_servers` is missing, empty, or holds an entry that is
/// not such an origin.
fn parse_nhentai_image_servers(api_url: &str, json: &Value) -> Result<Vec<String>, QuickDownloadError> {
    let servers = json
        .get("image_servers")
        .and_then(Value::as_array)
        .ok_or_else(|| unexpected_json(format!("nhentai cdn '{api_url}' has no image_servers array")))?;
    let mut origins = Vec::with_capacity(servers.len());
    for server in servers {
        let origin = server.as_str().map(|text| text.trim_end_matches('/'));
        let host = origin.and_then(|text| text.strip_prefix("https://"));
        match (origin, host) {
            (Some(origin), Some(host)) if !host.is_empty() && !host.contains(['/', '?', '#', '\\']) => {
                origins.push(origin.to_string());
            }
            _ => {
                return Err(unexpected_json(format!(
                    "nhentai cdn '{api_url}' image_servers entry {server} is not an https origin"
                )));
            }
        }
    }
    if origins.is_empty() {
        return Err(unexpected_json(format!("nhentai cdn '{api_url}' lists no image servers")));
    }
    Ok(origins)
}

/// Turns page paths into pages on the image servers: page `i` has its primary URL on server
/// `i mod n` and the other servers, in list order after it, as fallbacks.
///
/// `servers` must be non-empty (guaranteed by `parse_nhentai_image_servers`); with an empty
/// slice no page is produced.
fn nhentai_planned_images(servers: &[String], paths: &[String]) -> Vec<PlannedImage> {
    let server_count = servers.len();
    paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            let mut urls = servers
                .iter()
                .cycle()
                .skip(index % server_count.max(1))
                .take(server_count)
                .map(|server| format!("{server}/{path}"));
            let url = urls.next()?;
            Some(PlannedImage {
                url,
                fallbacks: urls.collect(),
                sha256: None,
            })
        })
        .collect()
}

/// A `unexpected_json_error` failure with `log_message` as its technical detail.
fn unexpected_json(log_message: String) -> QuickDownloadError {
    QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.unexpected_json_error").to_string(),
        log_message,
    }
}

#[cfg(test)]
mod tests {
    use super::{nhentai_gallery_id, nhentai_planned_images, parse_nhentai_image_servers, parse_nhentai_page_paths};
    use serde_json::json;

    const API_URL: &str = "https://nhentai.net/api/v2/galleries/705924";
    const CDN_URL: &str = "https://nhentai.net/api/v2/cdn";

    /// Trimmed from a real `galleries/{id}` answer, pages deliberately out of order.
    fn gallery_json() -> serde_json::Value {
        json!({
            "id": 705924,
            "media_id": "4403473",
            "num_pages": 3,
            "pages": [
                {"number": 2, "path": "galleries/4403473/2.jpg", "width": 1280, "height": 1663, "thumbnail": "galleries/4403473/2t.webp"},
                {"number": 1, "path": "galleries/4403473/1.webp", "width": 1280, "height": 1663, "thumbnail": "galleries/4403473/1t.webp"},
                {"number": 3, "path": "galleries/4403473/3.png", "width": 1280, "height": 1663, "thumbnail": "galleries/4403473/3t.webp"},
            ]
        })
    }

    #[test]
    fn gallery_id_comes_from_gallery_and_page_urls() {
        assert_eq!(nhentai_gallery_id("https://nhentai.net/g/705924/"), Some("705924".to_string()));
        assert_eq!(nhentai_gallery_id("https://nhentai.net/g/705924"), Some("705924".to_string()));
        assert_eq!(nhentai_gallery_id("https://www.nhentai.net/g/705924/3/"), Some("705924".to_string()));
        assert_eq!(nhentai_gallery_id("https://nhentai.net/g/705924/3/#top"), Some("705924".to_string()));
        assert_eq!(nhentai_gallery_id("https://nhentai.net/g/705924/?ref=x"), Some("705924".to_string()));
    }

    #[test]
    fn other_url_shapes_have_no_gallery_id() {
        for url in [
            "https://nhentai.net/",
            "https://nhentai.net/g/",
            "https://nhentai.net/g/abc/",
            "https://nhentai.net/g/705924/x/",
            "https://nhentai.net/g/705924/3/4/",
            "https://nhentai.net/tag/sole-female/",
            "https://nhentai.net/search/?q=705924",
        ] {
            assert_eq!(nhentai_gallery_id(url), None, "{url}");
        }
    }

    #[test]
    fn page_paths_are_full_size_and_sorted_by_number() {
        let paths = parse_nhentai_page_paths(API_URL, &gallery_json()).expect("valid gallery");
        assert_eq!(
            paths,
            ["galleries/4403473/1.webp", "galleries/4403473/2.jpg", "galleries/4403473/3.png"]
        );
        assert!(paths.iter().all(|path| !path.contains("t.")));
    }

    #[test]
    fn empty_pages_is_no_images() {
        let json = json!({"num_pages": 0, "pages": []});
        let err = parse_nhentai_page_paths(API_URL, &json).expect_err("empty gallery");
        assert!(err.log_message.contains("empty pages"), "{}", err.log_message);
    }

    #[test]
    fn malformed_gallery_json_is_an_error_naming_the_problem() {
        let cases = [
            (json!({"num_pages": 1}), "no pages array"),
            (json!({"num_pages": 1, "pages": [{"path": "galleries/1/1.jpg"}]}), "pages[0]"),
            (json!({"num_pages": 1, "pages": [{"number": 1}]}), "pages[0]"),
            (json!({"num_pages": 1, "pages": [{"number": 1, "path": "https://evil/1.jpg"}]}), "not a relative"),
            (json!({"num_pages": 1, "pages": [{"number": 1, "path": "/galleries/1/1.jpg"}]}), "not a relative"),
            (json!({"num_pages": 1, "pages": [{"number": 1, "path": "galleries/../1.jpg"}]}), "not a relative"),
            (json!({"num_pages": 1, "pages": [{"number": 1, "path": "galleries/1/1.jpg?x"}]}), "not a relative"),
            (json!({"num_pages": 2, "pages": [{"number": 1, "path": "a/1.jpg"}, {"number": 3, "path": "a/3.jpg"}]}), "not 1..=2"),
            (json!({"num_pages": 2, "pages": [{"number": 1, "path": "a/1.jpg"}, {"number": 1, "path": "a/1b.jpg"}]}), "not 1..=2"),
            (json!({"num_pages": 3, "pages": [{"number": 1, "path": "a/1.jpg"}]}), "num_pages is 3"),
            (json!({"pages": [{"number": 1, "path": "a/1.jpg"}]}), "num_pages"),
        ];
        for (json, expected) in cases {
            let Err(err) = parse_nhentai_page_paths(API_URL, &json) else {
                panic!("expected an error for {json}");
            };
            assert!(err.log_message.contains(expected), "{expected}: {}", err.log_message);
            assert!(err.log_message.contains(API_URL), "{}", err.log_message);
        }
    }

    #[test]
    fn image_servers_are_read_in_order_without_trailing_slash() {
        let json = json!({
            "image_servers": ["https://i1.nhentai.net", "https://i2.nhentai.net/"],
            "thumb_servers": ["https://t1.nhentai.net"],
        });
        assert_eq!(
            parse_nhentai_image_servers(CDN_URL, &json).expect("valid cdn"),
            ["https://i1.nhentai.net", "https://i2.nhentai.net"]
        );
    }

    #[test]
    fn bad_cdn_json_is_an_error() {
        for json in [
            json!({}),
            json!({"image_servers": []}),
            json!({"image_servers": [1]}),
            json!({"image_servers": ["http://i1.nhentai.net"]}),
            json!({"image_servers": ["https://"]}),
            json!({"image_servers": ["https://i1.nhentai.net/sub"]}),
        ] {
            let Err(err) = parse_nhentai_image_servers(CDN_URL, &json) else {
                panic!("expected an error for {json}");
            };
            assert!(err.log_message.contains(CDN_URL), "{}", err.log_message);
        }
    }

    #[test]
    fn planned_images_rotate_the_primary_server_and_fall_back_to_the_rest() {
        let servers = ["https://i1.x", "https://i2.x", "https://i3.x"].map(String::from);
        let paths = ["g/1.jpg", "g/2.jpg", "g/3.jpg", "g/4.jpg"].map(String::from);
        let images = nhentai_planned_images(&servers, &paths);
        assert_eq!(images.len(), 4);
        assert_eq!(images[0].url, "https://i1.x/g/1.jpg");
        assert_eq!(images[0].fallbacks, ["https://i2.x/g/1.jpg", "https://i3.x/g/1.jpg"]);
        assert_eq!(images[1].url, "https://i2.x/g/2.jpg");
        assert_eq!(images[1].fallbacks, ["https://i3.x/g/2.jpg", "https://i1.x/g/2.jpg"]);
        assert_eq!(images[2].url, "https://i3.x/g/3.jpg");
        assert_eq!(images[3].url, "https://i1.x/g/4.jpg");
        assert!(images.iter().all(|image| image.sha256.is_none()));
    }

    #[test]
    fn single_server_has_no_fallbacks_and_no_server_has_no_pages() {
        let paths = ["g/1.jpg".to_string(), "g/2.jpg".to_string()];
        let images = nhentai_planned_images(&["https://i1.x".to_string()], &paths);
        assert_eq!(images.len(), 2);
        assert!(images.iter().all(|image| image.fallbacks.is_empty()));
        assert!(nhentai_planned_images(&[], &paths).is_empty());
    }
}
