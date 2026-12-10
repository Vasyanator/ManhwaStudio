/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/pick_intake.rs

Purpose:
Turns one diverted canvas selection into a pick of the «Водяные знаки» build: decodes the page,
maps the LAYOUT rect onto the decoded page, validates it with the engine's pick rules, crops it,
classifies its background side and makes a small thumbnail. Runs on ONE worker thread with a
request queue (sequential, one decoded page at a time), joined on drop.

Key structures:
- `IntakeRequest` / `IntakeAnswer`: one drag in, one pick (or refusal) out, tagged with the
  session epoch so an answer for an abandoned session is dropped by the tool.
- `IntakePick`: what a pick slot needs (rect and page size in decoded px, side, thumbnail).
- `IntakeError`: why a drag gives no pick.
- `PickIntake`: the worker (start, submit, poll, join on drop).

Key functions:
- `intake_pick()`: the whole intake of one drag (pure apart from the page read; tested on a
  temp PNG).

Notes:
- The layout -> decoded mapping is `layout_rect_to_decoded_rect` (its one owner). Its
  documented edge case (a start rounding onto the far edge gives a 1 px rect OUTSIDE the
  image) is caught by `validate_pick_rect`, which runs before any crop.
- The pick rules (size, side) are the engine's (`ms_watermark::validate_pick_rect`,
  `classify_pick`); nothing here re-derives them.
- Logs: every refusal and every worker failure, tag `[cleaning::watermark_templates]`.
*/

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use eframe::egui;
use ms_log::runtime_log;
use ms_page_ops::page_decode::{PageDecodeError, open_page_image};
use ms_thread::JoinHandle;
use ms_watermark::{PickBackground, PickError, PxRect, classify_pick, validate_pick_rect};

use super::super::base::{DivertedSelection, layout_rect_to_decoded_rect};
use super::store_jobs::{LOG_TAG, fit_within};

/// Largest side of a pick thumbnail handed to the GUI, in pixels (shown at half that in points,
/// so a 2x display stays sharp).
pub(super) const THUMB_MAX_SIDE_PX: u32 = 128;

/// One drag to turn into a pick.
pub(super) struct IntakeRequest {
    /// The tool's pick-session epoch the drag belongs to.
    pub(super) epoch: u64,
    /// The page file of `selection.page_idx`.
    pub(super) path: PathBuf,
    pub(super) selection: DivertedSelection,
}

/// A validated pick.
pub(super) struct IntakePick {
    /// Canvas page index (`Page::idx`).
    pub(super) page_idx: usize,
    /// The pick rect, decoded page px (validated: inside the page, pick-sized).
    pub(super) rect: PxRect,
    /// `[width, height]` of the decoded page.
    pub(super) page_size: [u32; 2],
    /// Light or dark background (the engine's border-ring rule).
    pub(super) class: PickBackground,
    /// The crop, downscaled to at most `THUMB_MAX_SIDE_PX` per side.
    pub(super) thumb: egui::ColorImage,
}

