/*
File: crates/ms-launcher/src/new_project/quick_download/sites/hentaiera.rs

Purpose:
Gallery resolver for hentaiera.com (adult site).

Key functions:
- hentaiera_plan() - the I/O half: gallery id, one gallery-page request
- hentaiera_gallery_id() - pure: gallery id out of a gallery or view URL
- parse_hentaiera_images() - pure: gallery HTML -> full-size page URLs in reading order

Notes:
Hosts served: hentaiera.com (with or without a `www.` prefix). The site has no data API; it
is the imhentai/hentaifox template. A gallery lives at `/gallery/{id}/` and each page viewer
at `/view/{id}/{page}/`; both download the WHOLE gallery from ONE request to the gallery page,
which carries:
- hidden inputs `load_server`, `load_dir`, `load_id`, `load_pages`;
- an inline `var g_th = $.parseJSON('{"1":"w,1280,1816",...}')`: per 1-based page number,
  `<extension code>,<width>,<height>`.
The full-size image is `https://m{load_server}.hentaiera.com/{load_dir}/{load_id}/{n}.{ext}`
(`{n}t.jpg` there is the thumbnail and is never used). Only that server number serves the
gallery, so pages have no fallbacks. Extension codes are j/p/b/g/w; an unknown code is an
error, never a guess. An unknown gallery id redirects elsewhere, which shows up as a page
lacking these markers. No `Referer` is needed for the images.
*/

use super::super::html::{extract_html_tags, find_js_string_literal, get_html_attr};
use super::super::http::{HttpSession, fetch_text};
use super::super::plan::{PlannedImage, QuickDownloadError, SiteDownloadPlan};
use super::super::url_util::path_segments;
use serde_json::Value;

/// Site root; every accepted URL is normalized to `{root}/gallery/{id}/` before the fetch.
const HENTAIERA_ROOT: &str = "https://hentaiera.com";
/// Marker of the inline page table: the scanner reads the string literal right after it.
const PAGE_TABLE_MARKER: &str = "g_th = $.parseJSON(";

/// Builds the download plan for a hentaiera.com gallery or view URL: every page of the
/// gallery, full size, in reading order.
///
/// # Errors
/// Returns `QuickDownloadError` when the URL is not a gallery or view URL, when the gallery
/// page fetch fails, or when the page lacks or garbles its markers (see
/// `parse_hentaiera_images`).
pub(crate) fn hentaiera_plan(http: &HttpSession, url: &str) -> Result<SiteDownloadPlan, QuickDownloadError> {
    let gallery_id = hentaiera_gallery_id(url).ok_or_else(|| QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.invalid_url_error").to_string(),
        log_message: format!(
            "hentaiera url '{url}' is not a gallery url; expected https://hentaiera.com/gallery/<id>/ \
             or https://hentaiera.com/view/<id>/<page>/"
        ),
    })?;
    let gallery_url = format!("{HENTAIERA_ROOT}/gallery/{gallery_id}/");
    let html = fetch_text(http, &gallery_url, None)?;
    let image_urls = parse_hentaiera_images(&gallery_url, &html)?;
    Ok(SiteDownloadPlan {
        images: PlannedImage::from_urls(image_urls),
        referer: None,
    })
}

/// Extracts the numeric gallery id from `/gallery/{id}/` or `/view/{id}/{page}/` (query and
/// fragment ignored). Returns `None` for any other path shape or a non-numeric id or page.
fn hentaiera_gallery_id(url: &str) -> Option<String> {
    let without_fragment = url.split_once('#').map_or(url, |(before, _)| before);
    let segments = path_segments(without_fragment);
    match segments.as_slice() {
        [kind, id] if kind == "gallery" && is_ascii_number(id) => Some(id.clone()),
        [kind, id, page] if kind == "view" && is_ascii_number(id) && is_ascii_number(page) => Some(id.clone()),
        _ => None,
    }
}

