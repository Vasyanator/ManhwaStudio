/*
FILE OVERVIEW: crates/ms-tab-translation/src/panels/bubbles.rs
Translation tab panel with searchable/editable bubble cards and debounced text/footer syncing.

Main types:
- `BubbleFooterState`: editable footer metadata snapshot stored per bubble.
- `BubblesSearchScope`: search target (`All`, `Original`, `Translation`).
- `BubblesPanelFilters`: draft/applied search filters (query/page/character/scope).
- `BubblePanelEditorState`: per-bubble editor mirror for text/footer fields and lowercase caches.
- `BubbleCardBody`: the exhaustive `BubbleClass` -> card-shape decision (single-line hint text vs
  translation+original, image controls, character controls, «Перевести» action).
- `SentPanelTexts`: the texts of a flushed bubble while `project.bubbles` does not show them yet.
- `BubblesPanelState`: panel runtime state (filters, editor cache, pending flushes, sent texts, visible list cache).
- `BubblesPanelContext`: shared tab state links (footer overrides, pending patches, character refresh flags,
  the tab's image-bubble file-dialog and file-save slots, this frame's input).
- `ImageBubbleFilePick`: a pending «choose file» dialog for one external image bubble; started here
  or from the canvas footer, resolved by the tab (`tab/characters.rs::poll_image_bubble_pick`).

Main flow:
- `draw_bubbles_panel` -> `BubblesPanelState::draw`: renders controls, applies filters, draws card list.
- `flush_text_updates`: debounced write-through of text/original text into `CanvasView`; the editor
  stays protected from the older record until the sent text arrived (`SentPanelTexts`).
  `flush_text_drafts` sends drafts at once, ignoring the debounce: a canvas merge asks for its two
  bubbles', an undo / redo for all of them (`CanvasHooks::flush_bubble_text_drafts`).
- `draw_card`: renders one bubble card, queues footer/ImageBubble patches, and exposes card-level context menu actions
  (the card senses clicks behind its widgets; the menu opens on the `translation.bubble_card.menu` gesture).
- filter/cache helpers: `sync_editor_from_project` (the per-draw follow of `project.bubbles`: editors plus
  cache invalidation on a new allocation), `character_options`, `ensure_visible_cache`, `matches_filters`.

Utilities:
- footer parsing helpers: `footer_state_for_bubble`, `bubble_footer_state_from_record`,
  `bubble_extra_string` (без trim, сохраняет пользовательские пробелы),
  `bubble_extra_bool`, `ImageBubbleSave` + `ImageBubbleSource` (the one
  image-bubble file job — clipboard paste or picked-file copy, read + atomic write on a worker,
  shared with the canvas footer), `image_bubbles_dir`,
  `default_image_crop_rect` (the one default page-crop rect, from known page sizes) and
  `image_bubble_file_request` (the one «choose file» dialog request).
- patch helpers: `queue_footer_patch`, `keep_footer_override_while_queued` (the one gate of the
  "an override lives only while its patch is queued" contract).
*/

use ms_canvas::{BubbleClass, BubbleDraftScope, BubbleTextField, CanvasView};
use ms_input::{HitPhase, InputFrame};
use ms_sysprobe::paste_image;
use ms_project::bubble_order::{bubble_extra_i32, bubble_order_value};
use ms_project::{Bubble, ProjectData};
use ms_widgets::{WheelComboBox, WheelSpinBox};
use eframe::egui;
use egui::{Color32, Stroke};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use ms_platform::file_dialog::{self, DialogKind, DialogResult, FileDialogRequest, PendingDialog};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The file dialog of an external image bubble's «choose file» action.
#[must_use]
pub(crate) fn image_bubble_file_request() -> FileDialogRequest {
    FileDialogRequest::new(DialogKind::OpenFile)
        .filter(t!("translation.image_io.images_filter"), &["png", "jpg", "jpeg", "webp", "bmp"])
}

/// A pending «choose file» dialog for one external image bubble.
///
/// The Translation tab keeps ONE slot for it (`TranslationTabState::image_bubble_pick`), shared
/// by the canvas footer and this panel's cards: only one file dialog may be open at a time,
/// and the tab resolves the result once per frame whichever surface started it, so a result is
/// never lost because its card scrolled out of view.
pub struct ImageBubbleFilePick {
    bubble_id: i64,
    dialog: PendingDialog,
}

impl ImageBubbleFilePick {
    /// Opens the dialog for `bubble_id` without blocking; `ctx` is repainted when it closes.
    #[must_use]
    pub fn request(ctx: &egui::Context, bubble_id: i64) -> Self {
        let repaint_ctx = ctx.clone();
        let dialog = file_dialog::request(image_bubble_file_request(), Some(Arc::new(move || repaint_ctx.request_repaint())));
        Self { bubble_id, dialog }
    }

    /// The bubble the picked file is for.
    #[must_use]
    pub fn bubble_id(&self) -> i64 {
        self.bubble_id
    }

    /// `None` while the dialog is open; the result exactly once (`Ok(None)` = cancelled).
    pub fn poll(&mut self) -> Option<DialogResult> {
        self.dialog.poll()
    }
}

/// Where an external image bubble's file comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageBubbleSource {
    /// The image on the system clipboard, saved as PNG.
    Clipboard,
    /// A file the user picked, copied byte for byte (its extension kept, `png` without one).
    File(PathBuf),
}

/// A running «save the image-bubble file» job for one external image bubble (a clipboard
/// paste or a copy of a picked file): the read, the encode (paste) and the atomic write into
/// the chapter's staged image-bubble folder run on a worker, never on the GUI thread.
///
/// Like [`ImageBubbleFilePick`], the Translation tab keeps ONE slot for it
/// (`TranslationTabState::image_bubble_save`), shared by the canvas footer and this panel's
/// cards, and resolves the result once per frame (`tab/characters.rs::poll_image_bubble_save`).
/// The Paste and «choose file» buttons are disabled while a pick or a save is in flight, so a
/// finished pick always finds the slot free.
pub struct ImageBubbleSave {
    bubble_id: i64,
    rx: std::sync::mpsc::Receiver<Result<PathBuf, String>>,
}

impl ImageBubbleSave {
    /// Starts the job for `bubble_id` from `source`, writing into `project`'s staged
    /// image-bubble folder; `ctx` is repainted when it ends.
    ///
    /// # Errors
    /// A localized message when the worker thread cannot be started (logged).
    pub fn start(ctx: &egui::Context, project: &ProjectData, bubble_id: i64, source: ImageBubbleSource) -> Result<Self, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let dir = image_bubbles_dir(project);
        let repaint_ctx = ctx.clone();
        ms_thread::Builder::new()
            .name("ms-image-bubble-save".to_owned())
            .spawn(move || {
                let result = match &source {
                    ImageBubbleSource::Clipboard => save_clipboard_image_bubble(&dir, bubble_id),
                    ImageBubbleSource::File(file) => copy_image_bubble_file(&dir, bubble_id, file),
                };
                if let Err(err) = &result {
                    ms_log::runtime_log::log_warn(format!("[translation] image bubble {bubble_id}: {source:?} not saved into {}: {err}", dir.display()));
                }
                // A closed receiver means the tab dropped the job (closed): nothing waits for it.
                if tx.send(result).is_err() {
                    ms_log::runtime_log::log_info(format!("[translation] image bubble {bubble_id}: save result discarded, the tab no longer waits for it"));
                }
                repaint_ctx.request_repaint();
            })
            .map_err(|err| {
                ms_log::runtime_log::log_error(format!("[translation] image bubble {bubble_id}: could not start the save worker: {err}"));
                tf!("translation.image_io.save_worker_start_error", err = err)
            })?;
        Ok(Self { bubble_id, rx })
    }

    /// The bubble the saved file is for.
    #[must_use]
    pub fn bubble_id(&self) -> i64 {
        self.bubble_id
    }

    /// `None` while the job runs; its result exactly once: the saved file, or a localized
    /// error (also when the worker ended without answering).
    pub fn poll(&mut self) -> Option<Result<PathBuf, String>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                ms_log::runtime_log::log_error(format!("[translation] image bubble {}: the save worker ended without a result", self.bubble_id));
                Some(Err(t!("translation.image_io.save_worker_lost_error").to_string()))
            }
        }
    }
}

/// Atomic replace of an image-bubble file, creating the folder first.
fn write_image_bubble_bytes(path: &Path, bytes: &[u8]) -> Result<(), ms_atomic_file::AtomicWriteError> {
    let options = ms_atomic_file::AtomicWriteOptions { create_parent: true, ..ms_atomic_file::AtomicWriteOptions::new(ms_atomic_file::Durability::Contents) };
    ms_atomic_file::write_atomic_with(path, bytes, &options)
}

/// Copies the picked `source` as `dir/image_bubble_{bubble_id}.{ext}` (its extension, `png`
/// without one; the folder is created, the file replaced atomically). Worker thread only.
fn copy_image_bubble_file(dir: &Path, bubble_id: i64, source: &Path) -> Result<PathBuf, String> {
    if !source.is_file() {
        return Err(tf!("translation.image_io.file_not_found_error", source = source.display()));
    }
    let ext = source
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("png");
    let path = dir.join(format!("image_bubble_{bubble_id}.{ext}"));
    let copy_error = |err: &dyn std::fmt::Display| tf!("translation.image_io.copy_error", source = source.display(), path = path.display(), err = err);
    let bytes = fs::read(source).map_err(|err| copy_error(&err))?;
    write_image_bubble_bytes(&path, &bytes).map_err(|err| copy_error(&err))?;
    Ok(path)
}

/// Reads the clipboard image and writes it as `dir/image_bubble_{bubble_id}.png` (the folder
/// is created; the file is replaced atomically). Worker thread only: clipboard read, PNG
/// encode and file I/O. Returns the written path or a localized error naming the cause.
fn save_clipboard_image_bubble(dir: &Path, bubble_id: i64) -> Result<PathBuf, String> {
    write_image_bubble_png(dir, bubble_id, paste_image::read_image_from_clipboard()?)
}

