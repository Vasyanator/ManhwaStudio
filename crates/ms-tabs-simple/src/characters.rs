/*
File: crates/ms-tabs-simple/src/characters.rs

Purpose:
«Персонажи» tab: character cards (portrait, name, groups, description) over the title's
`characters/characters.json`, plus the readers other crates use.

Key structures:
- `CharactersTabState`: cached roster, filters, editor and portrait-thumbnail state.
- `CharacterEntry`: persisted roster entry (`name`, `description`, `group`).

Key functions:
- `load_character_names()` / `load_characters_for_notes()`: roster readers for the
  translation tab and the notes worker.
- `load_entries()` / `save_entries()`: the only access to `characters.json`, through
  `ms_docstore` (`read` / atomic `write`).

Notes:
- A malformed `characters.json` is reported and left untouched, also by later saves
  (`load_error` blocks them; `save_entries_in` refuses a malformed existing document); the
  legacy `*.txt` migration runs only when the document is absent.
- Roster load/save still run on the GUI thread (pre-existing CLAUDE.md §5 gap); portraits
  and clipboard work are worker-driven.
- The editor's new image (a user file or a clipboard paste) is decoded by `EditorImageLoader`
  on a detached `ms_thread` worker (`run_editor_image_job`), never in the button handler. The
  worker answers the FULL image (what Save writes, unchanged) plus a preview whose long side is
  at most `min(EDITOR_PREVIEW_MAX_SIDE_PX, max_texture_side)`; only the preview becomes a
  texture. One job is awaited at a time: a superseded or cancelled job's answer is dropped.
*/

use ms_sysprobe::paste_image;
use ms_project::ProjectData;
use ms_widgets::WheelComboBox;
use eframe::egui;
use egui::{ColorImage, TextureHandle, TextureOptions};
use image::ImageFormat;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use ms_log::runtime_log;
use ms_thread::{self as thread, JoinHandle};
use ms_widgets::tiled_image::{fit_within, tile_side_for};

/// Label for the "all groups" filter option. It is both a display label and the `==`
/// sentinel meaning "no group filter". Runtime (not `const`) because `t!` is not const.
/// The filter selection is session-only (never persisted), so a live UI-language switch
/// merely re-seeds it on the next character reload.
fn group_all() -> &'static str {
    t!("characters.list.group_filter_all")
}
const CARD_THUMB_SIDE_PX: u32 = 192;
const EDITOR_PREVIEW_SIDE_PX: f32 = 320.0;
/// Longest side, in pixels, of the editor preview TEXTURE (capped further at the backend's
/// `max_texture_side`). The preview box is small and never edited, so a large image is
/// downscaled for display instead of tiled; the full image is kept separately for Save.
const EDITOR_PREVIEW_MAX_SIDE_PX: usize = 2048;
const MAX_NAME_LEN: usize = 64;

#[derive(Debug, Clone)]
pub enum CharactersTabAction {
    CharactersChanged,
    OpenNotesForCharacter(String),
}

#[derive(Debug, Clone)]
pub struct CharacterNoteEntry {
    pub name: String,
    pub description: String,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CharacterEntry {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(rename = "group", default, deserialize_with = "deserialize_groups")]
    groups: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum GroupsWire {
    One(String),
    Many(Vec<String>),
}

fn deserialize_groups<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let parsed = Option::<GroupsWire>::deserialize(deserializer)?;
    Ok(match parsed {
        Some(GroupsWire::One(v)) => vec![v],
        Some(GroupsWire::Many(v)) => v,
        None => Vec::new(),
    })
}

#[derive(Debug, Clone)]
enum EditorMode {
    Add,
    Edit { original_name: String },
}

#[derive(Clone)]
struct CharacterEditorState {
    mode: EditorMode,
    name: String,
    description: String,
    groups: Vec<String>,
    group_input: String,
    image_path_input: String,
    /// The new image at full size, written as PNG by Save.
    pending_image: Option<ColorImage>,
    /// The bounded preview of `pending_image`, waiting for its texture upload (taken then).
    pending_preview: Option<ColorImage>,
    /// The preview texture of `pending_image`.
    pending_texture: Option<TextureHandle>,
    /// Bumped on every change of `pending_image`; names the preview texture.
    pending_image_rev: u64,
    remove_image: bool,
    open_notes_after_save: bool,
    open: bool,
}

impl CharacterEditorState {
    fn for_add(available_groups: &[String]) -> Self {
        Self {
            mode: EditorMode::Add,
            name: String::new(),
            description: String::new(),
            groups: Vec::new(),
            group_input: available_groups.first().cloned().unwrap_or_default(),
            image_path_input: String::new(),
            pending_image: None,
            pending_preview: None,
            pending_texture: None,
            pending_image_rev: 0,
            remove_image: false,
            open_notes_after_save: false,
            open: true,
        }
    }

    fn for_edit(entry: &CharacterEntry, image_path: &Path, available_groups: &[String]) -> Self {
        Self {
            mode: EditorMode::Edit {
                original_name: entry.name.clone(),
            },
            name: entry.name.clone(),
            description: entry.description.clone(),
            groups: entry.groups.clone(),
            group_input: available_groups.first().cloned().unwrap_or_default(),
            image_path_input: image_path.display().to_string(),
            pending_image: None,
            pending_preview: None,
            pending_texture: None,
            pending_image_rev: 0,
            remove_image: false,
            open_notes_after_save: false,
            open: true,
        }
    }

    fn title(&self) -> &'static str {
        match self.mode {
            EditorMode::Add => t!("characters.editor.title_add"),
            EditorMode::Edit { .. } => t!("characters.editor.title_edit"),
        }
    }
}

#[derive(Clone)]
struct PendingSave {
    mode: EditorMode,
    entry: CharacterEntry,
    pending_image: Option<ColorImage>,
    remove_image: bool,
    open_notes_after_save: bool,
}

#[derive(Debug)]
enum ThumbnailJob {
    Load { name: String, path: PathBuf },
    Stop,
}

#[derive(Debug)]
struct ThumbnailResult {
    name: String,
    decoded: Option<DecodedImage>,
    missing: bool,
    error: Option<String>,
}

/// Where the editor's new image comes from; read only by the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorImageSource {
    /// A user file, decoded with `image::open`.
    File(PathBuf),
    /// The system clipboard (`ms_sysprobe::paste_image`).
    Clipboard,
}

impl EditorImageSource {
    fn kind(&self) -> EditorImageKind {
        match self {
            Self::File(_) => EditorImageKind::File,
            Self::Clipboard => EditorImageKind::Clipboard,
        }
    }
}

/// Which request a job answers; selects the status / error text shown for its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorImageKind {
    File,
    Clipboard,
}

/// A decoded editor image: `full` is what Save writes (unchanged from the decoded pixels),
/// `preview` the same picture with its long side at most the job's preview bound.
#[derive(Debug)]
struct EditorImage {
    full: ColorImage,
    preview: ColorImage,
}

/// The worker's answer to one editor image job.
#[derive(Debug)]
enum EditorImageOutcome {
    /// Boxed: two whole `ColorImage`s are much larger than the error variant.
    Ready(Box<EditorImage>),
    /// Technical message of the failed read or decode (shown inside the localized error).
    Failed(String),
}

/// What the GUI applies from the awaited job.
#[derive(Debug)]
enum EditorImagePoll {
    /// The awaited job answered.
    Answer(EditorImageKind, EditorImageOutcome),
    /// The awaited job's worker ended without answering (a panic in a decoder).
    Interrupted(EditorImageKind),
}

