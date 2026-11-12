/*
File: crates/ms-tab-page-manager/src/lib.rs

Purpose:
Crate root of the "Page manager" tab. Re-exported by the binary from `src/tabs/mod.rs` as
`crate::tabs::page_manager`, so every existing `crate::tabs::page_manager::…` call site
keeps its path.

Layer: near the top of the library stack — above the page-op transaction, the models, the
widgets and `ms-tab-ps-editor` (the crop/split/stitch previews reuse its viewport camera),
and below only `studio.rs`. It must never name `studio` or `launcher`.

"Page manager" studio tab: a card grid of the chapter's pages with selection,
badges (bubble count / layer count), each page's clean card linked under it, a
«Клин без страницы» section of unassigned clean files, and structural page
operations (insert / create blank / move / delete) requested from the app
through `PageManagerAction`.

Key structures:
- PageManagerTabState: tab state — shared-model handles, selection, badge
  caches, the thumbnail/scan worker, the open dialog, the page viewer and its
  clean worker.
- PageManagerAction: what the tab asks the app to do (run a `PageOpKind`,
  or switch to another tab focused on a page).

Key functions:
- PageManagerTabState::draw(): per-frame entry point (toolbar / grid / status /
  dialogs), returns the requested actions.
- notify_pages_changed(): cache invalidation hook the app calls after a
  structural operation or project reload.
- poll_clean_events(): drains clean-worker replies; the app calls it every frame
  on every tab so `clean_op_in_flight()` never goes stale off-tab.
- viewer_source_page() / viewer_wants_nearest_source() (viewer.rs): the source
  page the viewer draws from the app's lent textures, for the app's residency
  window.
- release_hidden_viewer_clean() (viewer.rs): every-frame app hook that frees the
  viewer's clean tiles and textures while this tab is not drawn.
- `impl StudioTab` (studio_tab.rs): routes the root's order-free hooks to the
  functions above (background polls, source-page window, NEAREST sampling,
  committed-tree rescan).

Notes:
This tab is NOT a `CanvasView`. It never executes structural operations itself:
it only emits `PageManagerAction::RequestOp`, and the app quiesces writers,
executes the op, reloads the project, and calls `notify_pages_changed`.
All disk work (thumbnail decode, `layers.json` scans, and clean assignment
operations) runs on workers; shared-model locks are short and revision-gated
per frame.
*/

#![warn(clippy::all)]

// The `ms-i18n` UI-string macros (`t!` / `tf!` / `tp!`), mounted crate-wide exactly as
// `src/lib.rs` mounts them for the binary: this tab's localized labels use the bare
// macro names the extraction tool emits and the key-validation test scans for.
#[macro_use]
extern crate ms_i18n;

mod dialogs;
mod clean;
mod clean_cards;
mod clean_link;
mod crop;
mod crop_layout;
mod grid;
mod grid_layout;
mod split;
mod split_layout;
mod stitch;
mod stitch_layout;
mod studio_tab;
mod thumbs;
mod viewer;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use eframe::egui;

use ms_models::page_view::{PageImageInfo, PageTexture};
use ms_models::bubbles_model::BubblesModel;
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_models::layer_model::layer_doc::LayerDoc;
use ms_page_ops::PageOpKind;
use ms_project::ProjectData;
use ms_widgets::WheelSpinBox;

use dialogs::PageManagerDialog;
use clean::CleanRuntime;
use thumbs::ThumbRuntime;

/// How often an off-tab frame is scheduled while a clean job runs ([`PageManagerTabState::poll_clean_events`]).
const CLEAN_OP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// File name of the layer manifest inside a layers directory. Persistence
/// identifier (matches `layer_model::persist::MANIFEST_FILE`).
const LAYERS_MANIFEST_FILE: &str = "layers.json";

/// A request the page-manager tab emits for the app root to execute.
#[derive(Debug, Clone)]
pub enum PageManagerAction {
    /// Ask the app to run a structural page operation (quiesce + execute +
    /// project reload).
    RequestOp(PageOpKind),
    /// Switch to `tab` and focus page `page_idx` there.
    OpenPageIn {
        tab: ms_config::app_tab::AppTab,
        page_idx: usize,
    },
}