/// `true` for a non-empty run of ASCII digits.
fn is_ascii_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `true` for a non-empty run of ASCII letters and digits.
fn is_ascii_alphanumeric_word(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// Reads the full-size page URLs of a gallery page, pages 1..=`load_pages` in order.
///
/// `load_server` must be digits, `load_dir` / `load_id` ASCII letters and digits, and the
/// `g_th` table must hold exactly the keys 1..=`load_pages`, each starting with a known
/// extension code. `page_url` only names the source in log messages.
///
/// # Errors
/// `no_chapter_images_error` when a hidden input or the `g_th` table is missing, an input
/// value is malformed, `load_pages` is 0, or the table's keys or codes do not match;
/// `unexpected_json_error` when the `g_th` literal is not a JSON object.
fn parse_hentaiera_images(page_url: &str, html: &str) -> Result<Vec<String>, QuickDownloadError> {
    let tags = extract_html_tags(html);
    let hidden_input = |id: &str| -> Result<&str, QuickDownloadError> {
        tags.iter()
            .filter(|tag| !tag.is_end && tag.name.eq_ignore_ascii_case("input"))
            .find(|tag| get_html_attr(tag.attrs, "id") == Some(id))
            .and_then(|tag| get_html_attr(tag.attrs, "value"))
            .ok_or_else(|| no_images(format!("hentaiera page '{page_url}' has no hidden input id=\"{id}\" with a value")))
    };
    let server = hidden_input("load_server")?;
    let dir = hidden_input("load_dir")?;
    let gallery_key = hidden_input("load_id")?;
    let pages = hidden_input("load_pages")?;
    if !is_ascii_number(server) || !is_ascii_alphanumeric_word(dir) || !is_ascii_alphanumeric_word(gallery_key) {
        return Err(no_images(format!(
            "hentaiera page '{page_url}' has malformed load values: server='{server}' dir='{dir}' id='{gallery_key}'"
        )));
    }
    let page_count = pages
        .parse::<usize>()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| no_images(format!("hentaiera page '{page_url}' load_pages '{pages}' is not a positive number")))?;

    let literal = find_js_string_literal(html, PAGE_TABLE_MARKER)
        .ok_or_else(|| no_images(format!("hentaiera page '{page_url}' has no `{PAGE_TABLE_MARKER}'...')` page table")))?;
    let table = serde_json::from_str::<Value>(literal)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| QuickDownloadError {
            user_message: t!("launcher.new_project.quick_dl.unexpected_json_error").to_string(),
            log_message: format!("hentaiera page '{page_url}' g_th is not a JSON object: {literal}"),
        })?;
    if table.len() != page_count {
        return Err(no_images(format!(
            "hentaiera page '{page_url}' g_th has {} entries but load_pages is {page_count}",
            table.len()
        )));
    }

    (1..=page_count)
        .map(|number| {
            let entry = table
                .get(&number.to_string())
                .and_then(Value::as_str)
                .ok_or_else(|| no_images(format!("hentaiera page '{page_url}' g_th has no string entry for page {number}")))?;
            let code = entry.split(',').next().unwrap_or_default();
            let extension = extension_for_code(code).ok_or_else(|| {
                no_images(format!("hentaiera page '{page_url}' g_th page {number} has unknown extension code '{code}' in '{entry}'"))
            })?;
            Ok(format!("https://m{server}.hentaiera.com/{dir}/{gallery_key}/{number}.{extension}"))
        })
        .collect()
}

/// File extension of a `g_th` extension code; `None` for a code the template does not define.
fn extension_for_code(code: &str) -> Option<&'static str> {
    match code {
        "j" => Some("jpg"),
        "p" => Some("png"),
        "b" => Some("bmp"),
        "g" => Some("gif"),
        "w" => Some("webp"),
        _ => None,
    }
}

/// A `no_chapter_images_error` failure with `log_message` as its technical detail.
fn no_images(log_message: String) -> QuickDownloadError {
    QuickDownloadError {
        user_message: t!("launcher.new_project.quick_dl.no_chapter_images_error").to_string(),
        log_message,
    }
}

#[cfg(test)]
mod tests {
    use super::{hentaiera_gallery_id, parse_hentaiera_images};

    const PAGE_URL: &str = "https://hentaiera.com/gallery/1234/";

    /// Trimmed from a real gallery page: the four hidden inputs among others, thumbnails that
    /// must not be picked up, and the `g_th` page table (one entry per extension code).
    fn gallery_html(pages: &str, table: &str) -> String {
        format!(
            r#"<html><body>
<input type="hidden" name="csrf" id="csrf" value="tok" />
<input type="hidden" name="load_server" id="load_server" value="11" />
<input type="hidden" name="load_dir" id="load_dir" value="034" />
<input type="hidden" name="load_id" id="load_id" value="esxam24hvb" />
<input type="hidden" name="load_pages" id="load_pages" value="{pages}" />
<div class="gthumb"><img data-src="https://m11.hentaiera.com/034/esxam24hvb/1t.jpg" /></div>
<script>
var g_th = $.parseJSON('{table}');
</script>
</body></html>"#
        )
    }

    #[test]
    fn gallery_id_comes_from_gallery_and_view_urls() {
        assert_eq!(hentaiera_gallery_id("https://hentaiera.com/gallery/1234/"), Some("1234".to_string()));
        assert_eq!(hentaiera_gallery_id("https://hentaiera.com/gallery/1234"), Some("1234".to_string()));
        assert_eq!(hentaiera_gallery_id("https://www.hentaiera.com/view/1234/7/"), Some("1234".to_string()));
        assert_eq!(hentaiera_gallery_id("https://hentaiera.com/view/1234/7/#x"), Some("1234".to_string()));
    }

