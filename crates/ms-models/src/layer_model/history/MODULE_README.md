# Module: crates/ms-models/src/layer_model/history

## Purpose
The chapter's ONE undo/redo history of layer edits, shared by every tab that edits the layer
document (the PS editor and the typing tab). It is held by `LayerDoc` (field `history`), so it is
per chapter and survives page switches; every op names its page.

## Architecture
- Engine: `ms_actions::ActionHistory<LayerEditOp>`, `LAYER_UNDO_LIMIT` steps and the memory
  profile's undo byte budget (`MemoryBudget::ps_editor_undo_bytes`, default profile).
- Recording is observer style: a tab mutates the doc live (it always did), then calls
  `LayerDoc::record_edit(op)` with the op's `before` / `after` populated. Recording clears redo.
- `LayerDoc::undo` / `redo(layers_dir, fallback_dir)` apply the inverse / the original to the DOC,
  then persist the page through the doc's own saver funnels (`PagePersist`), and return an
  `UndoOutcome` for the caller's refresh. Tabs never apply an op to their runtime: they re-project
  the page when its `page_revision` moves, exactly as after any other doc edit.
- `ActionHistory` exposes no peek of the op and drops an op whose apply failed. Hence: `apply`
  leaves an `AppliedStep` on the doc (`history_step`) that the driver takes; an entry whose target
  left the page (`TargetGone`) is skipped and the walk continues (counted in `UndoOutcome::skipped`);
  so is a refused transformation-layer step (`Surface`, e.g. a restored surface shape that a bound
  layer, grown since by an unrecorded re-render, no longer fits): the doc is unchanged, only that
  entry is dropped (logged), the page's stack is kept. Any other failure prunes every entry of that
  page (its stack no longer matches the doc) and returns the error.

## Files and submodules
- `mod.rs` — the vocabulary (`LayerEditOp` incl. the surface ops, `NodeGeometry`, `GroupMetaValue`, `ZSlot`,
  `LifecycleDir`, `LayerEditKind`, `LayerEditError`, `PagePersist`, `UndoOutcome`) and the
  `impl LayerDoc` driver (`record_edit`, `undo`, `redo`, `can_undo`, `can_redo`, `peek_*_kind`,
  `history_clock`, `peek_*_seq`, the page persistence of a step); `HistoryEntry`, the engine's
  element (an op plus its record stamp).
- `apply.rs` — `ReversibleAction for LayerEditOp`: one apply body per variant, inverse, label,
  weight; the `RasterPixels` pixel core.
- `tests.rs` — per-variant round trips, driver behaviour, persistence against a temp directory.
- The single-bump doc primitives the ops and the recording sites use live in `../layer_doc.rs`:
  `node_geometry`, `set_node_geometry`, `node_snapshot`, `z_order_snapshot`, `restore_z_order`,
  `make_room_at_z`.

## Contracts and invariants
- Ops mutate the doc only; every successful apply bumps the op's page revision exactly once and
  no other page's. A refused apply changes nothing (sole exception: a corrupt pixel payload, see
  `LayerEditError::Raster`).
- Validity rests on a linear history: an undo meets the doc in the state the op left it. A tab must
  therefore record EVERY edit of a kind it records (an unrecorded delete turns older entries of that
  node into skipped `TargetGone` entries; an unrecorded add is tolerated by `ZOrder`, which re-ranks
  an unlisted node above the listed ones) and must not undo while it holds a runtime edit of the
  page in flight (the undo gate is the tab's).
- `NodeGeometry` is ONE placement value (transform + deform + transformation-layer binding, a
  single gesture). It is `#[non_exhaustive]`: built outside this crate only via `NodeGeometry::new`
  (an UNBOUND value) + `with_surface_binding`, or `node_geometry`. Writing it (`set_node_geometry`,
  the `Geometry` apply) sets all three verbatim, so undo restores a binding together with its
  materialized geometry. A new placement of a layer that may be bound goes through
  `LayerDoc::set_layer_placement` (which records nothing; the tab records the `Geometry` op).
- Transformation layers have their own ops, built and returned by the doc's surface edits
  (`surface/`): `SurfaceLifecycle` (keeps the node and the bound layers' placements, so the undo of
  a deletion rebinds them), `SurfaceGeometry` (grid / source / display; carries the bound layers' placements of both sides,
  applying one restores them re-materialized for the current size, the recorded geometry when that
  fails) and
  `SurfaceParams`. Their kinds read as `AddLayer` / `DeleteLayer` / `Geometry`, and
  `SurfaceParams` (`Visibility` when the eye changed). `NodeLifecycle` refuses a surface node
  (`KindMismatch`), and so does `MaskClip`. A refused surface step is `LayerEditError::Surface`.
- `ZOrder` carries exact per-node Z (`ZSlot`), never just an order, so an undone reorder gives every
  node back the Z it had.
- `NodeLifecycle` keeps the full node (`Arc<LayerNode>`, pixels included; weighed by its pixel
  bytes). A re-add marks it `pixels_dirty` and bumps its generation; it is refused (`Conflict`) when
  the uid is on the page. When its recorded Z is taken (an unrecorded add since: `add_node` puts a
  new node on the top Z a deleted top node left free) the occupant and every node above it move one
  step up (`make_room_at_z`), in the same single bump.
- `RasterPixels` is a delta over the raster's premultiplied BASE bytes; the display image is kept
  equal to the base and a leftover effects chain is dropped (a pixel-edited raster has none).
- Not in the history: clean-overlay (Клин) strokes (`CleanOverlaysModel`'s own history), text
  content / parameter edits, panel-only state (group collapse).
- Labels are stable ids (`LayerEditKind::label_id`), never UI text; tabs localize the kind.
- Every entry carries `seq`, the history clock value assigned at record time (`history_clock`,
  only increases; kept across undo / redo), read through `ActionHistory::peek_undo` / `peek_redo`.
  A tab ordering its own steps kept elsewhere against this history (the PS editor's stamped `Клин`
  strokes) compares stamps: an entry whose seq is above a step's clock value was recorded after it.
- Persistence of a step (`PagePersist`): a text node's field -> text-only save; a raster's field,
  pixels or group meta -> whole-page save; a raster delete -> whole-page save dropping it; a Z
  reorder or a re-add -> whole-page save, then the page's band order from the doc with the text pin
  flags mirrored (a page save alone keeps an existing raster's on-disk Z and puts a new one on top);
  a surface geometry / params step -> whole-page save; a surface add / delete -> whole-page save then
  band order. Every save of a page with surface state also carries its `SurfacesEdit`.

## Editing map
- New undoable edit: a variant in `mod.rs` (`page`, `kind`, a `LayerEditKind` + id), its apply,
  inverse and weight in `apply.rs`, its `PagePersist`, a round-trip test in `tests.rs`.
- How a step is saved: `PagePersist` + `LayerDoc::persist_history_step` (`mod.rs`).
- Undo budget or limit: `new_layer_history` (`mod.rs`).
