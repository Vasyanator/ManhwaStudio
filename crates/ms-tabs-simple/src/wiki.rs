/*
FILE OVERVIEW: crates/ms-tabs-simple/src/wiki.rs
Wiki tab for rendering local Markdown docs from `wiki/<lang>/` with file tabs and
an async image pipeline.

Localized wiki layout:
- `wiki/` holds one Markdown folder per UI language (`wiki/ru`, `wiki/en`, …) plus
  a single shared `wiki/images/` tree, so screenshots are not duplicated per
  language; the localized pages link them as `../images/...`.
- the folder is picked from the ACTIVE UI locale's language subtag
  (`resolve_locale_wiki_dir`): `wiki/<lang>` -> `wiki/en` -> `wiki/` itself, using
  the first one that exists. Resolution happens in the scan worker, never on the
  GUI thread, and the tab re-scans when the user switches the interface language.

Main structs:
- `WikiTabState`: tab state, selected file, async receivers, and image cache.
- `WikiFileEntry`: one markdown file from `wiki/`.
- `WikiDocument`: loaded markdown file plus parsed render blocks.
- `WikiBlock`: simplified markdown blocks (headings, paragraphs, lists, blockquotes,
  image rows, code).
- `WikiImageSpec`: one image inside a row (resolved source + optional `w=NN%`).
- `WikiImageEntry`: image cache record (pending/ready/failed).
- `InlineSegment`: inline markdown fragment for plain/code/bold text.

Background work (GUI-safe):
- wiki scan (`spawn_scan_thread`) runs in a worker thread.
- markdown read+parse (`spawn_document_load_thread`) runs in a worker thread.
- image decode (`spawn_image_load_thread`) runs in worker threads per unique image; the
  same worker splits the decoded image into `PreparedTiles` (side chosen on the GUI thread:
  `min(PORTABLE_TILE_SIDE, max_texture_side)`), so no texture side can exceed the backend
  limit. The GUI thread only uploads the prepared tiles once (`TiledImage::sync_prepared`)
  and paints them fitted (`paint_fitted_clipped`) at full resolution. The upload stays the plain
  `sync_prepared`, not the logged family: one attempt per loaded file, and its failure is the
  cache entry's state, shown inline.
All results are delivered via channels and polled from `draw()`.

Inline rendering notes:
- headings and body text use the same inline parser (`parse_inline_segments`),
  so markdown markers like `**bold**` are removed consistently in all block types.
- bold text prefers a dedicated bold font family (`system-ui-sans-bold`) and
  falls back to stronger color emphasis when bold font is unavailable.
- image destinations accept Markdown angle delimiters (`<path with spaces>`),
  which are stripped before local path resolution.
- relative local image paths are normalized through `PathBuf` on Windows and
  use the same invalid-character replacement as installer ZIP extraction.

List rendering notes:
- unordered items accept both Markdown markers, `- text` and `* text`; a marker
  must be followed by a space, so `**bold**` at line start and an asterisk
  thematic break (`***`, `* * *`) stay plain text.
- ordered items keep the ordinal written in the Markdown source (`1. 2. 3.`),
  they are not renumbered and not collapsed to a single `1.`.
- both list kinds draw the marker in the strong text color and align the item
  text past a measured marker column, so wrapped lines hang under the text.

Blockquote rendering notes:
- a line starting with `>` becomes a `Quote` block; consecutive `>` lines of the
  same nesting depth are merged into one block, and a depth change starts a new one.
- the block is highlighted: faint background across the full content width, an
  indent per nesting level, and one vertical accent bar per level in the margin.

Image rendering notes:
- a Markdown line made only of `![alt](src)` tags becomes one `ImageRow`; two
  tags on the same line render side by side, the shorter one vertically centered.
- each image defaults to `WIKI_DEFAULT_IMAGE_WIDTH_FRACTION` of the content
  width (so two defaults fill one row) and is never upscaled past its native
  size; a `w=NN%` token inside the alt text overrides the target width.
- the alt text itself is not drawn under the image (it only carries directives).
*/

use eframe::egui;
use egui::TextureOptions;
use ms_log::runtime_log;
use ms_widgets::tiled_image::{Alpha, PORTABLE_TILE_SIDE, PreparedTiles, TiledImage, UploadBudget, tile_side_for};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

#[derive(Debug, Clone)]
struct WikiFileEntry {
    title: String,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct WikiDocument {
    path: PathBuf,
    markdown: String,
    blocks: Vec<WikiBlock>,
}

#[derive(Debug, Clone)]
enum WikiBlock {
    Heading { level: usize, text: String },
    Paragraph(String),
    Bullet(String),
    /// Ordered list item. `number` is the number written in the Markdown source,
    /// so `1. 2. 3.` renders as written instead of repeating the first marker.
    Numbered { number: u32, text: String },
    Code(String),
    /// Markdown blockquote (`> text`). `level` is the nesting depth already
    /// clamped to `WIKI_QUOTE_MAX_LEVEL`; `text` holds the consecutive quote
    /// lines joined by `\n` with their `>` markers removed.
    Quote { level: u8, text: String },
    /// One or more images sharing a single horizontal row. A one-spec row is a
    /// normal standalone image; a two-spec row renders the images side by side.
    ImageRow(Vec<WikiImageSpec>),
}

/// One image inside a [`WikiBlock::ImageRow`].
///
/// `source` is the resolved storage-relative image path or remote URL.
/// `width_percent` is the optional `w=NN%` directive parsed from the Markdown
/// alt text (percentage of the wiki content width); `None` selects the default
/// width fraction. Alt text is not rendered, so it only carries directives.
#[derive(Debug, Clone)]
struct WikiImageSpec {
    source: String,
    width_percent: Option<f32>,
}

/// Image cache record. `tiles` is set once the worker's tiles were uploaded; its grid never
/// has a tile side above the backend's `max_texture_side`.
struct WikiImageEntry {
    tiles: Option<TiledImage>,
    original_size: egui::Vec2,
    pending: bool,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct InlineSegment {
    text: String,
    is_code: bool,
    is_bold: bool,
}

/// Root of the wiki tree, parent of the per-language Markdown folders and of the
/// shared `images/` tree they link into.
const WIKI_ROOT_DIR: &str = "wiki";

/// Language folder used when the active UI language has no folder of its own.
const WIKI_FALLBACK_LANGUAGE_DIR: &str = "en";

/// Default display width of a wiki image as a fraction of the available content
/// width when no `w=NN%` directive is present. Two default images fill one row.
const WIKI_DEFAULT_IMAGE_WIDTH_FRACTION: f32 = 0.5;

/// Left indent of a list item marker inside the wiki content, in points.
const WIKI_LIST_INDENT: f32 = 6.0;

/// Minimum width of the list marker column, in points. Wider markers (`10.`)
/// grow the column, so the text of one list stays aligned.
const WIKI_LIST_MARKER_MIN_WIDTH: f32 = 20.0;

/// Deepest blockquote nesting that still gets its own accent bar and indent
/// step. Deeper quotes render as this level, which keeps the computed inner
/// margin inside the `i8` range egui uses for margins.
const WIKI_QUOTE_MAX_LEVEL: u8 = 4;

/// Horizontal indent added per blockquote nesting level, in points. Also the
/// spacing between the accent bars of nested levels.
const WIKI_QUOTE_LEVEL_INDENT: i8 = 8;

/// Gap between the innermost blockquote accent bar and the quote text, in points.
const WIKI_QUOTE_TEXT_PADDING: i8 = 6;

/// Width of one blockquote accent bar, in points.
const WIKI_QUOTE_BAR_WIDTH: f32 = 3.0;

/// Owned render instruction for one slot of an image row, decoupled from the
/// image cache so the egui layout closure does not need to borrow the tab state.
enum WikiRowItem {
    /// A loaded image: its cache key (drawn from the tile cache) and display size.
    Image {
        key: String,
        size: egui::Vec2,
    },
    Pending(String),
    Error {
        source: String,
        error: String,
    },
    Missing(String),
}

enum WikiScanResult {
    /// The language folder the scan settled on plus the Markdown files inside it.
    Ok {
        dir: PathBuf,
        files: Vec<WikiFileEntry>,
    },
    Err(String),
}

enum WikiDocLoadResult {
    Ok(WikiDocument),
    Err(String),
}

enum WikiImageLoadResult {
    /// Decoded and split on the worker; boxed, the tiles hold the whole image.
    Ok {
        key: String,
        tiles: Box<PreparedTiles>,
    },
    Err {
        key: String,
        error: String,
    },
}

pub struct WikiTabState {
    /// Root of the wiki tree (`wiki/`), parent of the per-language folders.
    wiki_root: PathBuf,
    /// Language folder the last scan settled on; `wiki_root` until it reports.
    wiki_dir: PathBuf,
    /// UI locale the current file list was scanned for; a change re-scans.
    locale: ms_i18n::LocaleTag,
    files: Vec<WikiFileEntry>,
    selected_idx: Option<usize>,
    doc: Option<WikiDocument>,
    scan_rx: Option<Receiver<WikiScanResult>>,
    doc_rx: Option<Receiver<WikiDocLoadResult>>,
    image_rx: Receiver<WikiImageLoadResult>,
    image_tx: Sender<WikiImageLoadResult>,
    image_cache: HashMap<String, WikiImageEntry>,
    status: String,
}

impl WikiTabState {
    /// Creates the tab and starts the first scan for the active UI language.
    pub fn new() -> Self {
        let (image_tx, image_rx) = channel();
        let root = PathBuf::from(WIKI_ROOT_DIR);
        let mut state = Self {
            wiki_dir: root.clone(),
            wiki_root: root,
            locale: ms_i18n::active_locale(),
            files: Vec::new(),
            selected_idx: None,
            doc: None,
            scan_rx: None,
            doc_rx: None,
            image_rx,
            image_tx,
            image_cache: HashMap::new(),
            status: t!("wiki.initializing").to_owned(),
        };
        state.refresh_files();
        state
    }