/// The awaited editor image job.
#[derive(Debug)]
struct EditorImageJob {
    job_id: u64,
    kind: EditorImageKind,
    /// This job's own channel: dropping it (supersede / cancel) discards its answer.
    rx: Receiver<(u64, EditorImageOutcome)>,
}

/// GUI-side owner of the editor's background image loads (file and clipboard). At most one
/// job is awaited; `start` never runs the job inline, and every answer of a job that is not the
/// awaited one is dropped. Workers are detached and never joined on the GUI thread; each
/// requests a repaint after answering.
#[derive(Debug, Default)]
struct EditorImageLoader {
    next_job_id: u64,
    awaited: Option<EditorImageJob>,
}

impl EditorImageLoader {
    /// Starts `job` on a detached worker and makes it the awaited job (a previous one is
    /// superseded). Returns its id. `ctx` is repainted when the answer is queued.
    fn start(&mut self, ctx: &egui::Context, kind: EditorImageKind, job: impl FnOnce() -> EditorImageOutcome + Send + 'static) -> u64 {
        self.next_job_id = self.next_job_id.wrapping_add(1);
        let job_id = self.next_job_id;
        let (tx, rx) = mpsc::channel();
        self.awaited = Some(EditorImageJob { job_id, kind, rx });
        let ctx = ctx.clone();
        thread::spawn(move || {
            let outcome = job();
            if tx.send((job_id, outcome)).is_err() {
                // The receiver is gone: the job was superseded or cancelled, its answer is
                // dropped on purpose.
                runtime_log::log_info(format!("[characters] editor image job {job_id} was superseded; its answer is dropped"));
            }
            ctx.request_repaint();
        });
        job_id
    }

    /// Forgets the awaited job; its answer will be dropped.
    fn cancel(&mut self) {
        self.awaited = None;
    }

    /// The kind of the awaited job, `None` when idle.
    fn busy_kind(&self) -> Option<EditorImageKind> {
        self.awaited.as_ref().map(|job| job.kind)
    }

    /// Takes the awaited job's answer when it arrived (the job then stops being awaited).
    /// Non-blocking; an answer carrying another job id is dropped.
    fn poll(&mut self) -> Option<EditorImagePoll> {
        let job = self.awaited.as_ref()?;
        let kind = job.kind;
        let polled = loop {
            match job.rx.try_recv() {
                Ok((job_id, outcome)) if job_id == job.job_id => break Some(EditorImagePoll::Answer(kind, outcome)),
                // Unreachable with one channel per job; kept so a mixed-up answer is never applied.
                Ok(_) => continue,
                Err(mpsc::TryRecvError::Empty) => break None,
                Err(mpsc::TryRecvError::Disconnected) => break Some(EditorImagePoll::Interrupted(kind)),
            }
        };
        if polled.is_some() {
            self.awaited = None;
        }
        polled
    }
}

#[derive(Debug)]
struct DecodedImage {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

enum ThumbnailState {
    Loading,
    Ready(TextureHandle),
    Missing,
    Failed,
}

pub struct CharactersTabState {
    loaded_chars_dir: Option<PathBuf>,
    entries: Vec<CharacterEntry>,
    groups_filter_values: Vec<String>,
    selected_group_filter: String,
    search_query: String,
    editor: Option<CharacterEditorState>,
    pending_overwrite: Option<PendingSave>,
    pending_delete_name: Option<String>,
    info_message: Option<String>,
    error_message: Option<String>,
    thumb_tx: Sender<ThumbnailJob>,
    thumb_rx: Receiver<ThumbnailResult>,
    thumb_worker: Option<JoinHandle<()>>,
    thumb_state: HashMap<String, ThumbnailState>,
    thumb_requested: HashSet<String>,
    thumb_texture_serial: u64,
    /// Background decode of the editor's new image (file or clipboard).
    editor_image: EditorImageLoader,
    /// The localized load failure of the current roster, while it lasts. `entries` is then
    /// EMPTY (not the document's content), so every save and delete is refused and this
    /// message shown again: writing the empty list back would replace the unreadable or
    /// malformed file. Cleared only by a successful (re)load.
    load_error: Option<String>,
}

impl Default for CharactersTabState {
    fn default() -> Self {
        let (thumb_tx, thumb_rx, thumb_worker) = spawn_thumbnail_worker();
        Self {
            loaded_chars_dir: None,
            entries: Vec::new(),
            groups_filter_values: vec![group_all().to_string()],
            selected_group_filter: group_all().to_string(),
            search_query: String::new(),
            editor: None,
            pending_overwrite: None,
            pending_delete_name: None,
            info_message: None,
            error_message: None,
            thumb_tx,
            thumb_rx,
            thumb_worker: Some(thumb_worker),
            thumb_state: HashMap::new(),
            thumb_requested: HashSet::new(),
            thumb_texture_serial: 0,
            editor_image: EditorImageLoader::default(),
            load_error: None,
        }
    }
}

impl Drop for CharactersTabState {
    fn drop(&mut self) {
        let _ = self.thumb_tx.send(ThumbnailJob::Stop);
        if let Some(handle) = self.thumb_worker.take() {
            let _ = handle.join();
        }
    }
}

pub fn load_character_names(project: &ProjectData) -> Result<Vec<String>, String> {
    let entries = load_entries(project)?;
    Ok(entries.into_iter().map(|entry| entry.name).collect())
}

pub fn load_characters_for_notes(project: &ProjectData) -> Result<Vec<CharacterNoteEntry>, String> {
    let entries = load_entries(project)?;
    Ok(entries
        .into_iter()
        .map(|entry| CharacterNoteEntry {
            name: entry.name,
            description: entry.description,
            groups: entry.groups,
        })
        .collect())
}

impl CharactersTabState {
    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        project: &ProjectData,
    ) -> Vec<CharactersTabAction> {
        self.ensure_loaded(project);
        self.poll_thumbnail_results(ctx);
        // A load requested by an editor that is gone (closed, saved, reloaded) is never applied.
        if self.editor.is_none() {
            self.editor_image.cancel();
        }
        self.poll_editor_image();

        let mut actions = Vec::new();
        ui.vertical(|ui| {
            ui.heading(t!("characters.list.heading"));
            if let Some(msg) = &self.info_message {
                ui.colored_label(ms_theme::status::SUCCESS, msg);
            }
            if let Some(err) = &self.error_message {
                ui.colored_label(ms_theme::status::ERROR, err);
            }

            ui.horizontal_wrapped(|ui| {
                ui.label(t!("characters.list.search_label"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .desired_width(320.0)
                        .hint_text(t!("characters.list.search_placeholder")),
                );

                ui.add_space(8.0);
                ui.label(t!("characters.list.group_label"));
                WheelComboBox::from_id_salt("characters_group_filter")
                    .selected_text(self.selected_group_filter.clone())
                    .show_ui(ui, |ui| {
                        for group in &self.groups_filter_values {
                            ui.selectable_value(
                                &mut self.selected_group_filter,
                                group.clone(),
                                group,
                            );
                        }
                    });

                if ui.button(t!("characters.list.reset_filter_button")).clicked() {
                    self.search_query.clear();
                    self.selected_group_filter = group_all().to_string();
                }

                ui.add_space(10.0);
                if ui.button(t!("characters.list.add_button")).clicked() {
                    self.error_message = None;
                    self.info_message = None;
                    self.editor_image.cancel();
                    self.editor = Some(CharacterEditorState::for_add(
                        &self.groups_filter_values[1..],
                    ));
                }
            });

            ui.separator();

            let filtered = self.filtered_indices();
            if filtered.is_empty() {
                ui.label(t!("characters.list.empty"));
            } else {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for idx in filtered {
                            let entry = self.entries[idx].clone();
                            let card_action = self.draw_character_card(ui, project, &entry);
                            if let Some(action) = card_action {
                                actions.push(action);
                            }
                            ui.add_space(8.0);
                        }
                    });
            }
        });