/// Encodes `clipboard_image` as PNG and atomically writes it as `dir/image_bubble_{bubble_id}.png`
/// (creating `dir`). Worker thread only. Errors are localized and name the cause.
fn write_image_bubble_png(dir: &Path, bubble_id: i64, clipboard_image: paste_image::ClipboardImage) -> Result<PathBuf, String> {
    let width = u32::try_from(clipboard_image.width)
        .map_err(|_| t!("translation.image_io.clipboard_too_wide_error").to_string())?;
    let height = u32::try_from(clipboard_image.height)
        .map_err(|_| t!("translation.image_io.clipboard_too_tall_error").to_string())?;
    let Some(image) = image::RgbaImage::from_raw(width, height, clipboard_image.rgba) else {
        return Err(t!("translation.image_io.clipboard_size_mismatch_error").to_string());
    };
    let path = dir.join(format!("image_bubble_{bubble_id}.png"));
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|err| tf!("translation.image_io.save_error", path = path.display(), err = err))?;
    write_image_bubble_bytes(&path, png.get_ref())
        .map_err(|err| tf!("translation.image_io.save_error", path = path.display(), err = err))?;
    Ok(path)
}

/// Display placeholder + sentinel for "no character selected" in the footer
/// picker. Runtime (not `const`) because `t!` is not const. Never persisted:
/// callers filter these values out before storing a character name.
#[must_use]
pub fn footer_no_character() -> &'static str {
    t!("translation.bubbles.footer_no_character")
}

/// Display placeholder + sentinel for "no characters available". Runtime (not
/// `const`) because `t!` is not const; never persisted (filtered before save).
#[must_use]
pub fn footer_no_characters() -> &'static str {
    t!("translation.bubbles.footer_no_characters")
}
const BUBBLES_PANEL_TEXT_DEBOUNCE_SECS: f64 = 0.30;
/// How long a flushed text may take to show in `project.bubbles` before the record wins. A normal
/// write takes two frames, so this only ends the cases that cannot be told apart from "not
/// arrived yet", see [`SentPanelTexts`].
const BUBBLES_PANEL_SENT_TEXT_TIMEOUT_SECS: f64 = 0.5;

#[derive(Debug, Clone)]
pub struct BubbleFooterState {
    pub bubble_order: i32,
    pub is_known_character: bool,
    pub character_name: String,
    pub clarification: String,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
enum BubblesSearchScope {
    #[default]
    All,
    Original,
    Translation,
}

impl BubblesSearchScope {
    fn title(self) -> &'static str {
        match self {
            BubblesSearchScope::All => t!("translation.bubbles.search_scope_everywhere"),
            BubblesSearchScope::Original => t!("translation.common.original_label"),
            BubblesSearchScope::Translation => t!("translation.common.translation_label"),
        }
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
struct BubblesPanelFilters {
    query: String,
    page: Option<usize>,
    character: Option<String>,
    scope: BubblesSearchScope,
}

#[derive(Debug, Clone)]
struct BubblePanelEditorState {
    text: String,
    original_text: String,
    bubble_order: i32,
    is_known_character: bool,
    character_name: String,
    clarification: String,
    text_lc: String,
    original_text_lc: String,
    character_name_lc: String,
}

impl BubblePanelEditorState {
    fn from_bubble(bubble: &Bubble, footer: BubbleFooterState) -> Self {
        Self {
            text: bubble.text.clone(),
            original_text: bubble.original_text.clone(),
            bubble_order: footer.bubble_order,
            is_known_character: footer.is_known_character,
            character_name: footer.character_name.clone(),
            clarification: footer.clarification,
            text_lc: bubble.text.to_lowercase(),
            original_text_lc: bubble.original_text.to_lowercase(),
            character_name_lc: footer.character_name.to_lowercase(),
        }
    }

    fn footer_state(&self) -> BubbleFooterState {
        BubbleFooterState {
            bubble_order: self.bubble_order,
            is_known_character: self.is_known_character,
            character_name: self.character_name.clone(),
            clarification: self.clarification.clone(),
        }
    }

    fn refresh_text_lc(&mut self) {
        self.text_lc = self.text.to_lowercase();
    }

    fn refresh_original_text_lc(&mut self) {
        self.original_text_lc = self.original_text.to_lowercase();
    }

    fn refresh_character_name_lc(&mut self) {
        self.character_name_lc = self.character_name.to_lowercase();
    }

    fn sync_texts_from_project(&mut self, text: &str, original_text: &str) -> bool {
        let mut changed = false;
        if self.text != text {
            self.text.clear();
            self.text.push_str(text);
            self.refresh_text_lc();
            changed = true;
        }
        if self.original_text != original_text {
            self.original_text.clear();
            self.original_text.push_str(original_text);
            self.refresh_original_text_lc();
            changed = true;
        }
        changed
    }

    fn sync_footer_from_state(&mut self, footer: BubbleFooterState) -> bool {
        let mut changed = false;
        if self.bubble_order != footer.bubble_order {
            self.bubble_order = footer.bubble_order;
            changed = true;
        }
        if self.is_known_character != footer.is_known_character {
            self.is_known_character = footer.is_known_character;
            changed = true;
        }
        if self.character_name != footer.character_name {
            self.character_name = footer.character_name;
            self.refresh_character_name_lc();
            changed = true;
        }
        if self.clarification != footer.clarification {
            self.clarification = footer.clarification;
            changed = true;
        }
        changed
    }
}

/// The texts `flush_text_updates` sent for one bubble, kept while `project.bubbles` is behind.
///
/// A flushed text reaches the model on the canvas' next draw and the project copy on the frame
/// after that. Until then the record is OLDER than the editor, and following it would revert the
/// user's text and let a keystroke build on the old one. The protection ends by itself: the record
/// shows the sent texts, the bubble is gone, the record differs from BOTH the sent texts and the
/// record seen at the flush (a newer write, such as an undo past the edit or a merge into the
/// bubble, which wins at once), or the timeout passed. The record seen at the flush is what tells
/// "not arrived yet" from "overwritten": only it can mean the former. It cannot tell an undo back
/// to exactly that record, or a write that never lands (the canvas holds its upsert, an image
/// bubble's canonical text lives in its areas); the bound
/// [`BUBBLES_PANEL_SENT_TEXT_TIMEOUT_SECS`] gives those to the record. A bound in time rather than
/// an allocation change, because any other bubble's edit moves the allocation too.
#[derive(Debug, Clone)]
struct SentPanelTexts {
    text: String,
    original_text: String,
    record_text: String,
    record_original_text: String,
    /// `egui::InputState::time` of the flush, seconds.
    sent_at_s: f64,
}

impl SentPanelTexts {
    /// Whether the editor must still wait for this send, given the bubble's current `record`
    /// (`None` = gone) at time `now_s`.
    #[must_use]
    fn still_awaited(&self, record: Option<&Bubble>, now_s: f64) -> bool {
        let Some(record) = record else {
            return false;
        };
        let arrived = record.text == self.text && record.original_text == self.original_text;
        let unchanged = record.text == self.record_text && record.original_text == self.record_original_text;
        !arrived && unchanged && now_s - self.sent_at_s < BUBBLES_PANEL_SENT_TEXT_TIMEOUT_SECS
    }
}

#[derive(Debug)]
pub struct BubblesPanelState {
    filters_draft: BubblesPanelFilters,
    filters_applied: BubblesPanelFilters,
    filters_applied_query_lc: String,
    filters_applied_character_lc: Option<String>,
    editor: HashMap<i64, BubblePanelEditorState>,
    pending_text_flush_at: HashMap<i64, f64>,
    /// Flushed texts `project.bubbles` does not show yet; a bubble here keeps its editor text.
    sent_texts: HashMap<i64, SentPanelTexts>,
    /// The `project.bubbles` allocation the editors were last synced from. Held, not just its
    /// address, so a freed allocation cannot alias a new one (same reasoning as
    /// `ms_canvas::HookBubblesKey`). A different allocation means the shared list changed in any
    /// way (page, order, ids): both caches below are derived from it and go dirty.
    synced_bubbles: Option<Arc<Vec<Bubble>>>,
    visible_cache: Vec<usize>,
    visible_cache_dirty: bool,
    character_options_cache: Vec<String>,
    character_options_dirty: bool,
}

impl Default for BubblesPanelState {
    fn default() -> Self {
        Self {
            filters_draft: BubblesPanelFilters::default(),
            filters_applied: BubblesPanelFilters::default(),
            filters_applied_query_lc: String::new(),
            filters_applied_character_lc: None,
            editor: HashMap::new(),
            pending_text_flush_at: HashMap::new(),
            sent_texts: HashMap::new(),
            synced_bubbles: None,
            visible_cache: Vec::new(),
            visible_cache_dirty: true,
            character_options_cache: Vec::new(),
            character_options_dirty: true,
        }
    }
}

pub struct BubblesPanelContext<'a> {
    pub character_names: &'a [String],
    pub footer_overrides: &'a mut HashMap<i64, BubbleFooterState>,
    pub pending_footer_patches: &'a mut HashMap<i64, Map<String, Value>>,
    pub pending_footer_patch_changed_at: &'a mut HashMap<i64, f64>,
    /// The footer patches the tab flushed on this frame (the record does not show them yet),
    /// read by the image controls after the queued patch (see [`image_control_source`]).
    pub footer_patches_in_flight: &'a HashMap<i64, Map<String, Value>>,
    pub pending_characters_refresh: &'a mut bool,
    pub last_is_known_character: &'a mut bool,
    pub last_character_name: &'a mut String,
    pub last_clarification: &'a mut String,
    pub last_page_idx: &'a mut i64,
    pub last_bubble_order: &'a mut i32,
    /// The tab's one «choose file» slot for external image bubbles (see [`ImageBubbleFilePick`]).
    pub image_bubble_pick: &'a mut Option<ImageBubbleFilePick>,
    /// The tab's one «save the image-bubble file» slot (paste or picked-file copy, see
    /// [`ImageBubbleSave`]).
    pub image_bubble_save: &'a mut Option<ImageBubbleSave>,
    /// This frame's input (`None` outside the tab's draw): the card menu gesture.
    pub input: Option<&'a InputFrame>,
    /// Known source page sizes `[w, h]` by page index (the tab's `known_page_sizes`): the
    /// default page-crop rect is sized from them, never from a disk read.
    pub known_page_sizes: &'a HashMap<usize, [u32; 2]>,
}

/// Read-only inputs shared by every bubble card of one panel frame: the egui context (clipboard
/// copy / paste), the open project and the frame time in seconds (`egui::InputState::time`) that
/// stamps queued patches and text flushes.
#[derive(Clone, Copy)]
struct BubbleCardFrame<'a> {
    ctx: &'a egui::Context,
    project: &'a ProjectData,
    now_s: f64,
}

