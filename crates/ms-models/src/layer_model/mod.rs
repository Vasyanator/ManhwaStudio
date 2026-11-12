/*
File: models/layer_model/mod.rs

Purpose:
Home of the unified layer model shared between the PS editor and the typing tab. The goal is one
notion of "layer" for both tabs: a normal raster layer and a text layer are the same node type,
differing only in metadata and in which operations they permit.

Layer kinds:
- Normal (raster): pixels from any source — pasted, cut out of another layer, or rasterized text.
  Can be painted, deformed, cut, merged, transformed, and run through the effects render.
- Text: re-renderable from its text params (render type 1) and editable as text. Can be deformed,
  transformed, and run through the effects render. Cannot be painted / cut / merged without first
  rasterizing, because the next text render would discard those edits.
- Group: a folder of layers (`GroupRec`, referenced by `LayerRec.group_uid`); a PS-editor group may
  mix raster AND text nodes and is orthogonal to a text node's `layer_idx` (the typing tab's
  «Группа текста N» axis).
- Transformation layer (surface): a node with a Z that renders nothing but warps the layers bound
  to it (schema v5, `surface/`).
Per-kind capability gating (paint / clip / merge / text-render) is done by the tabs against
`LayerKind`.

Two render types:
1. Text render — regenerates a text layer's base image from its parameters (Text only).
2. Effects render — applies a post-effects chain over a *preserved* base image; available to any
   non-group layer. This is why every effected layer stores its pre-effects base separately.

Rasterizing a text layer freezes its current render into a normal raster base, drops the text
params (no more render type 1), and keeps the effects chain and deform (render type 2 still works).

The in-memory document is `LayerDoc` (`layer_doc.rs`), the sole writer of text and rasters for both
tabs; `text_info.json` is read-only legacy input. Module map: `MODULE_README.md`.
*/

pub mod compat;
pub mod effects;
pub mod geometry;
// The chapter's one layer undo/redo history (both tabs), held by `LayerDoc`.
pub mod history;
pub mod layer_doc;
pub mod manifest;
pub mod migrate;
pub mod ordering;
pub mod persist;
pub mod saver;
// Transformation layers (schema v5): mapping, binding, materialization, clip and their doc ops.
pub mod surface;
pub mod text_payload;