        if let Some(action) = self.draw_editor_window(ctx, project) {
            actions.push(action);
        }
        if let Some(action) = self.draw_overwrite_confirm_window(ctx, project) {
            actions.push(action);
        }
        if let Some(action) = self.draw_delete_confirm_window(ctx, project) {
            actions.push(action);
        }

        actions
    }

    fn draw_character_card(
        &mut self,
        ui: &mut egui::Ui,
        project: &ProjectData,
        entry: &CharacterEntry,
    ) -> Option<CharactersTabAction> {
        let image_path = image_path_for(project, &entry.name);
        self.ensure_thumbnail_requested(&entry.name, image_path);

        let mut action = None;
        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        let thumb_size =
                            egui::vec2(CARD_THUMB_SIDE_PX as f32, CARD_THUMB_SIDE_PX as f32);
                        match self.thumb_state.get(&entry.name) {
                            Some(ThumbnailState::Ready(tex)) => {
                                ui.add(
                                    egui::Image::new((tex.id(), thumb_size))
                                        .corner_radius(egui::CornerRadius::same(6)),
                                );
                            }
                            Some(ThumbnailState::Loading) => {
                                ui.allocate_ui_with_layout(
                                    thumb_size,
                                    egui::Layout::top_down_justified(egui::Align::Center),
                                    |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.label(t!("characters.card.thumbnail_loading"));
                                        });
                                    },
                                );
                            }
                            Some(ThumbnailState::Missing) => {
                                ui.allocate_ui_with_layout(
                                    thumb_size,
                                    egui::Layout::top_down_justified(egui::Align::Center),
                                    |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.label(t!("characters.card.thumbnail_none"));
                                        });
                                    },
                                );
                            }
                            Some(ThumbnailState::Failed) | None => {
                                ui.allocate_ui_with_layout(
                                    thumb_size,
                                    egui::Layout::top_down_justified(egui::Align::Center),
                                    |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.label(t!("characters.card.thumbnail_error"));
                                        });
                                    },
                                );
                            }
                        }

                        if ui.button(t!("characters.card.edit_button")).clicked() {
                            self.editor_image.cancel();
                            self.editor = Some(CharacterEditorState::for_edit(
                                entry,
                                &image_path_for(project, &entry.name),
                                &self.groups_filter_values[1..],
                            ));
                            self.error_message = None;
                            self.info_message = None;
                        }
                        if ui.button(t!("characters.card.to_notes_button")).clicked() {
                            action = Some(CharactersTabAction::OpenNotesForCharacter(
                                entry.name.clone(),
                            ));
                        }
                    });

                    ui.add_space(10.0);

                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(&entry.name).strong().size(18.0));
                        if !entry.groups.is_empty() {
                            ui.label(
                                egui::RichText::new(tf!("characters.card.groups", groups = entry.groups.join(", ")))
                                    .italics()
                                    .color(ui.visuals().weak_text_color()),
                            );
                        }
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(entry.description.clone())
                                .wrap()
                                .selectable(false),
                        );
                    });
                });
            });
        action
    }

    fn draw_editor_window(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
    ) -> Option<CharactersTabAction> {
        let mut action = None;
        let mut save_clicked = false;
        let mut delete_clicked = false;
        let available_groups = self.groups_filter_values.clone();
        let image_busy = self.editor_image.busy_kind();
        let mut request_image: Option<EditorImageSource> = None;
        let mut cancel_image_load = false;

        if let Some(editor) = self.editor.as_mut() {
            let mut keep_open = editor.open;
            egui::Window::new(editor.title())
                .id(egui::Id::new("characters_editor_window"))
                .open(&mut keep_open)
                .resizable(true)
                .default_size(egui::vec2(560.0, 700.0))
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label(t!("characters.editor.name_label"));
                    ui.add(
                        egui::TextEdit::singleline(&mut editor.name).desired_width(f32::INFINITY),
                    );

                    ui.add_space(6.0);
                    ui.label(t!("characters.editor.description_label"));
                    ui.add(
                        egui::TextEdit::multiline(&mut editor.description)
                            .desired_width(f32::INFINITY)
                            .desired_rows(8),
                    );

                    ui.add_space(10.0);
                    ui.label(t!("characters.editor.groups_label"));
                    ui.horizontal(|ui| {
                        WheelComboBox::from_id_salt("characters_editor_group_combo")
                            .selected_text(if editor.group_input.is_empty() {
                                t!("characters.editor.groups_combo_placeholder").to_string()
                            } else {
                                editor.group_input.clone()
                            })
                            .show_ui(ui, |ui| {
                                for group in available_groups.iter().skip(1) {
                                    ui.selectable_value(
                                        &mut editor.group_input,
                                        group.clone(),
                                        group,
                                    );
                                }
                            });
                        ui.add(
                            egui::TextEdit::singleline(&mut editor.group_input)
                                .hint_text(t!("characters.editor.new_group_placeholder"))
                                .desired_width(180.0),
                        );
                        if ui.button(t!("characters.editor.add_group_button")).clicked() {
                            let value = editor.group_input.trim();
                            if !value.is_empty()
                                && !editor
                                    .groups
                                    .iter()
                                    .any(|existing| existing.to_lowercase() == value.to_lowercase())
                            {
                                editor.groups.push(value.to_string());
                                editor.groups = normalize_groups(editor.groups.clone());
                            }
                            editor.group_input.clear();
                        }
                    });
                    ui.add_space(4.0);
                    if editor.groups.is_empty() {
                        ui.label(egui::RichText::new(t!("characters.editor.groups_empty")).italics());
                    } else {
                        let mut remove_idx = None;
                        ui.horizontal_wrapped(|ui| {
                            for (idx, group) in editor.groups.iter().enumerate() {
                                ui.group(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(group);
                                        if ui.small_button("x").clicked() {
                                            remove_idx = Some(idx);
                                        }
                                    });
                                });
                            }
                        });
                        if let Some(idx) = remove_idx {
                            editor.groups.remove(idx);
                        }
                    }

                    ui.separator();
                    ui.label(t!("characters.editor.image_label"));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut editor.image_path_input)
                                .desired_width(340.0)
                                .hint_text(t!("characters.editor.image_path_placeholder")),
                        );
                        // Both buttons only REQUEST a load (decoded on a worker after the
                        // window); they stay disabled while one runs, so two clipboard reads
                        // never overlap.
                        if ui
                            .add_enabled(image_busy.is_none(), egui::Button::new(t!("characters.editor.image_load_button")))
                            .clicked()
                        {
                            request_image = Some(EditorImageSource::File(PathBuf::from(editor.image_path_input.trim())));
                        }
                        if ui
                            .add_enabled(image_busy.is_none(), egui::Button::new(t!("characters.editor.image_paste_button")))
                            .clicked()
                        {
                            request_image = Some(EditorImageSource::Clipboard);
                        }
                    });
                    if image_busy == Some(EditorImageKind::Clipboard) {
                        ui.small(t!("characters.editor.image_paste_reading"));
                    }

                    ui.horizontal(|ui| {
                        if ui.button(t!("characters.editor.image_reset_new_button")).clicked()
                        {
                            cancel_image_load = true;
                            editor.pending_image = None;
                            editor.pending_preview = None;
                            editor.pending_texture = None;
                            editor.pending_image_rev = editor.pending_image_rev.saturating_add(1);
                        }
                        if matches!(editor.mode, EditorMode::Edit { .. })
                            && ui.button(t!("characters.editor.image_delete_current_button")).clicked()
                        {
                            cancel_image_load = true;
                            editor.remove_image = true;
                            editor.pending_image = None;
                            editor.pending_preview = None;
                            editor.pending_texture = None;
                            editor.pending_image_rev = editor.pending_image_rev.saturating_add(1);
                        }
                    });

                    ui.add_space(6.0);
                    draw_editor_preview(ui, ctx, editor, image_busy.is_some());
                    ui.checkbox(
                        &mut editor.open_notes_after_save,
                        t!("characters.editor.go_to_notes_after_save_label"),
                    );

                    ui.separator();
                    ui.horizontal(|ui| {
                        if matches!(editor.mode, EditorMode::Edit { .. })
                            && ui.button(t!("characters.editor.delete_button")).clicked()
                        {
                            delete_clicked = true;
                        }
                        ui.add_space(8.0);
                        if ui.button(t!("characters.editor.cancel_button")).clicked() {
                            editor.open = false;
                        }
                        if ui.button(t!("characters.editor.save_button")).clicked() {
                            save_clicked = true;
                        }
                    });
                });
            editor.open = keep_open;
        }

        if cancel_image_load {
            // A reset or delete wins over a load still running; its answer is dropped.
            self.editor_image.cancel();
        }
        if let Some(source) = request_image {
            self.start_editor_image_load(ctx, source);
        }
        if save_clicked {
            action = self.start_editor_save(project);
        }
        if delete_clicked {
            self.start_editor_delete();
        }
        if self
            .editor
            .as_ref()
            .map(|editor| !editor.open)
            .unwrap_or(false)
        {
            self.editor = None;
        }

        action
    }

    fn draw_overwrite_confirm_window(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
    ) -> Option<CharactersTabAction> {
        let mut action = None;
        if let Some(pending) = self.pending_overwrite.clone() {
            let mut keep_window = true;
            egui::Window::new(t!("characters.overwrite_dialog.title"))
                .id(egui::Id::new("characters_overwrite_confirm"))
                .open(&mut keep_window)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(tf!("characters.overwrite_dialog.message", name = pending.entry.name));
                    ui.horizontal(|ui| {
                        if ui.button(t!("characters.overwrite_dialog.yes_button")).clicked() {
                            self.pending_overwrite = None;
                            action = self.apply_pending_save(project, pending.clone());
                        }
                        if ui.button(t!("characters.overwrite_dialog.no_button")).clicked() {
                            self.pending_overwrite = None;
                        }
                    });
                });
            if !keep_window {
                self.pending_overwrite = None;
            }
        }
        action
    }

    fn draw_delete_confirm_window(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
    ) -> Option<CharactersTabAction> {
        let mut action = None;
        if let Some(name) = self.pending_delete_name.clone() {
            let mut keep_window = true;
            egui::Window::new(t!("characters.delete_dialog.title"))
                .id(egui::Id::new("characters_delete_confirm"))
                .open(&mut keep_window)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(tf!("characters.delete_dialog.message", name = name));
                    ui.horizontal(|ui| {
                        if ui.button(t!("characters.delete_dialog.confirm_button")).clicked() {
                            self.pending_delete_name = None;
                            action = self.delete_character(project, &name);
                        }
                        if ui.button(t!("characters.delete_dialog.cancel_button")).clicked() {
                            self.pending_delete_name = None;
                        }
                    });
                });
            if !keep_window {
                self.pending_delete_name = None;
            }
        }
        action
    }

    fn start_editor_save(&mut self, project: &ProjectData) -> Option<CharactersTabAction> {
        let editor = self.editor.as_ref().cloned()?;
        self.error_message = None;
        self.info_message = None;

        let safe = safe_name(&editor.name);
        if safe.trim().is_empty() {
            self.error_message = Some(t!("characters.editor.name_empty_error").to_string());
            return None;
        }
        let pending = PendingSave {
            mode: editor.mode.clone(),
            entry: CharacterEntry {
                name: safe,
                description: editor.description.trim().to_string(),
                groups: normalize_groups(editor.groups),
            },
            pending_image: editor.pending_image.clone(),
            remove_image: editor.remove_image,
            open_notes_after_save: editor.open_notes_after_save,
        };

        let needs_confirm = match &pending.mode {
            EditorMode::Add => self.find_entry_index(&pending.entry.name).is_some(),
            EditorMode::Edit { original_name } => {
                original_name != &pending.entry.name
                    && self.find_entry_index(&pending.entry.name).is_some()
            }
        };
        if needs_confirm {
            self.pending_overwrite = Some(pending);
            return None;
        }
        self.apply_pending_save(project, pending)
    }

    fn apply_pending_save(
        &mut self,
        project: &ProjectData,
        pending: PendingSave,
    ) -> Option<CharactersTabAction> {
        if !self.writes_allowed() {
            return None;
        }
        let original_name = match &pending.mode {
            EditorMode::Add => None,
            EditorMode::Edit { original_name } => Some(original_name.clone()),
        };
        let new_name = pending.entry.name.clone();

        match pending.mode {
            EditorMode::Add => {
                if let Some(idx) = self.find_entry_index(&pending.entry.name) {
                    self.entries[idx] = pending.entry.clone();
                } else {
                    self.entries.push(pending.entry.clone());
                }
            }
            EditorMode::Edit { original_name } => {
                if let Some(idx) = self.find_entry_index(&original_name) {
                    self.entries[idx] = pending.entry.clone();
                } else if let Some(idx) = self.find_entry_index(&pending.entry.name) {
                    self.entries[idx] = pending.entry.clone();
                } else {
                    self.entries.push(pending.entry.clone());
                }
            }
        }
        dedupe_and_sort_entries(&mut self.entries);

        if let Err(err) = save_entries(project, &self.entries) {
            self.error_message = Some(tf!("characters.save.save_error", err = err));
            return None;
        }

        if let Some(old_name) = original_name {
            let store = ms_storage::global::storage();
            let old_path = image_path_for(project, &old_name);
            let new_path = image_path_for(project, &new_name);
            let old_path_str = old_path.to_string_lossy();
            let new_path_str = new_path.to_string_lossy();
            if old_name != new_name && store.exists(old_path_str.as_ref()) {
                if store.exists(new_path_str.as_ref()) {
                    let _ = store.remove_file(new_path_str.as_ref());
                }
                let _ = store.rename(old_path_str.as_ref(), new_path_str.as_ref());
            }
            self.clear_thumbnail(&old_name);
        }
        self.clear_thumbnail(&new_name);

        let target_image_path = image_path_for(project, &new_name);
        if pending.remove_image {
            let target_image_str = target_image_path.to_string_lossy();
            let _ = ms_storage::global::storage().remove_file(target_image_str.as_ref());
            self.clear_thumbnail(&new_name);
        }
        if let Some(image) = pending.pending_image {
            if let Err(err) = save_color_image_png(&target_image_path, &image) {
                self.error_message =
                    Some(tf!("characters.save.image_save_error", err = err));
            } else {
                self.clear_thumbnail(&new_name);
            }
        }

        self.rebuild_group_filters();
        self.editor = None;
        self.info_message = Some(t!("characters.save.saved").to_string());

        if pending.open_notes_after_save {
            return Some(CharactersTabAction::OpenNotesForCharacter(new_name));
        }
        Some(CharactersTabAction::CharactersChanged)
    }

    fn start_editor_delete(&mut self) {
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let name = match &editor.mode {
            EditorMode::Add => safe_name(&editor.name),
            EditorMode::Edit { original_name } => original_name.clone(),
        };
        if !name.trim().is_empty() {
            self.pending_delete_name = Some(name);
        }
    }

    fn delete_character(
        &mut self,
        project: &ProjectData,
        name: &str,
    ) -> Option<CharactersTabAction> {
        if !self.writes_allowed() {
            return None;
        }
        let Some(idx) = self.find_entry_index(name) else {
            self.error_message = Some(t!("characters.save.already_deleted").to_string());
            return None;
        };
        self.entries.remove(idx);
        dedupe_and_sort_entries(&mut self.entries);
        if let Err(err) = save_entries(project, &self.entries) {
            self.error_message = Some(tf!("characters.save.save_error", err = err));
            return None;
        }
        let image_path = image_path_for(project, name);
        let image_path_str = image_path.to_string_lossy();
        let _ = ms_storage::global::storage().remove_file(image_path_str.as_ref());
        self.clear_thumbnail(name);
        self.rebuild_group_filters();
        self.info_message = Some(t!("characters.save.deleted").to_string());
        self.editor = None;
        Some(CharactersTabAction::CharactersChanged)
    }

    /// Whether the in-memory roster may be written back. After a failed load it may not
    /// (see `load_error`); the load error is then shown again instead.
    fn writes_allowed(&mut self) -> bool {
        match &self.load_error {
            Some(load_error) => {
                self.error_message = Some(load_error.clone());
                false
            }
            None => true,
        }
    }

    fn ensure_loaded(&mut self, project: &ProjectData) {
        let chars_dir = project.paths.characters_dir.clone();
        let needs_reload = self
            .loaded_chars_dir
            .as_ref()
            .map(|existing| existing != &chars_dir)
            .unwrap_or(true);
        if !needs_reload {
            return;
        }
        self.loaded_chars_dir = Some(chars_dir);
        self.search_query.clear();
        self.selected_group_filter = group_all().to_string();
        self.error_message = None;
        self.info_message = None;
        self.editor = None;
        self.pending_overwrite = None;
        self.pending_delete_name = None;
        self.clear_all_thumbnails();
        self.editor_image.cancel();

        match load_entries(project) {
            Ok(entries) => {
                self.entries = entries;
                self.load_error = None;
                self.rebuild_group_filters();
            }
            Err(err) => {
                self.entries.clear();
                self.rebuild_group_filters();
                let message = tf!("characters.save.load_error", err = err);
                self.error_message = Some(message.clone());
                self.load_error = Some(message);
            }
        }
    }

    fn rebuild_group_filters(&mut self) {
        let mut groups: HashSet<String> = HashSet::new();
        for entry in &self.entries {
            for group in &entry.groups {
                let trimmed = group.trim();
                if !trimmed.is_empty() {
                    groups.insert(trimmed.to_string());
                }
            }
        }
        let mut values: Vec<String> = groups.into_iter().collect();
        values.sort_by_key(|v| v.to_lowercase());
        values.insert(0, group_all().to_string());

        if !values.contains(&self.selected_group_filter) {
            self.selected_group_filter = group_all().to_string();
        }
        self.groups_filter_values = values;
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let term = self.search_query.trim().to_lowercase();
        let selected_group = self.selected_group_filter.trim().to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let haystack = format!(
                    "{} {} {}",
                    entry.name,
                    entry.description,
                    entry.groups.join(" ")
                )
                .to_lowercase();
                let by_term = term.is_empty() || haystack.contains(&term);
                let by_group = selected_group == group_all()
                    || entry
                        .groups
                        .iter()
                        .any(|group| group.trim().to_lowercase() == selected_group);
                if by_term && by_group { Some(idx) } else { None }
            })
            .collect()
    }

    fn find_entry_index(&self, name: &str) -> Option<usize> {
        let key = name.to_lowercase();
        self.entries
            .iter()
            .position(|entry| entry.name.to_lowercase() == key)
    }

    fn ensure_thumbnail_requested(&mut self, name: &str, path: PathBuf) {
        if self.thumb_requested.contains(name) {
            return;
        }
        self.thumb_requested.insert(name.to_string());
        self.thumb_state
            .insert(name.to_string(), ThumbnailState::Loading);
        let _ = self.thumb_tx.send(ThumbnailJob::Load {
            name: name.to_string(),
            path,
        });
    }

    fn poll_thumbnail_results(&mut self, ctx: &egui::Context) {
        loop {
            match self.thumb_rx.try_recv() {
                Ok(result) => {
                    if result.missing {
                        self.thumb_state
                            .insert(result.name.clone(), ThumbnailState::Missing);
                        continue;
                    }
                    if result.error.is_some() {
                        self.thumb_state
                            .insert(result.name.clone(), ThumbnailState::Failed);
                        continue;
                    }
                    if let Some(decoded) = result.decoded {
                        let color = ColorImage::from_rgba_unmultiplied(
                            [decoded.width, decoded.height],
                            &decoded.rgba,
                        );
                        self.thumb_texture_serial = self.thumb_texture_serial.saturating_add(1);
                        let texture = ctx.load_texture(
                            format!(
                                "characters-thumb-{}-{}",
                                sanitize_texture_id(&result.name),
                                self.thumb_texture_serial
                            ),
                            color,
                            TextureOptions::LINEAR,
                        );
                        self.thumb_state
                            .insert(result.name.clone(), ThumbnailState::Ready(texture));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
    }

    /// Starts the background read + decode of the editor's new image from `source`; the
    /// preview bound is the backend's texture limit read here, on the GUI thread.
    fn start_editor_image_load(&mut self, ctx: &egui::Context, source: EditorImageSource) {
        let preview_max_side = tile_side_for(ctx, EDITOR_PREVIEW_MAX_SIDE_PX);
        let kind = source.kind();
        self.editor_image.start(ctx, kind, move || run_editor_image_job(&source, preview_max_side));
    }

    /// Applies the awaited editor image answer, if it arrived: a ready image becomes the
    /// editor's pending image (full) and preview, a failure the existing error message.
    fn poll_editor_image(&mut self) {
        let Some(polled) = self.editor_image.poll() else {
            return;
        };
        let (kind, outcome) = match polled {
            EditorImagePoll::Answer(kind, outcome) => (kind, outcome),
            EditorImagePoll::Interrupted(EditorImageKind::Clipboard) => {
                (EditorImageKind::Clipboard, EditorImageOutcome::Failed(t!("characters.clipboard.thread_interrupted").to_string()))
            }
            EditorImagePoll::Interrupted(EditorImageKind::File) => {
                runtime_log::log_warn("[characters] editor image worker ended without an answer");
                // Technical detail inside the localized error, like the decoder messages.
                (EditorImageKind::File, EditorImageOutcome::Failed("image worker ended without an answer".to_string()))
            }
        };
        match outcome {
            EditorImageOutcome::Ready(image) => {
                let EditorImage { full, preview } = *image;
                // The loader is cancelled whenever the editor goes away, so one is present; a
                // missing editor just drops the answer.
                let Some(editor) = self.editor.as_mut() else {
                    return;
                };
                editor.pending_image = Some(full);
                editor.pending_preview = Some(preview);
                editor.pending_texture = None;
                editor.pending_image_rev = editor.pending_image_rev.saturating_add(1);
                editor.remove_image = false;
                self.error_message = None;
                match kind {
                    EditorImageKind::File => {}
                    EditorImageKind::Clipboard => {
                        self.info_message = Some(t!("characters.clipboard.image_pasted").to_string());
                    }
                }
            }
            EditorImageOutcome::Failed(err) => {
                self.error_message = Some(match kind {
                    EditorImageKind::File => tf!("characters.editor.image_load_error", err = err),
                    EditorImageKind::Clipboard => tf!("characters.clipboard.paste_error", err = err),
                });
            }
        }
    }

    fn clear_thumbnail(&mut self, name: &str) {
        self.thumb_state.remove(name);
        self.thumb_requested.remove(name);
    }

    fn clear_all_thumbnails(&mut self) {
        self.thumb_state.clear();
        self.thumb_requested.clear();
    }
}

/// Draws the editor's preview box: the pending image's preview texture (uploaded once from the
/// worker-built, bounded `pending_preview`; never from the full image), a spinner while a load
/// runs (`loading`), or the matching status line.
fn draw_editor_preview(ui: &mut egui::Ui, ctx: &egui::Context, editor: &mut CharacterEditorState, loading: bool) {
    let size = egui::vec2(EDITOR_PREVIEW_SIDE_PX, EDITOR_PREVIEW_SIDE_PX);
    ui.group(|ui| {
        ui.set_min_size(size + egui::vec2(16.0, 16.0));
        if loading {
            ui.spinner();
        }
        if editor.pending_image.is_some() {
            if let Some(preview) = editor.pending_preview.take() {
                editor.pending_texture = Some(ctx.load_texture(
                    format!("characters-editor-preview-{}", editor.pending_image_rev),
                    preview,
                    TextureOptions::LINEAR,
                ));
            }
            if let Some(tex) = editor.pending_texture.as_ref() {
                ui.add(egui::Image::new((tex.id(), size)));
                ui.label(t!("characters.editor.preview_will_save"));
                return;
            }
        }
        if editor.remove_image {
            ui.label(t!("characters.editor.preview_will_delete"));
        } else {
            ui.label(t!("characters.editor.preview_none_selected"));
        }
    });
}

fn spawn_thumbnail_worker() -> (
    Sender<ThumbnailJob>,
    Receiver<ThumbnailResult>,
    JoinHandle<()>,
) {
    let (tx_job, rx_job) = mpsc::channel::<ThumbnailJob>();
    let (tx_result, rx_result) = mpsc::channel::<ThumbnailResult>();
    let handle = thread::spawn(move || {
        while let Ok(job) = rx_job.recv() {
            match job {
                ThumbnailJob::Stop => break,
                ThumbnailJob::Load { name, path } => {
                    let path_str = path.to_string_lossy();
                    if !ms_storage::global::storage().exists(path_str.as_ref()) {
                        let _ = tx_result.send(ThumbnailResult {
                            name,
                            decoded: None,
                            missing: true,
                            error: None,
                        });
                        continue;
                    }
                    match load_thumb_image(&path) {
                        Ok(decoded) => {
                            let _ = tx_result.send(ThumbnailResult {
                                name,
                                decoded: Some(decoded),
                                missing: false,
                                error: None,
                            });
                        }
                        Err(err) => {
                            let _ = tx_result.send(ThumbnailResult {
                                name,
                                decoded: None,
                                missing: false,
                                error: Some(err),
                            });
                        }
                    }
                }
            }
        }
    });
    (tx_job, rx_result, handle)
}

fn load_thumb_image(path: &Path) -> Result<DecodedImage, String> {
    let img = image::open(path).map_err(|err| err.to_string())?;
    let thumb = img
        .thumbnail(CARD_THUMB_SIDE_PX, CARD_THUMB_SIDE_PX)
        .to_rgba8();
    let width = thumb.width() as usize;
    let height = thumb.height() as usize;
    Ok(DecodedImage {
        width,
        height,
        rgba: thumb.into_raw(),
    })
}

/// Worker body of one editor image job: reads `source` (file decode or clipboard read, both
/// blocking) and builds the full image plus a preview bounded by `preview_max_side` (>= 1).
/// Failures are logged here with their source and returned as the technical message.
fn run_editor_image_job(source: &EditorImageSource, preview_max_side: usize) -> EditorImageOutcome {
    let rgba = match source {
        EditorImageSource::File(path) => image::open(path).map(|decoded| decoded.to_rgba8()).map_err(|err| err.to_string()),
        EditorImageSource::Clipboard => paste_image::read_image_from_clipboard().and_then(|pasted| {
            let width = u32::try_from(pasted.width).map_err(|err| err.to_string())?;
            let height = u32::try_from(pasted.height).map_err(|err| err.to_string())?;
            image::RgbaImage::from_raw(width, height, pasted.rgba)
                .ok_or_else(|| format!("clipboard image buffer does not match its size {width}x{height}"))
        }),
    };
    match rgba.and_then(|rgba| editor_image_from_rgba(rgba, preview_max_side)) {
        Ok(image) => EditorImageOutcome::Ready(Box::new(image)),
        Err(err) => {
            runtime_log::log_warn(format!("[characters] editor image load failed: source={source:?} error={err}"));
            EditorImageOutcome::Failed(err)
        }
    }
}

/// Splits a decoded straight-alpha image into the editor's full image (converted exactly as
/// the former synchronous loader did, so Save writes the same bytes) and its preview, whose
/// long side is at most `preview_max_side` (the owner's `fit_within`: aspect kept; a smaller
/// image is not upscaled).
///
/// # Errors
/// A technical message when a size does not fit `usize`.
fn editor_image_from_rgba(rgba: image::RgbaImage, preview_max_side: usize) -> Result<EditorImage, String> {
    let (width, height) = rgba.dimensions();
    let (preview_width, preview_height) = fit_within(width, height, preview_max_side);
    let preview = if (preview_width, preview_height) == (width, height) {
        color_image_from_rgba(&rgba)?
    } else {
        color_image_from_rgba(&image::imageops::resize(&rgba, preview_width, preview_height, image::imageops::FilterType::Triangle))?
    };
    let full = color_image_from_rgba(&rgba)?;
    Ok(EditorImage { full, preview })
}

/// `ColorImage::from_rgba_unmultiplied` of a straight-alpha image (its buffer always matches
/// its size, so egui's length assert cannot fire).
fn color_image_from_rgba(rgba: &image::RgbaImage) -> Result<ColorImage, String> {
    let width = usize::try_from(rgba.width()).map_err(|err| err.to_string())?;
    let height = usize::try_from(rgba.height()).map_err(|err| err.to_string())?;
    Ok(ColorImage::from_rgba_unmultiplied([width, height], rgba.as_raw()))
}

fn save_color_image_png(path: &Path, image: &ColorImage) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let parent_str = parent.to_string_lossy();
        ms_storage::global::storage()
            .create_dir_all(parent_str.as_ref())
            .map_err(|err| err.to_string())?;
    }
    let mut rgba = Vec::with_capacity(image.pixels.len() * 4);
    for px in &image.pixels {
        rgba.extend_from_slice(&px.to_array());
    }
    image::save_buffer_with_format(
        path,
        &rgba,
        image.size[0] as u32,
        image.size[1] as u32,
        image::ColorType::Rgba8,
        ImageFormat::Png,
    )
    .map_err(|err| err.to_string())
}

/// Loads the title's character roster (`characters/characters.json`), normalized
/// (trimmed non-empty names, normalized groups, deduped and sorted by lowercase name).
///
/// When the document is ABSENT, legacy `characters/*.txt` files are migrated: they are
/// written as the new `characters.json` and then deleted.
///
/// # Errors
/// Returns a technical message when the characters directory cannot be created, the
/// document cannot be read, or it does not parse as a roster. A malformed
/// `characters.json` is NEVER replaced: no migration runs and the `*.txt` files stay.
fn load_entries(project: &ProjectData) -> Result<Vec<CharacterEntry>, String> {
    load_entries_in(&project.paths.characters_dir)
}

/// [`load_entries`] for the characters directory `chars_dir`.
///
/// # Errors
/// As [`load_entries`].
fn load_entries_in(chars_dir: &Path) -> Result<Vec<CharacterEntry>, String> {
    let store = ms_storage::global::storage();
    let chars_dir_str = chars_dir.to_string_lossy();
    store
        .create_dir_all(chars_dir_str.as_ref())
        .map_err(|err| err.to_string())?;
    let json_path = chars_dir.join(CHARACTERS_FILE_NAME);
    if let Some(parsed) = ms_docstore::read::<Vec<CharacterEntry>>(&characters_doc(chars_dir)).map_err(|err| {
        ms_log::runtime_log::log_error(format!(
            "[characters::load] failed to load characters; path={} error={err} possible_cause=damaged characters.json (left untouched, no txt migration)",
            json_path.display()
        ));
        err.to_string()
    })? {
        let mut normalized = parsed
            .into_iter()
            .filter_map(|entry| {
                let name = entry.name.trim().to_string();
                if name.is_empty() {
                    return None;
                }
                Some(CharacterEntry {
                    name,
                    description: entry.description,
                    groups: normalize_groups(entry.groups),
                })
            })
            .collect::<Vec<_>>();
        dedupe_and_sort_entries(&mut normalized);
        return Ok(normalized);
    }

    let mut from_txt = Vec::new();
    let mut txt_files_to_remove: Vec<PathBuf> = Vec::new();
    if let Ok(dir_entries) = store.read_dir(chars_dir_str.as_ref()) {
        for dir_entry in dir_entries {
            // Storage lists only files and directories; treat every non-directory
            // as a file, mirroring the previous `!path.is_file()` skip.
            if dir_entry.is_dir {
                continue;
            }
            // Rebuild the full path so extension/stem parsing and reads stay identical.
            let path = chars_dir.join(&dir_entry.name);
            let is_txt = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_ascii_lowercase() == "txt")
                .unwrap_or(false);
            if !is_txt {
                continue;
            }
            let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().to_string()) else {
                continue;
            };
            let path_str = path.to_string_lossy();
            let description = store
                .read_to_string(path_str.as_ref())
                .unwrap_or_default()
                .trim()
                .to_string();
            from_txt.push(CharacterEntry {
                name: stem,
                description,
                groups: Vec::new(),
            });
            txt_files_to_remove.push(path);
        }
    }
    dedupe_and_sort_entries(&mut from_txt);
    // The `*.txt` sources are deleted right below, so the new roster's directory entry must
    // be durable first (otherwise a power loss could leave neither).
    save_entries_in(chars_dir, &from_txt, ms_docstore::Durability::ContentsAndDirectory)?;
    for path in txt_files_to_remove {
        let path_str = path.to_string_lossy();
        let _ = store.remove_file(path_str.as_ref());
    }
    Ok(from_txt)
}