    /// Draws the tab, re-scanning first if the user switched the interface
    /// language since the last frame (the wiki folder is per-language).
    pub fn draw(&mut self, ui: &mut egui::Ui) {
        self.sync_locale();
        self.poll_background(ui.ctx());

        ui.horizontal(|ui| {
            if ui.button(t!("wiki.refresh_list_button")).clicked() {
                self.refresh_files();
            }
            ui.label(tf!("wiki.folder_path", path = self.wiki_dir.display()));
        });
        ui.label(&self.status);
        ui.separator();

        self.draw_file_tabs(ui);
        ui.separator();
        self.draw_document(ui);
    }

    fn draw_file_tabs(&mut self, ui: &mut egui::Ui) {
        let mut clicked_idx = None;
        egui::ScrollArea::horizontal()
            .id_salt("wiki_files_tabs")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (idx, entry) in self.files.iter().enumerate() {
                        let selected = self.selected_idx == Some(idx);
                        if ui.selectable_label(selected, &entry.title).clicked() {
                            clicked_idx = Some(idx);
                        }
                    }
                });
            });
        if self.files.is_empty() {
            ui.label(t!("wiki.no_files"));
        }
        if let Some(idx) = clicked_idx {
            self.selected_idx = Some(idx);
            self.load_selected_file();
        }
    }

    fn draw_document(&mut self, ui: &mut egui::Ui) {
        let Some(doc) = self.doc.as_ref() else {
            if self.files.is_empty() {
                ui.label(t!("wiki.add_files_hint"));
            } else {
                ui.label(t!("wiki.select_file_hint"));
            }
            return;
        };
        let path_label = doc.path.display().to_string();
        let chars_count = doc.markdown.chars().count();
        let blocks = doc.blocks.clone();

        // Russian needs the correct plural form of "символ" for the count, so the
        // count noun is a `tp!` plural entry (`wiki.chars`) rather than being baked
        // into the frame; the frame only positions the path and the pluralized count.
        let chars = tp!("wiki.chars", chars_count);
        ui.small(tf!("wiki.document_char_count", path_label = path_label, chars = chars));
        ui.separator();

        egui::ScrollArea::vertical()
            .id_salt("wiki_doc_scroll")
            .show(ui, |ui| {
                for block in &blocks {
                    self.draw_block(ui, block);
                }
            });
    }

    fn draw_block(&mut self, ui: &mut egui::Ui, block: &WikiBlock) {
        match block {
            WikiBlock::Heading { level, text } => {
                let size = match level {
                    1 => 28.0,
                    2 => 24.0,
                    3 => 20.0,
                    _ => 18.0,
                };
                ui.add_space(6.0);
                self.draw_inline_text(ui, text, Some(size), true);
            }
            WikiBlock::Paragraph(text) => {
                self.draw_inline_text(ui, text, None, false);
            }
            WikiBlock::Bullet(text) => {
                self.draw_list_item(ui, "•", text);
            }
            WikiBlock::Numbered { number, text } => {
                self.draw_list_item(ui, &format!("{number}."), text);
            }
            WikiBlock::Code(text) => {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(text).monospace())
                            .sense(egui::Sense::hover()),
                    );
                });
            }
            WikiBlock::Quote { level, text } => {
                self.draw_quote(ui, *level, text);
            }
            WikiBlock::ImageRow(specs) => {
                self.draw_image_row(ui, specs);
            }
        }
        ui.add_space(4.0);
    }

    /// Draws a block of body text, one Markdown source line per UI line.
    ///
    /// `base_size` overrides the font size (headings) and `base_strong` renders
    /// every segment bold; inline `**bold**` and `` `code` `` markers are applied
    /// on top of both.
    fn draw_inline_text(&self, ui: &mut egui::Ui, text: &str, base_size: Option<f32>, base_strong: bool) {
        for line in text.lines() {
            ui.horizontal_wrapped(|ui| {
                draw_inline_segments(ui, line, base_size, base_strong);
            });
        }
    }

    /// Draws one list item as a highlighted marker column followed by the text.
    ///
    /// `marker` is the already formatted bullet or ordinal (`•`, `3.`). It is
    /// drawn in the strong text color so lists stand out from body text, and the
    /// text of every line starts past a marker column at least
    /// [`WIKI_LIST_MARKER_MIN_WIDTH`] wide, so wrapped lines and longer ordinals
    /// keep the same left edge.
    fn draw_list_item(&self, ui: &mut egui::Ui, marker: &str, text: &str) {
        let marker_color = ui.visuals().strong_text_color();
        let font_id = egui::TextStyle::Body.resolve(ui.style());
        // The column is measured, not guessed, so `10.` does not push its own text
        // out of line with the shorter markers of the same list.
        let marker_width = ui.painter().layout_no_wrap(marker.to_owned(), font_id, marker_color).size().x;
        let column = marker_width.max(WIKI_LIST_MARKER_MIN_WIDTH);

        for (line_idx, line) in text.lines().enumerate() {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(WIKI_LIST_INDENT);
                if line_idx == 0 {
                    ui.label(egui::RichText::new(marker).strong().color(marker_color));
                    ui.add_space((column - marker_width).max(0.0));
                } else {
                    // Continuation lines are indented to the text column, giving the
                    // item a hanging indent instead of restarting at the margin.
                    ui.add_space(column);
                }
                draw_inline_segments(ui, line, None, false);
            });
        }
    }

    /// Draws a Markdown blockquote as a highlighted, indented block.
    ///
    /// `level` is the nesting depth (clamped to [`WIKI_QUOTE_MAX_LEVEL`]); the
    /// block is filled with the faint background color, spans the full content
    /// width, and carries one vertical accent bar per nesting level inside its
    /// left margin. `text` may contain `\n`, which renders as separate lines.
    fn draw_quote(&self, ui: &mut egui::Ui, level: u8, text: &str) {
        let level = level.clamp(1, WIKI_QUOTE_MAX_LEVEL);
        let bar_color = ui.visuals().weak_text_color();
        let frame = egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .corner_radius(egui::CornerRadius::same(2))
            .inner_margin(egui::Margin { left: quote_left_margin(level), right: 6, top: 4, bottom: 4 });
        let response = frame
            .show(ui, |ui| {
                // Stretch the frame across the content width so the highlight covers
                // the whole quoted line, not just the width of its text.
                ui.set_min_width(ui.available_width());
                self.draw_inline_text(ui, text, None, false);
            })
            .response;

        // The accent bars live inside the frame's left margin, so they are painted
        // after the frame body and never overlap the quoted text.
        let rect = response.rect;
        for index in 0..level {
            let x = rect.left() + f32::from(WIKI_QUOTE_TEXT_PADDING) / 2.0 + f32::from(index) * f32::from(WIKI_QUOTE_LEVEL_INDENT);
            let bar = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(WIKI_QUOTE_BAR_WIDTH, rect.height()));
            ui.painter().rect_filled(bar, egui::CornerRadius::same(1), bar_color);
        }
    }

    /// Draws a row of one or more images on a single horizontal line.
    ///
    /// Each image targets its `w=NN%` directive or the default width fraction of
    /// the available content width, is never upscaled past its native size, and
    /// the whole row is uniformly shrunk if the combined width (plus spacing)
    /// would overflow. Loaded images are vertically centered against the tallest
    /// one; pending or failed images render an inline placeholder in their slot.
    fn draw_image_row(&mut self, ui: &mut egui::Ui, specs: &[WikiImageSpec]) {
        let tile_side = tile_side_for(ui.ctx(), PORTABLE_TILE_SIDE);
        for spec in specs {
            self.ensure_image_loading(ui.ctx(), &spec.source, tile_side);
        }

        let available = ui.available_width().max(1.0);
        let spacing = ui.spacing().item_spacing.x;

        // First pass: resolve the display size of every already-loaded image.
        let display_sizes: Vec<Option<egui::Vec2>> = specs
            .iter()
            .map(|spec| self.image_display_size(spec, available))
            .collect();

        // Uniformly shrink the loaded images so the whole row fits the width
        // (keeps aspect ratios; only ever shrinks, never enlarges).
        let loaded_count = display_sizes.iter().filter(|size| size.is_some()).count();
        let total_w: f32 = display_sizes.iter().flatten().map(|size| size.x).sum();
        let gaps = spacing * (loaded_count.saturating_sub(1)) as f32;
        let total = total_w + gaps;
        let shrink = if total > available && total > 0.0 {
            available / total
        } else {
            1.0
        };

        // Build owned render items so the layout closure does not borrow `self`.
        let items: Vec<WikiRowItem> = specs
            .iter()
            .zip(display_sizes.iter())
            .map(|(spec, size)| self.build_row_item(spec, *size, shrink))
            .collect();

        // `ui.horizontal` uses `Align::Center`, so the shorter image is
        // vertically centered against the taller one automatically.
        let image_cache = &mut self.image_cache;
        ui.horizontal(|ui| {
            for item in &items {
                match item {
                    WikiRowItem::Image { key, size } => {
                        let rect = ui.allocate_exact_size(*size, egui::Sense::hover()).0;
                        if let Some(tiles) = image_cache.get_mut(key).and_then(|entry| entry.tiles.as_mut()) {
                            // The slot is allocated even without tiles (a failed upload keeps the
                            // row's layout), so this is the owner's clipped paint, not `show`.
                            tiles.paint_fitted_clipped(ui.painter(), rect, egui::Color32::WHITE);
                        }
                    }
                    WikiRowItem::Pending(source) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(tf!("wiki.image_loading", source = source));
                        });
                    }
                    WikiRowItem::Error { source, error } => {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            tf!("wiki.image_load_error", source = source, error = error),
                        );
                    }
                    WikiRowItem::Missing(source) => {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            tf!("wiki.image_not_loaded", source = source),
                        );
                    }
                }
            }
        });
    }

    /// Computes the pre-shrink display size of `spec` from its native size and
    /// width directive, or `None` if the image is not loaded yet.
    ///
    /// `available` is the row content width. The target width is `w=NN%` (or the
    /// default fraction) of `available`, clamped so it never exceeds the native
    /// width; the height follows the native aspect ratio.
    fn image_display_size(&self, spec: &WikiImageSpec, available: f32) -> Option<egui::Vec2> {
        let native = self
            .image_cache
            .get(&spec.source)
            .filter(|entry| entry.tiles.is_some())
            .map(|entry| entry.original_size)
            .filter(|size| size.x > 0.0 && size.y > 0.0)?;
        let fraction = spec
            .width_percent
            .map_or(WIKI_DEFAULT_IMAGE_WIDTH_FRACTION, |percent| percent / 100.0)
            .max(0.0);
        // Target width from the directive, never upscaled past the native width.
        let target_w = (available * fraction).clamp(1.0, native.x);
        let scale = target_w / native.x;
        Some(egui::vec2(target_w, native.y * scale))
    }

    /// Translates a spec plus its resolved size into an owned [`WikiRowItem`],
    /// applying the row-wide `shrink` factor to loaded images.
    fn build_row_item(
        &self,
        spec: &WikiImageSpec,
        display_size: Option<egui::Vec2>,
        shrink: f32,
    ) -> WikiRowItem {
        let Some(entry) = self.image_cache.get(&spec.source) else {
            return WikiRowItem::Missing(spec.source.clone());
        };
        if let (Some(size), Some(_)) = (display_size, entry.tiles.as_ref()) {
            return WikiRowItem::Image {
                key: spec.source.clone(),
                size: size * shrink,
            };
        }
        if entry.pending {
            WikiRowItem::Pending(spec.source.clone())
        } else if let Some(error) = entry.error.as_ref() {
            WikiRowItem::Error {
                source: spec.source.clone(),
                error: error.clone(),
            }
        } else {
            WikiRowItem::Missing(spec.source.clone())
        }
    }

    /// Inserts a pending cache entry for `source` and starts its background
    /// decode + split into `tile_side`-pixel tiles if the image is not already tracked.
    fn ensure_image_loading(&mut self, ctx: &egui::Context, source: &str, tile_side: usize) {
        if self.image_cache.contains_key(source) {
            return;
        }
        self.image_cache.insert(
            source.to_owned(),
            WikiImageEntry {
                tiles: None,
                original_size: egui::vec2(1.0, 1.0),
                pending: true,
                error: None,
            },
        );
        self.spawn_image_load_thread(ctx, source.to_owned(), tile_side);
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.poll_scan_results();
        self.poll_doc_results();
        self.poll_image_results(ctx);
    }

    fn poll_scan_results(&mut self) {
        let Some(rx) = self.scan_rx.as_ref() else {
            return;
        };
        let mut events = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        for event in events {
            match event {
                WikiScanResult::Ok { dir, files } => {
                    self.wiki_dir = dir;
                    self.files = files;
                    self.selected_idx = if self.files.is_empty() { None } else { Some(0) };
                    self.status = tf!("wiki.files_found", count = self.files.len());
                    self.load_selected_file();
                }
                WikiScanResult::Err(err) => {
                    self.files.clear();
                    self.selected_idx = None;
                    self.doc = None;
                    self.status = err;
                }
            }
        }
    }

    fn poll_doc_results(&mut self) {
        let Some(rx) = self.doc_rx.as_ref() else {
            return;
        };
        let mut events = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        for event in events {
            match event {
                WikiDocLoadResult::Ok(doc) => {
                    self.doc = Some(doc);
                    self.status = t!("wiki.file_loaded").to_owned();
                }
                WikiDocLoadResult::Err(err) => {
                    self.doc = None;
                    self.status = err;
                }
            }
        }
    }

    fn poll_image_results(&mut self, ctx: &egui::Context) {
        loop {
            match self.image_rx.try_recv() {
                Ok(WikiImageLoadResult::Ok { key, mut tiles }) => {
                    // A key no longer in the cache (list refreshed, other file) is stale: dropped.
                    if let Some(entry) = self.image_cache.get_mut(&key) {
                        let [width, height] = tiles.grid().image_size();
                        entry.pending = false;
                        match upload_wiki_image(ctx, &key, &mut tiles) {
                            Ok(uploaded) => {
                                entry.tiles = Some(uploaded);
                                entry.original_size = egui::vec2(width as f32, height as f32);
                                entry.error = None;
                            }
                            Err(error) => {
                                runtime_log::log_warn(format!("[wiki] image tile upload failed: source={key} size={width}x{height} error={error}"));
                                entry.error = Some(error);
                            }
                        }
                    }
                    ctx.request_repaint();
                }
                Ok(WikiImageLoadResult::Err { key, error }) => {
                    if let Some(entry) = self.image_cache.get_mut(&key) {
                        entry.pending = false;
                        entry.error = Some(error);
                    }
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    /// Re-scans when the active UI locale no longer matches the one the current
    /// file list was built for, so a language switch swaps `wiki/<lang>` live.
    fn sync_locale(&mut self) {
        let active = ms_i18n::active_locale();
        if active == self.locale {
            return;
        }
        self.locale = active;
        self.refresh_files();
    }

    fn refresh_files(&mut self) {
        self.status = t!("wiki.scanning").to_owned();
        self.doc = None;
        self.image_cache.clear();
        let root = self.wiki_root.clone();
        // The language subtag alone selects the folder: `pt-BR` reads `wiki/pt`.
        let language = self.locale.language().to_owned();
        let (tx, rx) = channel();
        self.scan_rx = Some(rx);
        spawn_scan_thread(root, language, tx);
    }

    fn load_selected_file(&mut self) {
        self.doc = None;
        self.image_cache.clear();
        let Some(idx) = self.selected_idx else {
            return;
        };
        let Some(entry) = self.files.get(idx) else {
            return;
        };
        self.status = tf!("wiki.file_loading", path = entry.path.display());
        let path = entry.path.clone();
        let (tx, rx) = channel();
        self.doc_rx = Some(rx);
        spawn_document_load_thread(path, tx);
    }

    /// Decodes `key` (local path or http(s) URL) and splits it into `tile_side`-pixel tiles on a
    /// detached worker; the answer is polled by `poll_image_results`, and `ctx` repainted.
    fn spawn_image_load_thread(&self, ctx: &egui::Context, key: String, tile_side: usize) {
        let tx = self.image_tx.clone();
        let ctx = ctx.clone();
        ms_thread::spawn(move || {
            let load = if key.starts_with("http://") || key.starts_with("https://") {
                load_remote_image_rgba(&key)
            } else {
                load_local_image_rgba(Path::new(&key))
            };
            let result = match load.and_then(|(w, h, rgba)| prepare_wiki_image_tiles(&rgba, [w, h], tile_side)) {
                Ok(tiles) => WikiImageLoadResult::Ok { key, tiles: Box::new(tiles) },
                Err(error) => {
                    runtime_log::log_warn(format!("[wiki] image load failed: source={key} error={error}"));
                    WikiImageLoadResult::Err { key, error }
                }
            };
            if tx.send(result).is_err() {
                // The tab was dropped while the image loaded; nothing waits for it.
                return;
            }
            ctx.request_repaint();
        });
    }
}

impl Default for WikiTabState {
    fn default() -> Self {
        Self::new()
    }
}

/// Picks the wiki folder for `language`: `wiki/<language>` when it exists,
/// otherwise the English folder, otherwise `root` itself.
///
/// `exists` reports whether a storage path is present; the caller supplies it so
/// this stays a pure decision (the storage seam is queried on a worker thread, not
/// the GUI thread). The last fallback keeps a wiki tree with no per-language
/// folders — loose `.md` files dropped straight into `wiki/` — working.
fn resolve_locale_wiki_dir(root: &Path, language: &str, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let localized = root.join(language);
    if exists(&localized) {
        return localized;
    }
    let english = root.join(WIKI_FALLBACK_LANGUAGE_DIR);
    if exists(&english) {
        return english;
    }
    root.to_path_buf()
}

fn spawn_scan_thread(root: PathBuf, language: String, tx: Sender<WikiScanResult>) {
    ms_thread::spawn(move || {
        // Routed through the storage seam so the web build scans its virtual store
        // instead of the desktop filesystem.
        let store = ms_storage::global::storage();
        let root_str = root.to_string_lossy();
        if let Err(err) = store.create_dir_all(root_str.as_ref()) {
            let _ = tx.send(WikiScanResult::Err(tf!("wiki.create_folder_error", wiki_dir = root.display(), err = err)));
            return;
        }

        let wiki_dir = resolve_locale_wiki_dir(&root, &language, &|dir: &Path| {
            store.exists(dir.to_string_lossy().as_ref())
        });
        let wiki_dir_str = wiki_dir.to_string_lossy();

        let entries = match store.read_dir(wiki_dir_str.as_ref()) {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.send(WikiScanResult::Err(tf!("wiki.read_folder_error", wiki_dir = wiki_dir.display(), err = err)));
                return;
            }
        };

        let mut files = Vec::new();
        for entry in entries {
            // Rebuild each child path by joining the scanned dir with the entry name.
            let path = wiki_dir.join(&entry.name);
            if !is_markdown_file(&path) {
                continue;
            }
            let title = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(t!("wiki.untitled"))
                .to_owned();
            files.push(WikiFileEntry { title, path });
        }
        files.sort_by(|a, b| a.title.cmp(&b.title));

        let _ = tx.send(WikiScanResult::Ok {
            dir: wiki_dir,
            files,
        });
    });
}

fn spawn_document_load_thread(path: PathBuf, tx: Sender<WikiDocLoadResult>) {
    ms_thread::spawn(move || {
        // Routed through the storage seam so the web build reads markdown from its
        // virtual store instead of the desktop filesystem.
        let path_str = path.to_string_lossy();
        let markdown = match ms_storage::global::storage().read_to_string(path_str.as_ref()) {
            Ok(text) => text,
            Err(err) => {
                let _ = tx.send(WikiDocLoadResult::Err(tf!("wiki.read_file_error", path = path.display(), err = err)));
                return;
            }
        };
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let blocks = parse_markdown_to_blocks(&markdown, base_dir);
        let _ = tx.send(WikiDocLoadResult::Ok(WikiDocument {
            path,
            markdown,
            blocks,
        }));
    });
}

fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("md"))
        .unwrap_or(false)
}

