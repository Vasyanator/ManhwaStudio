/*
File: tab/render_jobs.rs

Purpose:
Background render/job orchestration for the typing tab on `TypingTextOverlayLayer`:
edit-render token bookkeeping, project loader + eager v3 migration workers, create /
raster / raster-effects / edit-overlay job polling and dispatch, and the shape-variant
preview lifecycle (render, poll, draw, apply).

Notes:
Extracted verbatim from `tab.rs`. Methods are `pub(super)` so `tab.rs` and sibling
submodules of `tab` can use them. `use super::*;` pulls in the parent module's types and
imports. Struct/enum definitions and the rest of the big `impl TypingTextOverlayLayer`
block remain in `tab.rs`; these methods reach the private items that stay there as
descendants of module `tab`.

Contracts:
- Chapter load (`ensure_loader_started`, clears `overlays` at the START of an open so a switched-away
  chapter never lingers): a legacy chapter's `text_info.json` + its PNGs are read on workers, trying
  the unsaved `layers/`, committed `layers/`, then legacy `text_images/`; legacy placement schemas are
  normalized IN MEMORY by `ms_models::layer_model::text_payload::migrate_overlay_entries` (absolute
  ribbon `x`/`y` via `project::LegacyRibbonGeometry`, top-left `u`/`v` via the PNG footprint) and
  `text_info.json` is never rewritten. The eager chapter migration (`ms_models::layer_model::migrate`)
  renames the PNGs and retires the file to `.bak` last. The loader's COMPLETION (`poll_loader`) MERGES
  its overlays into `self.overlays` by `(uid, page)` (`helpers::merge_loaded_overlays`, replace in place
  or append) instead of replacing them — a migrated chapter's empty load would otherwise wipe the
  doc-created runtimes the instant it finished ("text shows then vanishes").
- External images are RASTER LAYERS, not overlays: «вставить/выбрать картинку» ->
  `create_upload::request_create_image_overlay` -> `render_store::render_and_store_created_raster`
  (worker: DECODE ONLY) -> `poll_create_raster_jobs` -> `add_created_raster_to_doc` (GUI thread, no
  disk I/O): a `pixels_dirty` raster node on top of the doc page, the WHOLE page save enqueued, the new
  raster selected via `pending_select_raster_uid`. Existing `overlay_type:image` overlays keep working.
  The page job seeds an unstaged page from the committed manifest (a typeset page keeps its text) and
  its text half writes the doc's CURRENT text in the same transaction (a page whose last text was
  deleted stays present-but-empty). The saver gives a new raster `max(disk Z) + 1`, which exceeds its
  doc Z when the disk page still holds a node the doc dropped, so the create also enqueues the doc's own
  band order (`persist_unified_band_order`): disk Z == doc Z. Without a shared doc the worker persists
  the raster itself (`persist::add_page_raster`) and the page cache reloads
  (`invalidate_raster_cache_for_page`, which never evicts a doc page with a pending save).
- Raster effects are NON-DESTRUCTIVE: `render_store::render_raster_effects` renders the chain from the
  ORIGINAL `base_file`, and `poll_raster_effects_jobs` persists via `doc.enqueue_raster_effects` (the
  off-thread effects-only saver path: a `_fx` PNG, base kept; sync `persist::update_raster_effects` when
  no doc / saver), so effects survive a restart and removing them restores the original.
- `apply_edit_overlay_render_result` hands the pixels to `doc.set_text_render` (the render never writes
  the PNG itself, see `render_store.rs`); while the layout editor is open on that overlay it syncs
  `center_page_px` to `frame_page_rect.center()` (see `panels.rs`).
- Centering centers at the render dispatch sites: see "Centering assist" in `tab/draw_page.rs`.
*/

use super::*;

impl TypingTextOverlayLayer {
    pub(super) fn next_edit_render_token(&mut self) -> u64 {
        self.edit_render_next_token = self.edit_render_next_token.wrapping_add(1);
        self.edit_render_latest_token
            .store(self.edit_render_next_token, Ordering::Release);
        self.edit_render_next_token
    }

    pub(super) fn cancel_active_edit_overlay_render(&mut self) {
        self.next_edit_render_token();
        self.edit_render_rx = None;
    }

    pub(super) fn set_clean_overlays_model(&mut self, model: Option<Arc<Mutex<CleanOverlaysModel>>>) {
        self.clean_overlays_model = model;
    }

    pub(super) fn ensure_loader_started(&mut self, project: &ProjectData) {
        let project_dir = project.project_dir.clone();
        if self.loaded_project_dir.as_ref() == Some(&project_dir) {
            return;
        }
        if self.loading_project_dir.as_ref() == Some(&project_dir) {
            return;
        }

        self.overlays.clear();
        // Every «Векторный» product, texture and job belonged to the old chapter's texts.
        self.transform_layers.vector.clear();
        self.pending_upload_indices.clear();
        self.pending_upload_set.clear();
        self.last_load_error = None;
        self.create_selection = None;
        self.create_editor = None;
        self.create_render_state = None;
        self.create_status_error = None;
        self.save_rx = None;
        self.save_requested_while_busy = false;
        self.migration_rx = None;
        self.pending_migration = None;
        self.export_rx = None;
        self.export_status = TypingExportUiStatus::Hidden;
        self.cancel_active_edit_overlay_render();
        // Chapter/project (re)load: drop any deferred edit from the OUTGOING chapter. Its overlays are
        // about to be replaced, so a surviving dirty flag would fire the next flush point against the
        // freshly loaded chapter. `last_page_idx` resets too, so the first frame of the new chapter
        // re-seeds the page tracker instead of reading a page change across the chapter boundary.
        self.clear_placement_save_dirty();
        self.last_page_idx = None;
        self.last_selected_overlay_idx = None;
        self.last_selected_raster = None;
        self.selected_overlay_idx = None;
        self.transform_mode_overlay_idx = None;
        self.drag_state = None;
        self.drag_has_changes = false;
        self.auto_typing_job = None;
        self.auto_typing_debug_visual = None;
        self.auto_typing_next_token = 0;
        self.loaded_project_dir = None;
        self.loaded_text_images_dir = None;

        // Text overlays now live in the chapter's `layers/` folder. Saves go to the unsaved
        // staging `layers/` dir; reads prefer it, then the committed `layers/` dir. Chapters that
        // predate this move still keep their overlays under the legacy `text_images/` folder, so
        // that is used as the committed read source until the next save migrates them into
        // `layers/`. Page masks are a separate store and stay under `text_images/`.
        let unsaved_layers_dir = project.paths.unsaved_layers_dir.clone();
        let main_layers_dir = project.paths.layers_dir.clone();
        let legacy_text_images_dir = project.paths.text_images_dir.clone();
        // Gate the legacy `text_images/` fallback ONCE per chapter (avoids a per-page `layers.json`
        // parse on the GUI hot path): a migrated chapter (inline text present) must NOT re-read a stale
        // `text_images/text_info.json`, so it decodes with `None`; an un-migrated one feeds the legacy
        // dir so the shared doc (hence the PS editor) sees its text.
        self.doc_legacy_text_dir = if ms_models::layer_model::migrate::manifest_has_inline_text(&main_layers_dir) {
            None
        } else {
            Some(legacy_text_images_dir.clone())
        };

        // Capture the dirs used to read read-only PS raster layers (Task B) and force a reload of
        // the raster cache for the current page on this project (re)load.
        self.layers_primary_dir = Some(unsaved_layers_dir.clone());
        self.layers_fallback_dir = Some(main_layers_dir.clone());
        self.raster_layers_by_page.clear();
        self.bands_by_page.clear();
        self.groups_by_page.clear();
        self.transform_layers.clear_projection();
        // The background page loader reads the OUTGOING chapter's dirs and pages: end it.
        self.reset_page_residency_loader();

        // Committed (non-staging) read source: migrated chapters have `text_info.json` under
        // `layers/`; older ones only under the legacy `text_images/` dir. Used as the save-time
        // fallback for locating original image PNGs.
        let committed_read_dir = if main_layers_dir.join(TEXT_INFO_FILE_NAME).is_file() {
            main_layers_dir.clone()
        } else if legacy_text_images_dir.join(TEXT_INFO_FILE_NAME).is_file() {
            legacy_text_images_dir.clone()
        } else {
            main_layers_dir.clone()
        };

        // Saves always go to the unsaved staging dir.
        self.text_images_save_dir = Some(unsaved_layers_dir.clone());
        // The committed dir is a read fallback: original image PNGs may still live only there
        // (including a legacy `text_images/` for not-yet-migrated chapters).
        self.text_images_fallback_dir = Some(committed_read_dir.clone());

        // Loading reads `text_info.json` from the first candidate that has it, and resolves each
        // overlay PNG from that dir then every later one. The order — unsaved staging, committed
        // `layers/`, legacy `text_images/` — means an old chapter's PNGs are still found after its
        // metadata has migrated into `layers/`.
        let candidate_dirs = [unsaved_layers_dir, main_layers_dir, legacy_text_images_dir];
        let primary_idx = candidate_dirs
            .iter()
            .position(|d| d.join(TEXT_INFO_FILE_NAME).is_file())
            .unwrap_or(0);
        let primary_load_dir = candidate_dirs[primary_idx].clone();
        let fallback_load_dirs: Vec<PathBuf> = candidate_dirs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != primary_idx)
            .map(|(_, d)| d.clone())
            .collect();

