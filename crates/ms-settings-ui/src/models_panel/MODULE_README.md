# Module: crates/ms-settings-ui/src/models_panel

## Purpose
The Settings › Models pane, on both surfaces: every app-managed model of the registry
(`ms_sysprobe::ai_models::registry`) with its state, size and Download / Resume / Verify / Accept
files / Delete, what the model folders really occupy, and the running model job wherever it was
started. It adds no download logic: jobs belong to `ms_model_store::jobs::JobService`, names to
`ms_model_store::display`, deletion rules to `ms_sysprobe`.

## Architecture
```text
SharedSettingsPanels::draw(Models)
  -> draw_models_panel (mod.rs)        per frame: job snapshot, finishes, scan triggers
       -> scan::StoreScanner           worker, latest-wins: leaf facts, then the disk walk
       -> scan::RelineCatalogReader    worker: the live Reline list, once its row is open
       -> rows::rows_for               pure: facts + job + --no-ai + platform -> RowView tree,
                                       rebuilt only when those change (mod.rs `RowsCache`)
       -> tree::draw_rows              egui only; a click -> PaneAction
       -> ModelsPanelState::apply      JobService::start / cancel_job
```
Every frame the pane reads two slots (the job service, the scanner) and maps them; it scans
nothing. `ModelsPanelState` holds view state only, so a job outlives the pane, the launcher and
the studio, and a new pane picks it up from the service.

## Files and submodules
- `mod.rs`: `ModelsPanelState`, `draw_models_panel`, the header (disk line, leftovers, running
  line, last message), when a scan is due, `RowsCache` (when the tree is rebuilt: an input changed,
  bare progress at most every 100 ms, always on opening the section, the rows being localized).
- `scan.rs`: `StoreSnapshot`, `LeafFacts`, `DiskFile` / `FileKey`, `ScanRoots`, `probe_store`,
  `StoreScanner`, `DiskState`, `RelineCatalogReader`, `RelineCatalogState`.
- `rows.rs`: `rows_for`, `RowContext`, `RowView` / `GroupRow` / `LeafRow`, `RunningRef`,
  `finished_message`. Tests in `rows/tests.rs`, over hand-built facts.
- `tree.rs`: the collapsing tree, `TreeColumns`, the variant row, the painted `StatusIcon`, the token
  row of a gated model, `PaneAction`. Pure column math tested in place.

## Contracts and invariants
- Draw code never calls `std::fs`, `ms_config::data_dir()`, `models_dir()` or `side_models_dir()`
  (uncached, they stat): workers resolve the roots. `JobService` calls and the cached
  `hf_token_state()` are the only process-wide reads.
- A scan runs when the section opens (a gap in `Context::cumulative_frame_nr`), when a job ended
  and when `store_revision` moved; never on a timer. A newer request cancels the running worker,
  and a superseded answer is dropped. Old figures stay on screen meanwhile.
- `DiskUsage` covers `ms_model_store::jobs::disk_scan_roots`, each physical file once, the targets
  of links included. The header says so, names what lies outside the folders, and says the rows
  count catalog models only, so their sum can only be smaller.
- Rows follow the same rule: every total is a set of `rows::Piece`, and a file's piece is keyed by
  `scan::FileKey`, the physical file, so a link or a hard link in a model folder counts once at
  every level. The size column of a variant is the catalog's, what it weighs wherever it lies.
- A row is one line of fixed columns at absolute x positions (`tree::TreeColumns`): name, size,
  runtime, status, actions. The tree stops at `tree::TREE_MAX_WIDTH`, left-aligned. A row shows the
  short name of `ms_model_store::display`; its tooltip and every sentence show the full one. A
  group's summary ends at the right edge of the size column.
- A caption carries no size: the column does. What a download would transfer, dependencies
  included, is in the button's tooltip (`rows::DownloadOffer::hover_text`). It leaves out what a
  catalog twin on disk provides (`LeafFacts::Pinned::reusable_bytes`, read by the scan worker).