fn parse_markdown_to_blocks(markdown: &str, base_dir: &Path) -> Vec<WikiBlock> {
    let mut blocks = Vec::new();
    let mut lines = markdown.lines().peekable();
    let mut in_code = false;
    let mut code_buf = String::new();

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_code {
                if !code_buf.is_empty() {
                    blocks.push(WikiBlock::Code(code_buf.trim_end().to_owned()));
                }
                code_buf.clear();
                in_code = false;
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            code_buf.push_str(line);
            code_buf.push('\n');
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if let Some((level, text)) = parse_heading(trimmed) {
            blocks.push(WikiBlock::Heading { level, text });
            continue;
        }
        if let Some(images) = parse_image_row(trimmed) {
            let specs = images
                .into_iter()
                .map(|(alt, source)| WikiImageSpec {
                    source: resolve_image_source(base_dir, &source),
                    width_percent: parse_image_alt_width(&alt),
                })
                .collect();
            blocks.push(WikiBlock::ImageRow(specs));
            continue;
        }
        if let Some((level, first_line)) = parse_quote(trimmed) {
            let mut quote = first_line;
            // Consecutive `>` lines of the same depth belong to one blockquote; a
            // depth change starts a new block so nesting stays visible.
            while let Some(next) = lines.peek() {
                let Some((next_level, next_text)) = parse_quote(next.trim()) else {
                    break;
                };
                if next_level != level {
                    break;
                }
                quote.push('\n');
                quote.push_str(&next_text);
                lines.next();
            }
            // Marker-only lines at the edges (`>`) carry no text and would render as
            // blank rows inside the highlight, so they are dropped here.
            let text = quote.trim().to_owned();
            if !text.is_empty() {
                blocks.push(WikiBlock::Quote { level, text });
            }
            continue;
        }
        if let Some(text) = parse_bullet(trimmed) {
            blocks.push(WikiBlock::Bullet(text.to_owned()));
            continue;
        }
        if let Some((number, text)) = parse_numbered(trimmed) {
            blocks.push(WikiBlock::Numbered { number, text });
            continue;
        }

        let mut paragraph = String::from(trimmed);
        while let Some(next) = lines.peek() {
            let n = next.trim();
            if n.is_empty()
                || n.starts_with('#')
                || parse_bullet(n).is_some()
                || n.starts_with('>')
                || n.starts_with("```")
                || parse_numbered(n).is_some()
                || parse_image_row(n).is_some()
            {
                break;
            }
            paragraph.push('\n');
            paragraph.push_str(n);
            lines.next();
        }
        blocks.push(WikiBlock::Paragraph(paragraph));
    }

    if in_code && !code_buf.is_empty() {
        blocks.push(WikiBlock::Code(code_buf.trim_end().to_owned()));
    }
    blocks
}

