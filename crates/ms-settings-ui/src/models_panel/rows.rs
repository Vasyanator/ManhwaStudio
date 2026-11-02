/*
File: crates/ms-settings-ui/src/models_panel/rows.rs

Purpose:
The pure mapping from what is known (registry, disk facts, running job, `--no-ai`, platform) to what
the Models pane shows. No `Ui`, no filesystem: everything the pane decides is tested here.

Key items:
- `rows_for()` + `RowContext`: the whole tree of `RowView`.
- `RowView` / `GroupRow` / `LeafRow`: a Type, Model or Part row, and a Variant row.
- `RunningRef`: the running job as the rows need it.
- `finished_message()`: the line a finished job leaves.

Notes:
- A leaf a sibling's shared file makes `Partial` reads as not downloaded, and a file several specs
  list counts once in every total (`Piece`). The EasyOCR scripts are the case.
- Display names are not here: `ms_model_store::display`.
- Reline is the one model whose variants are not registry leaves: `reline_model_row` builds one row
  per model of the live catalog and the disk. waifu2x is an ordinary leaf with a store of its own.
*/

use std::collections::HashSet;

use ms_local_ai::local_ai::{LocalAiAvailability, model_runtime_availability};
use ms_model_store::controller::{DownloadNotice, access_status_key, download_button_label, download_label_for_statuses, resume_button_label};
use ms_model_store::display::{external_model_display_name, format_bytes, main_repo_display_name, model_display_name};
use ms_model_store::jobs::{FinishedJob, JobKind, JobProgress, JobTarget, RunningJob};
use ms_model_store::status_view::job_progress_view;
use ms_sysprobe::ai_models::external::{ExternalModelSpec, ExternalModelStatus};
use ms_sysprobe::ai_models::registry::{Artifact, LeafEntry, MainRepoEntry, ModelEntry, ModelRuntime, ModelType, Show, all_leaves, all_models, leaf};
use ms_sysprobe::ai_models::reline::{RelineRow, merge_rows};
use ms_sysprobe::ai_models::waifu2x;
use ms_sysprobe::ai_models::{MainRepoStatus, main_repo_manifest_size};

use super::scan::{LeafFacts, RelineCatalogState, StoreSnapshot, is_hidden_entry};

/// The registry leaf of the waifu2x package.
const WAIFU2X_LEAF_ID: &str = "waifu2x";

/// Top-level rows, in display order.
const MODEL_TYPES: [ModelType; 3] = [ModelType::TextRecognition, ModelType::Inpaint, ModelType::Other];

/// The running job as the rows need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RunningRef {
    /// Its `JobInfo::seq`.
    pub(super) seq: u64,
    /// Its `JobInfo::key`: what a Reline row, which has no leaf of its own, is matched by.
    pub(super) key: String,
    /// What it does.
    pub(super) kind: JobKind,
    /// The user-facing name of its target.
    pub(super) name: String,
    /// Leaf ids it works on, requirements of a main-repository entry included.
    pub(super) target_ids: Vec<&'static str>,
    /// Spec ids of the target that already finished.
    pub(super) done_ids: Vec<&'static str>,
    /// The last progress report.
    pub(super) progress: Option<JobProgress>,
    /// Whether a cancel was requested and the job has not stopped yet.
    pub(super) cancel_requested: bool,
}

impl RunningRef {
    /// The view of one service read.
    pub(super) fn from_running(running: &RunningJob) -> Self {
        let target_ids = match &running.job.target {
            JobTarget::Pinned(specs) => specs.iter().map(|spec| spec.id).collect(),
            JobTarget::MainRepo(entry) => {
                let mut ids = Vec::new();
                add_entry_ids(entry, &mut ids);
                ids
            }
            JobTarget::Waifu2x => vec![WAIFU2X_LEAF_ID],
            JobTarget::Leftovers(_) | JobTarget::Reline(_) => Vec::new(),
        };
        Self {
            seq: running.job.seq,
            key: running.job.key.clone(),
            kind: running.job.kind,
            name: running.job.target.display_name(),
            target_ids,
            done_ids: running.installed.clone(),
            progress: running.progress.clone(),
            cancel_requested: running.cancel_requested,
        }
    }

    /// Fraction (when known) and text of the job's progress.
    pub(super) fn progress_view(&self) -> (Option<f32>, String) {
        match &self.progress {
            Some(progress) => job_progress_view(progress),
            None if self.kind == JobKind::Delete => (None, tf!("settings.models.deleting_status", name = self.name)),
            None => (None, tf!("settings.models.starting_status", name = self.name)),
        }
    }
}