/// State of the "Page manager" tab. Construct with `Default`, wire the shared
/// models through the `set_*` methods (mirroring the other tabs' wiring in
/// `StudioApp::new`), then call [`Self::draw`] every frame the tab is active.
pub struct PageManagerTabState {
    bubbles_model: Option<Arc<Mutex<BubblesModel>>>,
    overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
    layer_doc: Option<Arc<Mutex<LayerDoc>>>,

    /// `src/` dir of the project the caches were built for; a change resets the tab.
    loaded_src_dir: Option<PathBuf>,
    /// Bumped by [`Self::notify_pages_changed`]; thumbnails re-validate their
    /// (path, mtime) cache key against it.
    generation: u64,

    /// Selected CURRENT page indices (order of `ProjectData::pages`).
    selection: BTreeSet<usize>,
    /// Anchor of Shift range selection (last plain/Ctrl-clicked card).
    selection_anchor: Option<usize>,
    /// 1-based target for the "move to position" toolbar control.
    move_to_position: usize,

    /// Thumbnail decode + manifest scan worker and the LRU thumbnail cache.
    thumbs: ThumbRuntime,
    /// Dedicated worker for clean inventory scans and clean-file mutations.
    clean_runtime: CleanRuntime,
    /// Page whose in-gap unlink control is armed (a later deliberate click unlinks) and when it
    /// was armed. Dropped when the pointer leaves that gap and on `notify_pages_changed`.
    unlink_armed: Option<clean_cards::UnlinkArm>,
    /// The grid's content scroll anchor and the layout it was taken in; when the next frame's
    /// layout differs, the scroll offset is re-derived from the anchor (see `grid.rs`).
    grid_scroll: Option<grid::GridScrollMemo>,
    /// Current clean-inventory scan epoch; results from older epochs are dropped
    /// (mirrors the `scan_epoch` pattern of the layers scan).
    clean_scan_epoch: u64,
    /// Epoch a scan job has already been submitted for.
    clean_scan_requested_epoch: Option<u64>,
    /// Epoch whose scan result has been applied.
    clean_scan_done_epoch: Option<u64>,
    clean_op_in_flight: bool,
    /// Latest installed clean inventory (both trees); `None` until the first scan of the
    /// current pages lands.
    clean_inventory: Option<ms_models::clean_assign::CleanInventory>,
    /// Bumped on every inventory install; part of the link-cache key.
    clean_inventory_epoch: u64,
    /// Per-page model facts (`materialized`, remembered size), refreshed with `clean_present`.
    model_page_cleans: Vec<clean_link::ModelPageClean>,
    /// Per-page link state, recomputed only when `clean_links_key` changes.
    clean_links: Vec<clean_link::PageCleanLink>,
    /// `(overlays revision, inventory epoch, page count)` the links were computed at.
    clean_links_key: Option<(Option<u64>, u64, usize)>,
    /// The app's overlay loader is still delivering (`set_overlays_loading`).
    overlays_loading: bool,
    /// `op_in_progress` of the current frame (structural op / save running).
    op_in_progress: bool,
    /// `ctx.cumulative_frame_nr()` of the last frame this tab was drawn; a gap means the tab
    /// was re-activated, which triggers a clean rescan (other tabs may have changed the trees).
    last_drawn_frame: Option<u64>,
    clean_dialog: Option<clean::CleanDialog>,
    /// The open replacement-clean file dialog, polled by `clean::poll_clean_picker`.
    clean_picker: Option<ms_platform::file_dialog::PendingDialog>,