        let page_paths = project
            .pages
            .iter()
            .map(|page| (page.idx, page.path.clone()))
            .collect::<Vec<_>>();
        // Cache page image paths for lazy page-pixel-size resolution (legacy overlay uv→px), and drop
        // any stale sizes from a previous project.
        self.page_image_paths = page_paths.iter().cloned().collect();
        self.page_sizes_px.clear();
        let (tx, rx) = mpsc::channel::<TypingOverlayLoadResponse>();
        let project_dir_for_thread = project_dir.clone();
        let primary_load_dir_for_thread = primary_load_dir.clone();
        thread::spawn(move || {
            let page_sizes = load_typing_page_sizes(&page_paths);
            let fallback_refs: Vec<&Path> = fallback_load_dirs.iter().map(PathBuf::as_path).collect();
            let result = load_typing_overlays_from_dir(
                &primary_load_dir_for_thread,
                &fallback_refs,
                &page_sizes,
            );
            // A closed channel means the tab was dropped (tab reset / project switch); the loaded
            // overlays only feed that tab. Nobody is left to report to, so the send result is
            // deliberately ignored.
            let _ = tx.send((project_dir_for_thread, result));
        });
        self.loading_project_dir = Some(project_dir);
        self.loading_text_images_dir = Some(primary_load_dir);
        self.loading_rx = Some(rx);