fn parse_heading(line: &str) -> Option<(usize, String)> {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let text = line[hashes..].trim();
    if text.is_empty() {
        None
    } else {
        Some((hashes, text.to_owned()))
    }
}

/// Parses a Markdown line that consists only of `![alt](source)` image tags.
///
/// Returns the `(alt, source)` pairs in order (one entry for a standalone image,
/// two for a side-by-side row). Returns `None` when the line is not purely made
/// of image tags (mixed text or no image), so it can fall back to a paragraph.
fn parse_image_row(line: &str) -> Option<Vec<(String, String)>> {
    let mut rest = line.trim();
    if !rest.starts_with("![") {
        return None;
    }
    let mut images = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        // A non-empty, non-image remainder means the line mixes text with images
        // and is not a pure image row, so the whole line is rejected here.
        let (alt, source, consumed) = parse_leading_image_tag(rest)?;
        images.push((alt, source));
        rest = &rest[consumed..];
    }
    if images.is_empty() {
        None
    } else {
        Some(images)
    }
}

/// Parses a single leading `![alt](source)` image tag from `text`.
///
/// Returns the trimmed alt text, the normalized image source, and the number of
/// bytes consumed up to and including the closing `)`. Returns `None` if `text`
/// does not start with a well-formed image tag or the source is empty.
fn parse_leading_image_tag(text: &str) -> Option<(String, String, usize)> {
    if !text.starts_with("![") {
        return None;
    }
    let alt_end = text.find("](")?;
    let src_start = alt_end + 2;
    let close_rel = text[src_start..].find(')')?;
    let close_idx = src_start + close_rel;
    let alt = text[2..alt_end].trim().to_owned();
    let source = normalize_markdown_image_source(text[src_start..close_idx].trim());
    if source.is_empty() {
        return None;
    }
    Some((alt, source, close_idx + 1))
}

