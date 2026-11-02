/*
File: crates/ms-tab-translation/src/panels/ocr_model_download.rs

Purpose:
Compatibility path of the model download block for this crate and `ms-tab-cleaning`. The owners
are `ms_model_store::download_block` and `ms_model_store::display`; nothing lives here.
*/

pub use ms_model_store::display::external_model_display_name;
pub use ms_model_store::download_block::*;
