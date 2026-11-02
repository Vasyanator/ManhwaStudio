/*
FILE OVERVIEW: crates/ms-model-store/src/lib.rs
Crate root of the app-managed model download stack. Map: `MODULE_README.md`.

Submodules:
- `jobs`: the process-global model job service (one job at a time, outlives every screen).
- `unload`: the before-delete hook that releases a model from whatever runtime holds it, and the
  registration of the launcher's waifu2x owner.
- `controller`: per-screen status / download / verify / adoption view of the external models.
- `status_view`: the one owner of how a running app-managed model download reads.
- `download_block`: the download / verify block of one bundle.
- `display`: model display names and the byte-size formatter.
- `hf_token_row`: the Hugging Face token controls.
*/

#![warn(clippy::all)]

// The `ms-i18n` UI-string macros (`t!` / `tf!`), mounted crate-wide: the key-validation test
// scans for the bare macro names.
#[macro_use]
extern crate ms_i18n;

pub mod controller;
pub mod display;
pub mod download_block;
pub mod hf_token_row;
pub mod jobs;
pub mod status_view;
#[cfg(not(target_arch = "wasm32"))]
mod unload;

#[cfg(not(target_arch = "wasm32"))]
pub use unload::{Waifu2xBusy, Waifu2xReleaseHook, set_waifu2x_release_hook};

/// Test-only: holds the process-wide locale lock (`ms_config::locale_store::GLOBAL_LOCALE_LOCK`,
/// the one every test that switches the active catalog takes) for the life of the guard, so a
/// test comparing localized strings sees one catalog throughout — whichever one is active.
/// Not reentrant: a test that holds it must not also take a locale-installing helper's guard.
#[cfg(test)]
pub(crate) fn hold_locale_for_test() -> std::sync::MutexGuard<'static, ()> {
    ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Test-only: takes the process-wide locale lock (as [`hold_locale_for_test`]) AND installs the
/// embedded English catalog, for a test whose assertion needs real catalog text. Before any
/// install the active catalog is empty and `tf!` returns the bare key, so such a test must not
/// rely on another test having installed one first.
#[cfg(test)]
pub(crate) fn english_locale_for_test() -> std::sync::MutexGuard<'static, ()> {
    let guard = hold_locale_for_test();
    let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
    ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
    guard
}