    // --- badge caches, recomputed only when the source revision changes ---
    /// `BubblesModel::revision` the counts were computed at.
    bubbles_revision_seen: Option<u64>,
    /// Bubbles per page index.
    bubble_counts: HashMap<usize, usize>,
    /// Total bubble count for the status line.
    bubble_total: usize,
    /// `CleanOverlaysModel::revision` the flags were computed at.
    overlays_revision_seen: Option<u64>,
    /// Whether page `idx` has any clean-overlay content.
    clean_present: Vec<bool>,
    /// `LayerDoc::version` the resident counts were computed at.
    layer_doc_version_seen: Option<u64>,
    /// Live layer counts of pages resident in the shared `LayerDoc` (fresher
    /// than the manifest, overrides it per page).
    resident_layer_counts: HashMap<usize, usize>,
    /// Layer counts scanned from `layers.json` on the worker (`tree` + `surfaces` per page, the
    /// same rule as [`resident_layer_counts`]).
    manifest_layer_counts: HashMap<usize, usize>,
    /// Current manifest-scan epoch; results from older epochs are dropped.
    scan_epoch: u64,
    /// Epoch a scan has already been submitted for.
    scan_requested_epoch: Option<u64>,

    /// The currently open modal dialog, if any.
    dialog: Option<PageManagerDialog>,
    /// The full-resolution page / clean viewer (`viewer.rs`). A separate slot from `dialog`: it
    /// is non-modal and emits no operation, so opening a dialog does not close it.
    viewer: Option<viewer::PageViewer>,
    /// The viewer's clean decode/split thread: one per tab, started on the first clean request
    /// and reused by every later viewer, so at most one clean decode runs at a time. Ends when
    /// the tab is dropped.
    viewer_worker: Option<viewer::ViewerWorker>,
    /// Last user-facing error (e.g. the file-picker worker died).
    error_message: Option<String>,
}

impl Default for PageManagerTabState {
    fn default() -> Self {
        Self {
            bubbles_model: None,
            overlays_model: None,
            layer_doc: None,
            loaded_src_dir: None,
            generation: 0,
            selection: BTreeSet::new(),
            selection_anchor: None,
            move_to_position: 1,
            thumbs: ThumbRuntime::default(),
            clean_runtime: CleanRuntime::default(),
            unlink_armed: None,
            grid_scroll: None,
            clean_scan_epoch: 0,
            clean_scan_requested_epoch: None,
            clean_scan_done_epoch: None,
            clean_op_in_flight: false,
            clean_inventory: None,
            clean_inventory_epoch: 0,
            model_page_cleans: Vec::new(),
            clean_links: Vec::new(),
            clean_links_key: None,
            overlays_loading: false,
            op_in_progress: false,
            last_drawn_frame: None,
            clean_dialog: None,
            clean_picker: None,
            bubbles_revision_seen: None,
            bubble_counts: HashMap::new(),
            bubble_total: 0,
            overlays_revision_seen: None,
            clean_present: Vec::new(),
            layer_doc_version_seen: None,
            resident_layer_counts: HashMap::new(),
            manifest_layer_counts: HashMap::new(),
            scan_epoch: 0,
            scan_requested_epoch: None,
            dialog: None,
            viewer: None,
            viewer_worker: None,
            error_message: None,
        }
    }
}

impl PageManagerTabState {
    /// Wires the shared bubbles model (same instance the canvas tabs hold).
    pub fn set_bubbles_model(&mut self, model: Arc<Mutex<BubblesModel>>) {
        self.bubbles_model = Some(model);
        self.bubbles_revision_seen = None;
    }

    /// Wires the shared clean-overlays model.
    pub fn set_overlays_model(&mut self, model: Arc<Mutex<CleanOverlaysModel>>) {
        self.overlays_model = Some(model);
        self.overlays_revision_seen = None;
        self.clean_links_key = None;
        // Model thumbnails are keyed by page index of the PREVIOUS model.
        self.thumbs.clear_model_clean_thumbs();
    }

    /// Tells the tab whether the app's clean-overlay loader is still delivering pages. While it
    /// is, clean mutations are refused ([`Self::clean_op_in_flight`]'s counterpart): the loader's
    /// late `load_prepared_overlay` would overwrite what a bind/unlink put into the model. The app
    /// calls this every frame before [`Self::draw`].
    pub fn set_overlays_loading(&mut self, loading: bool) {
        self.overlays_loading = loading;
    }

    /// Requests a fresh clean-inventory scan on the next drawn frame, superseding any in-flight
    /// one. The app calls this after a save-to-project merge rewrote `clean_layers/` and removed
    /// the staging tree.
    pub fn request_clean_rescan(&mut self) {
        self.clean_scan_epoch = self.clean_scan_epoch.wrapping_add(1);
    }