/// Replaces the title's `characters.json` with `entries` (atomic write through the
/// document store, historical 2-space layout without a trailing newline; the characters
/// directory is created when missing). Runs on the GUI thread, so the write is not fsynced
/// (`Durability::None`: a crash may lose it, never tear the file).
///
/// # Errors
/// Returns a technical message when the existing document cannot be read or is malformed
/// (it is never replaced), or the new one cannot be serialized or written.
fn save_entries(project: &ProjectData, entries: &[CharacterEntry]) -> Result<(), String> {
    save_entries_in(&project.paths.characters_dir, entries, ms_docstore::Durability::None)
}

/// [`save_entries`] for the characters directory `chars_dir` with `durability`. Under the
/// document lock the existing document is read first: an unreadable or malformed one is
/// NEVER replaced (the check and the write are one critical section).
///
/// # Errors
/// As [`save_entries`].
fn save_entries_in(chars_dir: &Path, entries: &[CharacterEntry], durability: ms_docstore::Durability) -> Result<(), String> {
    let options = ms_docstore::WriteOptions { durability, ..ms_docstore::WriteOptions::default() };
    ms_docstore::with_lock(&characters_doc(chars_dir), |locked| {
        locked.read_value().map_err(|err| err.to_string())?;
        locked.write(entries, options).map(|_| ()).map_err(|err| err.to_string())
    })
}