/// Extracts an optional display-width directive from Markdown image alt text.
///
/// Recognizes a `w=NN` or `w=NN%` token as a percentage of the wiki content
/// width. Returns `None` when no positive, valid directive is present.
fn parse_image_alt_width(alt: &str) -> Option<f32> {
    alt.split_whitespace().find_map(|token| {
        let value = token.strip_prefix("w=")?;
        let value = value.strip_suffix('%').unwrap_or(value);
        value.parse::<f32>().ok().filter(|percent| *percent > 0.0)
    })
}

fn normalize_markdown_image_source(source: &str) -> String {
    source
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(source)
        .trim()
        .to_owned()
}

/// Parses a Markdown blockquote line (`> text`, `>> text`, `> > text`).
///
/// Returns the nesting depth (number of leading `>` markers, clamped to
/// [`WIKI_QUOTE_MAX_LEVEL`]) and the remaining text with the markers stripped
/// and trimmed. A marker-only line yields an empty string, which the caller
/// treats as a blank line inside the quote. Returns `None` when `line` does not
/// start with `>`.
fn parse_quote(line: &str) -> Option<(u8, String)> {
    let mut rest = line.strip_prefix('>')?;
    let mut level: u8 = 1;
    // `>>`, `> >` and any mix of both mark the same nesting depth.
    while let Some(next) = rest.trim_start_matches(' ').strip_prefix('>') {
        level = level.saturating_add(1);
        rest = next;
    }
    Some((level.min(WIKI_QUOTE_MAX_LEVEL), rest.trim().to_owned()))
}

/// Left inner margin of a blockquote frame, in points, for nesting depth `level`.
///
/// `level` is clamped to [`WIKI_QUOTE_MAX_LEVEL`] first, so the product always
/// fits `i8` and the fallback in the conversion is unreachable in practice.
fn quote_left_margin(level: u8) -> i8 {
    let level = i8::try_from(level.clamp(1, WIKI_QUOTE_MAX_LEVEL)).unwrap_or(1);
    WIKI_QUOTE_TEXT_PADDING + WIKI_QUOTE_LEVEL_INDENT * level
}

/// Parses an unordered list line (`- text`, `* text`).
///
/// Both Markdown bullet markers are accepted and the marker must be followed by
/// a space, so emphasis at line start (`**bold** …`, `*italic*`) is not a list
/// item. A thematic break of asterisks (`***`, `* * *`) is rejected as well.
/// Returns the item text with the surrounding whitespace removed.
fn parse_bullet(line: &str) -> Option<&str> {
    if is_asterisk_thematic_break(line) {
        return None;
    }
    let rest = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "))?.trim();
    if rest.is_empty() { None } else { Some(rest) }
}

/// Reports whether `line` is a Markdown thematic break written with asterisks
/// (`***`, `* * *`): three or more `*` with nothing but spaces around them.
///
/// Such a line starts with `* ` but is not a list item, so bullet parsing has to
/// reject it explicitly.
fn is_asterisk_thematic_break(line: &str) -> bool {
    let stars = line.chars().filter(|&ch| ch == '*').count();
    stars >= 3 && line.chars().all(|ch| ch == '*' || ch == ' ' || ch == '\t')
}