/// Which class-dependent rows one bubble card draws.
///
/// The shared rows (page/id header, class selector, replica-order spin box, move/delete actions)
/// are unconditional; this struct covers only the parts that differ per [`BubbleClass`].
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct BubbleCardBody {
    /// Draw ONE single-line field bound to `Bubble.text` and no ORIGINAL field.
    single_line_text: bool,
    /// Draw the image-source / description controls.
    image_controls: bool,
    /// Draw the character (speaker) controls.
    character_controls: bool,
    /// Offer the per-bubble «Перевести» action.
    translate_action: bool,
}

impl BubbleCardBody {
    /// Resolves the card shape for `class`.
    ///
    /// Exhaustive over [`BubbleClass`] on purpose: a new class must state what its card shows
    /// instead of silently inheriting the text-bubble layout.
    #[must_use]
    fn for_class(class: BubbleClass) -> Self {
        match class {
            BubbleClass::Text => Self {
                single_line_text: false,
                image_controls: false,
                character_controls: true,
                translate_action: true,
            },
            BubbleClass::Image => Self {
                single_line_text: false,
                image_controls: true,
                character_controls: false,
                translate_action: true,
            },
            // A hint is a one-line author note: it has no original, no speaker and no image
            // source, and it is never sent to a translator (it is not a replica).
            BubbleClass::Hint => Self {
                single_line_text: true,
                image_controls: false,
                character_controls: false,
                translate_action: false,
            },
        }
    }
}

pub fn draw_bubbles_panel(
    state: &mut BubblesPanelState,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    canvas: &mut CanvasView,
    project: &ProjectData,
    panel_ctx: &mut BubblesPanelContext<'_>,
) {
    state.draw(ui, ctx, canvas, project, panel_ctx);
}