/// `entry`'s id and those of everything it `requires`.
fn add_entry_ids(entry: &'static MainRepoEntry, ids: &mut Vec<&'static str>) {
    ids.push(entry.id);
    entry.requires.iter().for_each(|required| add_entry_ids(required, ids));
}

/// Everything [`rows_for`] reads.
pub(super) struct RowContext<'a> {
    /// The last status snapshot.
    pub(super) store: &'a StoreSnapshot,
    /// The running job, if any.
    pub(super) running: Option<&'a RunningRef>,
    /// The live Reline list.
    pub(super) reline_catalog: &'a RelineCatalogState,
    /// `--no-ai` and the platform, per runtime.
    pub(super) local_ai: &'a LocalAiAvailability,
    /// Whether this platform has a runtime at all.
    pub(super) runtime_exists: &'a dyn Fn(ModelRuntime) -> bool,
}

/// What a variant row says about itself.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum RowStatus {
    /// Everything is on disk.
    Installed,
    /// Some of it is on disk.
    Partial,
    /// Nothing of its own is on disk.
    Missing,
    /// The running job works on it: progress fraction (when known) and text.
    Running(Option<f32>, String),
}

/// The Download / Resume button of a row.
#[derive(Debug, Clone)]
pub(super) struct DownloadOffer {
    /// The caption.
    pub(super) caption: String,
    /// What the click starts.
    pub(super) target: JobTarget,
    /// Why it is closed (`--no-ai`); `None`: it is open.
    pub(super) disabled_reason: Option<String>,
    /// What else the click takes, or what else the model needs.
    pub(super) tooltip: Option<String>,
}

/// A variant row.
#[derive(Debug, Clone)]
pub(super) struct LeafRow {
    /// The registry leaf id, or a Reline model's own id; salts every widget of the row.
    pub(super) leaf_id: String,
    /// The name.
    pub(super) name: String,
    /// Which runtimes read it.
    pub(super) runtimes: String,
    /// Its size: exact for a pinned leaf, approximate or "size unknown" for the main repository.
    pub(super) size: String,
    /// Its state.
    pub(super) status: RowStatus,
    /// The download button, when one is offered.
    pub(super) download: Option<DownloadOffer>,
    /// What Verify checks, when offered (pinned and installed).
    pub(super) verify: Option<JobTarget>,
    /// What Delete removes, when offered.
    pub(super) delete: Option<JobTarget>,
    /// Shown before a delete; never blocks one.
    pub(super) delete_warning: Option<String>,
}

/// A Type, Model or Part row.
#[derive(Debug, Clone)]
pub(super) struct GroupRow {
    /// Stable salt built from registry ids.
    pub(super) salt: String,
    /// The title.
    pub(super) title: String,
    /// Open on first sight.
    pub(super) default_open: bool,
    /// Listed variants that are fully on disk.
    pub(super) downloaded: usize,
    /// Listed variants.
    pub(super) listed: usize,
    /// Bytes of the listed variants on disk; a file several specs share counts once.
    pub(super) bytes: u64,
    /// Notes shown on the row.
    pub(super) notes: Vec<&'static str>,
    /// Gated repositories whose download is still open; drawn once, on the model row.
    pub(super) gated_repos: Vec<&'static str>,
    /// Whether opening this row reads the live Reline list.
    pub(super) reads_reline_catalog: bool,
    /// The rows below it.
    pub(super) children: Vec<RowView>,
}

/// One row of the tree.
#[derive(Debug, Clone)]
pub(super) enum RowView {
    /// A collapsible group.
    Group(GroupRow),
    /// A variant; boxed, it is the larger of the two by far.
    Leaf(Box<LeafRow>),
}

