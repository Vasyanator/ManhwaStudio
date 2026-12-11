/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/page_source.rs

Purpose:
The «Водяные знаки» tool's one owner of "a page as the canvas shows it" for its workers: the
decoded source page plus the page's clean overlay (клин) as the canvas would show it, and their
composite. Detection searches the composite, so a copy the user already cleaned is not found.

Key structures:
- `ChapterPages`: the GUI-thread snapshot of every page (index, source path, clean paths) and
  the canvas's clean model handle; cloning it is a `Vec` + `Arc` clone.
- `PageSource`: one page of that snapshot.
- `SeenPage`: one loaded page — the source, the clean used (same size as the source, or none) and
  why a clean was not used (`CleanNote`).

Key functions:
- `load_page()`: decode the source and take the clean (worker only).
- `SeenPage::into_composite()`: the clean over the source.

Notes:
- The clean comes from `ms_models::clean_assign::page_clean_snapshot` with
  `loader_clean_file` (the one owner of "a page's clean for a worker"): the model's in-memory
  straight overlay (unsaved edits included) when it holds one, else the file the overlay loader
  would load (staged over committed). Read-only toward the model.
- A clean whose size differs from the DECODED source, or that cannot be read, is not used: the
  page still loads, a `CleanNote` says why and one warning is logged. A clean FILE whose header
  size differs from the page header is already dropped by `loader_clean_file` (the canvas does
  not show it either), so it yields no note.
- The composite is `ms_raster::straight_rgba_over_rgb` (the one owner of the straight-RGBA
  source-over rule): opaque RGB out.
*/

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use image::{RgbImage, RgbaImage};
use ms_log::runtime_log;
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_models::clean_assign::{PageCleanPaths, loader_clean_file, page_clean_snapshot};
use ms_page_ops::page_decode::open_page_image;
use ms_project::ProjectData;

use super::store_jobs::LOG_TAG;
use crate::watermark_detections::CleanNote;

/// The consumer name `loader_clean_file` logs a skipped clean under.
const CLEAN_CONTEXT: &str = "watermark templates";

/// The GUI-thread snapshot a worker loads pages from: every page of the chapter, in order, and
/// the canvas's clean model (`None` when the canvas has none bound; the files are then the
/// clean's only source). Cloning shares the model handle.
#[derive(Clone)]
pub(super) struct ChapterPages {
    /// Every page of the chapter, in order.
    pub(super) pages: Vec<PageSource>,
    model: Option<Arc<Mutex<CleanOverlaysModel>>>,
}

impl ChapterPages {
    /// The snapshot of `project` with the canvas's clean `model`
    /// (`CanvasView::clean_overlays_model_handle`). Pure: no I/O, no lock taken.
    pub(super) fn of(project: &ProjectData, model: Option<Arc<Mutex<CleanOverlaysModel>>>) -> Self {
        let pages = project
            .pages
            .iter()
            .map(|page| PageSource { page_idx: page.idx, path: page.path.clone(), clean_paths: PageCleanPaths::for_writer(&project.paths, page) })
            .collect();
        Self { pages, model }
    }

    /// A snapshot of explicit `pages` (tests and callers that build pages themselves).
    #[cfg(test)]
    pub(super) fn new(pages: Vec<PageSource>, model: Option<Arc<Mutex<CleanOverlaysModel>>>) -> Self {
        Self { pages, model }
    }
}

/// One page of a `ChapterPages` snapshot.
#[derive(Clone, Debug)]
pub(super) struct PageSource {
    /// Canvas page index (`Page::idx`).
    pub(super) page_idx: usize,
    /// The source page file.
    pub(super) path: PathBuf,
    /// The clean files the overlay writer and loader use for this page
    /// (`PageCleanPaths::for_writer`).
    pub(super) clean_paths: PageCleanPaths,
}

/// One page loaded as the canvas shows it. Invariant (established by `load_page`, the only
/// constructor): a held clean has exactly the source's size.
pub(super) struct SeenPage {
    source: RgbImage,
    clean: Option<Arc<RgbaImage>>,
    note: Option<CleanNote>,
}

impl SeenPage {
    /// The decoded source page (RGB).
    pub(super) fn source(&self) -> &RgbImage {
        &self.source
    }

    /// The page's clean overlay (straight RGBA, the source's size), when one is used.
    pub(super) fn clean(&self) -> Option<&Arc<RgbaImage>> {
        self.clean.as_ref()
    }

    /// Why the page's clean was not used, if it was not.
    pub(super) fn note(&self) -> Option<&CleanNote> {
        self.note.as_ref()
    }

    /// The clean over the source (`ms_raster::straight_rgba_over_rgb`), built in the source's own
    /// buffer (no page copy; the source itself when no clean is used), with the clean note.
    pub(super) fn into_composite(self) -> (RgbImage, Option<CleanNote>) {
        let Self { source, clean, note } = self;
        (over(source, clean.as_deref()), note)
    }
}

/// `clean` over `base` in place. The size invariant of `SeenPage` makes the composite's
/// pixel-count error unreachable; were it ever hit, the base is returned unchanged with an
/// error log line rather than a panic.
fn over(mut base: RgbImage, clean: Option<&RgbaImage>) -> RgbImage {
    if let Some(clean) = clean
        && let Err(err) = ms_raster::straight_rgba_over_rgb(&mut base, clean.as_raw())
    {
        runtime_log::log_error(format!("{LOG_TAG} clean composite refused ({}x{} page, {}x{} clean): {err}", base.width(), base.height(), clean.width(), clean.height()));
    }
    base
}

