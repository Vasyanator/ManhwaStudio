/*
File: clipboard/unavailable.rs

Purpose:
Clipboard backend of targets without a system clipboard reader in this build: every read on
wasm32, and the file-list / HTML reads on Android (its text and image reads are `android.rs`).

Notes:
The reason follows the capability table: a feature the platform has (Android text) reports
`BridgeMissing` (this build lacks the bridge), any other `NotOnThisPlatform`.
*/

use std::path::PathBuf;

use super::ClipboardError;
#[cfg(target_arch = "wasm32")]
use super::ClipboardRgba;
use crate::{PlatformFeature, Unavailable, UnavailableReason};

// Android's text read is `android.rs`; only wasm has no text reader at all.
#[cfg(target_arch = "wasm32")]
pub(super) fn read_text() -> Result<Option<String>, ClipboardError> {
    Err(unavailable(PlatformFeature::ClipboardText))
}

// Android's image read is `android.rs`.
#[cfg(target_arch = "wasm32")]
pub(super) fn read_image() -> Result<ClipboardRgba, ClipboardError> {
    Err(unavailable(PlatformFeature::ClipboardImage))
}

pub(super) fn read_file_list() -> Result<Vec<PathBuf>, ClipboardError> {
    Err(unavailable(PlatformFeature::ClipboardRichFormats))
}

pub(super) fn read_html() -> Result<Option<String>, ClipboardError> {
    Err(unavailable(PlatformFeature::ClipboardRichFormats))
}

fn unavailable(feature: PlatformFeature) -> ClipboardError {
    let reason = if feature.is_available() { UnavailableReason::BridgeMissing } else { UnavailableReason::NotOnThisPlatform };
    Unavailable::new(feature, reason).into()
}