/// One thing on disk. A set of these is what makes a total count a shared file once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Piece {
    /// A published file of a pinned spec, keyed by where it lives.
    File { dir: &'static str, path: &'static str, size: u64 },
    /// A spec's staging.
    Staged { id: &'static str, bytes: u64 },
    /// A main-repository entry, or the waifu2x root.
    Entry { id: &'static str, bytes: u64 },
    /// Every Reline checkpoint on disk.
    Reline { bytes: u64 },
}

/// Sum of a set of pieces.
fn total_bytes(pieces: &HashSet<Piece>) -> u64 {
    pieces.iter().fold(0_u64, |total, piece| {
        let bytes = match piece {
            Piece::File { size, .. } => *size,
            Piece::Staged { bytes, .. } | Piece::Entry { bytes, .. } | Piece::Reline { bytes } => *bytes,
        };
        total.saturating_add(bytes)
    })
}

/// The pieces `leaf_entry` accounts for.
fn leaf_pieces(leaf_entry: &LeafEntry, store: &StoreSnapshot) -> Vec<Piece> {
    match (leaf_entry.artifact, store.leaves.get(leaf_entry.id)) {
        (Artifact::Pinned(spec), Some(LeafFacts::Pinned { disk, .. })) => {
            let files = disk.published.iter().map(|(path, size)| Piece::File { dir: spec.dir, path, size: *size });
            files.chain((disk.staged_bytes > 0).then_some(Piece::Staged { id: spec.id, bytes: disk.staged_bytes })).collect()
        }
        (Artifact::MainRepo(entry), _) => {
            let mut ids = Vec::new();
            add_entry_ids(entry, &mut ids);
            // A required entry with a leaf of its own has its own row.
            ids.into_iter()
                .filter(|id| *id == entry.id || is_hidden_entry(id))
                .map(|id| Piece::Entry { id, bytes: store.entry_bytes.get(id).copied().unwrap_or(0) })
                .filter(|piece| matches!(piece, Piece::Entry { bytes, .. } if *bytes > 0))
                .collect()
        }
        (Artifact::Waifu2x, Some(LeafFacts::Waifu2x { bytes, .. })) if *bytes > 0 => vec![Piece::Entry { id: leaf_entry.id, bytes: *bytes }],
        (Artifact::Pinned(_) | Artifact::Reline | Artifact::Waifu2x, _) => Vec::new(),
    }
}

/// A leaf's state on disk, as the pane reads it.
fn disk_status(leaf_entry: &LeafEntry, store: &StoreSnapshot) -> RowStatus {
    match store.leaves.get(leaf_entry.id) {
        Some(LeafFacts::Pinned { status: ExternalModelStatus::Installed, .. }) => RowStatus::Installed,
        // Bytes of its own, or a download of its own: what the catalog's `Partial` also says for a
        // script that only sees a sibling's shared detector. Files present without a marker
        // (`Missing`, adoptable) and what a failed delete left count as well: a download adopts
        // them and a delete removes them.
        Some(LeafFacts::Pinned { disk, own_bytes, delete_leftovers, .. }) if *own_bytes > 0 || *delete_leftovers > 0 || disk.download_started => RowStatus::Partial,
        Some(LeafFacts::Pinned { .. }) | None => RowStatus::Missing,
        Some(LeafFacts::MainRepo { status: MainRepoStatus::Present }) => RowStatus::Installed,
        Some(LeafFacts::MainRepo { status: MainRepoStatus::Partial { .. } }) => RowStatus::Partial,
        Some(LeafFacts::MainRepo { status: MainRepoStatus::Missing }) => RowStatus::Missing,
        Some(LeafFacts::Waifu2x { available: true, .. }) => RowStatus::Installed,
        // Files of an unfinished install: a download finishes it and a delete removes them.
        Some(LeafFacts::Waifu2x { available: false, bytes }) => {
            if *bytes > 0 {
                RowStatus::Partial
            } else {
                RowStatus::Missing
            }
        }
    }
}

/// The reason a download of `leaf_entry` is closed: none of its runtimes may run here.
fn download_block(leaf_entry: &LeafEntry, local_ai: &LocalAiAvailability) -> Option<String> {
    let first_refusal = leaf_entry.runtimes.iter().map(|runtime| model_runtime_availability(*runtime, local_ai)).find_map(Result::err)?;
    leaf_entry.runtimes.iter().all(|runtime| model_runtime_availability(*runtime, local_ai).is_err()).then(|| first_refusal.user_message())
}

/// The leaf's display name.
pub(super) fn leaf_name(leaf_entry: &LeafEntry) -> String {
    match leaf_entry.artifact {
        Artifact::Pinned(spec) => external_model_display_name(spec),
        Artifact::MainRepo(entry) => main_repo_display_name(entry),
        // Product names, shown as is in every language.
        Artifact::Reline => "Reline".to_owned(),
        Artifact::Waifu2x => "waifu2x".to_owned(),
    }
}

/// The exact size of this platform's waifu2x package; `None` where there is none.
fn waifu2x_size() -> Option<u64> {
    waifu2x::package().ok().map(|package| package.size)
}

/// The runtime note of a row.
fn runtimes_text(leaf_entry: &LeafEntry) -> String {
    let names: Vec<&str> = leaf_entry
        .runtimes
        .iter()
        .map(|runtime| match runtime {
            ModelRuntime::NativeOnnx => t!("settings.models.runtime.native"),
            ModelRuntime::PythonBackend => t!("settings.models.runtime.backend"),
            ModelRuntime::SdCpp => t!("settings.models.runtime.sdcpp"),
            ModelRuntime::Waifu2xNcnn => t!("settings.models.runtime.waifu2x"),
        })
        .collect();
    names.join(" + ")
}

/// A main-repository entry's size per the generated listing; `None` while a file is not listed.
fn main_repo_estimate(entry: &MainRepoEntry) -> Option<u64> {
    entry.files.iter().try_fold(0_u64, |total, path| main_repo_manifest_size(path).map(|size| total.saturating_add(size)))
}

/// The size text of a row.
fn size_text(leaf_entry: &LeafEntry) -> String {
    match leaf_entry.artifact {
        Artifact::Pinned(spec) => format_bytes(spec.total_bytes()),
        Artifact::MainRepo(entry) => match main_repo_estimate(entry) {
            Some(size) => tf!("settings.models.size_estimate_label", size = format_bytes(size)),
            None => t!("settings.models.size_unknown_label").to_string(),
        },
        Artifact::Waifu2x => waifu2x_size().map_or_else(|| t!("settings.models.size_unknown_label").to_string(), format_bytes),
        // Sized per model: `reline_row`.
        Artifact::Reline => t!("settings.models.size_unknown_label").to_string(),
    }
}

/// The leaves `leaf_entry` needs, however deep, that are not installed, in dependency order.
fn unmet_dependencies(leaf_entry: &LeafEntry, store: &StoreSnapshot) -> Vec<&'static LeafEntry> {
    fn add(leaf_entry: &LeafEntry, store: &StoreSnapshot, unmet: &mut Vec<&'static LeafEntry>) {
        for id in leaf_entry.depends_on {
            let Some(needed) = leaf(id) else { continue };
            add(needed, store, unmet);
            if disk_status(needed, store) != RowStatus::Installed && !unmet.iter().any(|known| known.id == needed.id) {
                unmet.push(needed);
            }
        }
    }
    let mut unmet = Vec::new();
    add(leaf_entry, store, &mut unmet);
    unmet
}