/// File name of the roster inside a title's characters directory.
const CHARACTERS_FILE_NAME: &str = "characters.json";

/// The roster `characters.json` inside `chars_dir` as a docstore document.
fn characters_doc(chars_dir: &Path) -> ms_docstore::DocRef {
    ms_docstore::DocRef::new(chars_dir.join(CHARACTERS_FILE_NAME), ms_docstore::DocKind::Characters)
}

fn dedupe_and_sort_entries(entries: &mut Vec<CharacterEntry>) {
    let mut map = HashMap::new();
    for entry in entries.drain(..) {
        map.insert(entry.name.to_lowercase(), entry);
    }
    let mut values: Vec<CharacterEntry> = map.into_values().collect();
    values.sort_by_key(|entry| entry.name.to_lowercase());
    *entries = values;
}

fn normalize_groups(values: Vec<String>) -> Vec<String> {
    let mut used = HashSet::new();
    let mut out = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_lowercase();
        if used.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    out.sort_by_key(|v| v.to_lowercase());
    out
}

fn safe_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\n' | '\r' | '\t'
        ) {
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= MAX_NAME_LEN {
            break;
        }
    }
    if out.is_empty() {
        "unnamed".to_string()
    } else {
        out
    }
}

fn sanitize_texture_id(name: &str) -> String {
    name.chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { '_' })
        .collect()
}