/// Parses an ordered list line (`3. text`).
///
/// Returns the ordinal written in the source and the item text, so the wiki
/// renders `1. 2. 3.` as written. Returns `None` when the line has no leading
/// `<digits>.` marker, when the ordinal does not fit `u32`, or when the text
/// after the marker is empty.
fn parse_numbered(line: &str) -> Option<(u32, String)> {
    let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = line.get(digits.len()..)?.strip_prefix('.')?.trim();
    if rest.is_empty() {
        return None;
    }
    // An ordinal too large for `u32` is not a list marker worth rendering; the
    // line falls back to a paragraph instead of being silently truncated.
    let number = digits.parse::<u32>().ok()?;
    Some((number, rest.to_owned()))
}

/// Renders one Markdown source line into the current horizontal layout.
///
/// Splits the line with [`parse_inline_segments`] and paints each fragment as
/// plain, bold, or inline-code text. `base_size` overrides the font size and
/// `base_strong` makes every fragment bold.
fn draw_inline_segments(ui: &mut egui::Ui, line: &str, base_size: Option<f32>, base_strong: bool) {
    for seg in parse_inline_segments(line) {
        if seg.is_code {
            let mut rich = egui::RichText::new(format!(" {} ", seg.text))
                .monospace()
                .background_color(ui.visuals().code_bg_color);
            if let Some(size) = base_size {
                rich = rich.size(size);
            }
            ui.label(rich);
        } else {
            let mut rich = egui::RichText::new(seg.text);
            if let Some(size) = base_size {
                rich = rich.size(size);
            }
            if base_strong || seg.is_bold {
                rich = rich.strong();
            }
            if seg.is_bold {
                rich = rich.color(ui.visuals().strong_text_color());
            }
            ui.label(rich);
        }
    }
}

fn parse_inline_segments(line: &str) -> Vec<InlineSegment> {
    let mut segments = Vec::new();
    let mut is_code = false;
    for part in line.split('`') {
        if !part.is_empty() {
            if is_code {
                segments.push(InlineSegment {
                    text: part.to_owned(),
                    is_code: true,
                    is_bold: false,
                });
            } else {
                segments.extend(parse_bold_segments(part));
            }
        }
        is_code = !is_code;
    }
    segments
}

fn parse_bold_segments(text: &str) -> Vec<InlineSegment> {
    let mut segments = Vec::new();
    let mut cursor = 0usize;

    while let Some((open_idx, marker_len)) = find_next_bold_marker(text, cursor) {
        if open_idx > cursor {
            segments.push(InlineSegment {
                text: text[cursor..open_idx].to_owned(),
                is_code: false,
                is_bold: false,
            });
        }

        let content_start = open_idx + marker_len;
        let marker = if marker_len == 3 { "***" } else { "**" };
        let Some(close_rel) = text[content_start..].find(marker) else {
            // Unclosed marker: keep it as plain text.
            segments.push(InlineSegment {
                text: text[open_idx..].to_owned(),
                is_code: false,
                is_bold: false,
            });
            cursor = text.len();
            break;
        };

        let close_idx = content_start + close_rel;
        if close_idx > content_start {
            segments.push(InlineSegment {
                text: text[content_start..close_idx].to_owned(),
                is_code: false,
                is_bold: true,
            });
        }
        cursor = close_idx + marker_len;
    }

    if cursor < text.len() {
        segments.push(InlineSegment {
            text: text[cursor..].to_owned(),
            is_code: false,
            is_bold: false,
        });
    }

    segments
}

fn find_next_bold_marker(text: &str, from: usize) -> Option<(usize, usize)> {
    let rel = text[from..].find("**")?;
    let idx = from + rel;
    let marker_len = if text[idx..].starts_with("***") { 3 } else { 2 };
    Some((idx, marker_len))
}

/// Resolves a Markdown image destination against the page's folder.
///
/// Remote and absolute sources pass through unchanged. A relative source is
/// joined onto `base_dir` and then lexically normalized (`.` dropped, `..`
/// popping the previous component), because localized pages in `wiki/<lang>/`
/// reach the shared tree as `../images/...` and the storage seam addresses
/// entries by literal path, not by an OS-resolved one.
fn resolve_image_source(base_dir: &Path, source: &str) -> String {
    if source.starts_with("http://") || source.starts_with("https://") {
        return source.to_owned();
    }
    let path = Path::new(source);
    if path.is_absolute() {
        return path.to_string_lossy().to_string();
    }
    let joined = base_dir.join(relative_local_image_source_path(source));
    normalize_relative_path(&joined).to_string_lossy().to_string()
}