impl BubblesPanelState {
    /// Ends the protection of the sent texts that no longer wait for `bubbles` (the project's
    /// list), then writes the texts past their debounce through `canvas`.
    ///
    /// A bubble whose write `canvas` refused (it no longer holds the bubble) is logged and gets
    /// no protection: nothing is on its way, so the record stays the truth. Runs every frame the
    /// tab is drawn, panel drawn or not, so a protection always ends within its timeout.
    pub fn flush_text_updates(&mut self, canvas: &mut CanvasView, bubbles: &[Bubble], now_s: f64) {
        self.sent_texts.retain(|bubble_id, sent| sent.still_awaited(bubbles.iter().find(|bubble| bubble.id == *bubble_id), now_s));
        if self.pending_text_flush_at.is_empty() {
            return;
        }
        let ready = self
            .pending_text_flush_at
            .iter()
            .filter_map(|(bubble_id, changed_at)| {
                if now_s - *changed_at >= BUBBLES_PANEL_TEXT_DEBOUNCE_SECS {
                    Some(*bubble_id)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for bubble_id in ready {
            self.send_pending_text(canvas, bubbles, bubble_id, now_s);
        }
    }

    /// Sends the texts that still wait for their debounce, of the bubbles `scope` names, through
    /// `canvas` now, exactly as their debounce would ([`Self::flush_text_updates`]); named ids
    /// without a pending text are left alone. The canvas asks for them
    /// (`CanvasHooks::flush_bubble_text_drafts`) right before it rewrites bubbles: a merge (its two
    /// ids), so a draft becomes part of the merge instead of overwriting the merged bubble once its
    /// debounce ends; an undo / redo (`All`), so a draft becomes its own history entry instead of
    /// the step reverting an older one and the draft landing afterwards.
    pub fn flush_text_drafts(&mut self, canvas: &mut CanvasView, bubbles: &[Bubble], scope: BubbleDraftScope<'_>, now_s: f64) {
        let mut bubble_ids: Vec<i64> = match scope {
            BubbleDraftScope::Bubbles(ids) => ids.iter().copied().filter(|bubble_id| self.pending_text_flush_at.contains_key(bubble_id)).collect(),
            BubbleDraftScope::All => self.pending_text_flush_at.keys().copied().collect(),
        };
        // Deterministic order (the map's iteration order is not); the writes are independent.
        bubble_ids.sort_unstable();
        for bubble_id in bubble_ids {
            self.send_pending_text(canvas, bubbles, bubble_id, now_s);
        }
    }

    /// Ends the debounce of `bubble_id` and writes its editor texts through `canvas`, protecting
    /// the editor until they arrived ([`SentPanelTexts`], keyed on the record in `bubbles`). A
    /// write `canvas` refuses (it no longer holds the bubble) is logged and gets no protection.
    fn send_pending_text(&mut self, canvas: &mut CanvasView, bubbles: &[Bubble], bubble_id: i64, now_s: f64) {
        self.pending_text_flush_at.remove(&bubble_id);
        let Some(editor) = self.editor.get(&bubble_id) else {
            return;
        };
        if !canvas.set_bubble_texts_from_panel(bubble_id, Some(editor.text.clone()), Some(editor.original_text.clone()), now_s, true) {
            ms_log::runtime_log::log_warn(format!("[translation::bubbles_panel] text flush refused: the canvas no longer holds bubble {bubble_id}"));
            return;
        }
        if let Some(record) = bubbles.iter().find(|bubble| bubble.id == bubble_id) {
            let sent = SentPanelTexts {
                text: editor.text.clone(),
                original_text: editor.original_text.clone(),
                record_text: record.text.clone(),
                record_original_text: record.original_text.clone(),
                sent_at_s: now_s,
            };
            self.sent_texts.insert(bubble_id, sent);
        }
    }

    pub fn has_pending_text_updates(&self) -> bool {
        !self.pending_text_flush_at.is_empty()
    }

    /// Whether a flushed text still waits for its record. Bounded in time, so a repaint driven
    /// by this ends by itself (see [`Self::flush_text_updates`]).
    #[must_use]
    pub fn has_sent_texts_awaiting_record(&self) -> bool {
        !self.sent_texts.is_empty()
    }

    fn draw(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        canvas: &mut CanvasView,
        project: &ProjectData,
        panel_ctx: &mut BubblesPanelContext<'_>,
    ) {
        self.sync_editor_from_project(&project.bubbles, panel_ctx.footer_overrides);

        ui.horizontal(|ui| {
            if ui.button(t!("translation.common.refresh_button")).clicked() {
                self.editor.clear();
                self.pending_text_flush_at.clear();
                self.sent_texts.clear();
                self.visible_cache_dirty = true;
                self.character_options_dirty = true;
                self.sync_editor_from_project(&project.bubbles, panel_ctx.footer_overrides);
            }
        });

        ui.add_space(2.0);
        let character_options = self.character_options(project).to_vec();
        let draft_before = self.filters_draft.clone();

        ui.horizontal_wrapped(|ui| {
            let character_title = self
                .filters_draft
                .character
                .as_ref()
                .cloned()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| t!("translation.bubbles.all_characters").to_string());
            WheelComboBox::from_id_salt("translation_bubbles_panel_character_filter")
                .selected_text(character_title)
                .width(170.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.filters_draft.character, None, t!("translation.bubbles.all_characters"));
                    for name in &character_options {
                        ui.selectable_value(
                            &mut self.filters_draft.character,
                            Some(name.clone()),
                            name,
                        );
                    }
                });

            WheelComboBox::from_id_salt("translation_bubbles_panel_scope_filter")
                .selected_text(self.filters_draft.scope.title())
                .width(120.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.filters_draft.scope,
                        BubblesSearchScope::All,
                        BubblesSearchScope::All.title(),
                    );
                    ui.selectable_value(
                        &mut self.filters_draft.scope,
                        BubblesSearchScope::Original,
                        BubblesSearchScope::Original.title(),
                    );
                    ui.selectable_value(
                        &mut self.filters_draft.scope,
                        BubblesSearchScope::Translation,
                        BubblesSearchScope::Translation.title(),
                    );
                });
        });

        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.filters_draft.query)
                    .desired_width(180.0)
                    .hint_text(t!("translation.bubbles.search_placeholder")),
            );

            let page_title = self
                .filters_draft
                .page
                .map(|idx| tf!("translation.bubbles.page_number", idx = idx + 1))
                .unwrap_or_else(|| t!("translation.bubbles.all_pages").to_string());
            WheelComboBox::from_id_salt("translation_bubbles_panel_page_filter")
                .selected_text(page_title)
                .width(140.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.filters_draft.page, None, t!("translation.bubbles.all_pages"));
                    for idx in 0..project.pages.len() {
                        ui.selectable_value(
                            &mut self.filters_draft.page,
                            Some(idx),
                            tf!("translation.bubbles.page_number", idx = idx + 1),
                        );
                    }
                });
        });

        if self.filters_draft != draft_before {
            self.filters_applied.query = self.filters_draft.query.trim().to_string();
            self.filters_applied.page = self.filters_draft.page;
            self.filters_applied.scope = self.filters_draft.scope;
            self.filters_applied.character = self
                .filters_draft
                .character
                .as_ref()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            self.filters_applied_query_lc = self.filters_applied.query.to_lowercase();
            self.filters_applied_character_lc = self
                .filters_applied
                .character
                .as_ref()
                .map(|value| value.to_lowercase());
            self.visible_cache_dirty = true;
        }

        ui.separator();
        self.ensure_visible_cache(project);

        ui.label(tf!("translation.bubbles.visible_count_status", shown = self.visible_cache.len(), total = project.bubbles.len()));
        ui.add_space(4.0);

        let frame = BubbleCardFrame { ctx, project, now_s: ctx.input(|i| i.time) };
        let visible_indices = self.visible_cache.clone();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for bubble_idx in visible_indices.iter().copied() {
                    let Some(bubble) = project.bubbles.get(bubble_idx) else {
                        continue;
                    };
                    self.draw_card(ui, frame, canvas, bubble, panel_ctx);
                    ui.add_space(8.0);
                }
            });
    }

    /// Draws one bubble card for `bubble` and applies its edits: card actions go to `canvas`,
    /// footer / ImageBubble patches are queued in `panel_ctx`, editor state is kept in `self`.
    fn draw_card(
        &mut self,
        ui: &mut egui::Ui,
        frame: BubbleCardFrame<'_>,
        canvas: &mut CanvasView,
        bubble: &Bubble,
        panel_ctx: &mut BubblesPanelContext<'_>,
    ) {
        let BubbleCardFrame { ctx, project, now_s } = frame;
        let bubble_id = bubble.id;
        let mut bubble_class = bubble
            .bubble_class
            .as_deref()
            .map(BubbleClass::from_str)
            .unwrap_or(BubbleClass::Text);
        let footer = footer_state_for_bubble(panel_ctx.footer_overrides, bubble);
        let placed = bubble.side.is_some() && bubble.img_idx < project.pages.len();
        let mut translation_changed = false;
        let mut original_changed = false;
        let mut text_search_dirty = false;
        let mut character_dirty = false;
        let mut move_clicked = false;
        let mut copy_original_clicked = false;
        let mut copy_translation_clicked = false;
        let mut paste_original_clicked = false;
        let mut paste_translation_clicked = false;
        let mut translate_clicked = false;
        let mut delete_clicked = false;
        let mut class_changed = false;
        let mut image_error: Option<String> = None;
        let mut footer_state;
        let allow_paste = canvas.editable;

        {
            let editor = self
                .editor
                .entry(bubble_id)
                .or_insert_with(|| BubblePanelEditorState::from_bubble(bubble, footer));

            // The card's own Ui senses clicks BEHIND its widgets (a `Ui`'s widget is registered
            // when it is created, before its children; `Frame::show`'s response is hover-only
            // and allocated after them), so the buttons and fields keep their clicks and a click
            // on the card's background reaches the card menu gesture.
            let card_response = ui.scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgb(31, 31, 31))
                    .stroke(Stroke::new(1.0, Color32::from_gray(60)))
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if placed {
                                ui.strong(tf!("translation.bubbles.image_number", bubble = bubble.img_idx.saturating_add(1)));
                            } else {
                                ui.colored_label(ms_theme::status::ERROR, t!("translation.bubbles.not_bound"));
                            }
                            ui.label(format!("#{}", bubble_id));
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label(t!("translation.bubbles.class_label"));
                            if ui
                                .selectable_label(bubble_class == BubbleClass::Text, "TextBubble")
                                .clicked()
                            {
                                bubble_class = BubbleClass::Text;
                                class_changed = true;
                            }
                            if ui
                                .selectable_label(bubble_class == BubbleClass::Image, "ImageBubble")
                                .clicked()
                            {
                                bubble_class = BubbleClass::Image;
                                class_changed = true;
                            }
                            if ui
                                .selectable_label(
                                    bubble_class == BubbleClass::Hint,
                                    t!("translation.bubbles.class_hint_label"),
                                )
                                .clicked()
                            {
                                bubble_class = BubbleClass::Hint;
                                class_changed = true;
                            }
                        });

                        // Resolved AFTER the selector so a class switch reshapes the card in the same
                        // frame it is clicked (matching the pre-existing ImageBubble behavior).
                        let card_body = BubbleCardBody::for_class(bubble_class);

                        ui.add_space(4.0);
                        if card_body.single_line_text {
                            // A hint owns exactly ONE canonical line, stored in `Bubble.text`;
                            // `original_text` stays empty for the class, so the ORIGINAL field is
                            // dropped and the line is single-line, mirroring the canvas hint card.
                            let hint_resp = ui.add(
                                egui::TextEdit::singleline(&mut editor.text)
                                    .hint_text(t!("canvas.bubble.hint_text_placeholder")),
                            );
                            if hint_resp.changed() {
                                translation_changed = true;
                                text_search_dirty = true;
                                editor.refresh_text_lc();
                            }
                        } else {
                            let translated_resp = ui.add(
                                egui::TextEdit::multiline(&mut editor.text)
                                    .desired_rows(3)
                                    .hint_text(t!("translation.common.translation_label")),
                            );
                            if translated_resp.changed() {
                                translation_changed = true;
                                text_search_dirty = true;
                                editor.refresh_text_lc();
                            }

                            ui.add_space(4.0);
                            ui.label(egui::RichText::new(t!("translation.bubbles.original_field_label")).small());
                            let original_resp = ui.add(
                                egui::TextEdit::multiline(&mut editor.original_text)
                                    .desired_rows(2)
                                    .hint_text(t!("translation.bubbles.original_placeholder")),
                            );
                            if original_resp.changed() {
                                original_changed = true;
                                text_search_dirty = true;
                                editor.refresh_original_text_lc();
                            }
                        }

                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(t!("translation.bubbles.order_label"));
                            let mut bubble_order = editor.bubble_order;
                            let order_resp = ui.add(
                                WheelSpinBox::new(&mut bubble_order)
                                    .range(0..=100_000)
                                    .speed(0.25),
                            );
                            if order_resp.changed() {
                                editor.bubble_order = bubble_order.clamp(0, 100_000);
                                queue_footer_patch(
                                    panel_ctx.pending_footer_patches,
                                    panel_ctx.pending_footer_patch_changed_at,
                                    bubble_id,
                                    "bubble_order",
                                    Value::Number(editor.bubble_order.into()),
                                    now_s,
                                );
                                *panel_ctx.last_page_idx = bubble.img_idx as i64;
                                *panel_ctx.last_bubble_order = editor.bubble_order;
                            }
                        });

                        // Class dispatch AFTER the order spin box: every class keeps the replica order,
                        // but the rows below it differ (see `BubbleCardBody`).
                        if card_body.image_controls {
                            Self::draw_image_bubble_controls(
                                ui,
                                project,
                                bubble,
                                bubble_id,
                                now_s,
                                panel_ctx,
                                &mut image_error,
                            );
                        } else if card_body.character_controls {
                            ui.horizontal_wrapped(|ui| {
                                let known_resp = ui
                                    .checkbox(&mut editor.is_known_character, t!("translation.bubbles.nominative_case_label"))
                                    .on_hover_text(
                                        t!("translation.bubbles.character_name_hint"),
                                    );
                                if known_resp.changed() {
                                    queue_footer_patch(
                                        panel_ctx.pending_footer_patches,
                                        panel_ctx.pending_footer_patch_changed_at,
                                        bubble_id,
                                        "is_known_character",
                                        Value::Bool(editor.is_known_character),
                                        now_s,
                                    );
                                    let prev_character_name = editor.character_name.clone();
                                    if editor.is_known_character {
                                        if panel_ctx.character_names.is_empty() {
                                            editor.character_name.clear();
                                        } else if editor.character_name == footer_no_characters()
                                            || !panel_ctx
                                                .character_names
                                                .iter()
                                                .any(|item| item == &editor.character_name)
                                        {
                                            editor.character_name =
                                                panel_ctx.character_names[0].clone();
                                        }
                                        if editor.character_name == footer_no_characters() {
                                            editor.character_name.clear();
                                        }
                                    }
                                    if editor.character_name != prev_character_name {
                                        editor.refresh_character_name_lc();
                                        character_dirty = true;
                                    }
                                    queue_footer_patch(
                                        panel_ctx.pending_footer_patches,
                                        panel_ctx.pending_footer_patch_changed_at,
                                        bubble_id,
                                        "character_name",
                                        Value::String(editor.character_name.clone()),
                                        now_s,
                                    );
                                    *panel_ctx.last_is_known_character = editor.is_known_character;
                                    *panel_ctx.last_character_name = editor.character_name.clone();
                                }
                            });

                            ui.horizontal_wrapped(|ui| {
                                if editor.is_known_character {
                                    if panel_ctx.character_names.is_empty() {
                                        ui.label(footer_no_characters());
                                    } else {
                                        let mut selected_name = editor.character_name.clone();
                                        WheelComboBox::from_id_salt((
                                            "translation_bubbles_panel_character",
                                            bubble_id,
                                        ))
                                        .selected_text(if selected_name.trim().is_empty() {
                                            footer_no_character().to_string()
                                        } else {
                                            selected_name.clone()
                                        })
                                        .width(160.0)
                                        .show_ui(ui, |ui| {
                                            for item in panel_ctx.character_names {
                                                ui.selectable_value(
                                                    &mut selected_name,
                                                    item.clone(),
                                                    item,
                                                );
                                            }
                                        });
                                        if selected_name != editor.character_name {
                                            editor.character_name = selected_name;
                                            editor.refresh_character_name_lc();
                                            character_dirty = true;
                                            queue_footer_patch(
                                                panel_ctx.pending_footer_patches,
                                                panel_ctx.pending_footer_patch_changed_at,
                                                bubble_id,
                                                "character_name",
                                                Value::String(editor.character_name.clone()),
                                                now_s,
                                            );
                                            if !editor.clarification.is_empty() {
                                                editor.clarification.clear();
                                                queue_footer_patch(
                                                    panel_ctx.pending_footer_patches,
                                                    panel_ctx.pending_footer_patch_changed_at,
                                                    bubble_id,
                                                    "clarification",
                                                    Value::String(String::new()),
                                                    now_s,
                                                );
                                            }
                                            *panel_ctx.last_character_name =
                                                editor.character_name.clone();
                                            panel_ctx.last_clarification.clear();
                                        }
                                    }

                                    if ui
                                        .small_button("↻")
                                        .on_hover_text(t!("translation.bubbles.refresh_characters_tooltip"))
                                        .clicked()
                                    {
                                        *panel_ctx.pending_characters_refresh = true;
                                    }

                                    let clarification_resp = ui.add(
                                        egui::TextEdit::singleline(&mut editor.clarification)
                                            .hint_text(t!("translation.bubbles.clarification_placeholder"))
                                            .desired_width(150.0),
                                    );
                                    if clarification_resp.changed() {
                                        queue_footer_patch(
                                            panel_ctx.pending_footer_patches,
                                            panel_ctx.pending_footer_patch_changed_at,
                                            bubble_id,
                                            "clarification",
                                            Value::String(editor.clarification.clone()),
                                            now_s,
                                        );
                                        *panel_ctx.last_clarification = editor.clarification.clone();
                                    }
                                } else {
                                    let character_resp = ui.add(
                                        egui::TextEdit::singleline(&mut editor.character_name)
                                            .hint_text(t!("translation.bubbles.character_name_placeholder"))
                                            .desired_width(180.0),
                                    );
                                    if character_resp.changed() {
                                        editor.refresh_character_name_lc();
                                        character_dirty = true;
                                        queue_footer_patch(
                                            panel_ctx.pending_footer_patches,
                                            panel_ctx.pending_footer_patch_changed_at,
                                            bubble_id,
                                            "character_name",
                                            Value::String(editor.character_name.clone()),
                                            now_s,
                                        );
                                        *panel_ctx.last_character_name = editor.character_name.clone();
                                    }
                                }
                            });
                        }

                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            let move_btn = if canvas.is_bubble_move_mode_active(bubble_id) {
                                t!("translation.bubbles.cancel_move_button")
                            } else if placed {
                                t!("translation.bubbles.move_button")
                            } else {
                                t!("translation.bubbles.place_button")
                            };
                            if ui.small_button(move_btn).clicked() {
                                move_clicked = true;
                            }
                            // A hint is not a replica: translating it would overwrite the author's own
                            // note with machine output, so the action is not offered for that class.
                            if card_body.translate_action
                                && ui.small_button(t!("translation.common.translate_button")).clicked()
                            {
                                translate_clicked = true;
                            }
                            if ui.small_button(t!("translation.common.delete_button")).clicked() {
                                delete_clicked = true;
                            }
                        });
                    });
            })
            .response;

            let menu_hit = panel_ctx.input.and_then(|input| input.gesture_for(&card_response, &[(crate::input::TARGET_BUBBLE_CARD, true)]));
            let menu_opened = menu_hit.is_some_and(|hit| hit.action == crate::input::BUBBLE_CARD_MENU && hit.phase == HitPhase::Clicked);
            // A secondary click the menu binding does not own opens nothing (the menu may be bound
            // elsewhere); a binding on another button opens it at the pointer.
            let foreign_secondary = card_response.secondary_clicked() && !menu_opened;
            let anchor = (menu_opened && !card_response.secondary_clicked()).then(|| card_response.interact_pointer_pos().or_else(|| card_response.hover_pos())).flatten();
            if !foreign_secondary {
                ms_input::touch::context_menu_popup(&card_response, anchor).show(|ui| {
                    if ui.button(t!("translation.common.copy_original_button")).clicked() {
                        copy_original_clicked = true;
                        ui.close();
                    }
                    if ui.button(t!("translation.common.copy_translation_button")).clicked() {
                        copy_translation_clicked = true;
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(allow_paste, egui::Button::new(t!("translation.common.paste_original_button")))
                        .clicked()
                    {
                        paste_original_clicked = true;
                        ui.close();
                    }
                    if ui
                        .add_enabled(allow_paste, egui::Button::new(t!("translation.common.paste_translation_button")))
                        .clicked()
                    {
                        paste_translation_clicked = true;
                        ui.close();
                    }
                });
            }
            footer_state = editor.footer_state();
        }

        if copy_original_clicked {
            let _ = canvas.copy_bubble_text_to_clipboard(ctx, bubble_id, BubbleTextField::Original);
        }
        if copy_translation_clicked {
            let _ =
                canvas.copy_bubble_text_to_clipboard(ctx, bubble_id, BubbleTextField::Translation);
        }
        if paste_original_clicked
            && let Some(pasted_text) =
                canvas.paste_bubble_text_from_clipboard(ctx, bubble_id, BubbleTextField::Original)
        {
            if let Some(editor) = self.editor.get_mut(&bubble_id) {
                editor.original_text = pasted_text;
                editor.refresh_original_text_lc();
                footer_state = editor.footer_state();
            }
            original_changed = true;
            text_search_dirty = true;
        }
        if paste_translation_clicked {
            let mut changed = false;
            if let Some(pasted_text) = canvas.paste_bubble_text_from_clipboard(
                ctx,
                bubble_id,
                BubbleTextField::Translation,
            ) {
                if let Some(editor) = self.editor.get_mut(&bubble_id) {
                    editor.text = pasted_text;
                    editor.refresh_text_lc();
                    footer_state = editor.footer_state();
                }
                translation_changed = true;
                text_search_dirty = true;
                changed = true;
            }
            if changed {
                queue_footer_patch(
                    panel_ctx.pending_footer_patches,
                    panel_ctx.pending_footer_patch_changed_at,
                    bubble_id,
                    "translation_status",
                    Value::String("translated".to_string()),
                    now_s,
                );
            }
        }

        if translation_changed || original_changed {
            self.pending_text_flush_at.insert(bubble_id, now_s);
            self.sent_texts.remove(&bubble_id);
        }
        if text_search_dirty {
            self.visible_cache_dirty = true;
        }

        if move_clicked {
            let _ = canvas.toggle_move_mode_for_bubble(bubble_id);
        }
        if translate_clicked {
            let _ = canvas.request_translate_bubble(bubble_id);
        }
        if delete_clicked {
            let _ = canvas.request_delete_bubble(bubble_id);
        }
        if class_changed {
            let converted = canvas.set_bubble_class_for_bid(bubble_id, bubble_class);
            if converted && bubble_class == BubbleClass::Hint {
                // Mirror the canvas-side normalization (`set_bubble_class_for_bid`) into this
                // panel's editor buffer: a hint owns ONE line in `text`, so a blank `text` takes
                // over the original. Without the mirror the card would show the stale pair until
                // the model round-trips back through `sync_editor_from_project`, and a still
                // pending debounced text flush would write it back.
                if let Some(editor) = self.editor.get_mut(&bubble_id)
                    && editor.text.trim().is_empty()
                {
                    editor.text = std::mem::take(&mut editor.original_text);
                    editor.refresh_text_lc();
                    editor.refresh_original_text_lc();
                    self.visible_cache_dirty = true;
                }
            }
            // The hint visibility flag is NOT patched here: `set_bubble_class_for_bid` seeds the
            // runtime mirror from the same user-level default, and the per-frame
            // `flush_bubble_upserts_to_model` owns writing (and, on the way out, removing)
            // `extra["hint_show_outside_translation"]`. One writer, one source of truth.
            let mut patch = Map::new();
            if bubble_class == BubbleClass::Image {
                patch.insert(
                    "image_source_type".to_string(),
                    Value::String("external".to_string()),
                );
                patch.insert("description".to_string(), Value::String(String::new()));
            }
            if !patch.is_empty() {
                for (field, value) in patch {
                    queue_footer_patch(
                        panel_ctx.pending_footer_patches,
                        panel_ctx.pending_footer_patch_changed_at,
                        bubble_id,
                        &field,
                        value,
                        now_s,
                    );
                }
            }
        }
        if let Some(error) = image_error {
            ui.colored_label(ms_theme::status::ERROR, error);
        }
        if character_dirty {
            self.visible_cache_dirty = true;
            self.character_options_dirty = true;
        }

        keep_footer_override_while_queued(panel_ctx.footer_overrides, panel_ctx.pending_footer_patches, bubble_id, footer_state);
    }

    fn draw_image_bubble_controls(
        ui: &mut egui::Ui,
        project: &ProjectData,
        bubble: &Bubble,
        bubble_id: i64,
        now_s: f64,
        panel_ctx: &mut BubblesPanelContext<'_>,
        image_error: &mut Option<String>,
    ) {
        ui.add_space(4.0);
        // What the controls show is the user's newest edit, not the record: the queued patch, else
        // the patch flushed on this frame, else the record. Read once, before any control queues.
        let (shown_source_type, has_crop_rect, shown_crop_page_idx, mut description) = {
            let queued = panel_ctx.pending_footer_patches.get(&bubble_id);
            let in_flight = panel_ctx.footer_patches_in_flight.get(&bubble_id);
            let shown = |key: &str| image_control_source(key, queued, in_flight, &bubble.extra);
            (
                bubble_extra_string(shown("image_source_type"), "image_source_type"),
                shown("crop_rect").contains_key("crop_rect"),
                bubble_extra_i32(shown("crop_page_idx"), "crop_page_idx", i32::try_from(bubble.img_idx).unwrap_or(0)),
                bubble_extra_string(shown("description"), "description"),
            )
        };
        // An absent type reads as "external" everywhere (the canvas flush included).
        let shown_source_type = if shown_source_type.is_empty() { "external".to_string() } else { shown_source_type };
        ui.horizontal_wrapped(|ui| {
            let mut source_type = shown_source_type.clone();
            WheelComboBox::from_id_salt(("image_bubble_source_type", bubble_id))
                .selected_text(if source_type == "page_crop" {
                    t!("translation.bubbles.image_source_page_crop")
                } else {
                    t!("translation.common.image_source_external")
                })
                .width(190.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut source_type,
                        "external".to_string(),
                        t!("translation.common.image_source_external"),
                    );
                    ui.selectable_value(
                        &mut source_type,
                        "page_crop".to_string(),
                        t!("translation.bubbles.image_source_page_crop"),
                    );
                });
            // Compared with what was shown (defaulted as above), so only a user choice is queued: a
            // choice still in its debounce, or the default of a record without the key, queued
            // again every frame would restart the debounce for good.
            if shown_source_type != source_type {
                queue_footer_patch(
                    panel_ctx.pending_footer_patches,
                    panel_ctx.pending_footer_patch_changed_at,
                    bubble_id,
                    "image_source_type",
                    Value::String(source_type.clone()),
                    now_s,
                );
                if source_type == "page_crop" && !has_crop_rect {
                    queue_footer_patch(
                        panel_ctx.pending_footer_patches,
                        panel_ctx.pending_footer_patch_changed_at,
                        bubble_id,
                        "crop_rect",
                        Value::Array(default_image_crop_rect(
                            panel_ctx.known_page_sizes.get(&bubble.img_idx).copied(),
                            bubble,
                        )),
                        now_s,
                    );
                    queue_footer_patch(
                        panel_ctx.pending_footer_patches,
                        panel_ctx.pending_footer_patch_changed_at,
                        bubble_id,
                        "crop_page_idx",
                        Value::Number(u64::try_from(bubble.img_idx).unwrap_or(u64::MAX).into()),
                        now_s,
                    );
                }
            }

            if source_type == "external" {
                // Disabled while a file dialog is open or a save runs: one at a time (it may
                // belong to another bubble). The tab applies the saved file
                // (`poll_image_bubble_save`) and resolves the dialog (`poll_image_bubble_pick`).
                let busy = panel_ctx.image_bubble_pick.is_some() || panel_ctx.image_bubble_save.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new(t!("translation.common.paste_image_button")).small())
                    .clicked()
                {
                    match ImageBubbleSave::start(ui.ctx(), project, bubble_id, ImageBubbleSource::Clipboard) {
                        Ok(save) => *panel_ctx.image_bubble_save = Some(save),
                        Err(err) => *image_error = Some(err),
                    }
                }
                if ui
                    .add_enabled(!busy, egui::Button::new(t!("translation.common.choose_file_button")).small())
                    .clicked()
                {
                    *panel_ctx.image_bubble_pick = Some(ImageBubbleFilePick::request(ui.ctx(), bubble_id));
                }
            } else {
                ui.label(t!("translation.bubbles.page_field_label"));
                let mut page_number = shown_crop_page_idx.saturating_add(1);
                let max_page = i32::try_from(project.pages.len())
                    .unwrap_or(i32::MAX)
                    .max(1);
                if ui
                    .add(
                        WheelSpinBox::new(&mut page_number)
                            .range(1..=max_page)
                            .speed(0.25),
                    )
                    .changed()
                {
                    let next_idx = page_number.saturating_sub(1).clamp(0, max_page - 1);
                    queue_footer_patch(
                        panel_ctx.pending_footer_patches,
                        panel_ctx.pending_footer_patch_changed_at,
                        bubble_id,
                        "crop_page_idx",
                        Value::Number(i64::from(next_idx).into()),
                        now_s,
                    );
                }
            }
        });

        if ui
            .add(
                egui::TextEdit::multiline(&mut description)
                    .desired_rows(2)
                    .hint_text(t!("translation.common.description_label")),
            )
            .changed()
        {
            queue_footer_patch(
                panel_ctx.pending_footer_patches,
                panel_ctx.pending_footer_patch_changed_at,
                bubble_id,
                "description",
                Value::String(description),
                now_s,
            );
        }
    }

    /// Follows `bubbles` (the project's shared list), called once per drawn frame: creates and
    /// removes editors, copies texts (unless a debounced text flush of that bubble is pending or
    /// its flushed text has not arrived, [`SentPanelTexts`]: the user's draft wins) and footer fields (through `footer_overrides`, so a queued footer
    /// patch wins) into them, and marks the filter and character caches dirty when any of that
    /// changed or `bubbles` is a new allocation. A new allocation alone can matter: a move to
    /// another page or a reindexed list leaves every editor equal.
    fn sync_editor_from_project(
        &mut self,
        bubbles: &Arc<Vec<Bubble>>,
        footer_overrides: &HashMap<i64, BubbleFooterState>,
    ) {
        let mut changed = !self.synced_bubbles.as_ref().is_some_and(|held| Arc::ptr_eq(held, bubbles));
        if changed {
            self.synced_bubbles = Some(Arc::clone(bubbles));
        }
        let mut alive = HashSet::with_capacity(bubbles.len());
        for bubble in bubbles.iter() {
            let bubble_id = bubble.id;
            alive.insert(bubble_id);
            let footer = footer_state_for_bubble(footer_overrides, bubble);
            if let Some(editor) = self.editor.get_mut(&bubble_id) {
                if !self.pending_text_flush_at.contains_key(&bubble_id)
                    && !self.sent_texts.contains_key(&bubble_id)
                    && editor.sync_texts_from_project(&bubble.text, &bubble.original_text)
                {
                    changed = true;
                }
                if editor.sync_footer_from_state(footer) {
                    changed = true;
                }
                continue;
            }
            self.editor.insert(
                bubble_id,
                BubblePanelEditorState::from_bubble(bubble, footer),
            );
            changed = true;
        }

        let editor_len_before = self.editor.len();
        self.editor.retain(|bubble_id, _| alive.contains(bubble_id));
        if self.editor.len() != editor_len_before {
            changed = true;
        }

        let pending_len_before = self.pending_text_flush_at.len();
        self.pending_text_flush_at
            .retain(|bubble_id, _| alive.contains(bubble_id));
        if self.pending_text_flush_at.len() != pending_len_before {
            changed = true;
        }
        if changed {
            self.visible_cache_dirty = true;
            self.character_options_dirty = true;
        }
    }

    fn character_options(&mut self, project: &ProjectData) -> &[String] {
        if self.character_options_dirty {
            self.rebuild_character_options_cache(project);
        }
        &self.character_options_cache
    }

    fn rebuild_character_options_cache(&mut self, project: &ProjectData) {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for bubble in project.bubbles.iter() {
            let name = self
                .editor
                .get(&bubble.id)
                .map(|editor| editor.character_name.clone())
                .unwrap_or_else(|| bubble_extra_string(&bubble.extra, "character_name"));
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_lowercase();
            if seen.insert(key) {
                out.push(trimmed.to_string());
            }
        }
        out.sort_by_key(|value| value.to_lowercase());
        self.character_options_cache = out;
        self.character_options_dirty = false;
    }

    fn ensure_visible_cache(&mut self, project: &ProjectData) {
        if !self.visible_cache_dirty {
            return;
        }
        self.visible_cache.clear();
        for (idx, bubble) in project.bubbles.iter().enumerate() {
            if self
                .editor
                .get(&bubble.id)
                .is_some_and(|editor| self.matches_filters(bubble, editor))
            {
                self.visible_cache.push(idx);
            }
        }
        self.visible_cache
            .sort_by_key(|idx| project.bubbles[*idx].id);
        self.visible_cache_dirty = false;
    }

    fn matches_filters(&self, bubble: &Bubble, editor: &BubblePanelEditorState) -> bool {
        if let Some(page) = self.filters_applied.page
            && bubble.img_idx != page
        {
            return false;
        }

        if let Some(character_lc) = self.filters_applied_character_lc.as_ref()
            && editor.character_name_lc != *character_lc
        {
            return false;
        }

        if self.filters_applied_query_lc.is_empty() {
            return true;
        }
        match self.filters_applied.scope {
            BubblesSearchScope::All => {
                editor
                    .original_text_lc
                    .contains(&self.filters_applied_query_lc)
                    || editor.text_lc.contains(&self.filters_applied_query_lc)
            }
            BubblesSearchScope::Original => editor
                .original_text_lc
                .contains(&self.filters_applied_query_lc),
            BubblesSearchScope::Translation => {
                editor.text_lc.contains(&self.filters_applied_query_lc)
            }
        }
    }
}