fn image_path_for(project: &ProjectData, name: &str) -> PathBuf {
    project.paths.characters_dir.join(format!("{name}.png"))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod persistence_tests {
    use super::{CHARACTERS_FILE_NAME, CharacterEntry, CharactersTabState, load_entries_in, save_entries_in};
    use ms_docstore::Durability;

    fn io<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, String> {
        result.map_err(|err| err.to_string())
    }

    /// Declared behavior change: a malformed `characters.json` is reported and left
    /// byte-identical, and the legacy `*.txt` files are neither migrated nor deleted.
    #[test]
    fn malformed_roster_is_never_replaced_by_txt_migration() -> Result<(), String> {
        let dir = io(tempfile::tempdir())?;
        let json = dir.path().join(CHARACTERS_FILE_NAME);
        let txt = dir.path().join("Alice.txt");
        io(std::fs::write(&json, "[{\"name\": "))?;
        io(std::fs::write(&txt, "legacy"))?;
        assert!(load_entries_in(dir.path()).is_err());
        assert_eq!(io(std::fs::read_to_string(&json))?, "[{\"name\": ");
        assert!(txt.exists());
        Ok(())
    }

    /// An absent roster is migrated from `*.txt` (written, then the txt removed), and a
    /// saved roster reads back normalized in the historical layout.
    #[test]
    fn absent_roster_migrates_txt_and_round_trips() -> Result<(), String> {
        let dir = io(tempfile::tempdir())?;
        let txt = dir.path().join("Bob.txt");
        io(std::fs::write(&txt, " about bob \n"))?;
        let migrated = load_entries_in(dir.path())?;
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].name, "Bob");
        assert_eq!(migrated[0].description, "about bob");
        assert!(!txt.exists());

        let entries = vec![CharacterEntry { name: "Zed".to_string(), description: String::new(), groups: vec!["a".to_string()] }];
        save_entries_in(dir.path(), &entries, Durability::None)?;
        let raw = io(std::fs::read_to_string(dir.path().join(CHARACTERS_FILE_NAME)))?;
        assert_eq!(raw, io(serde_json::to_string_pretty(&entries))?);
        let loaded = load_entries_in(dir.path())?;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].groups, vec!["a".to_string()]);
        Ok(())
    }

    /// A save never replaces a malformed roster (e.g. corrupted after it was loaded).
    #[test]
    fn save_refuses_to_replace_a_malformed_roster() -> Result<(), String> {
        let dir = io(tempfile::tempdir())?;
        let json = dir.path().join(CHARACTERS_FILE_NAME);
        io(std::fs::write(&json, "[{\"name\": "))?;
        let entries = vec![CharacterEntry { name: "Zed".to_string(), description: String::new(), groups: Vec::new() }];
        assert!(save_entries_in(dir.path(), &entries, Durability::None).is_err());
        assert_eq!(io(std::fs::read_to_string(&json))?, "[{\"name\": ");
        Ok(())
    }

    /// After a failed load the tab refuses to write and shows the load error again.
    #[test]
    fn a_failed_load_blocks_writes_until_a_successful_reload() {
        let mut state = CharactersTabState::default();
        state.load_error = Some("load failed".to_string());
        assert!(!state.writes_allowed());
        assert_eq!(state.error_message.as_deref(), Some("load failed"));
        state.load_error = None;
        assert!(state.writes_allowed());
    }
}