/// Lexically normalizes a relative path: drops `.` components and pops the
/// previous component for each `..`.
///
/// A `..` with nothing left to pop is kept, so a source escaping above the wiki
/// root stays visibly wrong (and fails to load) instead of silently resolving to
/// an unrelated file. No filesystem access, so it is symlink-oblivious by design;
/// wiki image links are plain relative paths inside the repo.
fn normalize_relative_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Only pop a real, popped-back name; keep a leading `..` verbatim.
                let popped = normalized
                    .components()
                    .next_back()
                    .is_some_and(|last| matches!(last, Component::Normal(_)))
                    && normalized.pop();
                if !popped {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn relative_local_image_source_path(source: &str) -> PathBuf {
    #[cfg(windows)]
    {
        source
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .map(sanitize_windows_local_path_component)
            .collect()
    }

    #[cfg(not(windows))]
    {
        PathBuf::from(source)
    }
}

#[cfg(windows)]
fn sanitize_windows_local_path_component(component: &str) -> String {
    // `.` and `..` are navigation, not file names: the trailing-dot stripping below
    // would erase them, and localized wiki pages reach the shared image tree
    // through `../images/...`.
    if component == "." || component == ".." {
        return component.to_owned();
    }

    let mut sanitized: String = component
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();

    while sanitized.ends_with([' ', '.']) {
        sanitized.pop();
    }
    if sanitized.is_empty() {
        sanitized.push('_');
    }
    let stem = sanitized
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let is_reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .and_then(|suffix| suffix.parse::<u8>().ok())
            .is_some_and(|n| (1..=9).contains(&n))
        || stem
            .strip_prefix("LPT")
            .and_then(|suffix| suffix.parse::<u8>().ok())
            .is_some_and(|n| (1..=9).contains(&n));
    if is_reserved {
        sanitized.push('_');
    }
    sanitized
}

fn load_local_image_rgba(path: &Path) -> Result<(usize, usize, Vec<u8>), String> {
    // Routed through the storage seam so the web build decodes image bytes from its
    // virtual store instead of reading the desktop filesystem directly.
    let path_str = path.to_string_lossy();
    let bytes = ms_storage::global::storage()
        .read(path_str.as_ref())
        .map_err(|e| e.to_string())?;
    let image = image::load_from_memory(&bytes)
        .map_err(|e| e.to_string())?
        .to_rgba8();
    let (w, h) = image.dimensions();
    Ok((w as usize, h as usize, image.into_raw()))
}

/// Largest accepted remote wiki image; the cap only stops a wrong URL from filling memory.
#[cfg(not(target_arch = "wasm32"))]
const REMOTE_IMAGE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Fetches a remote image over HTTP and decodes it to RGBA.
///
/// Native builds use `ms_download::fetch_small`: transient failures are retried with
/// capped backoff and `Range` resume, 15 s connect / 60 s read timeouts, a
/// [`REMOTE_IMAGE_MAX_BYTES`] cap. There is no cancel: the per-image worker is detached
/// and its result is simply dropped when the tab no longer waits for it. On wasm there is
/// no synchronous HTTP client here, so remote image loading is unavailable and this
/// returns an error instead of a blank image.
#[cfg(not(target_arch = "wasm32"))]
fn load_remote_image_rgba(url: &str) -> Result<(usize, usize, Vec<u8>), String> {
    use ms_download::resumable::{RetryPolicy, UreqFetcher};
    use std::sync::atomic::AtomicBool;

    // Never set: see the doc comment (no cancel for a detached image worker).
    let never_cancelled = AtomicBool::new(false);
    let request = ms_download::SmallRequest { url, max_bytes: REMOTE_IMAGE_MAX_BYTES };
    let bytes = ms_download::fetch_small(&UreqFetcher::new(None), &RetryPolicy::standard(), &never_cancelled, &request, "[wiki]", url)
        .map_err(|e| e.to_string())?;
    let image = image::load_from_memory(&bytes)
        .map_err(|e: image::ImageError| e.to_string())?
        .to_rgba8();
    let (w, h) = image.dimensions();
    Ok((w as usize, h as usize, image.into_raw()))
}

/// Worker side of a wiki image: splits straight-alpha RGBA8 pixels of `size` (`[width,
/// height]`) into `tile_side`-pixel tiles (no tile side above `tile_side`).
///
/// # Errors
/// The technical message of a buffer / size mismatch, a zero tile side or too many tiles.
fn prepare_wiki_image_tiles(rgba: &[u8], size: [usize; 2], tile_side: usize) -> Result<PreparedTiles, String> {
    PreparedTiles::from_rgba(rgba, size, Alpha::Unmultiplied, tile_side).map_err(|error| error.to_string())
}

/// GUI side of a wiki image: uploads every prepared tile at once (a static image, uploaded
/// once, like the former single texture) into a new `TiledImage` named after `key`.
///
/// # Errors
/// The technical message when the prepared grid cannot be materialized.
fn upload_wiki_image(ctx: &egui::Context, key: &str, tiles: &mut PreparedTiles) -> Result<TiledImage, String> {
    let mut image = TiledImage::new(format!("wiki-img-{key}"), TextureOptions::LINEAR, PORTABLE_TILE_SIDE);
    image.sync_prepared(ctx, tiles, &mut UploadBudget::unlimited()).map_err(|error| error.to_string())?;
    Ok(image)
}

#[cfg(target_arch = "wasm32")]
fn load_remote_image_rgba(_url: &str) -> Result<(usize, usize, Vec<u8>), String> {
    Err(t!("wiki.remote_image_web_unavailable").to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        WikiBlock, parse_bullet, parse_image_alt_width, parse_image_row, parse_markdown_to_blocks,
        parse_numbered, parse_quote, resolve_image_source, resolve_locale_wiki_dir,
    };
    use std::path::{Path, PathBuf};

    /// Russian selects the correct CLDR plural form of "символ" for the wiki
    /// document character count. Installs the `ru` catalog under the shared locale
    /// lock so the process-global active-catalog swap cannot race another test in
    /// this binary, then asserts the exact `tp!("wiki.chars", n)` rendering — the
    /// same key `draw_document` uses: 1/21 -> one, 2 -> few, 5/11 -> many.
    #[test]
    fn wiki_chars_uses_russian_plural_forms() {
        let _guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap();
        let ru = ms_i18n::LocaleTag::parse("ru").expect("ru tag is valid");
        ms_i18n::set_locale(&ru).expect("ru catalog installs");
        assert_eq!(tp!("wiki.chars", 1_usize), "1 символ");
        assert_eq!(tp!("wiki.chars", 2_usize), "2 символа");
        assert_eq!(tp!("wiki.chars", 5_usize), "5 символов");
        assert_eq!(tp!("wiki.chars", 11_usize), "11 символов");
        assert_eq!(tp!("wiki.chars", 21_usize), "21 символ");
    }

    #[test]
    fn parse_image_row_strips_markdown_angle_delimiters() {
        let parsed =
            parse_image_row("![alt text](<images/1: Лента картинок и её параметры/image.png>)");

        assert_eq!(
            parsed,
            Some(vec![(
                "alt text".to_owned(),
                "images/1: Лента картинок и её параметры/image.png".to_owned()
            )])
        );
    }

    #[test]
    fn parse_image_row_keeps_plain_sources_unchanged() {
        let parsed = parse_image_row("![alt text](images/with spaces/image.png)");

        assert_eq!(
            parsed,
            Some(vec![(
                "alt text".to_owned(),
                "images/with spaces/image.png".to_owned()
            )])
        );
    }

    #[test]
    fn parse_image_row_parses_two_images_on_one_line() {
        let parsed = parse_image_row("![a](images/1_1.png) ![b w=70%](images/1_2.png)");

        assert_eq!(
            parsed,
            Some(vec![
                ("a".to_owned(), "images/1_1.png".to_owned()),
                ("b w=70%".to_owned(), "images/1_2.png".to_owned()),
            ])
        );
    }

    #[test]
    fn parse_image_row_rejects_mixed_text_or_no_image() {
        assert_eq!(parse_image_row("![a](images/1.png) trailing text"), None);
        assert_eq!(parse_image_row("plain paragraph"), None);
    }

    #[test]
    fn parse_bullet_accepts_both_markers_and_rejects_emphasis() {
        assert_eq!(parse_bullet("- dash"), Some("dash"));
        assert_eq!(parse_bullet("* star"), Some("star"));
        assert_eq!(parse_bullet("*   spaced  "), Some("spaced"));
        assert_eq!(parse_bullet("**bold** text"), None);
        assert_eq!(parse_bullet("*italic*"), None);
        assert_eq!(parse_bullet("*nospace"), None);
        assert_eq!(parse_bullet("* "), None);
        assert_eq!(parse_bullet("***"), None);
        assert_eq!(parse_bullet("* * *"), None);
    }

    #[test]
    fn parse_markdown_treats_star_lines_as_bullets_but_keeps_emphasis_text() {
        let blocks = parse_markdown_to_blocks("**note** here\n* one\n* two\n", Path::new("."));
        match blocks.as_slice() {
            [
                WikiBlock::Paragraph(note),
                WikiBlock::Bullet(first),
                WikiBlock::Bullet(second),
            ] => {
                assert_eq!(note, "**note** here");
                assert_eq!(first, "one");
                assert_eq!(second, "two");
            }
            other => panic!("unexpected blocks: {other:?}"),
        }
    }

    #[test]
    fn parse_numbered_keeps_the_source_ordinal() {
        assert_eq!(parse_numbered("1. first"), Some((1, "first".to_owned())));
        assert_eq!(parse_numbered("10.  tenth"), Some((10, "tenth".to_owned())));
        assert_eq!(parse_numbered("0. zero"), Some((0, "zero".to_owned())));
        assert_eq!(parse_numbered("1."), None);
        assert_eq!(parse_numbered("1 no dot"), None);
        assert_eq!(parse_numbered("- bullet"), None);
        // Out of `u32` range: rendered as a paragraph rather than a wrong ordinal.
        assert_eq!(parse_numbered("99999999999. huge"), None);
    }

    #[test]
    fn parse_markdown_numbers_list_items_from_the_source() {
        let blocks = parse_markdown_to_blocks("1. one\n2. two\n3. three\n", Path::new("."));
        let numbers: Vec<u32> = blocks
            .iter()
            .filter_map(|block| match block {
                WikiBlock::Numbered { number, .. } => Some(*number),
                WikiBlock::Heading { .. }
                | WikiBlock::Paragraph(_)
                | WikiBlock::Bullet(_)
                | WikiBlock::Code(_)
                | WikiBlock::Quote { .. }
                | WikiBlock::ImageRow(_) => None,
            })
            .collect();
        assert_eq!(numbers, vec![1, 2, 3]);
    }

    #[test]
    fn parse_quote_strips_marker_and_reports_depth() {
        assert_eq!(parse_quote("> note"), Some((1, "note".to_owned())));
        assert_eq!(parse_quote(">note"), Some((1, "note".to_owned())));
        assert_eq!(parse_quote(">> deep"), Some((2, "deep".to_owned())));
        assert_eq!(parse_quote("> > deep"), Some((2, "deep".to_owned())));
        assert_eq!(parse_quote(">"), Some((1, String::new())));
        assert_eq!(parse_quote("plain"), None);
        assert_eq!(parse_quote("a > b"), None);
    }

    #[test]
    fn parse_quote_clamps_excessive_nesting() {
        let (level, text) = parse_quote(">>>>>>> deep").expect("quote line");
        assert_eq!(level, super::WIKI_QUOTE_MAX_LEVEL);
        assert_eq!(text, "deep");
    }

    #[test]
    fn parse_markdown_merges_consecutive_quote_lines_of_one_depth() {
        let blocks = parse_markdown_to_blocks("> first\n> second\n>> nested\n", Path::new("."));
        match blocks.as_slice() {
            [
                WikiBlock::Quote { level: 1, text: outer },
                WikiBlock::Quote { level: 2, text: inner },
            ] => {
                assert_eq!(outer, "first\nsecond");
                assert_eq!(inner, "nested");
            }
            other => panic!("unexpected blocks: {other:?}"),
        }
    }

    #[test]
    fn parse_markdown_does_not_swallow_a_quote_into_the_previous_paragraph() {
        let blocks = parse_markdown_to_blocks("body text\n> quoted\ntail\n", Path::new("."));
        match blocks.as_slice() {
            [
                WikiBlock::Paragraph(body),
                WikiBlock::Quote { level: 1, text: quoted },
                WikiBlock::Paragraph(tail),
            ] => {
                assert_eq!(body, "body text");
                assert_eq!(quoted, "quoted");
                assert_eq!(tail, "tail");
            }
            other => panic!("unexpected blocks: {other:?}"),
        }
    }

    #[test]
    fn parse_markdown_drops_a_marker_only_quote() {
        let blocks = parse_markdown_to_blocks(">\n>   \n", Path::new("."));
        assert!(blocks.is_empty(), "unexpected blocks: {blocks:?}");
    }

    #[test]
    fn parse_image_alt_width_reads_percent_directive() {
        assert_eq!(parse_image_alt_width("image w=70%"), Some(70.0));
        assert_eq!(parse_image_alt_width("w=50"), Some(50.0));
        assert_eq!(parse_image_alt_width("image"), None);
        assert_eq!(parse_image_alt_width("w=0%"), None);
    }

    /// The active language selects its own folder when it exists.
    #[test]
    fn resolve_locale_wiki_dir_prefers_the_active_language_folder() {
        let present = |dir: &Path| dir == Path::new("wiki/fr") || dir == Path::new("wiki/en");

        assert_eq!(
            resolve_locale_wiki_dir(Path::new("wiki"), "fr", &present),
            PathBuf::from("wiki/fr")
        );
    }

    /// A language with no folder of its own reads the English one; a wiki with no
    /// language folders at all keeps reading the root (loose `.md` files).
    #[test]
    fn resolve_locale_wiki_dir_falls_back_to_english_then_root() {
        let only_english = |dir: &Path| dir == Path::new("wiki/en");
        assert_eq!(
            resolve_locale_wiki_dir(Path::new("wiki"), "de", &only_english),
            PathBuf::from("wiki/en")
        );

        let nothing = |_: &Path| false;
        assert_eq!(
            resolve_locale_wiki_dir(Path::new("wiki"), "de", &nothing),
            PathBuf::from("wiki")
        );
    }

    /// A localized page in `wiki/<lang>/` links the shared image tree as
    /// `../images/...`; the `..` must be resolved away, because the storage seam
    /// addresses entries by literal path.
    #[test]
    fn resolve_image_source_normalizes_parent_dir_into_shared_images() {
        assert_eq!(
            resolve_image_source(Path::new("wiki/ru"), "../images/Вкладка-Текст/1.png"),
            "wiki/images/Вкладка-Текст/1.png"
        );
        assert_eq!(
            resolve_image_source(Path::new("wiki/en"), "./../images/a.png"),
            "wiki/images/a.png"
        );
    }

    /// A `..` that would escape above the wiki root is kept verbatim (the image
    /// then fails to load) rather than silently resolving to an unrelated file.
    #[test]
    fn resolve_image_source_keeps_unpoppable_parent_dir() {
        assert_eq!(
            resolve_image_source(Path::new("wiki"), "../../etc/passwd.png"),
            "../etc/passwd.png"
        );
    }

    #[test]
    fn resolve_image_source_joins_angle_delimited_relative_path_after_parse() {
        let row = parse_image_row("![alt](<images/with spaces/image.png>)")
            .expect("valid image markdown must parse");
        let (_, source) = &row[0];

        assert_eq!(
            resolve_image_source(Path::new("wiki"), source),
            "wiki/images/with spaces/image.png"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_image_source_normalizes_markdown_slashes_on_windows() {
        assert_eq!(
            resolve_image_source(Path::new("wiki"), "images/Вкладка-Термины/1.png"),
            r"wiki\images\Вкладка-Термины\1.png"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_image_source_uses_installer_safe_names_on_windows() {
        assert_eq!(
            resolve_image_source(
                Path::new("wiki"),
                "images/1: Лента картинок и её параметры/1.png"
            ),
            r"wiki\images\1_ Лента картинок и её параметры\1.png"
        );
    }

    /// A 500x20000 wiki image (one texture would exceed 16384) is split on the worker side at
    /// the side the GUI picks for a backend limited to 1024 (the lowest a headless context
    /// accepts), and uploaded as tiles none of which exceeds that limit.
    #[test]
    fn tall_wiki_image_uploads_tiles_within_the_backend_limit() {
        use super::{PORTABLE_TILE_SIDE, prepare_wiki_image_tiles, tile_side_for, upload_wiki_image};
        use eframe::egui;

        let ctx = egui::Context::default();
        let size = [500_usize, 20_000];
        let rgba: Vec<u8> = (0..size[0] * size[1] * 4).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let input = egui::RawInput { screen_rect: Some(screen), max_texture_side: Some(1024), ..Default::default() };
        let mut uploaded = None;
        let mut output = ctx.run_ui(input, |ui| {
            let tile_side = tile_side_for(ui.ctx(), PORTABLE_TILE_SIDE);
            assert_eq!(tile_side, 1024);
            let mut tiles = match prepare_wiki_image_tiles(&rgba, size, tile_side) {
                Ok(tiles) => tiles,
                Err(error) => panic!("split failed: {error}"),
            };
            uploaded = Some(upload_wiki_image(ui.ctx(), "probe", &mut tiles));
        });
        let uploads: Vec<[usize; 2]> = output
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| **id != egui::TextureId::default())
            .flat_map(|(_, deltas)| deltas.iter().map(|delta| delta.image.size()))
            .collect();
        // No renderer applies the deltas; egui debug-asserts that they are consumed.
        output.textures_delta.clear();
        assert!(matches!(&uploaded, Some(Ok(image)) if image.size() == Some(size)));
        // 1 column x ceil(20000 / 1024) = 20 rows.
        assert_eq!(uploads.len(), 20);
        assert!(uploads.iter().all(|tile| tile[0] <= 1024 && tile[1] <= 1024), "{uploads:?}");
    }

    /// A buffer that does not match its declared size is refused on the worker side.
    #[test]
    fn mismatched_wiki_buffer_is_an_error() {
        assert!(super::prepare_wiki_image_tiles(&[0_u8; 12], [2, 2], 1024).is_err());
    }
}