        // EAGER one-shot migration: if this is a legacy chapter (a `text_info.json` not yet fully
        // inlined into v3 `layers.json`), convert the WHOLE chapter to v3 on disk once, in the
        // background. Pixels are preserved by renaming the overlay PNGs; `text_info.json` becomes
        // `.bak` LAST. RECORD the request now (cheap detection); it is STARTED only after the initial
        // overlay load completes (`poll_loader`), so the migration never races the loader on the
        // overlay PNGs it renames.
        use ms_models::layer_model::migrate;
        self.pending_migration = None;
        let committed_layers = project.paths.layers_dir.clone();
        let legacy_text_images = project.paths.text_images_dir.clone();
        if migrate::chapter_needs_migration(&committed_layers, &legacy_text_images).is_some() {
            let page_paths = project
                .pages
                .iter()
                .map(|page| (page.idx, page.path.clone()))
                .collect::<Vec<_>>();
            self.pending_migration = Some((
                committed_layers,
                legacy_text_images,
                project.paths.unsaved_layers_dir.clone(),
                page_paths,
            ));
        }
    }

    /// True iff the chapter load of `project` has fully settled: the initial overlay loader finished
    /// for THIS chapter directory and no eager migration is pending or running (a migration finishing
    /// later evicts pages from the doc, so a snapshot taken before it could miss its text). Cheap field
    /// reads. The single-image flatten-to-file gates on it because it may run before the typing tab was
    /// ever drawn.
    #[must_use]
    pub(super) fn chapter_load_settled(&self, project: &ProjectData) -> bool {
        self.loading_rx.is_none()
            && self.loaded_project_dir.as_deref() == Some(project.project_dir.as_path())
            && self.pending_migration.is_none()
            && self.migration_rx.is_none()
    }

    /// Spawns the eager chapter-migration worker for the `pending_migration` request captured at open.
    /// Called once the initial overlay load has completed, so the migration (which renames overlay
    /// PNGs) does not race the loader. The result is polled by `poll_migration`.
    pub(super) fn start_pending_migration(&mut self) {
        use ms_models::layer_model::migrate;
        if self.migration_rx.is_some() {
            return;
        }
        let Some((committed_layers, legacy_text_images, unsaved_layers, page_paths)) =
            self.pending_migration.take()
        else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let page_sizes = load_typing_page_sizes(&page_paths);
            let result = migrate::migrate_chapter_to_v3(
                &committed_layers,
                &legacy_text_images,
                Some(&unsaved_layers),
                &page_sizes,
            );
            // A closed channel means the tab was dropped (tab reset / project switch); the loaded
            // overlays only feed that tab. Nobody is left to report to, so the send result is
            // deliberately ignored.
            let _ = tx.send(result);
        });
        self.migration_rx = Some(rx);
    }

    /// Polls the eager migration worker. On success, evicts clean migrated doc pages so both tabs
    /// re-project the v3 data; drops their page caches so they reload. Returns true when it completed.
    pub(super) fn poll_migration(&mut self) -> bool {
        let Some(rx) = self.migration_rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.migration_rx = None;
                match result {
                    Ok(report) => {
                        if !report.migrated_pages.is_empty() {
                            ms_log::runtime_log::log_info(format!(
                                "[migrate] chapter migrated to v3: {} overlays, {} PNGs renamed, {} missing, {} pages; backup {:?}",
                                report.migrated_overlays,
                                report.renamed_pngs,
                                report.missing_pngs,
                                report.migrated_pages.len(),
                                report.backup_path
                            ));
                            // Evict CLEAN migrated pages from the shared doc so both tabs re-project the
                            // v3 inline data (the doc version bump drives their per-frame reproject),
                            // then drop ONLY those pages' local caches so doc and cache stay in lockstep.
                            // A page with ANY pending save (an edit made DURING migration whose enqueued
                            // or still-dirty save has not been acknowledged-durable) is left resident so
                            // it is not clobbered by a reload of the pre-edit v3 geometry; the GUI thread
                            // cannot safely wait on a saver barrier here.
                            let refreshed_pages: Vec<usize> = if let Some(doc) = self.layer_doc.clone() {
                                match doc.lock() {
                                    Ok(mut guard) => {
                                        // Compute the evicted set INSIDE the successful-lock block so the
                                        // cache drop below matches exactly what left the doc.
                                        let evicted: Vec<usize> = report
                                            .migrated_pages
                                            .iter()
                                            .copied()
                                            .filter(|&page| !guard.page_has_pending_save(page))
                                            .collect();
                                        for &page in &evicted {
                                            guard.evict_page(page);
                                        }
                                        evicted
                                    }
                                    Err(_) => {
                                        // Lock poisoned/unavailable: evict nothing AND drop no caches, so
                                        // doc and cache stay in lockstep — the pages stay resident and
                                        // re-project later once the doc is reachable.
                                        ms_log::runtime_log::log_warn(
                                            "[migrate] layer doc lock unavailable; leaving migrated pages resident and their caches intact (they re-project later)",
                                        );
                                        Vec::new()
                                    }
                                }
                            } else {
                                // No shared doc wired to this tab: there is no doc/cache lockstep to
                                // preserve, so refresh every migrated page's cache from the freshly
                                // written v3 data on disk.
                                report.migrated_pages.clone()
                            };
                            // Drop the local per-page caches for the refreshed pages so they reload the
                            // migrated bands/text; pages left resident in the doc keep their caches.
                            for &page in &refreshed_pages {
                                self.bands_by_page.remove(&page);
                                self.groups_by_page.remove(&page);
                                self.raster_layers_by_page.remove(&page);
                                self.transform_layers.forget_page(page);
                            }
                            // A background decode of a refreshed page may predate the migration.
                            if !refreshed_pages.is_empty() {
                                self.invalidate_pending_page_loads();
                            }
                        }
                    }
                    Err(err) => ms_log::runtime_log::log_warn(format!(
                        "[migrate] chapter migration failed (will retry on next open, text_info.json intact): {err}"
                    )),
                }
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.migration_rx = None;
                ms_log::runtime_log::log_warn("[migrate] migration worker disconnected");
                true
            }
        }
    }

    pub(super) fn poll_loader(&mut self) -> bool {
        let Some(rx) = self.loading_rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok((project_dir, result)) => {
                self.loading_rx = None;
                self.loading_project_dir = None;
                self.loaded_project_dir = Some(project_dir);
                match result {
                    Ok(decoded) => {
                        self.loaded_text_images_dir = self.loading_text_images_dir.take();
                        // MERGE by (uid, page) instead of wholesale-replace, so doc-created runtimes
                        // (materialized by an early `sync_from_doc` on a MIGRATED chapter, whose loader
                        // returns an empty set) are NOT wiped on loader completion. See
                        // `merge_loaded_overlays`. Only the merged-in entries are (re)queued for upload;
                        // doc-created runtimes keep whatever upload state `sync_from_doc` gave them.
                        let touched = merge_loaded_overlays(&mut self.overlays, decoded);
                        for idx in touched {
                            self.queue_overlay_texture_upload(idx);
                        }
                        self.export_rx = None;
                        self.export_status = TypingExportUiStatus::Hidden;
                        self.last_load_error = None;
                        self.cancel_active_edit_overlay_render();
                        // Chapter load completed: the selection and any deferred edit belong to the
                        // outgoing chapter and are dropped along with it (see `ensure_loader_started`).
                        self.clear_placement_save_dirty();
                        self.last_page_idx = None;
                        self.last_selected_overlay_idx = None;
                        self.last_selected_raster = None;
                        self.selected_overlay_idx = None;
                        self.transform_mode_overlay_idx = None;
                        self.drag_state = None;
                        self.drag_has_changes = false;
                        self.auto_typing_job = None;
                        self.auto_typing_debug_visual = None;
                    }
                    Err(err) => {
                        // Do NOT wholesale-clear `overlays` (same class as the merge fix): on a CORRUPT
                        // / unreadable `text_info.json` the doc-created runtimes are authoritative and
                        // must survive — clearing would wipe text the user is editing. Just record the
                        // error and log it; keep the existing runtimes + their upload queue intact.
                        self.loading_text_images_dir = None;
                        self.loaded_text_images_dir = None;
                        ms_log::runtime_log::log_warn(format!(
                            "[typing] overlay load failed (keeping doc-created runtimes): {err}"
                        ));
                        self.export_rx = None;
                        self.export_status = TypingExportUiStatus::Hidden;
                        self.last_load_error = Some(err);
                        self.cancel_active_edit_overlay_render();
                        // Only the render-data flag is cleared (the cancelled render will never land).
                        // Deliberately NOT `clear_placement_save_dirty`: unlike the paths above, this
                        // one KEEPS the doc-created runtimes, so a deferred placement edit against a
                        // surviving overlay is still live and must still reach disk.
                        self.edit_render_data_dirty = false;
                    }
                }
                // The initial overlay load is done reading `text_info.json` + the overlay PNGs, so it is
                // now safe to start the eager migration (which renames those PNGs) without a race.
                self.start_pending_migration();
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.loading_rx = None;
                self.loading_project_dir = None;
                self.loading_text_images_dir = None;
                self.loaded_text_images_dir = None;
                self.last_load_error =
                    Some(t!("typing.render.text_info_load_error").to_string());
                self.cancel_active_edit_overlay_render();
                // Loader channel dropped: this tears the chapter's overlay state down entirely, so any
                // deferred edit against it is moot (same reasoning as the load-completed path).
                self.clear_placement_save_dirty();
                self.last_page_idx = None;
                self.last_selected_overlay_idx = None;
                self.last_selected_raster = None;
                self.selected_overlay_idx = None;
                self.transform_mode_overlay_idx = None;
                self.drag_state = None;
                self.drag_has_changes = false;
                self.auto_typing_job = None;
                self.auto_typing_debug_visual = None;
                self.pending_upload_indices.clear();
                self.pending_upload_set.clear();
                self.export_rx = None;
                self.export_status = TypingExportUiStatus::Hidden;
                true
            }
        }
    }

    pub(super) fn poll_create_overlay_jobs(&mut self, ctx: &egui::Context) -> bool {
        let recv_result = {
            let Some(state) = self.create_render_state.as_ref() else {
                return false;
            };
            match state.rx.try_recv() {
                Ok(result) => Some(Ok(result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(
                    t!("typing.render.create_overlay_channel_error").to_string(),
                )),
            }
        };

        let Some(recv_result) = recv_result else {
            return false;
        };
        self.create_render_state = None;

        match recv_result {
            Ok(Ok(decoded)) => {
                ms_log::trace_log!(
                    cat::SYNC,
                    "create_overlay_render result=ok uid={} kind={:?} size={}x{} warnings={}",
                    decoded.uid,
                    decoded.kind,
                    decoded.size_px[0],
                    decoded.size_px[1],
                    decoded.warnings.len()
                );
                if !decoded.warnings.is_empty() {
                    self.set_create_warning(ctx, decoded.warnings.join("; "));
                }
                let (page_idx, uid) = (decoded.page_idx, decoded.uid.clone());
                self.insert_runtime_overlay(decoded);
                // A text created on a transformation layer binds like a dropped one, BEFORE the add is
                // recorded, so the one add step re-creates it bound.
                self.bind_created_layer(page_idx, &uid);
                // The create is ONE undo step once its render landed in the doc (an image overlay has
                // no doc node and records nothing).
                self.record_node_added(page_idx, &uid);
                // EDIT (a newly created overlay's initial placement): deferred. The overlay already
                // lives in the shared doc, so it is not lost — only its write is postponed to the next
                // flush point (which the create gesture reaches almost immediately via focus loss).
                self.mark_placement_save_dirty();
                true
            }
            Ok(Err(err)) | Err(err) => {
                ms_log::trace_log!(cat::SYNC, "create_overlay_render result=err err={}", err);
                self.set_create_error(ctx, err);
                true
            }
        }
    }

    /// Drops the cached raster layers + bands for `page_idx` so they reload from disk on the next
    /// `ensure_raster_layers_for_page`. Used ONLY by the doc-less raster-create fallback, whose worker
    /// wrote the new raster straight into the staging manifest (disk is the authority there).
    ///
    /// If a shared doc happens to hold the page, it is evicted too so the reload re-reads it — but
    /// NEVER while the page has an unacknowledged save (`page_has_pending_save`): evicting then would
    /// drop edits the saver has not written yet and reload the page from a stale disk state. In that
    /// case the doc page is kept and simply re-projected on the next `ensure_raster_layers_for_page`.
    pub(super) fn invalidate_raster_cache_for_page(&mut self, page_idx: usize) {
        self.raster_layers_by_page.remove(&page_idx);
        self.bands_by_page.remove(&page_idx);
        self.groups_by_page.remove(&page_idx);
        self.transform_layers.forget_page(page_idx);
        self.invalidate_pending_page_loads();
        if let Some(doc) = &self.layer_doc
            && let Ok(mut guard) = doc.lock()
        {
            if guard.page_has_pending_save(page_idx) {
                ms_log::runtime_log::log_warn(format!(
                    "[typing] raster cache invalidation: page {page_idx} has unsaved layer edits queued, \
                     so it is NOT evicted from the shared document (its in-memory state stays the \
                     authority; a raster written straight to disk may only appear after a reload)."
                ));
            } else {
                guard.evict_page(page_idx);
            }
        }
        // Drop this page's raster texture-generation cache so re-projected nodes re-upload cleanly.
        self.raster_texture_generations
            .retain(|(p, _), _| *p != page_idx);
    }

    /// Polls the "create raster from external image" worker.
    ///
    /// Doc-first result ([`TypingCreatedRasterBody::Decoded`]): the layer is added to the shared doc
    /// on top of the page's stack and its page save is ENQUEUED (see
    /// [`Self::add_created_raster_to_doc`]) — nothing is written or re-read on this thread. Doc-less
    /// result ([`TypingCreatedRasterBody::Persisted`]): the worker already wrote it, so the page's
    /// raster cache reloads from disk. Either way the new raster is selected once its page projects
    /// (`pending_select_raster_uid`), and the cross-tab doc version moves so the PS tab picks it up.
    pub(super) fn poll_create_raster_jobs(&mut self, ctx: &egui::Context) -> bool {
        let recv_result = {
            let Some(state) = self.create_raster_state.as_ref() else {
                return false;
            };
            match state.rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(t!("typing.render.create_raster_channel_error").to_string()))
                }
            }
        };
        let Some(recv_result) = recv_result else {
            return false;
        };
        self.create_raster_state = None;
        match recv_result {
            Ok(TypingCreatedRaster {
                page_idx,
                uid,
                body: TypingCreatedRasterBody::Decoded { name, transform, image },
            }) => {
                if let Err(reason) = self.add_created_raster_to_doc(page_idx, &uid, name, transform, image) {
                    ms_log::runtime_log::log_error(format!(
                        "[typing] creating a raster layer from an image FAILED.\n\
                         Page: {page_idx}\nLayer uid: {uid}\nCause: {reason}\n\
                         Effect: the image was not added to the page and nothing was written."
                    ));
                    self.set_create_error(
                        ctx,
                        tf!("typing.errors.save_page_error", job = page_idx + 1, err = reason),
                    );
                }
                true
            }
            Ok(TypingCreatedRaster {
                page_idx,
                uid,
                body: TypingCreatedRasterBody::Persisted,
            }) => {
                self.invalidate_raster_cache_for_page(page_idx);
                self.pending_select_raster_uid = Some((page_idx, uid));
                true
            }
            Err(err) => {
                self.set_create_error(ctx, err);
                true
            }
        }
    }

    /// Doc-first half of raster creation (GUI thread, no disk I/O on the normal path): adds the decoded
    /// image as a NEW `pixels_dirty` raster node on top of `page_idx` in the shared doc, enqueues the
    /// page's whole save (the saver writes the base PNG + record, and the page's CURRENT doc text in the
    /// same transaction — so a page whose last text was deleted this session is written present-but-
    /// empty instead of re-seeding stale committed text), then aligns the on-disk Z with the doc's.
    ///
    /// Z alignment: the saver gives a NEW raster `max(on-disk Z) + 1`, and the on-disk page can still
    /// hold nodes the doc already dropped (a deleted text whose removal is written by the same job's
    /// text half, after the raster half), so the raster's disk Z can exceed its doc Z. A text created
    /// later takes its Z from the doc, so it would sort BELOW (or tie with) the raster after a reload.
    /// Enqueueing the doc's own full band order right after the page save (applied after it by the
    /// saver) renumbers the page to the doc's order on both sides, exactly like a ▲▼ reorder.
    ///
    /// `pending_select_raster_uid` is set BEFORE the node is routed, so the projection that follows
    /// selects the new raster (same contract as the disk path).
    ///
    /// # Errors
    /// A technical reason (for the log and the status line) when persistence is not wired, the page
    /// cannot be made resident in the doc, or the synchronous no-saver fallback write failed. In the
    /// first two cases nothing was added; in the last the layer IS in the doc and is written by the
    /// next save of the page.
    pub(super) fn add_created_raster_to_doc(
        &mut self,
        page_idx: usize,
        uid: &str,
        name: String,
        transform: ms_models::layer_model::manifest::TransformRec,
        image: ColorImage,
    ) -> Result<(), String> {
        use ms_models::layer_model::layer_doc::{LayerNode, NodeBody, NodeKind};
        let Some(primary) = self.layers_primary_dir.clone() else {
            return Err("no staging layers directory is wired for this chapter".to_string());
        };
        if self.layer_doc.is_none() {
            return Err("no shared layer document is wired".to_string());
        }
        let fallback = self.layers_fallback_dir.clone();
        // The page save below writes the doc's text, so the live overlay placement (a settled but not
        // yet saved drag, grouping, mask clip) must reach the doc first — otherwise the save would put
        // the stale node on disk.
        self.sync_overlay_state_into_doc();
        // A local projection can outlive its doc page (the doc evicts pages the shared page index moved
        // away from); drop it then, so `ensure_raster_layers_for_page` makes the page resident again
        // instead of returning early on the stale cache.
        let resident = self
            .layer_doc
            .as_ref()
            .and_then(|doc| doc.lock().ok().map(|guard| guard.page(page_idx).is_some()))
            .unwrap_or(false);
        if !resident {
            self.raster_layers_by_page.remove(&page_idx);
            self.bands_by_page.remove(&page_idx);
            self.groups_by_page.remove(&page_idx);
            self.transform_layers.forget_page(page_idx);
            self.invalidate_pending_page_loads();
        }
        self.ensure_raster_layers_for_page(page_idx);
        let node = LayerNode {
            uid: uid.to_string(),
            name,
            kind: NodeKind::Raster,
            z: 0, // `add_node` places it on top.
            visible: true,
            opacity: 1.0,
            group_uid: None,
            text_layer_idx: None,
            text_pinned: false,
            text_pinned_by_group: false,
            transform,
            deform: None,
            generation: 0,
            // Never written yet: the page save must encode its base PNG.
            pixels_dirty: true,
            // A new layer is unbound; binding happens at its placement (`set_layer_placement`).
            surface_binding: None,
            body: NodeBody::Raster {
                base_image: image.clone(),
                display_image: image,
                effects: Vec::new(),
                base_file: ms_models::layer_model::persist::base_file_name(page_idx, uid),
                // Rasters default to no mask clip; `None` writes exactly what `add_page_raster` did.
                mask_clip: None,
            },
        };
        let previous_pending_select = self.pending_select_raster_uid.replace((page_idx, uid.to_string()));
        if !self.route_to_doc_reporting(page_idx, |doc| doc.add_node(page_idx, node)) {
            self.pending_select_raster_uid = previous_pending_select;
            return Err(format!("page {page_idx} could not be loaded into the shared layer document"));
        }
        let enqueued = match self.layer_doc.clone() {
            Some(doc) => match doc.lock() {
                Ok(mut guard) => guard.enqueue_page_save(page_idx, &primary, fallback.as_deref()),
                Err(_) => Err("the shared layer document lock is poisoned".to_string()),
            },
            None => Err("no shared layer document is wired".to_string()),
        };
        enqueued.map_err(|err| format!("the page save could not be enqueued: {err}"))?;
        let order = self.flatten_page_bands_to_refs(page_idx);
        self.persist_unified_band_order(page_idx, &primary, &order, uid);
        // ONE undo step for the new raster, at the Z the band order just gave it.
        self.record_node_added(page_idx, uid);
        Ok(())
    }

    /// Applies a scale/rotation edit from the image panel to a raster layer (by uid), enqueueing its
    /// persistence through the shared document saver. Rotation arrives in degrees (panel space) and is
    /// converted to radians.
    pub(super) fn apply_raster_transform_edit(
        &mut self,
        page_idx: usize,
        uid: &str,
        user_scale: f32,
        rotation_deg: f32,
    ) {
        let Some(layer) = self
            .raster_layers_by_page
            .get_mut(&page_idx)
            .and_then(|ls| ls.iter_mut().find(|l| l.uid == uid))
        else {
            return;
        };
        layer.transform.scale = user_scale.clamp(0.05, 20.0);
        layer.transform.rotation = rotation_deg.to_radians();
        let transform = layer.transform;
        // Nothing is retired on this write and a failure is already logged with full context
        // inside, so the dispatch outcome is informational at this call site.
        let _: RasterPersistDispatch = self.persist_raster_transform_deferred(page_idx, uid, transform);
    }

    /// Applies an effects edit (non-destructive) from the image panel to a raster: updates the
    /// transform, then spawns a worker that renders the effects chain from the ORIGINAL base image.
    /// `poll_raster_effects_jobs` writes the rendered PNG (or clears it) and persists the chain via
    /// `update_raster_effects`, leaving the base untouched so the effects stay reversible.
    pub(super) fn apply_raster_effects_edit(
        &mut self,
        page_idx: usize,
        uid: &str,
        render_data_json: &Value,
        user_scale: f32,
        rotation_deg: f32,
    ) {
        self.apply_raster_transform_edit(page_idx, uid, user_scale, rotation_deg);
        if self.raster_effects_state.is_some() {
            // A render is already in flight: stash the latest request (superseding any older
            // pending one) so `poll_raster_effects_jobs` reapplies it once the current render
            // finishes. Otherwise this edit would be silently lost — e.g. effecting a second
            // raster right after a first, leaving the second without its effects on save.
            self.pending_raster_effects = Some((
                page_idx,
                uid.to_string(),
                render_data_json.clone(),
                user_scale,
                rotation_deg,
            ));
            return;
        }
        let effects: Vec<Value> = render_data_json
            .get("effects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let Some(layer) = self
            .raster_layers_by_page
            .get(&page_idx)
            .and_then(|ls| ls.iter().find(|l| l.uid == uid))
        else {
            return;
        };
        let base_file = layer.base_file.clone();
        let uid = uid.to_string();
        let primary = self.layers_primary_dir.clone();
        let fallback = self.layers_fallback_dir.clone();
        // Prefer the resident doc's in-memory base pixels: a freshly created raster (e.g. a cut)
        // may not be flushed to disk yet, so the disk-only load would fail. Clone the pixels and
        // drop the guard BEFORE spawning so the lock is never held across the worker thread.
        let base_in_memory: Option<ColorImage> = self
            .layer_doc
            .clone()
            .and_then(|doc| doc.lock().ok().and_then(|g| g.raster_base_image(page_idx, &uid)));
        let (tx, rx) = mpsc::channel::<Result<TypingRasterEffectsResult, String>>();
        thread::spawn(move || {
            // A closed channel means the tab dropped this request; the effects render only feeds
            // the display. Nobody is left to report to, so the send result is deliberately ignored.
            let _ = tx.send(render_raster_effects(
                page_idx,
                uid,
                base_file,
                primary,
                fallback,
                effects,
                base_in_memory,
            ));
        });
        self.raster_effects_state = Some(rx);
    }

    /// Polls the non-destructive raster-effects worker: swaps the cached display image, persists the
    /// chain (`update_raster_effects` — base untouched), and bumps the cross-tab revision.
    pub(super) fn poll_raster_effects_jobs(&mut self, ctx: &egui::Context) -> bool {
        let recv = {
            let Some(rx) = self.raster_effects_state.as_ref() else {
                return false;
            };
            match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(t!("typing.render.raster_effects_channel_error").to_string()))
                }
            }
        };
        let Some(recv) = recv else {
            return false;
        };
        self.raster_effects_state = None;
        let result = match recv {
            Ok(r) => r,
            Err(err) => {
                self.set_create_error(ctx, err);
                return true;
            }
        };

        // Route the rendered display image + effects chain to the shared doc (the source of truth),
        // then re-project. `set_effects` bumps the node generation, so `sync_from_doc` re-uploads
        // the raster texture. Falls back to mutating the local cache directly if no doc is wired.
        let routed = {
            let page = result.page_idx;
            let uid = result.uid.clone();
            let effects = result.effects.clone();
            let display = result.display_image.clone();
            self.route_to_doc(page, move |doc| doc.set_effects(page, &uid, effects, display))
        };
        if !routed
            && let Some(layer) = self
                .raster_layers_by_page
                .get_mut(&result.page_idx)
                .and_then(|ls| ls.iter_mut().find(|l| l.uid == result.uid))
        {
            layer.image = result.display_image.clone();
            layer.effects = result.effects.clone();
            layer.texture = None; // size may have changed → re-upload on next draw
        }
        if let Some(dir) = self.layers_primary_dir.clone() {
            let rendered = if result.effects.is_empty() {
                None
            } else {
                Some(&result.display_image)
            };
            let fallback = self.layers_fallback_dir.clone();
            // ASYNC: route the effects persist through the doc's effects-only saver path (targeted
            // single-raster RMW, PNG encode off-thread). Falls back to a direct synchronous
            // `update_raster_effects` when no doc/saver is wired. The save-to-project / app-close
            // barriers guarantee the enqueued effects land before merge/exit.
            let effects_persist = self
                .layer_doc
                .as_ref()
                .and_then(|doc| {
                    doc.lock().ok().map(|mut guard| {
                        guard.enqueue_raster_effects(
                            result.page_idx,
                            &dir,
                            fallback.as_deref(),
                            &result.uid,
                            &result.effects,
                            rendered,
                        )
                    })
                })
                .unwrap_or_else(|| {
                    ms_models::layer_model::persist::update_raster_effects(
                        &dir,
                        result.page_idx,
                        &result.uid,
                        &result.effects,
                        rendered,
                        fallback.as_deref(),
                    )
                });
            if let Err(err) = effects_persist {
                ms_log::runtime_log::log_warn(format!("[typing] persist raster effects: {err}"));
            }
        }
        // Reapply an edit that arrived while this render was in flight, so the last requested
        // effects (e.g. on a second raster) are not lost. `raster_effects_state` is now `None`,
        // so this spawns a fresh render instead of re-stashing.
        if let Some((page_idx, uid, render_data_json, user_scale, rotation_deg)) =
            self.pending_raster_effects.take()
        {
            self.apply_raster_effects_edit(
                page_idx,
                &uid,
                &render_data_json,
                user_scale,
                rotation_deg,
            );
        }
        true
    }

    pub(super) fn poll_edit_overlay_jobs(&mut self, ctx: &egui::Context) -> bool {
        let recv_result = {
            let Some(rx) = self.edit_render_rx.as_ref() else {
                return false;
            };
            match rx.try_recv() {
                Ok(result) => Some(Ok(result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(
                    t!("typing.render.edit_overlay_channel_error")
                        .to_string(),
                )),
            }
        };
        let Some(recv_result) = recv_result else {
            return false;
        };

        self.edit_render_rx = None;
        let mut repainted = false;
        match recv_result {
            Ok(Ok(Some(result))) => {
                ms_log::trace_log!(
                    cat::SYNC,
                    "edit_overlay_render result=ok token={} overlay_idx={} image_effects={} size={}x{} warnings={}",
                    result.token,
                    result.overlay_idx,
                    result.is_image_effects,
                    result.size_px[0],
                    result.size_px[1],
                    result.warnings.len()
                );
                if !result.warnings.is_empty() {
                    self.set_create_warning(ctx, result.warnings.join("; "));
                }
                repainted |= self.apply_edit_overlay_render_result(result);
            }
            Ok(Ok(None)) => {
                ms_log::trace_log!(cat::SYNC, "edit_overlay_render result=none (skipped/cancelled)");
            }
            Ok(Err(err)) | Err(err) => {
                ms_log::trace_log!(cat::SYNC, "edit_overlay_render result=err err={}", err);
                self.set_create_error(ctx, err);
                repainted = true;
            }
        }

        if self.edit_render_rx.is_none()
            && self.save_requested_while_busy
            && self.save_rx.is_none()
            && self.create_render_state.is_none()
        {
            self.save_requested_while_busy = false;
            self.spawn_overlay_placement_save();
            repainted = true;
        }

        repainted
    }

    pub(super) fn apply_edit_overlay_render_result(&mut self, result: TypingEditOverlayResult) -> bool {
        if self.edit_render_latest_token.load(Ordering::Acquire) != result.token {
            return false;
        }
        // While the layout editor is open on THIS text overlay, the rendered layer must FOLLOW the
        // editor frame, not stay centered on its previous position. `result.size_px` (the actual
        // rendered bitmap size) may differ from the optimistic frame-derived size set in
        // `rerender_layout_editor_overlay`, so re-sync the center to the frame center here too — this
        // is also the center that `transform_rec()` pushes into the shared doc below.
        let layout_editor_frame_center = self
            .layout_editor
            .as_ref()
            .filter(|editor| !result.is_image_effects && editor.overlay_idx == result.overlay_idx)
            .map(|editor| editor.frame_page_rect.center());
        {
            let Some(overlay) = self.overlays.get_mut(result.overlay_idx) else {
                return false;
            };
            if result.is_image_effects {
                // У image-эффектов имя показываемого файла может смениться (исходник <-> `_fx`),
                // поэтому идентичность оверлея проверяем по виду, а не по имени файла.
                if overlay.kind != TypingOverlayKind::Image {
                    return false;
                }
                overlay.file_name = result.file_name;
                overlay.original_file_name = result.image_original_file_name;
            } else if overlay.file_name != result.file_name {
                return false;
            }

            overlay.user_scale = result.user_scale.clamp(0.05, 20.0);
            overlay.angle_deg = normalize_angle_deg(result.rotation_deg);
            overlay.render_data_json = Some(result.render_data_json.clone());
            overlay.size_px = result.size_px;
            overlay.source_rgba = result.rgba.clone();
            // Centering-assist centers: update the mean/median center data IN THE SAME block as `size_px`/
            // `source_rgba` so the centers and the pixels they index never fall out of sync. Image-effects
            // renders return default (all-`None`) extras, which correctly clears any stale text centers.
            // For a TEXT overlay this local write is only the optimistic half: the `route_to_doc` below
            // pushes the SAME centers into the doc node, and the projection that follows reads them back
            // (a doc that did not carry them would project empty centers over this assignment).
            overlay.extra = result.extra.clone();
            if let Some(center) = layout_editor_frame_center {
                overlay.center_page_px = [center.x, center.y];
            }
        }
        // Route a TEXT overlay's re-render (render_data + rendered image) to the shared doc, the
        // source of truth for text MODEL state, then re-project. Image-effect overlays are not doc
        // nodes (they are local image overlays), so they keep only the local runtime mutation above.
        if !result.is_image_effects
            && let Some(overlay) = self.overlays.get(result.overlay_idx)
            && overlay.kind == TypingOverlayKind::Text
            && overlay.size_px[0] > 0
            && overlay.size_px[1] > 0
            && result.rgba.len() == result.size_px[0] * result.size_px[1] * 4
        {
            let page_idx = overlay.page_idx;
            let uid = overlay.uid.clone();
            let render_data = result.render_data_json.clone();
            let image =
                ColorImage::from_rgba_unmultiplied(result.size_px, result.rgba.as_slice());
            // The edit-render carries the placement fields the panel edited via the top transform
            // sliders (rotation, scale). `set_text_render` writes only pixels + render_data and leaves
            // the doc node's transform untouched, so we must also push the fresh transform in the SAME
            // doc mutation. Otherwise the version bump triggers `maybe_reproject_from_doc_version` →
            // `sync_from_doc`, which reads the STALE `node.transform.rotation`/`scale` back into the
            // runtime, snapping the slider back the frame after the render lands. The autosave path
            // (`request_overlay_placement_save`) cannot cover this: it is suppressed while the render is
            // in flight and would race the reproject even after.
            let transform = overlay.transform_rec();
            let bound = overlay.surface_binding.is_some();
            let extra_centers = result.extra.clone();
            let mut refit_refused = false;
            self.route_to_doc(page_idx, |doc| {
                doc.set_text_render(page_idx, &uid, render_data, image, extra_centers);
                // A re-render NEVER binds or rebinds: a bound text keeps its surface and flat position
                // and is refitted to the new image size, taking the panel's rotation / scale when they
                // differ from the doc's binding (compared there: the live preview already copied them
                // into the runtime binding); an unbound one keeps its plain transform push.
                let refit = bound.then(|| {
                    const EPS: f32 = 1e-5;
                    let stored = doc.node_geometry(page_idx, &uid).and_then(|placed| placed.surface_binding);
                    let rotation = stored.as_ref().filter(|b| (b.rotation - transform.rotation).abs() > EPS).map(|_| transform.rotation);
                    let scale = stored.as_ref().filter(|b| (b.scale - transform.scale).abs() > EPS).map(|_| transform.scale);
                    doc.refit_bound_layer_with(page_idx, &uid, rotation, scale)
                });
                match refit {
                    Some(Ok(_)) => {}
                    Some(Err(ms_models::layer_model::surface::PlacementError::BeyondHorizon { .. })) => {
                        ms_log::runtime_log::log_warn(format!(
                            "[typing] re-rendered text {uid} on page {page_idx} would cross the horizon of its transformation layer at its new size; its previous placement is kept"
                        ));
                        refit_refused = true;
                    }
                    // Not bound to an active transformation layer (any more): the unbound path.
                    Some(Err(ms_models::layer_model::surface::PlacementError::NotBound { .. })) | None => doc.set_transform(page_idx, &uid, transform),
                    Some(Err(err)) => ms_log::runtime_log::log_warn(format!("[typing] re-rendered bound text {uid} on page {page_idx} not refitted: {err}")),
                }
            });
            if refit_refused {
                self.pending_status_error = Some(t!("typing.transform_layer.refit_refused_error").to_string());
            }
        }
        // A vector-transform re-render (settle/reset) just changed the overlay's baked pixels and warp;
        // drop the cached un-warped base so the Phase-3b live preview re-derives it from the fresh state
        // on the next drag (settle ⇒ re-render un-warped; reset ⇒ reuse the fresh un-warped source_rgba).
        if self.transform_mode_kind == TypingTransformModeKind::Vector
            && self.transform_mode_overlay_idx == Some(result.overlay_idx)
        {
            self.vector_transform_base = None;
        }
        self.mark_overlay_pixels_dirty(result.overlay_idx);
        self.edit_render_data_dirty = true;
        true
    }

    pub(super) fn queue_selected_overlay_edit_request(
        &mut self,
        ctx: &egui::Context,
        request: TypingOverlayEditRequest,
    ) {
        match request {
            TypingOverlayEditRequest::ImageTransform {
                target,
                user_scale,
                rotation_deg,
            } => match target {
                TypingEditTarget::Raster { page_idx, uid } => {
                    self.apply_raster_transform_edit(page_idx, &uid, user_scale, rotation_deg);
                }
                TypingEditTarget::Overlay(overlay_idx) => {
                    if self.selected_overlay_idx != Some(overlay_idx) {
                        return;
                    }
                    {
                        let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
                            return;
                        };
                        if overlay.kind != TypingOverlayKind::Image {
                            return;
                        }
                        overlay.user_scale = user_scale.clamp(0.05, 20.0);
                        overlay.angle_deg = normalize_angle_deg(rotation_deg);
                    }
                    self.mark_overlay_geometry_changed(overlay_idx, false);
                    // EDIT (image-overlay scale/rotation from the edit panel): deferred — the panel
                    // emits one of these per widget interaction frame.
                    self.mark_placement_save_dirty();
                }
            },
            TypingOverlayEditRequest::ImageEffects {
                target,
                render_data_json,
                user_scale,
                rotation_deg,
            } => match target {
                TypingEditTarget::Raster { page_idx, uid } => {
                    self.apply_raster_effects_edit(
                        page_idx,
                        &uid,
                        &render_data_json,
                        user_scale,
                        rotation_deg,
                    );
                }
                TypingEditTarget::Overlay(overlay_idx) => {
                    // Re-render пишет в неподтверждённую staging-папку.
                    let Some(text_images_dir) = self.text_images_save_dir.clone() else {
                        self.set_create_error(
                            ctx,
                            t!("typing.render.text_images_dir_missing_image_error"),
                        );
                        return;
                    };
                    if self.selected_overlay_idx != Some(overlay_idx) {
                        return;
                    }
                    let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
                        return;
                    };
                    if overlay.kind != TypingOverlayKind::Image {
                        return;
                    }
                    overlay.user_scale = user_scale.clamp(0.05, 20.0);
                    overlay.angle_deg = normalize_angle_deg(rotation_deg);

                    let edit_request = TypingEditImageEffectsRequest {
                        token: 0,
                        latest_token: Arc::clone(&self.edit_render_latest_token),
                        overlay_idx,
                        file_name: overlay.file_name.clone(),
                        original_file_name: overlay.original_file_name.clone(),
                        text_images_dir,
                        fallback_text_images_dir: self.text_images_fallback_dir.clone(),
                        user_scale: overlay.user_scale,
                        rotation_deg: overlay.angle_deg,
                        render_data_json,
                    };

                    self.start_edit_image_effects_render_job(edit_request);
                }
            },
            TypingOverlayEditRequest::Text {
                overlay_idx,
                render_params,
                render_data_json,
                user_scale,
                rotation_deg,
            } => {
                let render_params = *render_params;
                // Re-render writes to the unsaved staging dir.
                let Some(text_images_dir) = self.text_images_save_dir.clone() else {
                    self.set_create_error(
                        ctx,
                        t!("typing.errors.text_images_dir_missing_overlay"),
                    );
                    return;
                };
                if self.selected_overlay_idx != Some(overlay_idx) {
                    return;
                }
                let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
                    return;
                };
                if overlay.kind != TypingOverlayKind::Text {
                    return;
                }
                overlay.user_scale = user_scale.clamp(0.05, 20.0);
                overlay.angle_deg = normalize_angle_deg(rotation_deg);

                let edit_request = TypingEditOverlayRequest {
                    token: 0,
                    latest_token: Arc::clone(&self.edit_render_latest_token),
                    overlay_idx,
                    file_name: overlay.file_name.clone(),
                    text_images_dir,
                    user_scale: overlay.user_scale,
                    rotation_deg: overlay.angle_deg,
                    render_params,
                    render_data_json,
                    font_provider: Arc::clone(&self.font_provider),
                };

                self.start_edit_overlay_render_job(edit_request);
            }
        }
    }

    /// Updates the tab-side font source used by background render workers. Called
    /// each frame from the canvas hook so a font reload in the panel propagates here.
    pub(crate) fn set_font_provider(&mut self, provider: Arc<dyn FontProvider>) {
        self.font_provider = provider;
    }

    /// Mirrors the top panel's centering-assist toggle + bound-center kind onto the layer each frame so
    /// the re-render dispatch sites and the reconciliation (which run on `TypingTextOverlayLayer`,
    /// without panel access) can request the renderer's mean/median centers and drive the guide frame.
    pub(crate) fn set_centering_assist(
        &mut self,
        enabled: bool,
        kind: CenteringAssistCenterKind,
        show_center: bool,
    ) {
        self.centering_assist_enabled = enabled;
        self.centering_assist_kind = kind;
        self.centering_show_center = show_center;
    }

    pub(super) fn start_edit_overlay_render_job(&mut self, mut request: TypingEditOverlayRequest) {
        request.token = self.next_edit_render_token();
        let preempted = self.edit_render_rx.is_some();
        ms_log::trace_log!(
            cat::SYNC,
            "edit_overlay_render dispatch kind=text token={} overlay_idx={} scale={:.3} rot={:.1} preempted_prev={}",
            request.token,
            request.overlay_idx,
            request.user_scale,
            request.rotation_deg,
            preempted
        );
        let (tx, rx) = mpsc::channel::<Result<Option<TypingEditOverlayResult>, String>>();
        thread::spawn(move || {
            let result = render_and_store_edited_overlay(request);
            // A closed channel means the tab was dropped (tab reset / app closing) while this ran;
            // a failure would then reach nobody, so it is logged here instead of being lost.
            if let Err(std::sync::mpsc::SendError(Err(err))) = tx.send(result) {
                ms_log::runtime_log::log_warn(format!("typing: edited text layer render/store failed after its tab was dropped: {err}"));
            }
        });
        self.edit_render_rx = Some(rx);
    }

    pub(super) fn start_edit_image_effects_render_job(&mut self, mut request: TypingEditImageEffectsRequest) {
        request.token = self.next_edit_render_token();
        let preempted = self.edit_render_rx.is_some();
        ms_log::trace_log!(
            cat::SYNC,
            "edit_overlay_render dispatch kind=image_effects token={} overlay_idx={} scale={:.3} rot={:.1} preempted_prev={}",
            request.token,
            request.overlay_idx,
            request.user_scale,
            request.rotation_deg,
            preempted
        );
        let (tx, rx) = mpsc::channel::<Result<Option<TypingEditOverlayResult>, String>>();
        thread::spawn(move || {
            let result = render_and_store_image_effects_overlay(request);
            // A closed channel means the tab was dropped (tab reset / app closing) while this ran;
            // a failure would then reach nobody, so it is logged here instead of being lost.
            if let Err(std::sync::mpsc::SendError(Err(err))) = tx.send(result) {
                ms_log::runtime_log::log_warn(format!("typing: image layer effects render/store failed after its tab was dropped: {err}"));
            }
        });
        self.edit_render_rx = Some(rx);
    }

    pub(super) fn start_shape_variant_preview_if_available(
        &mut self,
        ctx: &egui::Context,
        overlay_idx: usize,
        origin: Pos2,
    ) {
        let Some(overlay) = self.overlays.get(overlay_idx) else {
            self.shape_variant_preview = None;
            return;
        };
        let Some(render_data_json) = overlay.render_data_json.as_ref() else {
            self.shape_variant_preview = None;
            return;
        };
        let Some(base_params) = text_render_params_from_render_data(render_data_json) else {
            self.shape_variant_preview = None;
            return;
        };
        let overlay_kind = overlay.kind;
        let overlay_size_px = overlay.size_px;
        if !shape_variant_preview_available(overlay_kind) {
            self.shape_variant_preview = None;
            return;
        }

        let variants = build_shape_variant_grid(&base_params);
        let dark_checkerboard = use_dark_shape_variant_checkerboard(base_params.text_color);
        let menu_id = self.next_shape_variant_preview_id();
        let cancel_render = Arc::new(AtomicBool::new(false));
        let worker_cancel_render = Arc::clone(&cancel_render);
        let fonts = Arc::clone(&self.font_provider);
        let (tx, rx) = mpsc::channel::<Result<TypingShapeVariantPreviewResult, String>>();
        thread::spawn(move || {
            if worker_cancel_render.load(Ordering::Relaxed) {
                return;
            }
            let tiles = render_shape_variant_preview_tiles(
                base_params,
                variants,
                &fonts,
                &worker_cancel_render,
            );
            if worker_cancel_render.load(Ordering::Relaxed) {
                return;
            }
            // A closed channel means the menu that asked for this preview was closed; the tiles
            // only feed it. Nobody is left to report to, so the send result is deliberately
            // ignored.
            let _ = tx.send(Ok(TypingShapeVariantPreviewResult { menu_id, tiles }));
        });

        let slot_size = shape_variant_slot_size(overlay_size_px);
        let screen_rect = ctx.content_rect();
        self.shape_variant_preview = Some(TypingShapeVariantPreviewState {
            menu_id,
            overlay_idx,
            origin,
            menu_rect: None,
            place_above: origin.y >= screen_rect.center().y,
            dark_checkerboard,
            slot_size,
            gap_px: TEXT_SHAPE_VARIANT_TILE_GAP_PX,
            padding_px: TEXT_SHAPE_VARIANT_PANEL_PADDING_PX,
            cancel_render,
            rx,
            tiles: None,
        });
    }

    pub(super) fn poll_shape_variant_preview(&mut self, ctx: &egui::Context) {
        if !ctx.any_popup_open() {
            self.shape_variant_preview = None;
            return;
        }
        let Some(state) = self.shape_variant_preview.as_mut() else {
            return;
        };
        let Ok(message) = state.rx.try_recv() else {
            return;
        };
        match message {
            Ok(result) if result.menu_id == state.menu_id => {
                state.tiles = Some(result.tiles);
                ctx.request_repaint();
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "ERROR typing::shape_variant_preview overlay_idx={} err={}",
                    state.overlay_idx, err
                );
                self.shape_variant_preview = None;
            }
        }
    }

    pub(super) fn update_shape_variant_preview_menu_rect(&mut self, overlay_idx: usize, menu_rect: Rect) {
        let Some(state) = self.shape_variant_preview.as_mut() else {
            return;
        };
        if state.overlay_idx == overlay_idx {
            state.menu_rect = Some(menu_rect);
        }
    }

    pub(super) fn draw_shape_variant_preview(&mut self, ctx: &egui::Context) -> Option<TypingShapeVariant> {
        if !ctx.any_popup_open() {
            self.shape_variant_preview = None;
            return None;
        }
        let state = self.shape_variant_preview.as_mut()?;
        if self.selected_overlay_idx != Some(state.overlay_idx) {
            self.shape_variant_preview = None;
            return None;
        }
        let tiles = state.tiles.as_mut()?;
        if tiles.is_empty() {
            return None;
        }

        for tile in tiles.iter_mut().filter(|tile| tile.texture.is_none()) {
            let Some(rgba) = tile.rgba.take() else {
                continue;
            };
            let image = ColorImage::from_rgba_unmultiplied(tile.size_px, rgba.as_slice());
            tile.texture = Some(ctx.load_texture(
                format!(
                    "typing_shape_variant_{}_{}_{}",
                    state.menu_id, tile.variant.row, tile.variant.col
                ),
                image,
                TextureOptions::LINEAR,
            ));
        }

        let panel_size = shape_variant_panel_size(state.slot_size, state.gap_px, state.padding_px);
        let screen_rect = ctx.content_rect();
        let anchor_rect = state
            .menu_rect
            .unwrap_or_else(|| Rect::from_min_size(state.origin, Vec2::ZERO));
        let mut pos =
            shape_variant_panel_pos(anchor_rect, panel_size, screen_rect, state.place_above);
        pos.x = pos.x.clamp(
            screen_rect.left(),
            (screen_rect.right() - panel_size.x).max(screen_rect.left()),
        );
        pos.y = pos.y.clamp(
            screen_rect.top(),
            (screen_rect.bottom() - panel_size.y).max(screen_rect.top()),
        );

        let mut clicked_variant = None;
        egui::Area::new(Id::new(("typing_shape_variant_preview", state.menu_id)))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                ui.set_min_size(panel_size);
                let panel_rect = Rect::from_min_size(ui.min_rect().min, panel_size);
                paint_shape_variant_checkerboard(
                    ui.painter(),
                    panel_rect,
                    8.0,
                    state.dark_checkerboard,
                );

                for tile in tiles.iter() {
                    let Some(texture) = tile.texture.as_ref() else {
                        continue;
                    };
                    let slot_min = Pos2::new(
                        panel_rect.left()
                            + state.padding_px
                            + tile.variant.col as f32 * (state.slot_size.x + state.gap_px),
                        panel_rect.top()
                            + state.padding_px
                            + tile.variant.row as f32 * (state.slot_size.y + state.gap_px),
                    );
                    let slot_rect = Rect::from_min_size(slot_min, state.slot_size);
                    let response = ui.interact(
                        slot_rect,
                        Id::new((
                            "typing_shape_variant_tile",
                            state.menu_id,
                            tile.variant.row,
                            tile.variant.col,
                        )),
                        Sense::click(),
                    );
                    let scale = if response.hovered() { 1.06 } else { 1.0 };
                    let draw_size = fit_size_to_box(tile.size_px, state.slot_size * scale);
                    let draw_rect = Rect::from_center_size(slot_rect.center(), draw_size);
                    ui.painter().image(
                        texture.id(),
                        draw_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    if response.hovered() {
                        ui.painter().rect_stroke(
                            draw_rect.expand(3.0),
                            6.0,
                            Stroke::new(2.0, Color32::WHITE),
                            egui::StrokeKind::Outside,
                        );
                    }
                    if response.clicked() {
                        clicked_variant = Some(tile.variant.clone());
                    }
                }
            });

        clicked_variant
    }

    pub(super) fn apply_shape_variant_to_overlay(&mut self, ctx: &egui::Context, variant: TypingShapeVariant) {
        let Some(overlay_idx) = self.selected_overlay_idx else {
            return;
        };
        let Some(text_images_dir) = self.text_images_save_dir.clone() else {
            self.set_create_error(
                ctx,
                t!("typing.errors.text_images_dir_missing_overlay"),
            );
            return;
        };
        let Some(overlay) = self.overlays.get(overlay_idx) else {
            return;
        };
        if overlay.kind != TypingOverlayKind::Text {
            return;
        }
        let Some(current_render_data) = overlay.render_data_json.as_ref() else {
            return;
        };
        let Some((mut render_params, render_data_json)) =
            build_shape_variant_apply_payload(current_render_data, &variant)
        else {
            return;
        };
        // The shape-variant apply lands in the live overlay runtime, so request the renderer's
        // mean/median centers while centering assist is on — or when this layer already HAS stored
        // centers ("sticky centers"), since those are persisted and an all-`None` result would erase
        // them. `overlay` is the borrow taken above, so the bit is read before any mutation.
        if self.centering_assist_enabled || overlay.has_centering_centers() {
            render_params.extra_info = RenderExtraInfoRequest {
                mean_center: true,
                median_center: true,
            };
        }

        let edit_request = TypingEditOverlayRequest {
            token: 0,
            latest_token: Arc::clone(&self.edit_render_latest_token),
            overlay_idx,
            file_name: overlay.file_name.clone(),
            text_images_dir,
            user_scale: overlay.user_scale,
            rotation_deg: overlay.angle_deg,
            render_params,
            render_data_json,
            font_provider: Arc::clone(&self.font_provider),
        };
        self.shape_variant_preview = None;
        self.start_edit_overlay_render_job(edit_request);
    }
}