    #[test]
    fn other_url_shapes_have_no_gallery_id() {
        for url in [
            "https://hentaiera.com/",
            "https://hentaiera.com/gallery/",
            "https://hentaiera.com/gallery/abc/",
            "https://hentaiera.com/gallery/1234/2/",
            "https://hentaiera.com/view/1234/",
            "https://hentaiera.com/view/1234/x/",
            "https://hentaiera.com/tag/full-color/",
        ] {
            assert_eq!(hentaiera_gallery_id(url), None, "{url}");
        }
    }

    #[test]
    fn builds_full_size_urls_in_page_order_from_every_extension_code() {
        let html = gallery_html(
            "5",
            r#"{"1":"w,1280,1816","2":"j,1105,2051","3":"p,800,600","4":"g,10,10","5":"b,10,10"}"#,
        );
        assert_eq!(
            parse_hentaiera_images(PAGE_URL, &html).expect("valid gallery"),
            [
                "https://m11.hentaiera.com/034/esxam24hvb/1.webp",
                "https://m11.hentaiera.com/034/esxam24hvb/2.jpg",
                "https://m11.hentaiera.com/034/esxam24hvb/3.png",
                "https://m11.hentaiera.com/034/esxam24hvb/4.gif",
                "https://m11.hentaiera.com/034/esxam24hvb/5.bmp",
            ]
        );
    }

    #[test]
    fn page_order_is_numeric_not_lexical() {
        let entries = (1..=11).map(|n| format!(r#""{n}":"j,1,1""#)).collect::<Vec<_>>().join(",");
        let html = gallery_html("11", &format!("{{{entries}}}"));
        let urls = parse_hentaiera_images(PAGE_URL, &html).expect("valid gallery");
        assert_eq!(urls.len(), 11);
        assert!(urls[1].ends_with("/2.jpg"), "{}", urls[1]);
        assert!(urls[10].ends_with("/11.jpg"), "{}", urls[10]);
    }

    #[test]
    fn missing_markers_name_the_marker() {
        let without_table = gallery_html("1", r#"{"1":"j,1,1"}"#).replace("g_th", "g_other");
        let err = parse_hentaiera_images(PAGE_URL, &without_table).expect_err("no table");
        assert!(err.log_message.contains("g_th"), "{}", err.log_message);

        for id in ["load_server", "load_dir", "load_id", "load_pages"] {
            let html = gallery_html("1", r#"{"1":"j,1,1"}"#).replace(&format!(r#"id="{id}""#), r#"id="other""#);
            let err = parse_hentaiera_images(PAGE_URL, &html).expect_err("missing input");
            assert!(err.log_message.contains(id), "{id}: {}", err.log_message);
            assert!(err.log_message.contains(PAGE_URL), "{}", err.log_message);
        }

        let unrelated = "<html><body><p>Not found</p></body></html>";
        assert!(parse_hentaiera_images(PAGE_URL, unrelated).is_err());
    }

    #[test]
    fn table_and_page_count_must_agree() {
        let cases = [
            ("2", r#"{"1":"j,1,1"}"#, "1 entries"),
            ("1", r#"{"1":"j,1,1","2":"j,1,1"}"#, "2 entries"),
            ("2", r#"{"1":"j,1,1","3":"j,1,1"}"#, "page 2"),
            ("0", r"{}", "load_pages"),
            ("x", r#"{"1":"j,1,1"}"#, "load_pages"),
        ];
        for (pages, table, expected) in cases {
            let Err(err) = parse_hentaiera_images(PAGE_URL, &gallery_html(pages, table)) else {
                panic!("expected an error for pages={pages} table={table}");
            };
            assert!(err.log_message.contains(expected), "{expected}: {}", err.log_message);
        }
    }

    #[test]
    fn unknown_extension_code_and_bad_json_are_errors() {
        let err = parse_hentaiera_images(PAGE_URL, &gallery_html("1", r#"{"1":"x,1,1"}"#)).expect_err("unknown code");
        assert!(err.log_message.contains("unknown extension code 'x'"), "{}", err.log_message);
        let err = parse_hentaiera_images(PAGE_URL, &gallery_html("1", r#"["j,1,1"]"#)).expect_err("not an object");
        assert!(err.log_message.contains("not a JSON object"), "{}", err.log_message);
    }

    #[test]
    fn malformed_load_values_are_rejected_before_building_urls() {
        for (from, to) in [
            (r#"value="11""#, r#"value="1a""#),
            (r#"value="034""#, r#"value="../x""#),
            (r#"value="esxam24hvb""#, r#"value="a/b""#),
        ] {
            let html = gallery_html("1", r#"{"1":"j,1,1"}"#).replace(from, to);
            let err = parse_hentaiera_images(PAGE_URL, &html).expect_err("malformed value");
            assert!(err.log_message.contains("malformed load values"), "{}", err.log_message);
        }
    }
}
