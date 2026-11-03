/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/mod.rs

Purpose:
The descriptors of the reference-edit engine, one file per model: everything a model is,
expressed as an `EngineDescriptor` static over its catalog functions, config vocabulary and
locale keys. The engine reads nothing else about a model.

Submodules:
- `flux3.rs`: FLUX.3 klein.
- `fibo2.rs`: Fibo 2.0 Edit Turbo.
- `qwen_image21.rs`: Qwen Image 2.1 Turbo.
- `edit_formats.rs`: the weight-format tables and captions those two share (one config vocabulary).
- `test_edit_models.rs` (`cfg(test)`): what must hold for those two descriptors.
- `test_minimal.rs` (`cfg(test)`): a descriptor with no optional capability, which keeps every
  `None` / `false` path of the engine compiled and tested.
*/

use super::*;

mod edit_formats;
mod fibo2;
mod flux3;
mod qwen_image21;
pub(in crate::tools::ai_editor::engines) use fibo2::FIBO2_EDIT;
pub(in crate::tools::ai_editor::engines) use flux3::FLUX3;
pub(in crate::tools::ai_editor::engines) use qwen_image21::QWEN_IMAGE21;

#[cfg(test)]
mod test_edit_models;
#[cfg(test)]
mod test_minimal;