/// The bytes a download of `spec` still has to transfer. `Missing` counts what is on disk too: a
/// download keeps every file that hashes to its pin.
fn missing_bytes(spec: &ExternalModelSpec, leaf_id: &str, store: &StoreSnapshot) -> u64 {
    let present = match store.leaves.get(leaf_id) {
        Some(LeafFacts::Pinned { status: ExternalModelStatus::Installed, .. }) => spec.total_bytes(),
        Some(LeafFacts::Pinned { status: ExternalModelStatus::Partial { bytes_present }, .. }) => *bytes_present,
        Some(LeafFacts::Pinned { status: ExternalModelStatus::Missing, disk, .. }) => disk.total_bytes(),
        Some(LeafFacts::MainRepo { .. } | LeafFacts::Waifu2x { .. }) | None => 0,
    };
    spec.total_bytes().saturating_sub(present)
}

/// Names joined for a sentence.
fn joined_names<'a>(leaves: impl Iterator<Item = &'a LeafEntry>) -> String {
    leaves.map(leaf_name).collect::<Vec<_>>().join(", ")
}

/// The Download / Resume offer of a leaf whose state on disk is `status`.
fn download_offer(leaf_entry: &'static LeafEntry, status: &RowStatus, ctx: &RowContext<'_>) -> Option<DownloadOffer> {
    if leaf_entry.show == Show::WhenPresent || !matches!(status, RowStatus::Partial | RowStatus::Missing) {
        return None;
    }
    let resume = *status == RowStatus::Partial;
    let unmet = unmet_dependencies(leaf_entry, ctx.store);
    let (pinned_deps, other_deps): (Vec<&'static LeafEntry>, Vec<&'static LeafEntry>) = unmet.into_iter().partition(|dep| matches!(dep.artifact, Artifact::Pinned(_)));
    let (caption, target) = match leaf_entry.artifact {
        Artifact::Pinned(spec) => {
            let specs: Vec<&'static ExternalModelSpec> = pinned_deps.iter().filter_map(|dep| pinned_spec(dep)).chain([spec]).collect();
            let missing = pinned_deps.iter().filter_map(|dep| pinned_spec(dep).map(|dep_spec| missing_bytes(dep_spec, dep.id, ctx.store))).fold(missing_bytes(spec, leaf_entry.id, ctx.store), u64::saturating_add);
            (if resume { resume_button_label(missing) } else { download_button_label(missing) }, JobTarget::Pinned(specs))
        }
        Artifact::MainRepo(entry) => {
            let caption = match (resume, main_repo_estimate(entry)) {
                (true, _) => t!("settings.models.resume_button").to_string(),
                (false, Some(size)) => tf!("settings.models.download_estimate_button", size = format_bytes(size)),
                (false, None) => t!("settings.models.download_button").to_string(),
            };
            (caption, JobTarget::MainRepo(entry))
        }
        // The archive unpacks into a new generation, so nothing resumes but the transfer.
        Artifact::Waifu2x => (download_button_label(waifu2x_size()?), JobTarget::Waifu2x),
        Artifact::Reline => return None,
    };
    // A main-repository target fetches its `requires`; only a pinned one takes dependencies here.
    let taken = matches!(leaf_entry.artifact, Artifact::Pinned(_)).then(|| joined_names(pinned_deps.iter().copied())).filter(|names| !names.is_empty());
    let needed = joined_names(other_deps.iter().copied().chain(if matches!(leaf_entry.artifact, Artifact::MainRepo(_)) { pinned_deps.clone() } else { Vec::new() }));
    let tooltip = match (taken, needed.is_empty()) {
        (Some(names), _) => Some(tf!("settings.models.download_with_dependencies_tooltip", names = names)),
        (None, false) => Some(tf!("settings.models.download_also_needs_tooltip", names = needed)),
        (None, true) => None,
    };
    Some(DownloadOffer { caption, target, disabled_reason: download_block(leaf_entry, ctx.local_ai), tooltip })
}