#[cfg(test)]
mod editor_image_tests {
    use super::{
        EditorImageKind, EditorImageLoader, EditorImageOutcome, EditorImagePoll, EditorImageSource, editor_image_from_rgba,
        run_editor_image_job,
    };
    use eframe::egui;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Polls `loader` until it answers, failing after a generous deadline.
    fn wait_answer(loader: &mut EditorImageLoader) -> EditorImagePoll {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(polled) = loader.poll() {
                return polled;
            }
            assert!(Instant::now() < deadline, "the editor image job never answered");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn failed_text(polled: EditorImagePoll) -> String {
        match polled {
            EditorImagePoll::Answer(_, EditorImageOutcome::Failed(text)) => text,
            other => panic!("expected a failed answer, got {other:?}"),
        }
    }

    /// The worker result holds the FULL image (converted exactly as the former synchronous
    /// loader did, so Save writes the same bytes) and a preview within the bound.
    #[test]
    fn worker_result_holds_the_full_image_and_a_bounded_preview() -> Result<(), String> {
        let rgba = image::RgbaImage::from_fn(5000, 300, |x, y| image::Rgba([u8::try_from(x % 256).unwrap_or(0), u8::try_from(y % 256).unwrap_or(0), 7, 128]));
        let expected_full = egui::ColorImage::from_rgba_unmultiplied([5000, 300], rgba.as_raw());
        let image = editor_image_from_rgba(rgba, 2048)?;
        assert_eq!(image.full.size, [5000, 300]);
        assert_eq!(image.full.pixels, expected_full.pixels);
        assert_eq!(image.preview.size, [2048, 123]);
        Ok(())
    }

    /// End to end over a real file: decode + preview on the job, a missing file is a failure.
    #[test]
    fn file_job_decodes_full_image_and_preview() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
        let path = dir.path().join("tall.png");
        image::RgbaImage::from_pixel(10, 3000, image::Rgba([1, 2, 3, 255])).save(&path).map_err(|err| err.to_string())?;
        match run_editor_image_job(&EditorImageSource::File(path), 1024) {
            EditorImageOutcome::Ready(image) => {
                assert_eq!(image.full.size, [10, 3000]);
                assert!(image.preview.size[0] <= 1024 && image.preview.size[1] <= 1024, "{:?}", image.preview.size);
            }
            EditorImageOutcome::Failed(err) => return Err(err),
        }
        let missing = run_editor_image_job(&EditorImageSource::File(dir.path().join("absent.png")), 1024);
        assert!(matches!(missing, EditorImageOutcome::Failed(_)));
        Ok(())
    }