- A status never rests on colour alone: each has its own painted shape, and the full text on hover.
- `RowStatus::Unverified` (`unmarked_files_present`, stat-only): every file on disk, no marker, no
  tombstone. The tree never hashes on its own: «Принять файлы» runs `JobKind::Adopt` through the job
  service, «Принять все» one bundle of the Unverified variants below a Model or Part row (never a
  Type row). Such a variant is not "downloaded" in the counts, its bytes are in the sizes, and the
  row keeps Resume: that is what repairs a file a mismatch names.
- A failed adoption or verify names the button the row offers then (`rows::repair_button`).
- `RowStatus::Legacy`: waifu2x in the unversioned layout of older builds. Nothing reads it, so it
  is not "downloaded"; `waifu2x::delete` does not reach it, so the row offers only Update, whose
  install removes the old folders.
- Reline is one registry leaf but many rows: `rows::reline_model_row` builds them from
  `ai_models::reline::merge_rows` (the catalog, or nothing, plus the checkpoints on disk), so the
  row exists offline and a model the user placed by hand has its Delete. Opening the row reads the
  catalog once per pane; a failed read says so and is tried again when the section reopens. Row ids
  are `reline.<model key>`; a job is matched to its row by `RunningRef::key`.
- A Reline row of a file that can run code when loaded has the warning mark and hover text
  (`rows::LeafRow::code_warning`, `ms_widgets::warning_mark`), and its Download tooltip says the
  same. `RelineRow::runs_code_on_load` decides; an archive is judged once it is unpacked. The pane
  only warns: the confirmation belongs to the run (`new_project/reline_code_gate.rs`).
- waifu2x is an ordinary leaf with its own facts (`LeafFacts::Waifu2x`) and no Verify: its archive
  is verified by the install. `--no-ai` leaves it open, the platform rule of `is_listed` decides.
- One job at a time: buttons stay open while another job runs, and the click gets the service's
  refusal text. Only the running leaves lose their buttons.
- `--no-ai` closes Download (reason: `LocalAiOff::user_message`, only when no runtime of the leaf
  may run), never Verify or Delete. A leaf with no runtime on this platform is hidden unless it is
  `Show::WhenPresent`, which lists it only while on disk, without a download.
- A pinned download takes its unmet pinned `depends_on`, deepest first, in one bundle (the tooltip
  says so); a main-repository entry's `requires` are its ensure's business, so a logical
  dependency is only named.
- A delete warns (reverse `depends_on` among what is on disk, plus the model's `model_deps` notes)
  and never blocks.
- `Shared` directories: a spec's `Partial` that rests only on a file a sibling also lists reads
  as not downloaded, and offers no delete (`scan::pinned_own_bytes`,
  `ExternalModelSpec::shares_file_with`). Totals are sets of `rows::Piece`, so such a file counts
  once at every level. A hidden entry (the LaMa config) counts with the rows that require it; a
  required entry with its own leaf counts on that leaf only.
- A spec with SOME files at their size and no marker reads `Partial`: a download keeps what hashes
  to its pin. A tombstoned spec with files left reads `Partial` too: only a delete or download ends it.
- Ids are built from registry ids, never labels. The token row and access hint are drawn once per
  gated model while something gated is not installed.
- Pane keys are `settings.models.*`. The registry's `name_key` / `model_deps` keys are tested to
  resolve in `en` and `ru`.

## Known gaps
- `model_deps` warns on the model that carries the note: deleting LaMa does not warn about the
  SDXL 4-channel mode, whose note sits on the SDXL row. A reverse edge needs a registry field.

## Editing map
- What a row says or offers: `rows.rs`, with a test in `rows/tests.rs`.
- How a row looks, the column widths: `tree.rs`.
- A variant's short name: `ms_model_store::display`.
- What is measured, or when: `scan.rs`, and `scan_due` in `mod.rs`.
- A new artifact kind: every match on `Artifact` in `rows.rs` and `scan.rs`.
- Job kinds, targets and their texts: `ms_model_store::jobs`.