/// The spec of a pinned leaf.
fn pinned_spec(leaf_entry: &LeafEntry) -> Option<&'static ExternalModelSpec> {
    match leaf_entry.artifact {
        Artifact::Pinned(spec) => Some(spec),
        Artifact::MainRepo(_) | Artifact::Reline | Artifact::Waifu2x => None,
    }
}

/// What a delete of `leaf_entry` runs on.
fn delete_target(leaf_entry: &LeafEntry) -> Option<JobTarget> {
    match leaf_entry.artifact {
        Artifact::Pinned(spec) => Some(JobTarget::Pinned(vec![spec])),
        Artifact::MainRepo(entry) => Some(JobTarget::MainRepo(entry)),
        Artifact::Waifu2x => Some(JobTarget::Waifu2x),
        // Per model: `reline_row`.
        Artifact::Reline => None,
    }
}

/// What a delete of `leaf_entry` takes from others, and the model's own notes.
fn delete_warning(leaf_entry: &LeafEntry, model: &ModelEntry, store: &StoreSnapshot) -> Option<String> {
    let dependents: Vec<&LeafEntry> = all_leaves().filter(|other| other.depends_on.contains(&leaf_entry.id) && disk_status(other, store) != RowStatus::Missing).collect();
    let mut lines: Vec<String> = Vec::new();
    if !dependents.is_empty() {
        lines.push(tf!("settings.models.delete_dependents_warning", names = joined_names(dependents.into_iter())));
    }
    lines.extend(model.model_deps.iter().map(|key| ms_i18n::resolve_key(key).to_string()));
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The row of one leaf. `title` replaces its name on a one-variant model.
fn leaf_row(leaf_entry: &'static LeafEntry, model: &ModelEntry, title: Option<&str>, ctx: &RowContext<'_>) -> LeafRow {
    let on_disk = disk_status(leaf_entry, ctx.store);
    let done = ctx.running.is_some_and(|running| running.done_ids.contains(&leaf_entry.id));
    let running = ctx.running.filter(|running| !done && running.target_ids.contains(&leaf_entry.id));
    let shown = if done { RowStatus::Installed } else { on_disk.clone() };
    let status = running.map_or_else(
        || shown.clone(),
        |running| {
            let (fraction, text) = running.progress_view();
            RowStatus::Running(fraction, text)
        },
    );
    let idle = running.is_none();
    let verify = pinned_spec(leaf_entry).filter(|_| idle && shown == RowStatus::Installed).map(|spec| JobTarget::Pinned(vec![spec]));
    let delete = delete_target(leaf_entry).filter(|_| idle && shown != RowStatus::Missing);
    LeafRow {
        leaf_id: leaf_entry.id.to_owned(),
        name: title.map_or_else(|| leaf_name(leaf_entry), str::to_owned),
        runtimes: runtimes_text(leaf_entry),
        size: size_text(leaf_entry),
        download: if idle { download_offer(leaf_entry, &shown, ctx) } else { None },
        verify,
        delete_warning: delete.as_ref().and_then(|_| delete_warning(leaf_entry, model, ctx.store)),
        delete,
        status,
    }
}

/// The row of one Reline model. Its size is the catalog's for a model still to download; a model
/// the catalog offers no file for can only be placed by hand, which the size text says.
fn reline_row(leaf_entry: &'static LeafEntry, row: RelineRow, ctx: &RowContext<'_>) -> LeafRow {
    let RelineRow { entry, installed } = row;
    let target = JobTarget::Reline(entry.clone());
    let key = target.key();
    let running = ctx.running.filter(|running| running.key == key);
    let on_disk = if installed.is_some() { RowStatus::Installed } else { RowStatus::Missing };
    let status = running.map_or_else(
        || on_disk.clone(),
        |running| {
            let (fraction, text) = running.progress_view();
            RowStatus::Running(fraction, text)
        },
    );
    let size = match (&installed, entry.size, &entry.url) {
        (Some(file), ..) => format_bytes(file.bytes),
        (None, _, None) => t!("settings.models.reline_manual_label").to_string(),
        (None, Some(size), Some(_)) => format_bytes(size),
        (None, None, Some(_)) => t!("settings.models.size_unknown_label").to_string(),
    };
    let offered = running.is_none() && on_disk == RowStatus::Missing && entry.url.is_some();
    let caption = entry.size.map_or_else(|| t!("settings.models.download_button").to_string(), download_button_label);
    LeafRow {
        leaf_id: format!("reline.{}", entry.key()),
        runtimes: runtimes_text(leaf_entry),
        size,
        status,
        download: offered.then(|| DownloadOffer { caption, target: target.clone(), disabled_reason: download_block(leaf_entry, ctx.local_ai), tooltip: None }),
        verify: None,
        delete: (running.is_none() && on_disk == RowStatus::Installed).then_some(target),
        delete_warning: None,
        name: entry.name,
    }
}

/// The note under the Reline row while the catalog says nothing yet.
fn reline_catalog_note(state: &RelineCatalogState) -> Option<&'static str> {
    match state {
        RelineCatalogState::NotRead | RelineCatalogState::Reading => Some(t!("settings.models.reline_catalog_reading_status")),
        RelineCatalogState::Unavailable => Some(t!("settings.models.reline_catalog_unavailable_status")),
        RelineCatalogState::Ready(_) => None,
    }
}

