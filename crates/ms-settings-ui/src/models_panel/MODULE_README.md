# Module: crates/ms-settings-ui/src/models_panel

## Purpose
The Settings › Models pane, on both surfaces: every app-managed model of the registry
(`ms_sysprobe::ai_models::registry`) with its state, size and Download / Resume / Verify / Delete,
what the model folder really occupies, and the running model job wherever it was started. It adds
no download logic: jobs belong to `ms_model_store::jobs::JobService`, names to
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
- `scan.rs`: `StoreSnapshot`, `LeafFacts`, `ScanRoots`, `probe_store`, `StoreScanner`, `DiskState`,
  `RelineCatalogReader`, `RelineCatalogState`.
- `rows.rs`: `rows_for`, `RowContext`, `RowView` / `GroupRow` / `LeafRow`, `RunningRef`,
  `finished_message`. Tests in `rows/tests.rs`, over hand-built facts.
- `tree.rs`: the collapsing tree, the variant row, the token row of a gated model, `PaneAction`.

## Contracts and invariants
- Draw code never calls `std::fs`, `ms_config::data_dir()`, `models_dir()` or `side_models_dir()`
  (uncached, they stat): workers resolve the roots. `JobService` calls and the cached
  `hf_token_state()` are the only process-wide reads.
- A scan runs when the section opens (a gap in `Context::cumulative_frame_nr`), when a job ended
  and when `store_revision` moved; never on a timer. A newer request cancels the running worker,
  and a superseded answer is dropped. Old figures stay on screen meanwhile.
- `DiskUsage` covers `ms_model_store::jobs::disk_scan_roots`: the header says it is the whole
  model folder plus waifu2x with unfinished downloads, so it can exceed the sum of the rows.
- Reline is one registry leaf but many rows: `rows::reline_model_row` builds them from
  `ai_models::reline::merge_rows` (the catalog, or nothing, plus the checkpoints on disk), so the
  row exists offline and a model the user placed by hand has its Delete. Opening the row reads the
  catalog once per pane; a failed read says so and is tried again when the section reopens. Row ids
  are `reline.<model key>`; a job is matched to its row by `RunningRef::key`.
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
- Files of a spec without its marker read `Partial`: a download adopts them by hash.
- Ids are built from registry ids, never labels. The token row and access hint are drawn once per
  gated model while something gated is not installed.
- Pane keys are `settings.models.*`. The registry's `name_key` / `model_deps` keys are tested to
  resolve in `en` and `ru`.

## Known gaps
- `model_deps` warns on the model that carries the note: deleting LaMa does not warn about the
  SDXL 4-channel mode, whose note sits on the SDXL row. A reverse edge needs a registry field.

## Editing map
- What a row says or offers: `rows.rs`, with a test in `rows/tests.rs`.
- How a row looks: `tree.rs`.
- What is measured, or when: `scan.rs`, and `scan_due` in `mod.rs`.
- A new artifact kind: every match on `Artifact` in `rows.rs` and `scan.rs`.
- Job kinds, targets and their texts: `ms_model_store::jobs`.