/// The map an image-bubble control reads `key` from: the bubble's `queued` footer patch when it
/// has the key, else its patch flushed on this frame (`in_flight`; the record is a frame behind
/// the model), else the `record`'s `extra`. Parsing stays with the usual `bubble_extra_*` helpers.
/// The one read order of the panel card's and the canvas footer's image controls.
#[must_use]
pub(crate) fn image_control_source<'a>(
    key: &str,
    queued: Option<&'a Map<String, Value>>,
    in_flight: Option<&'a Map<String, Value>>,
    record: &'a Map<String, Value>,
) -> &'a Map<String, Value> {
    [queued, in_flight]
        .into_iter()
        .flatten()
        .find(|patch| patch.contains_key(key))
        .unwrap_or(record)
}

fn queue_footer_patch(
    pending_footer_patches: &mut HashMap<i64, Map<String, Value>>,
    pending_footer_patch_changed_at: &mut HashMap<i64, f64>,
    bubble_id: i64,
    field: &str,
    value: Value,
    now_s: f64,
) {
    pending_footer_patches
        .entry(bubble_id)
        .or_default()
        .insert(field.to_string(), value);
    pending_footer_patch_changed_at.insert(bubble_id, now_s);
}

/// Stores `state` as the footer override of `bubble_id` if a footer patch of that bubble is
/// queued, else leaves the map alone.
///
/// The one gate of the override contract: an override only bridges the gap between an edit and
/// its record in `project.bubbles`. While no patch is queued the record is the truth, so a model
/// change (undo, a merge, a direct `extra` patch) reaches every reader; an override stored
/// unconditionally would shadow it for good. An override whose patch was just flushed is not
/// touched here: `TranslationTabState::settle_footer_overrides` drops it.
pub(crate) fn keep_footer_override_while_queued(
    footer_overrides: &mut HashMap<i64, BubbleFooterState>,
    pending_footer_patches: &HashMap<i64, Map<String, Value>>,
    bubble_id: i64,
    state: BubbleFooterState,
) {
    if pending_footer_patches.contains_key(&bubble_id) {
        footer_overrides.insert(bubble_id, state);
    }
}