/// The Reline row: one variant per model of the catalog and the disk. It stays a group with nothing
/// in it, because opening it is what reads the catalog.
fn reline_model_row(model: &'static ModelEntry, leaf_entry: &'static LeafEntry, ctx: &RowContext<'_>) -> (RowView, Tally) {
    let catalog: &[_] = match ctx.reline_catalog {
        RelineCatalogState::Ready(catalog) => catalog,
        RelineCatalogState::NotRead | RelineCatalogState::Reading | RelineCatalogState::Unavailable => &[],
    };
    let rows: Vec<LeafRow> = merge_rows(catalog, ctx.store.reline.clone()).into_iter().map(|row| reline_row(leaf_entry, row, ctx)).collect();
    let mut tally = Tally { listed: rows.len(), ..Tally::default() };
    tally.downloaded = rows.iter().filter(|row| row.status == RowStatus::Installed).count();
    let bytes = ctx.store.reline.iter().fold(0_u64, |total, model| total.saturating_add(model.bytes));
    tally.pieces.extend((bytes > 0).then_some(Piece::Reline { bytes }));
    let mut group = tally.clone().group(model.id.to_owned(), model_display_name(model), false, rows.into_iter().map(|row| RowView::Leaf(Box::new(row))).collect());
    group.notes.extend(reline_catalog_note(ctx.reline_catalog));
    group.reads_reline_catalog = true;
    (RowView::Group(group), tally)
}