    /// `start` (what the Load / Paste buttons lead to) returns before the job runs: the job is
    /// blocked until released, and the loader reports busy with no answer meanwhile.
    #[test]
    fn start_never_runs_the_job_inline() {
        let ctx = egui::Context::default();
        let mut loader = EditorImageLoader::default();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        loader.start(&ctx, EditorImageKind::File, move || {
            if release_rx.recv().is_err() {
                return EditorImageOutcome::Failed("released by drop".to_string());
            }
            EditorImageOutcome::Failed("done".to_string())
        });
        assert_eq!(loader.busy_kind(), Some(EditorImageKind::File));
        assert!(loader.poll().is_none());
        assert!(release_tx.send(()).is_ok());
        assert_eq!(failed_text(wait_answer(&mut loader)), "done");
        assert_eq!(loader.busy_kind(), None);
    }

    /// A superseded job's answer is dropped: only the latest job is applied, and a cancelled
    /// job answers nothing.
    #[test]
    fn stale_answers_are_dropped() {
        let ctx = egui::Context::default();
        let mut loader = EditorImageLoader::default();
        let (release_a_tx, release_a_rx) = mpsc::channel::<()>();
        loader.start(&ctx, EditorImageKind::File, move || {
            // Answers only after the newer job was applied.
            if release_a_rx.recv().is_err() {
                return EditorImageOutcome::Failed("A (released by drop)".to_string());
            }
            EditorImageOutcome::Failed("A".to_string())
        });
        loader.start(&ctx, EditorImageKind::Clipboard, || EditorImageOutcome::Failed("B".to_string()));
        let polled = wait_answer(&mut loader);
        assert!(matches!(&polled, EditorImagePoll::Answer(EditorImageKind::Clipboard, _)));
        assert_eq!(failed_text(polled), "B");
        assert!(release_a_tx.send(()).is_ok());

        loader.start(&ctx, EditorImageKind::File, || EditorImageOutcome::Failed("C".to_string()));
        loader.cancel();
        std::thread::sleep(Duration::from_millis(50));
        assert!(loader.poll().is_none(), "A and the cancelled C are never applied");
        assert_eq!(loader.busy_kind(), None);
    }
}
