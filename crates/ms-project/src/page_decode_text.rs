/*
File: crates/ms-project/src/page_decode_text.rs

Purpose:
The one localized text for a page image refused by the page decoder
(`ms_page_ops::page_decode`, `PageDecodeError::TooLarge`). `ms-page-ops` is i18n-free, so every
caller above it (studio residency, page manager, image-set open, layer and clean readers,
typing export, launcher) formats the refusal here instead of restating the key and its
arguments.

Key functions:
- `page_too_large_message()`: `project.page.decode_too_large_error` filled from the rejected
  size and the page limits.
- `MAX_PAGE_MEGAPIXELS`: the area limit as the integer megapixel count messages show.
*/

use std::path::Path;

use ms_page_ops::page_decode::{MAX_PAGE_PIXELS, MAX_PAGE_SIDE_PX, PageSizeError};

/// Megapixel count shown to the user for the page area limit (an integer, 200). Every message
/// that names the area limit in megapixels takes it from here.
pub const MAX_PAGE_MEGAPIXELS: u64 = MAX_PAGE_PIXELS / 1_000_000;

/// The user-facing message for a page image at `path` whose size `size` the page limits refuse:
/// names the file, its size and both limits (side in pixels, area in megapixels).
#[must_use]
pub fn page_too_large_message(path: &Path, size: PageSizeError) -> String {
    let [width, height] = size.size();
    tf!(
        "project.page.decode_too_large_error",
        path = path.display(),
        width = width,
        height = height,
        max_side = MAX_PAGE_SIDE_PX,
        max_mp = MAX_PAGE_MEGAPIXELS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_names_the_size_and_both_limits() {
        let message = page_too_large_message(Path::new("/home/u/p/001.png"), PageSizeError::SideTooLarge { width: 10, height: 70_000, max_side: MAX_PAGE_SIDE_PX });
        assert_eq!(
            message,
            tf!("project.page.decode_too_large_error", path = "/home/u/p/001.png", width = 10, height = 70_000, max_side = 65_535, max_mp = 200)
        );
        assert_eq!(MAX_PAGE_MEGAPIXELS, 200);
    }
}