/// Whether a leaf is listed: per its `Show`, by platform or by being on disk.
fn is_listed(leaf_entry: &LeafEntry, ctx: &RowContext<'_>) -> bool {
    match leaf_entry.show {
        Show::Always => leaf_entry.runtimes.iter().any(|runtime| (ctx.runtime_exists)(*runtime)),
        Show::WhenPresent => disk_status(leaf_entry, ctx.store) != RowStatus::Missing,
    }
}

/// What a level of the tree hands to the level above.
#[derive(Debug, Clone, Default)]
struct Tally {
    downloaded: usize,
    listed: usize,
    pieces: HashSet<Piece>,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.downloaded = self.downloaded.saturating_add(other.downloaded);
        self.listed = self.listed.saturating_add(other.listed);
        self.pieces.extend(other.pieces);
    }

    fn add_leaf(&mut self, leaf_entry: &LeafEntry, row: &LeafRow, store: &StoreSnapshot) {
        self.listed = self.listed.saturating_add(1);
        if row.status == RowStatus::Installed {
            self.downloaded = self.downloaded.saturating_add(1);
        }
        self.pieces.extend(leaf_pieces(leaf_entry, store));
    }

    /// `salt` / `title` as a group row with this tally.
    fn group(self, salt: String, title: String, default_open: bool, children: Vec<RowView>) -> GroupRow {
        GroupRow { salt, title, default_open, downloaded: self.downloaded, listed: self.listed, bytes: total_bytes(&self.pieces), notes: Vec::new(), gated_repos: Vec::new(), reads_reline_catalog: false, children }
    }
}

/// The repositories of a model's listed leaves that are gated and not installed, once each.
fn gated_repos(rows: &[(&'static LeafEntry, LeafRow)]) -> Vec<&'static str> {
    let mut repos = Vec::new();
    for (leaf_entry, row) in rows {
        if let Some(repo) = pinned_spec(leaf_entry).and_then(ExternalModelSpec::gated_repo)
            && row.status != RowStatus::Installed
            && !repos.contains(&repo)
        {
            repos.push(repo);
        }
    }
    repos
}

/// The row of one model, or `None` when nothing of it is listed. A model of one variant without
/// parts, notes or gating is that variant's row.
fn model_row(model: &'static ModelEntry, ctx: &RowContext<'_>) -> Option<(RowView, Tally)> {
    if let Some(reline) = model.parts.iter().flat_map(|part| part.leaves).find(|leaf_entry| matches!(leaf_entry.artifact, Artifact::Reline)) {
        return is_listed(reline, ctx).then(|| reline_model_row(model, reline, ctx));
    }
    let title = model_display_name(model);
    let mut tally = Tally::default();
    let mut children = Vec::new();
    let mut listed_rows = Vec::new();
    let single = match model.parts {
        [part] if part.name_key.is_none() => part.leaves.iter().filter(|leaf_entry| is_listed(leaf_entry, ctx)).count() == 1,
        _ => false,
    };
    for part in model.parts {
        let mut part_tally = Tally::default();
        let mut leaves = Vec::new();
        for leaf_entry in part.leaves.iter().filter(|leaf_entry| is_listed(leaf_entry, ctx)) {
            let row = leaf_row(leaf_entry, model, single.then_some(title.as_str()), ctx);
            part_tally.add_leaf(leaf_entry, &row, ctx.store);
            listed_rows.push((leaf_entry, row.clone()));
            leaves.push(RowView::Leaf(Box::new(row)));
        }
        if leaves.is_empty() {
            continue;
        }
        match part.name_key {
            Some(key) => children.push(RowView::Group(part_tally.clone().group(format!("{}.{}", model.id, part.id), ms_i18n::resolve_key(key).to_string(), false, leaves))),
            None => children.extend(leaves),
        }
        tally.add(part_tally);
    }
    if children.is_empty() {
        return None;
    }
    let repos = gated_repos(&listed_rows);
    if single
        && model.model_deps.is_empty()
        && repos.is_empty()
        && let [RowView::Leaf(_)] = children.as_slice()
        && let Some(only) = children.pop()
    {
        return Some((only, tally));
    }
    let mut group = tally.clone().group(model.id.to_owned(), title, false, children);
    group.notes = model.model_deps.iter().map(|key| ms_i18n::resolve_key(key)).collect();
    group.gated_repos = repos;
    Some((RowView::Group(group), tally))
}

/// The title of a top-level row.
fn type_title(kind: ModelType) -> &'static str {
    match kind {
        ModelType::TextRecognition => t!("settings.models.type.text_recognition"),
        ModelType::Inpaint => t!("settings.models.type.inpaint"),
        ModelType::Other => t!("settings.models.type.other"),
    }
}

/// The stable salt of a top-level row.
fn type_salt(kind: ModelType) -> &'static str {
    match kind {
        ModelType::TextRecognition => "text_recognition",
        ModelType::Inpaint => "inpaint",
        ModelType::Other => "other",
    }
}

/// The whole tree: Type -> Model -> optional Part -> Variant. Types are open by default, the
/// rest collapsed; a level with nothing listed is left out.
pub(super) fn rows_for(ctx: &RowContext<'_>) -> Vec<RowView> {
    let mut rows = Vec::new();
    for kind in MODEL_TYPES {
        let mut tally = Tally::default();
        let mut children = Vec::new();
        for (row, model_tally) in all_models().iter().filter(|model| model.kind == kind).filter_map(|model| model_row(model, ctx)) {
            children.push(row);
            tally.add(model_tally);
        }
        if !children.is_empty() {
            rows.push(RowView::Group(tally.group(type_salt(kind).to_owned(), type_title(kind).to_owned(), true, children)));
        }
    }
    rows
}

/// A line under the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaneMessage {
    /// Whether it reports a failure or a refusal.
    pub(super) is_error: bool,
    /// The text.
    pub(super) text: String,
}