/// Decodes page `spec`'s source (`open_page_image`: page limits checked on the header) and takes
/// its clean through `page_clean_snapshot` + `loader_clean_file`. A clean whose size differs
/// from the decoded source, or that cannot be read, is NOT used: the page still loads with a
/// `CleanNote` and one warning. Synchronous storage I/O and a brief model lock (one `Arc`
/// clone): worker threads only.
///
/// # Errors
/// The source decoder's message when the source cannot be decoded.
pub(super) fn load_page(pages: &ChapterPages, spec: &PageSource) -> Result<SeenPage, String> {
    let source = open_page_image(&spec.path).map(image::DynamicImage::into_rgb8).map_err(|err| err.to_string())?;
    let snapshot = page_clean_snapshot(pages.model.as_ref(), spec.page_idx, || loader_clean_file(&spec.clean_paths, &spec.path, CLEAN_CONTEXT));
    let (clean, note) = match snapshot {
        Ok(None) => (None, None),
        Ok(Some(clean)) if clean.dimensions() == source.dimensions() => (Some(clean), None),
        Ok(Some(clean)) => (None, Some(CleanNote::SizeMismatch { clean: [clean.width(), clean.height()], page: [source.width(), source.height()] })),
        Err(err) => (None, Some(CleanNote::Unreadable(err.to_string()))),
    };
    if let Some(note) = &note {
        runtime_log::log_warn(format!("{LOG_TAG} page {} ({}): clean not used: {note}", spec.page_idx, spec.path.display()));
    }
    Ok(SeenPage { source, clean, note })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use super::super::store_jobs::tests::ScratchRoot;

    /// Clean paths under `root` named after `page_idx` (nothing is written there).
    pub(in crate::tools::watermark_templates) fn clean_paths_in(root: &std::path::Path, page_idx: usize) -> PageCleanPaths {
        PageCleanPaths { committed: root.join("clean_layers").join(format!("{page_idx:03}.png")), staged: root.join("unsaved_clean_layers").join(format!("{page_idx:03}.png")) }
    }

    /// A one-page chapter under `root`: a 4 × 2 grey page, with a model holding `overlay`.
    fn one_page(root: &ScratchRoot, overlay: Option<RgbaImage>) -> (ChapterPages, PageSource) {
        std::fs::create_dir_all(&root.0).expect("the scratch root is creatable");
        let path = root.0.join("001.png");
        RgbImage::from_pixel(4, 2, image::Rgb([100, 100, 100])).save(&path).expect("the page is writable");
        let spec = PageSource { page_idx: 0, path: path.clone(), clean_paths: clean_paths_in(&root.0, 0) };
        let model = overlay.map(|overlay| {
            let mut model = CleanOverlaysModel::new_from_pages(&[path]);
            model.replace_from_rgba(0, overlay);
            Arc::new(Mutex::new(model))
        });
        (ChapterPages::new(vec![spec.clone()], model), spec)
    }

    #[test]
    fn a_model_clean_is_composited_over_the_source_and_both_stay_available() {
        let root = ScratchRoot::new("page-source-model");
        let mut overlay = RgbaImage::from_pixel(4, 2, image::Rgba([0, 0, 0, 0]));
        overlay.put_pixel(1, 0, image::Rgba([255, 255, 255, 255]));
        let (pages, spec) = one_page(&root, Some(overlay));
        let seen = load_page(&pages, &spec).expect("the page decodes");
        assert!(seen.note().is_none());
        assert_eq!(seen.source().get_pixel(1, 0).0, [100, 100, 100], "the source is untouched");
        assert_eq!(seen.clean().map(|clean| clean.get_pixel(1, 0).0), Some([255, 255, 255, 255]));
        let (composite, note) = seen.into_composite();
        assert_eq!(composite.get_pixel(1, 0).0, [255, 255, 255]);
        assert_eq!(composite.get_pixel(0, 0).0, [100, 100, 100], "a transparent clean pixel shows the source");
        assert!(note.is_none());
    }

    #[test]
    fn a_clean_of_another_size_is_not_used_and_noted() {
        let root = ScratchRoot::new("page-source-size");
        let (pages, spec) = one_page(&root, Some(RgbaImage::from_pixel(8, 4, image::Rgba([255, 255, 255, 255]))));
        let seen = load_page(&pages, &spec).expect("the page still decodes");
        assert!(seen.clean().is_none());
        assert_eq!(seen.note(), Some(&CleanNote::SizeMismatch { clean: [8, 4], page: [4, 2] }));
        let source = seen.source().clone();
        assert_eq!(seen.into_composite().0, source, "no clean: the source itself");
    }

    #[test]
    fn an_unreadable_clean_file_is_not_used_and_noted() {
        let root = ScratchRoot::new("page-source-unreadable");
        let (pages, spec) = one_page(&root, None);
        let staged = &spec.clean_paths.staged;
        std::fs::create_dir_all(staged.parent().expect("the staged path has a parent")).expect("the staged dir is creatable");
        // A valid PNG header of the page's size followed by garbage: the header probe binds the
        // file, the decode fails.
        let mut bytes = Vec::new();
        RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 4])).write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).expect("encodes");
        bytes.truncate(40);
        std::fs::write(staged, &bytes).expect("the staged clean is writable");
        let seen = load_page(&pages, &spec).expect("the page still decodes");
        assert!(seen.clean().is_none());
        assert!(matches!(seen.note(), Some(CleanNote::Unreadable(_))), "{:?}", seen.note());
    }

    #[test]
    fn a_missing_source_is_an_error() {
        let root = ScratchRoot::new("page-source-missing");
        let spec = PageSource { page_idx: 0, path: root.0.join("missing.png"), clean_paths: clean_paths_in(&root.0, 0) };
        assert!(load_page(&ChapterPages::new(vec![spec.clone()], None), &spec).is_err());
    }
}