/// The footer state readers show for `bubble`: its override while one exists (see
/// [`keep_footer_override_while_queued`]), else what the record says.
pub fn footer_state_for_bubble(
    footer_overrides: &HashMap<i64, BubbleFooterState>,
    bubble: &Bubble,
) -> BubbleFooterState {
    footer_overrides
        .get(&bubble.id)
        .cloned()
        .unwrap_or_else(|| bubble_footer_state_from_record(bubble))
}

pub fn bubble_footer_state_from_record(bubble: &Bubble) -> BubbleFooterState {
    BubbleFooterState {
        bubble_order: bubble_order_value(bubble).clamp(0, 100_000),
        is_known_character: bubble_extra_bool(&bubble.extra, "is_known_character", true),
        character_name: bubble_extra_string(&bubble.extra, "character_name"),
        clarification: bubble_extra_string(&bubble.extra, "clarification"),
    }
}

pub fn bubble_extra_string(extra: &Map<String, Value>, key: &str) -> String {
    extra
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub fn bubble_extra_bool(extra: &Map<String, Value>, key: &str, default: bool) -> bool {
    let Some(raw) = extra.get(key) else {
        return default;
    };
    match raw {
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_i64().is_some_and(|iv| iv != 0),
        Value::String(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

/// Default page-crop rect `[u0, v0, u1, v1]` (normalized, clamped to `0..=1`) centered on the
/// bubble anchor, sized to a 256x256 source-pixel square of its page.
///
/// `page_size` is the page's known `[w, h]` in source pixels (the tab's `known_page_sizes`, fed
/// from the page loader's `PageImageInfo`): this runs on the GUI thread, so it never reads the
/// image. While the size is unknown (page loading or unreadable) it falls back to a `±0.05` UV
/// box. The one default for both the canvas footer and the bubble cards.
pub(crate) fn default_image_crop_rect(page_size: Option<[u32; 2]>, bubble: &Bubble) -> Vec<Value> {
    const DEFAULT_IMAGE_CROP_SIDE_SRC_PX: f64 = 256.0;
    const UNKNOWN_SIZE_UV_HALF: f64 = 0.05;
    let half = DEFAULT_IMAGE_CROP_SIDE_SRC_PX * 0.5;
    let (u_half, v_half) = page_size
        .map(|[w, h]| (half / f64::from(w.max(1)), half / f64::from(h.max(1))))
        .unwrap_or((UNKNOWN_SIZE_UV_HALF, UNKNOWN_SIZE_UV_HALF));
    let (u, v) = (f64::from(bubble.img_u), f64::from(bubble.img_v));
    [u - u_half, v - v_half, u + u_half, v + v_half]
        .into_iter()
        .map(|value| Value::from(value.clamp(0.0, 1.0)))
        .collect()
}

/// The chapter's staged image-bubble folder (`{chapter}_unsaved/...`), where pasted and
/// copied image-bubble files go.
pub(crate) fn image_bubbles_dir(project: &ProjectData) -> PathBuf {
    project.paths.unsaved_image_bubbles_dir.clone()
}

#[cfg(test)]
mod tests {
    use super::{BUBBLES_PANEL_SENT_TEXT_TIMEOUT_SECS, BubbleFooterState, BubblesPanelState, ImageBubbleSave, bubble_footer_state_from_record, copy_image_bubble_file, default_image_crop_rect, image_control_source, keep_footer_override_while_queued, write_image_bubble_png};
    use crate::panels::composition::tests::{TestBubblesModel, test_bubbles_model, test_project, text_bubble};
    use ms_canvas::{BubbleDraftScope, CanvasView};
    use ms_sysprobe::paste_image::ClipboardImage;
    use ms_project::Bubble;
    use serde_json::{Map, Value};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn bubble_at(img_u: f32, img_v: f32) -> Bubble {
        Bubble {
            id: 1,
            img_idx: 0,
            img_u,
            img_v,
            side: None,
            bubble_class: Some("image".to_string()),
            bubble_type: None,
            text: String::new(),
            original_text: String::new(),
            extra: Map::new(),
        }
    }

    /// A text bubble of page `img_idx` whose record names `character`.
    fn spoken_bubble(id: i64, img_idx: usize, character: &str) -> Bubble {
        let mut bubble = bubble_at(0.5, 0.5);
        bubble.id = id;
        bubble.img_idx = img_idx;
        bubble.bubble_class = Some("text".to_string());
        bubble.extra.insert("character_name".to_string(), Value::String(character.to_string()));
        bubble
    }

    fn footer_named(character: &str) -> BubbleFooterState {
        BubbleFooterState { bubble_order: 0, is_known_character: true, character_name: character.to_string(), clarification: String::new() }
    }

    fn editor_character(panel: &BubblesPanelState, id: i64) -> Option<&str> {
        panel.editor.get(&id).map(|editor| editor.character_name.as_str())
    }

    /// A list that leaves every editor equal but moves a bubble to another page still reaches
    /// the page filter: the new allocation alone dirties the caches, and the same allocation
    /// synced again does not.
    #[test]
    fn a_new_allocation_refreshes_the_filter_cache_with_equal_editors() {
        let mut panel = BubblesPanelState::default();
        panel.filters_applied.page = Some(0);
        let mut project = test_project(vec![spoken_bubble(1, 0, "Ann")]);
        let overrides = HashMap::new();
        panel.sync_editor_from_project(&project.bubbles, &overrides);
        panel.ensure_visible_cache(&project);
        panel.character_options(&project);
        assert_eq!(panel.visible_cache, vec![0]);

        panel.sync_editor_from_project(&project.bubbles, &overrides);
        assert!(!panel.visible_cache_dirty, "same allocation, nothing changed");
        assert!(!panel.character_options_dirty);

        project.bubbles = Arc::new(vec![spoken_bubble(1, 1, "Ann")]);
        panel.sync_editor_from_project(&project.bubbles, &overrides);
        assert!(panel.visible_cache_dirty);
        assert!(panel.character_options_dirty);
        panel.ensure_visible_cache(&project);
        assert!(panel.visible_cache.is_empty(), "the bubble left the filtered page");
    }

    /// The list shrinks: the card index of the old list is gone before anything draws with it.
    #[test]
    fn a_shorter_list_never_leaves_a_stale_card_index() {
        let mut panel = BubblesPanelState::default();
        let mut project = test_project(vec![spoken_bubble(1, 0, ""), spoken_bubble(2, 0, "")]);
        let overrides = HashMap::new();
        panel.sync_editor_from_project(&project.bubbles, &overrides);
        panel.ensure_visible_cache(&project);
        assert_eq!(panel.visible_cache, vec![0, 1]);
        project.bubbles = Arc::new(vec![spoken_bubble(2, 0, "")]);
        panel.sync_editor_from_project(&project.bubbles, &overrides);
        panel.ensure_visible_cache(&project);
        assert_eq!(panel.visible_cache, vec![0]);
        assert!(!panel.editor.contains_key(&1));
    }

    /// With no patch queued the record is the truth: a card leaves no override behind, so a
    /// model-side change of the character reaches the editor.
    #[test]
    fn a_model_side_footer_change_reaches_the_editor_when_no_patch_is_queued() {
        let mut panel = BubblesPanelState::default();
        let mut overrides = HashMap::new();
        let pending: HashMap<i64, Map<String, Value>> = HashMap::new();
        let before = Arc::new(vec![spoken_bubble(1, 0, "Ann")]);
        panel.sync_editor_from_project(&before, &overrides);
        keep_footer_override_while_queued(&mut overrides, &pending, 1, footer_named("Ann"));
        assert!(overrides.is_empty(), "no queued patch, no override");

        panel.sync_editor_from_project(&Arc::new(vec![spoken_bubble(1, 0, "Bob")]), &overrides);
        assert_eq!(editor_character(&panel, 1), Some("Bob"));
    }

    /// A queued patch is the user's newest edit: a model change must not overwrite it, the same
    /// way `pending_text_flush_at` protects the text.
    #[test]
    fn a_queued_patch_is_not_overwritten_by_a_model_change() {
        let mut panel = BubblesPanelState::default();
        let mut overrides = HashMap::new();
        let mut pending: HashMap<i64, Map<String, Value>> = HashMap::new();
        panel.sync_editor_from_project(&Arc::new(vec![spoken_bubble(1, 0, "Ann")]), &overrides);
        pending.entry(1).or_default().insert("character_name".to_string(), Value::String("Typed".to_string()));
        keep_footer_override_while_queued(&mut overrides, &pending, 1, footer_named("Typed"));

        panel.sync_editor_from_project(&Arc::new(vec![spoken_bubble(1, 0, "Bob")]), &overrides);
        assert_eq!(editor_character(&panel, 1), Some("Typed"));
    }

    /// The flush frame: the patch left the queue and went to the model, `project.bubbles` is one
    /// frame behind. The override must survive the card (no queued patch, no store) and keep the
    /// editor on the edit; next frame the record has it and the override is gone.
    #[test]
    fn the_flush_frame_does_not_revert_the_editor_to_the_stale_record() {
        let mut panel = BubblesPanelState::default();
        let mut overrides = HashMap::from([(1, footer_named("Typed"))]);
        let pending: HashMap<i64, Map<String, Value>> = HashMap::new();
        let stale = Arc::new(vec![spoken_bubble(1, 0, "Ann")]);
        panel.sync_editor_from_project(&stale, &overrides);
        keep_footer_override_while_queued(&mut overrides, &pending, 1, footer_named("Typed"));
        assert_eq!(editor_character(&panel, 1), Some("Typed"));
        assert_eq!(overrides.get(&1).map(|state| state.character_name.as_str()), Some("Typed"), "not rewritten, not dropped");

        overrides.clear();
        let written = spoken_bubble(1, 0, "Typed");
        assert_eq!(bubble_footer_state_from_record(&written).character_name, "Typed");
        panel.sync_editor_from_project(&Arc::new(vec![written]), &overrides);
        assert_eq!(editor_character(&panel, 1), Some("Typed"));
    }

    /// One translated bubble #1, as a record.
    fn translated(text: &str) -> Bubble {
        text_bubble(1, 0.5, "source", text)
    }

    /// A canvas holding the bubbles of `bubbles`, and the model fixture that must outlive the
    /// test body (its drop stops the saver and removes the documents' temp directory).
    fn canvas_holding(bubbles: &[Bubble]) -> (CanvasView, TestBubblesModel) {
        let model = test_bubbles_model(bubbles.to_vec());
        let mut canvas = CanvasView::default();
        canvas.set_bubbles_model(Arc::clone(&model));
        canvas.sync_shared_models_while_hidden(&test_project(bubbles.to_vec()));
        (canvas, model)
    }

    /// A panel synced from `record` with "typed" in the editor and its debounce over at 0.3 s.
    fn panel_with_typed_text(record: &Bubble) -> BubblesPanelState {
        let mut panel = BubblesPanelState::default();
        panel.sync_editor_from_project(&Arc::new(vec![record.clone()]), &HashMap::new());
        panel.editor.get_mut(&record.id).expect("synced editor").text = "typed".to_string();
        panel.pending_text_flush_at.insert(record.id, 0.0);
        panel
    }

    fn editor_text(panel: &BubblesPanelState) -> Option<&str> {
        panel.editor.get(&1).map(|editor| editor.text.as_str())
    }

    /// One frame of the hook and the dock over the list `bubbles` at `now_s`.
    fn frame(panel: &mut BubblesPanelState, canvas: &mut CanvasView, bubbles: &[Bubble], now_s: f64) {
        panel.flush_text_updates(canvas, bubbles, now_s);
        panel.sync_editor_from_project(&Arc::new(bubbles.to_vec()), &HashMap::new());
    }

    /// The frames between the flush and the record showing it keep the editor, whatever else
    /// moves the allocation; the arrived record ends the protection.
    #[test]
    fn the_flush_frames_do_not_revert_and_the_arrived_record_ends_the_protection() {
        let old = translated("old");
        // Held for its drop: it stops the saver before the temp directory goes.
        let (mut canvas, _model_guard) = canvas_holding(std::slice::from_ref(&old));
        let mut panel = panel_with_typed_text(&old);

        frame(&mut panel, &mut canvas, std::slice::from_ref(&old), 0.3);
        assert_eq!(editor_text(&panel), Some("typed"), "the flush frame");
        assert!(panel.has_sent_texts_awaiting_record());
        frame(&mut panel, &mut canvas, &[old, text_bubble(2, 0.6, "other", "")], 0.32);
        assert_eq!(editor_text(&panel), Some("typed"), "another bubble's edit is no arrival");
        assert!(panel.has_sent_texts_awaiting_record());

        frame(&mut panel, &mut canvas, &[translated("typed")], 0.34);
        assert!(!panel.has_sent_texts_awaiting_record());
        assert_eq!(editor_text(&panel), Some("typed"));
    }

    /// A merge asks for the drafts of its two bubbles inside their debounce: a pending one is
    /// sent at once (and protected like any flush), an id without one is left alone, and the
    /// regular flush has nothing left to send over the merged bubble.
    #[test]
    fn a_merge_takes_a_draft_still_inside_its_debounce() {
        let old = translated("old");
        // Held for its drop: it stops the saver before the temp directory goes.
        let (mut canvas, _model_guard) = canvas_holding(std::slice::from_ref(&old));
        let mut panel = panel_with_typed_text(&old);

        panel.flush_text_drafts(&mut canvas, std::slice::from_ref(&old), BubbleDraftScope::Bubbles(&[1, 2]), 0.1);
        assert!(!panel.has_pending_text_updates(), "the draft left the debounce");
        assert!(panel.has_sent_texts_awaiting_record());
        assert!(canvas.has_pending_bubble_edits(), "the canvas holds the draft now");

        // The merged record shows next: the editor follows it, and no later flush resends "typed".
        frame(&mut panel, &mut canvas, &[translated("merged")], 0.3);
        assert!(!panel.has_sent_texts_awaiting_record());
        assert!(!panel.has_pending_text_updates());
        assert_eq!(editor_text(&panel), Some("merged"));
    }

    /// An undo / redo asks for every draft (`BubbleDraftScope::All`): each pending text is sent at
    /// once, inside its debounce, and nothing is left for the regular flush to send after the step.
    #[test]
    fn an_undo_takes_every_draft_still_inside_its_debounce() {
        let first = translated("old");
        let second = text_bubble(2, 0.6, "other", "");
        let bubbles = vec![first.clone(), second.clone()];
        // `model` is held for its drop too: it stops the saver before the temp directory goes.
        let (mut canvas, model) = canvas_holding(&bubbles);
        let mut panel = panel_with_typed_text(&first);
        panel.sync_editor_from_project(&Arc::new(bubbles.clone()), &HashMap::new());
        panel.editor.get_mut(&2).expect("synced editor 2").text = "typed 2".to_string();
        panel.pending_text_flush_at.insert(2, 0.0);

        panel.flush_text_drafts(&mut canvas, &bubbles, BubbleDraftScope::All, 0.1);

        assert!(!panel.has_pending_text_updates(), "both drafts left the debounce");
        assert!(canvas.has_pending_bubble_edits(), "the canvas holds the drafts now");
        canvas.flush_all_bubble_edits_now(&test_project(bubbles));
        let model_text = |bubble_id: i64| model.lock().expect("lock model").with_bubble(bubble_id, |bubble| bubble.text.clone());
        assert_eq!(model_text(1).as_deref(), Some("typed"));
        assert_eq!(model_text(2).as_deref(), Some("typed 2"));
    }

    /// The image controls show the queued patch first, then the patch flushed on this frame,
    /// then the record, per key.
    #[test]
    fn image_controls_read_the_queued_patch_then_the_flushed_one_then_the_record() {
        let mut record = Map::new();
        record.insert("description".to_string(), Value::String("record".to_string()));
        record.insert("image_source_type".to_string(), Value::String("external".to_string()));
        let mut queued = Map::new();
        queued.insert("description".to_string(), Value::String("queued".to_string()));
        let mut in_flight = Map::new();
        in_flight.insert("description".to_string(), Value::String("flushed".to_string()));
        in_flight.insert("image_source_type".to_string(), Value::String("page_crop".to_string()));

        let read = |key: &str, queued: Option<&Map<String, Value>>, in_flight: Option<&Map<String, Value>>| {
            image_control_source(key, queued, in_flight, &record).get(key).and_then(Value::as_str).map(str::to_string)
        };
        assert_eq!(read("description", Some(&queued), Some(&in_flight)).as_deref(), Some("queued"));
        assert_eq!(read("image_source_type", Some(&queued), Some(&in_flight)).as_deref(), Some("page_crop"), "per key");
        assert_eq!(read("description", None, Some(&in_flight)).as_deref(), Some("flushed"));
        assert_eq!(read("description", None, None).as_deref(), Some("record"));
        assert_eq!(read("crop_rect", Some(&queued), Some(&in_flight)), None, "absent everywhere reads the record");
    }

    /// A record that is neither the sent text nor the one seen at the flush is a newer write
    /// (an undo past the edit, a merge): it wins on the first frame it shows.
    #[test]
    fn a_newer_write_after_the_flush_wins_at_once() {
        let old = translated("old");
        // Held for its drop: it stops the saver before the temp directory goes.
        let (mut canvas, _model_guard) = canvas_holding(std::slice::from_ref(&old));
        let mut panel = panel_with_typed_text(&old);
        frame(&mut panel, &mut canvas, std::slice::from_ref(&old), 0.3);

        frame(&mut panel, &mut canvas, &[translated("merged")], 0.32);
        assert!(!panel.has_sent_texts_awaiting_record());
        assert_eq!(editor_text(&panel), Some("merged"));
    }

    /// An undo back to exactly the record seen at the flush reads as "not arrived"; the timeout
    /// hands it to the record, so neither it nor a write that never lands stays shadowed.
    #[test]
    fn an_undo_to_the_old_record_wins_at_the_timeout() {
        let old = translated("old");
        // Held for its drop: it stops the saver before the temp directory goes.
        let (mut canvas, _model_guard) = canvas_holding(std::slice::from_ref(&old));
        let mut panel = panel_with_typed_text(&old);
        frame(&mut panel, &mut canvas, std::slice::from_ref(&old), 0.3);

        frame(&mut panel, &mut canvas, std::slice::from_ref(&old), 0.3 + BUBBLES_PANEL_SENT_TEXT_TIMEOUT_SECS * 0.5);
        assert_eq!(editor_text(&panel), Some("typed"));
        frame(&mut panel, &mut canvas, std::slice::from_ref(&old), 0.3 + BUBBLES_PANEL_SENT_TEXT_TIMEOUT_SECS);
        assert!(!panel.has_sent_texts_awaiting_record());
        assert_eq!(editor_text(&panel), Some("old"));
    }

    /// A write the canvas refused is not on its way: no protection, the record stays the truth.
    #[test]
    fn a_refused_write_does_not_protect() {
        let old = translated("old");
        let mut canvas = CanvasView::default();
        let mut panel = panel_with_typed_text(&old);
        frame(&mut panel, &mut canvas, std::slice::from_ref(&old), 0.3);
        assert!(!panel.has_sent_texts_awaiting_record());
        assert!(!panel.has_pending_text_updates());
        assert_eq!(editor_text(&panel), Some("old"));
    }

    /// A deleted bubble ends the protection even while the panel is not drawn: the tab's flush
    /// alone settles it, so a repaint driven by it cannot run on.
    #[test]
    fn a_gone_bubble_ends_the_protection_without_a_panel_draw() {
        let old = translated("old");
        // Held for its drop: it stops the saver before the temp directory goes.
        let (mut canvas, _model_guard) = canvas_holding(std::slice::from_ref(&old));
        let mut panel = panel_with_typed_text(&old);
        panel.flush_text_updates(&mut canvas, std::slice::from_ref(&old), 0.3);
        assert!(panel.has_sent_texts_awaiting_record());
        panel.flush_text_updates(&mut canvas, &[], 0.32);
        assert!(!panel.has_sent_texts_awaiting_record());
    }

    fn as_f64s(values: &[Value]) -> Vec<f64> {
        values.iter().filter_map(Value::as_f64).collect()
    }

    fn assert_close(actual: &[f64], expected: &[f64]) {
        assert_eq!(actual.len(), expected.len(), "{actual:?} vs {expected:?}");
        for (a, e) in actual.iter().zip(expected) {
            assert!((a - e).abs() < 1e-6, "{actual:?} vs {expected:?}");
        }
    }

    #[test]
    fn known_page_size_gives_a_256_px_square_around_the_anchor() {
        let rect = default_image_crop_rect(Some([1000, 2000]), &bubble_at(0.5, 0.5));
        assert_close(&as_f64s(&rect), &[0.372, 0.436, 0.628, 0.564]);
    }

    #[test]
    fn unknown_page_size_falls_back_to_a_small_uv_box() {
        let rect = default_image_crop_rect(None, &bubble_at(0.5, 0.5));
        assert_close(&as_f64s(&rect), &[0.45, 0.45, 0.55, 0.55]);
    }

    #[test]
    fn rect_is_clamped_to_the_page_and_a_zero_size_does_not_divide_by_zero() {
        let rect = default_image_crop_rect(Some([0, 0]), &bubble_at(0.0, 1.0));
        assert_close(&as_f64s(&rect), &[0.0, 0.0, 1.0, 1.0]);
    }

    /// The pasted image lands as `image_bubble_{id}.png` in a folder that is created on demand
    /// and decodes back to the same pixels; a buffer that does not match its size is refused.
    #[test]
    fn a_pasted_image_is_written_as_a_png_and_a_bad_buffer_is_refused() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let target = dir.path().join("image_bubbles");
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 128];
        let path = write_image_bubble_png(&target, 7, ClipboardImage { width: 2, height: 1, rgba: rgba.clone() })?;
        assert_eq!(path, target.join("image_bubble_7.png"));
        let decoded = image::open(&path).map_err(|err| err.to_string())?.to_rgba8();
        assert_eq!(decoded.into_raw(), rgba);
        assert!(write_image_bubble_png(&target, 8, ClipboardImage { width: 3, height: 1, rgba: vec![0; 4] }).is_err());
        assert!(!target.join("image_bubble_8.png").exists());
        Ok(())
    }

    /// A worker that ended without answering reads as an error, never as "still running".
    #[test]
    fn a_lost_save_worker_is_an_error() {
        let (tx, rx) = std::sync::mpsc::channel::<Result<std::path::PathBuf, String>>();
        let mut save = ImageBubbleSave { bubble_id: 3, rx };
        assert!(save.poll().is_none());
        drop(tx);
        assert!(matches!(save.poll(), Some(Err(_))));
    }

    /// A picked file is copied byte for byte with its extension (`png` without one) into a
    /// folder created on demand; a missing source is refused and writes nothing.
    #[test]
    fn a_picked_file_is_copied_with_its_extension() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let target = dir.path().join("image_bubbles");
        let jpg = dir.path().join("photo.jpg");
        std::fs::write(&jpg, b"jpeg bytes").map_err(|err| err.to_string())?;
        let path = copy_image_bubble_file(&target, 5, &jpg)?;
        assert_eq!(path, target.join("image_bubble_5.jpg"));
        assert_eq!(std::fs::read(&path).map_err(|err| err.to_string())?, b"jpeg bytes");
        let bare = dir.path().join("noext");
        std::fs::write(&bare, b"x").map_err(|err| err.to_string())?;
        assert_eq!(copy_image_bubble_file(&target, 6, &bare)?, target.join("image_bubble_6.png"));
        assert!(copy_image_bubble_file(&target, 7, &dir.path().join("missing.png")).is_err());
        assert!(!target.join("image_bubble_7.png").exists());
        Ok(())
    }
}