impl PaneMessage {
    fn plain(text: String) -> Self {
        Self { is_error: false, text }
    }

    pub(super) fn error(text: String) -> Self {
        Self { is_error: true, text }
    }
}

/// The caption a notice about `job` names: what downloads its specs again.
fn repair_button(job: &FinishedJob) -> String {
    let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = job.target.specs().iter().map(|spec| (*spec, ExternalModelStatus::Missing)).collect();
    download_label_for_statuses(&statuses)
}

/// The line `job` leaves, `None` for a download or verify that needs no comment.
pub(super) fn finished_message(job: &FinishedJob) -> Option<PaneMessage> {
    let kept_shared = job.delete_report.as_ref().map_or(0, |report| report.kept_shared.len());
    outcome_message(job.kind, job.notice.as_ref(), kept_shared, &job.target.display_name(), &|| repair_button(job))
}

/// [`finished_message`] over the job's parts. `button` is asked only by a notice that names it.
fn outcome_message(kind: JobKind, notice: Option<&DownloadNotice>, kept_shared: usize, name: &str, button: &dyn Fn() -> String) -> Option<PaneMessage> {
    let Some(notice) = notice else {
        return (kind == JobKind::Delete).then(|| {
            PaneMessage::plain(if kept_shared > 0 { tf!("settings.models.deleted_kept_shared_status", name = name, count = kept_shared) } else { tf!("settings.models.deleted_status", name = name) })
        });
    };
    let message = match notice {
        DownloadNotice::Cancelled => PaneMessage::plain(t!("translation.ocr_model.cancelled_status").to_string()),
        // The delete texts are whole sentences of their own.
        DownloadNotice::Failed(err) if kind == JobKind::Delete => PaneMessage::error(err.clone()),
        DownloadNotice::Failed(err) => PaneMessage::error(tf!("translation.ocr_model.failed_error", err = err)),
        DownloadNotice::VerifyIntact => PaneMessage::plain(t!("translation.ocr_model.verify_intact_status").to_string()),
        DownloadNotice::VerifyRemoved { files } => PaneMessage::error(tf!("translation.ocr_model.verify_removed_status", count = files, button = button())),
        DownloadNotice::VerifyCancelled => PaneMessage::plain(t!("translation.ocr_model.verify_cancelled_status").to_string()),
        DownloadNotice::AdoptMismatch { file } => PaneMessage::error(tf!("translation.ocr_model.adopt_mismatch_status", file = file, button = button())),
        DownloadNotice::AdoptFailed(err) => PaneMessage::error(tf!("translation.ocr_model.adopt_failed_error", err = err)),
        DownloadNotice::AdoptCancelled => PaneMessage::plain(tf!("translation.ocr_model.adopt_cancelled_status", button = button())),
        DownloadNotice::Access { repo_id, access } => {
            let text = access_status_key(access).map_or_else(|| tf!("settings.models.access_refused_error", repo = repo_id), |key| ms_i18n::interpolate(ms_i18n::resolve_key(key), &[("repo", repo_id)]));
            PaneMessage::error(text)
        }
    };
    Some(PaneMessage { text: tf!("settings.models.job_result_line", name = name, text = message.text), ..message })
}

#[cfg(test)]
mod tests;