/// Why a drag gives no pick.
#[derive(Debug, thiserror::Error)]
pub(super) enum IntakeError {
    /// The page file could not be decoded.
    #[error("cannot read the page: {0}")]
    Decode(#[from] PageDecodeError),
    /// The layout rect does not map onto the decoded page (an empty page or rect).
    #[error("the selection does not map onto the decoded page")]
    Unmappable,
    /// The rect breaks a pick rule (outside the page, too small, too large).
    #[error(transparent)]
    Pick(#[from] PickError),
}

/// One intake answer.
pub(super) struct IntakeAnswer {
    /// The epoch of the request.
    pub(super) epoch: u64,
    /// Page index of the request (also for a refusal).
    pub(super) page_idx: usize,
    pub(super) result: Result<IntakePick, IntakeError>,
}

/// Turns one diverted selection on the page at `path` into a pick.
///
/// # Errors
/// [`IntakeError::Decode`] when the page cannot be decoded, [`IntakeError::Unmappable`] when the
/// rect does not map, [`IntakeError::Pick`] for a rect breaking the engine's pick rules.
pub(super) fn intake_pick(path: &Path, selection: DivertedSelection) -> Result<IntakePick, IntakeError> {
    let page = open_page_image(path)?.into_rgb8();
    let (page_w, page_h) = page.dimensions();
    let to_usize = |v: u32| usize::try_from(v).map_err(|_| IntakeError::Unmappable);
    let decoded = layout_rect_to_decoded_rect(selection.source_rect, selection.source_size, [to_usize(page_w)?, to_usize(page_h)?]).ok_or(IntakeError::Unmappable)?;
    let to_u32 = |v: usize| u32::try_from(v).map_err(|_| IntakeError::Unmappable);
    let rect = PxRect { x: to_u32(decoded.x)?, y: to_u32(decoded.y)?, w: to_u32(decoded.w)?, h: to_u32(decoded.h)? };
    // Before any crop: also refuses the 1 px rect the mapping yields outside the image when a
    // start rounds onto the far edge (`layout_rect_to_decoded_rect` contract).
    validate_pick_rect(rect, page_w, page_h)?;
    let crop = image::imageops::crop_imm(&page, rect.x, rect.y, rect.w, rect.h).to_image();
    drop(page);
    let class = classify_pick(&crop)?;
    let (thumb_w, thumb_h) = fit_within(rect.w, rect.h, THUMB_MAX_SIDE_PX);
    let thumb = image::imageops::resize(&crop, thumb_w, thumb_h, image::imageops::FilterType::Triangle);
    // `thumb` is exactly `thumb_w × thumb_h × 3` bytes, `from_rgb`'s only precondition; both
    // sides are at most `THUMB_MAX_SIDE_PX`, so they fit `usize`.
    let thumb = egui::ColorImage::from_rgb([to_usize(thumb_w)?, to_usize(thumb_h)?], thumb.as_raw());
    Ok(IntakePick { page_idx: selection.page_idx, rect, page_size: [page_w, page_h], class, thumb })
}

/// The intake worker died (it panicked); the details are in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IntakeLost;

/// The intake worker: one thread, a request queue, answered in order.
pub(super) struct PickIntake {
    tx: Sender<Option<IntakeRequest>>,
    rx: Receiver<IntakeAnswer>,
    handle: Option<JoinHandle<()>>,
}

impl PickIntake {
    /// Starts the worker.
    ///
    /// # Errors
    /// The OS refused the thread.
    pub(super) fn start() -> std::io::Result<Self> {
        let (tx, request_rx) = mpsc::channel::<Option<IntakeRequest>>();
        let (answer_tx, rx) = mpsc::channel();
        let handle = ms_thread::Builder::new().name("cleaning-wm-pick-intake".to_owned()).spawn(move || {
            // `None` (or a dropped sender) ends the worker: the tool is going away.
            while let Ok(Some(request)) = request_rx.recv() {
                let page_idx = request.selection.page_idx;
                let result = intake_pick(&request.path, request.selection);
                if let Err(err) = &result {
                    runtime_log::log_warn(format!("{LOG_TAG} pick on page {page_idx} refused ({}): {err}", request.path.display()));
                }
                if answer_tx.send(IntakeAnswer { epoch: request.epoch, page_idx, result }).is_err() {
                    // The receiver lives in the tool, which joins this thread on drop after
                    // sending `None`; nobody waits for this answer any more.
                    runtime_log::log_info(format!("{LOG_TAG} pick intake answer for page {page_idx} discarded: the tool is gone"));
                    break;
                }
            }
        })?;
        Ok(Self { tx, rx, handle: Some(handle) })
    }

    /// Queues one drag.
    ///
    /// # Errors
    /// [`IntakeLost`] when the worker is gone.
    pub(super) fn submit(&self, request: IntakeRequest) -> Result<(), IntakeLost> {
        self.tx.send(Some(request)).map_err(|_| IntakeLost)
    }

    /// The next answer, if one is ready. `Some(Err)` once the worker died.
    pub(super) fn poll(&self) -> Option<Result<IntakeAnswer, IntakeLost>> {
        match self.rx.try_recv() {
            Ok(answer) => Some(Ok(answer)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(IntakeLost)),
        }
    }
}

impl PickIntake {
    /// Test seam: an intake whose worker is gone (both channels closed, nothing to join).
    #[cfg(test)]
    pub(super) fn dead() -> Self {
        let (tx, request_rx) = mpsc::channel();
        drop(request_rx);
        let (answer_tx, rx) = mpsc::channel();
        drop(answer_tx);
        Self { tx, rx, handle: None }
    }
}

impl Drop for PickIntake {
    /// Ends and joins the worker: a request in flight is one page decode (short), and the
    /// worker must not outlive the tool. Runs at studio teardown, on the teardown worker.
    fn drop(&mut self) {
        if self.tx.send(None).is_err() {
            // The worker already ended (it panicked or its answer channel closed); the join
            // below reports a panic.
            runtime_log::log_info(format!("{LOG_TAG} pick intake worker already ended before its tool"));
        }
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            runtime_log::log_error(format!("{LOG_TAG} pick intake worker panicked"));
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use ms_canvas::OverlayRectPx;

    use super::super::store_jobs::tests::ScratchRoot;

    /// Writes a `w × h` page, white with a black block at `black` (decoded px), as PNG.
    pub(in crate::tools::watermark_templates) fn write_page(root: &ScratchRoot, name: &str, w: u32, h: u32, black: PxRect) -> PathBuf {
        std::fs::create_dir_all(&root.0).expect("the scratch root is creatable");
        let page = image::RgbImage::from_fn(w, h, |x, y| {
            let inside = x >= black.x && y >= black.y && x < black.x + black.w && y < black.y + black.h;
            image::Rgb(if inside { [5, 5, 5] } else { [250, 250, 250] })
        });
        let path = root.0.join(name);
        page.save(&path).expect("the test page is writable");
        path
    }

    fn selection(rect: OverlayRectPx, size: [usize; 2]) -> DivertedSelection {
        DivertedSelection { page_idx: 3, source_rect: rect, source_size: size }
    }

    #[test]
    fn a_drag_becomes_a_classified_pick_in_decoded_pixels() {
        let root = ScratchRoot::new("intake");
        let path = write_page(&root, "p.png", 400, 300, PxRect { x: 200, y: 100, w: 150, h: 150 });
        // Layout is half the decoded size: the rect doubles.
        let light = intake_pick(&path, selection(OverlayRectPx { x: 10, y: 10, w: 40, h: 30 }, [200, 150])).expect("a light pick");
        assert_eq!(light.page_idx, 3);
        assert_eq!(light.rect, PxRect { x: 20, y: 20, w: 80, h: 60 });
        assert_eq!(light.page_size, [400, 300]);
        assert_eq!(light.class, PickBackground::Light);
        assert!(light.thumb.size[0] <= 128 && light.thumb.size[1] <= 128);
        let dark = intake_pick(&path, selection(OverlayRectPx { x: 110, y: 55, w: 30, h: 30 }, [200, 150])).expect("a dark pick");
        assert_eq!(dark.class, PickBackground::Dark);
    }

    #[test]
    fn a_too_small_or_outside_drag_is_refused() {
        let root = ScratchRoot::new("intake-refuse");
        let path = write_page(&root, "p.png", 400, 300, PxRect { x: 0, y: 0, w: 1, h: 1 });
        let small = intake_pick(&path, selection(OverlayRectPx { x: 0, y: 0, w: 10, h: 10 }, [400, 300]));
        assert!(matches!(small, Err(IntakeError::Pick(PickError::TooSmall { .. }))));
        // The start rounds onto the far edge: a 1 px rect outside the image, refused before
        // any crop.
        let edge = intake_pick(&path, selection(OverlayRectPx { x: 400, y: 0, w: 60, h: 60 }, [400, 300]));
        assert!(matches!(edge, Err(IntakeError::Pick(_))), "{:?}", edge.err());
        let missing = intake_pick(&root.0.join("absent.png"), selection(OverlayRectPx { x: 0, y: 0, w: 60, h: 60 }, [400, 300]));
        assert!(matches!(missing, Err(IntakeError::Decode(_))));
    }

    #[test]
    fn the_worker_answers_in_order_with_the_epoch() {
        let root = ScratchRoot::new("intake-worker");
        let path = write_page(&root, "p.png", 400, 300, PxRect { x: 200, y: 100, w: 150, h: 150 });
        let intake = PickIntake::start().expect("the worker starts");
        for epoch in [7, 8] {
            intake.submit(IntakeRequest { epoch, path: path.clone(), selection: selection(OverlayRectPx { x: 10, y: 10, w: 80, h: 60 }, [400, 300]) }).expect("queued");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut epochs = Vec::new();
        while epochs.len() < 2 {
            assert!(Instant::now() < deadline, "the intake did not answer in time");
            match intake.poll() {
                Some(answer) => epochs.push(answer.expect("the worker is alive").epoch),
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert_eq!(epochs, [7, 8]);
    }
}