    /// Wires the app-owned shared unified layer document (same wiring shape as
    /// the typing / PS-editor tabs).
    pub fn set_layer_doc(&mut self, doc: Arc<Mutex<LayerDoc>>) {
        self.layer_doc = Some(doc);
        self.layer_doc_version_seen = None;
    }

    /// Invalidates thumbnails and scans. The app calls this after a structural
    /// page operation or a project reload: page indices may have shifted, so the
    /// selection and any open dialog are dropped and every cache re-validates.
    pub fn notify_pages_changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.scan_epoch = self.scan_epoch.wrapping_add(1);
        self.scan_requested_epoch = None;
        self.selection.clear();
        self.selection_anchor = None;
        self.dialog = None;
        // The viewer holds a page index (or a clean resolved through one).
        self.close_viewer();
        self.bubbles_revision_seen = None;
        self.overlays_revision_seen = None;
        self.layer_doc_version_seen = None;
        self.resident_layer_counts.clear();
        self.manifest_layer_counts.clear();
        self.unlink_armed = None;
        self.clean_inventory = None;
        self.clean_links.clear();
        self.clean_links_key = None;
        // Model clean thumbnails are keyed by page index, which may have shifted.
        self.thumbs.clear_model_clean_thumbs();
        // New epoch: any in-flight scan result is stale (page indices may have
        // shifted) and a fresh scan is requested on the next frame. A pending
        // clean confirmation or picker also refers to pre-reload indices.
        self.clean_scan_epoch = self.clean_scan_epoch.wrapping_add(1);
        self.clean_scan_requested_epoch = None;
        self.clean_scan_done_epoch = None;
        self.clean_dialog = None;
        self.clean_picker = None;
    }

    /// True while a clean attach/detach/delete/probe worker job is running. The
    /// app root gates structural page operations and project saves on this: those
    /// flows reload or merge page-indexed state that the clean worker is mutating.
    /// Only as fresh as the last [`Self::poll_clean_events`].
    #[must_use]
    pub fn clean_op_in_flight(&self) -> bool {
        self.clean_op_in_flight
    }

    /// Applies the clean worker's finished replies (clearing [`Self::clean_op_in_flight`]) whether
    /// or not the tab is shown. The app root calls this every frame BEFORE it reads the flag, so a
    /// job that finished while another tab was active does not keep saves and page operations
    /// blocked; [`Self::draw`] calls it too (a second call in one frame drains nothing). While a job
    /// runs, a follow-up frame is scheduled: the worker cannot wake the UI itself.
    pub fn poll_clean_events(&mut self, ctx: &egui::Context, project: &ProjectData) {
        self.absorb_clean_events(project);
        if self.clean_op_in_flight {
            ctx.request_repaint_after(CLEAN_OP_POLL_INTERVAL);
        }
    }

    /// Per-frame entry point. Renders the toolbar, the card grid, the status
    /// line, any open dialog and the page viewer, and returns the actions the app
    /// must execute. `op_in_progress` disables every structural button while an
    /// operation or save is running. `textures` is the app's resident source-page
    /// tiles, lent for this frame: the page viewer draws a page from them (and may
    /// re-upload an evicted tile) instead of decoding it again.
    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        project: &ProjectData,
        page_infos: &HashMap<usize, PageImageInfo>,
        textures: &mut HashMap<usize, PageTexture>,
        op_in_progress: bool,
    ) -> Vec<PageManagerAction> {
        let mut actions = Vec::new();
        let page_count = project.pages.len();

        self.op_in_progress = op_in_progress;
        self.ensure_project(project);
        let frame_nr = ctx.cumulative_frame_nr();
        if self.last_drawn_frame.is_some_and(|last| frame_nr > last.saturating_add(1)) {
            // The tab was not drawn for a while (another tab was active): its edits, autosaves and
            // saves may have changed both clean trees.
            self.request_clean_rescan();
        }
        self.last_drawn_frame = Some(frame_nr);
        self.absorb_worker_events(ctx);
        self.poll_clean_events(ctx, project);
        self.refresh_badges(page_count);
        self.refresh_clean_links(project);
        self.request_layers_scan_if_needed(project);
        self.request_clean_scan_if_needed(project);
        self.clamp_selection(page_count);

        egui::Panel::top("page_manager_toolbar").show(ui, |ui| {
            self.draw_toolbar(ui, page_count, op_in_progress, &mut actions);
        });
        egui::Panel::bottom("page_manager_status").show(ui, |ui| {
            self.draw_status(ui, page_count);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.draw_grid(ui, project, page_infos, op_in_progress, &mut actions);
        });

        // The create dialog seeds its default size from a neighbouring page:
        // authoritative geometry first, thumbnail-probed size second. Sizes are
        // snapshotted into an owned map so the lookup closure does not keep
        // `self` borrowed while `draw_dialogs` needs it mutably; the O(pages)
        // walk only runs while the create dialog is open.
        let mut known_sizes: HashMap<usize, (u32, u32)> = HashMap::new();
        if matches!(self.dialog, Some(PageManagerDialog::Create(_))) {
            for (idx, page) in project.pages.iter().enumerate() {
                let size = page_infos
                    .get(&idx)
                    .map(|info| (info.width_px, info.height_px))
                    .filter(|(w, h)| *w > 0 && *h > 0)
                    .or_else(|| {
                        self.thumbs
                            .cache
                            .peek(&page.path)
                            .and_then(|entry| entry.full_size)
                    });
                if let Some(size) = size {
                    known_sizes.insert(idx, size);
                }
            }
        }
        let size_of = move |idx: usize| known_sizes.get(&idx).copied();
        self.draw_dialogs(
            ctx,
            project,
            page_infos,
            &size_of,
            op_in_progress,
            &mut actions,
        );
        self.poll_clean_picker(project, page_infos);
        self.draw_clean_dialog(ctx, project);
        self.draw_viewer(ctx, project, page_infos, textures);

        // Keep frames coming while background work is pending so its results land.
        if self.thumbs.has_in_flight()
            || self
                .dialog
                .as_ref()
                .is_some_and(PageManagerDialog::picker_active)
            || self.clean_scan_in_flight()
            || self.clean_op_in_flight
            || self.clean_picker.is_some()
        {
            ctx.request_repaint();
        }
        actions
    }

    /// Resets the tab when a different project (chapter) is shown.
    fn ensure_project(&mut self, project: &ProjectData) {
        let src_dir = project.paths.src_dir.clone();
        let changed = self
            .loaded_src_dir
            .as_ref()
            .map(|existing| existing != &src_dir)
            .unwrap_or(true);
        if !changed {
            return;
        }
        self.loaded_src_dir = Some(src_dir);
        self.thumbs.reset();
        self.error_message = None;
        self.move_to_position = 1;
        self.notify_pages_changed();
    }

    /// Drains thumbnail/scan worker events; applies layer scans of the current epoch.
    fn absorb_worker_events(&mut self, ctx: &egui::Context) {
        for (epoch, counts) in self.thumbs.poll(ctx) {
            if epoch == self.scan_epoch {
                self.manifest_layer_counts = counts;
            }
        }
    }

    /// Recomputes the badge caches whose source revision changed. Every shared
    /// model lock here is short: snapshot/flags are copied out and all counting
    /// happens after the lock is released.
    fn refresh_badges(&mut self, page_count: usize) {
        if let Some(model) = self.bubbles_model.as_ref()
            && let Ok(guard) = model.lock()
        {
            let revision = guard.revision();
            if self.bubbles_revision_seen != Some(revision) {
                let snapshot = guard.snapshot_shared();
                drop(guard);
                self.bubbles_revision_seen = Some(revision);
                self.bubble_counts.clear();
                self.bubble_total = snapshot.len();
                for bubble in snapshot.iter() {
                    *self.bubble_counts.entry(bubble.img_idx).or_insert(0) += 1;
                }
            }
        }
        if let Some(model) = self.overlays_model.as_ref()
            && let Ok(guard) = model.lock()
        {
            let revision = guard.revision();
            if self.overlays_revision_seen != Some(revision)
                || self.clean_present.len() != page_count
            {
                self.overlays_revision_seen = Some(revision);
                self.model_page_cleans = (0..page_count)
                    .map(|idx| clean_link::ModelPageClean::of(&guard, idx))
                    .collect();
                drop(guard);
                self.clean_present = self.model_page_cleans.iter().map(|model| model.materialized).collect();
            }
        }
        if let Some(doc) = self.layer_doc.as_ref()
            && let Ok(guard) = doc.lock()
        {
            let version = guard.version();
            if self.layer_doc_version_seen != Some(version) {
                self.layer_doc_version_seen = Some(version);
                self.resident_layer_counts = resident_layer_counts(&guard);
            }
        }
    }

    /// Submits a `layers.json` scan for the current epoch if none is pending.
    fn request_layers_scan_if_needed(&mut self, project: &ProjectData) {
        if self.scan_requested_epoch == Some(self.scan_epoch) {
            return;
        }
        self.scan_requested_epoch = Some(self.scan_epoch);
        self.thumbs.request_layers_scan(
            self.scan_epoch,
            project.paths.layers_dir.join(LAYERS_MANIFEST_FILE),
            project.paths.unsaved_layers_dir.join(LAYERS_MANIFEST_FILE),
        );
    }

    /// Drops selected indices that no longer exist (e.g. right after a reload).
    fn clamp_selection(&mut self, page_count: usize) {
        self.selection.retain(|idx| *idx < page_count);
        if self
            .selection_anchor
            .is_some_and(|anchor| anchor >= page_count)
        {
            self.selection_anchor = None;
        }
        self.move_to_position = self.move_to_position.clamp(1, page_count.max(1));
    }

    /// The selected page index when EXACTLY one page is selected (move
    /// operations are defined for a single page).
    fn single_selection(&self) -> Option<usize> {
        if self.selection.len() == 1 {
            self.selection.first().copied()
        } else {
            None
        }
    }

    /// Pixel size of page `idx`: authoritative geometry first, then the sizes
    /// probed by the thumbnail and preview decoders. `None` while unknown.
    ///
    /// Shared by the stitch and split windows: both need a page's real size to
    /// build their board, and neither may decode anything on the GUI thread. A
    /// `None` answer is the caller's cue to request a thumbnail — the thumbnail
    /// worker's reply carries the full image dimensions.
    fn page_pixel_size(
        &mut self,
        idx: usize,
        project: &ProjectData,
        page_infos: &HashMap<usize, PageImageInfo>,
    ) -> Option<[u32; 2]> {
        if let Some(info) = page_infos.get(&idx)
            && info.width_px > 0
            && info.height_px > 0
        {
            return Some([info.width_px, info.height_px]);
        }
        let path = &project.pages.get(idx)?.path;
        let probed = self
            .thumbs
            .cache
            .peek(path)
            .and_then(|entry| entry.full_size)
            .or_else(|| match self.thumbs.preview_state(path) {
                thumbs::PreviewState::Ready { full_size, .. } => full_size,
                thumbs::PreviewState::Pending | thumbs::PreviewState::Failed => None,
            })?;
        (probed.0 > 0 && probed.1 > 0).then_some([probed.0, probed.1])
    }

    /// Layer count of page `idx`: live in-memory count for pages resident in the
    /// shared `LayerDoc`, manifest-scanned count otherwise.
    fn effective_layer_count(&self, idx: usize) -> usize {
        self.resident_layer_counts
            .get(&idx)
            .or_else(|| self.manifest_layer_counts.get(&idx))
            .copied()
            .unwrap_or(0)
    }

    /// Draws the structural-operations toolbar.
    fn draw_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        page_count: usize,
        op_in_progress: bool,
        actions: &mut Vec<PageManagerAction>,
    ) {
        if let Some(error) = &self.error_message {
            ui.colored_label(ui.visuals().warn_fg_color, error);
        }
        ui.horizontal_wrapped(|ui| {
            let insert_response = ui.add_enabled(
                !op_in_progress,
                egui::Button::new(t!("page_manager.toolbar.insert_pages_button")),
            );
            if insert_response.clicked() {
                self.error_message = None;
                self.dialog = Some(PageManagerDialog::insert(!self.selection.is_empty()));
            }
            if ui
                .add_enabled(
                    !op_in_progress,
                    egui::Button::new(t!("page_manager.toolbar.create_page_button")),
                )
                .clicked()
            {
                self.error_message = None;
                self.dialog = Some(PageManagerDialog::create(!self.selection.is_empty()));
            }
            if ui
                .add_enabled(
                    !op_in_progress && !self.selection.is_empty(),
                    egui::Button::new(t!("page_manager.toolbar.delete_button")),
                )
                .on_disabled_hover_text(if op_in_progress {
                    t!("page_manager.toolbar.op_in_progress_hint")
                } else {
                    t!("page_manager.toolbar.requires_selection_hint")
                })
                .clicked()
            {
                self.dialog = Some(PageManagerDialog::delete(
                    self.selection.iter().copied().collect(),
                ));
            }

            ui.separator();

            let single = self.single_selection();
            let single_hint = || {
                if op_in_progress {
                    t!("page_manager.toolbar.op_in_progress_hint")
                } else {
                    t!("page_manager.toolbar.single_selection_hint")
                }
            };
            if ui
                .add_enabled(
                    !op_in_progress && single.is_some_and(|idx| idx > 0),
                    egui::Button::new(t!("page_manager.toolbar.move_up_button")),
                )
                .on_disabled_hover_text(single_hint())
                .clicked()
                && let Some(from) = single
            {
                // Move semantics (see PageOpKind::Move): `to` indexes the NEW
                // order, so one step up is exactly `from - 1`.
                actions.push(PageManagerAction::RequestOp(PageOpKind::Move {
                    from,
                    to: from.saturating_sub(1),
                }));
            }
            if ui
                .add_enabled(
                    !op_in_progress && single.is_some_and(|idx| idx + 1 < page_count),
                    egui::Button::new(t!("page_manager.toolbar.move_down_button")),
                )
                .on_disabled_hover_text(single_hint())
                .clicked()
                && let Some(from) = single
            {
                actions.push(PageManagerAction::RequestOp(PageOpKind::Move {
                    from,
                    to: from + 1,
                }));
            }

            ui.separator();

            ui.label(t!("page_manager.toolbar.move_to_label"));
            ui.add_enabled(
                !op_in_progress && single.is_some() && page_count > 0,
                WheelSpinBox::new(&mut self.move_to_position).range(1..=page_count.max(1)),
            );
            if ui
                .add_enabled(
                    !op_in_progress
                        && single.is_some_and(|idx| self.move_to_position != idx + 1),
                    egui::Button::new(t!("page_manager.toolbar.move_to_button")),
                )
                .on_disabled_hover_text(single_hint())
                .clicked()
                && let Some(from) = single
            {
                // 1-based UI position P -> new-order index P-1.
                actions.push(PageManagerAction::RequestOp(PageOpKind::Move {
                    from,
                    to: self.move_to_position.saturating_sub(1),
                }));
            }
        });
    }

    /// Draws the status line: total pages / pages with clean / total bubbles / unassigned cleans.
    fn draw_status(&self, ui: &mut egui::Ui, page_count: usize) {
        // Counted from the links the grid draws clean cards from (OK and problem alike), so the
        // status line and the cards always agree.
        let cleaned = self.linked_clean_count();
        ui.label(tf!(
            "page_manager.status.summary",
            pages = page_count,
            cleaned = cleaned,
            bubbles = self.bubble_total,
            orphans = self.unassigned_cleans().len()
        ));
    }
}

/// Layer count of every page resident in `doc`: all of the page's nodes, transformation layers
/// (surface nodes) included. The page manager counts a transformation layer as a layer; the disk
/// scan (`thumbs::scan_layer_counts`) follows the same rule with the manifest's `tree` plus its
/// `surfaces` side table, so a page's count does not change when it becomes resident.
fn resident_layer_counts(doc: &LayerDoc) -> HashMap<usize, usize> {
    doc.resident_pages().into_iter().filter_map(|idx| Some((idx, doc.page(idx)?.nodes.len()))).collect()
}
