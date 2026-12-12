/*
File: src/shell/text_selection.rs

Purpose:
Keeps the localized labels of the touch text-selection action bar (Cut / Copy / Paste /
Select all, drawn by the egui fork's `TextEdit` on Android) stored in the main window's
`egui::Context`. egui has no localization, so the fork reads the labels the application put into
the context's temporary data (`egui::text_selection::touch::TouchSelectionLabels`) and falls back
to English until then.

Key items:
- `TextSelectionLabelSync`: the shell-owned sync; `sync(ctx)` runs at the start of every `ui`.
- `current_labels()`: the four labels of the active UI catalog (`shell.text_selection.*`).

Notes:
- There is no UI-language change signal: Settings › General live-installs a new catalog
  (`ms_config::locale_store::install_ui_locale`) and nothing is notified. So the sync compares the
  four catalog lookups with the labels it stored last, every frame, and stores only on a change.
  The lookups are wait-free and allocation-free (`t!` returns `&'static str`), so the per-frame
  cost is four hash lookups and four string comparisons; the bar itself appears only after a
  selection gesture, so a one-frame lag after a switch is invisible.
- The context's temporary data survives every screen switch (the shell never resets egui
  `Memory`), and every secondary window shares the one `Context`, so one store covers the window
  for its whole life. Harmless on desktop: storing is valid everywhere, only Android draws the bar.
*/

use egui::text_selection::touch::TouchSelectionLabels;

/// The bar labels as catalog lookups: `[cut, copy, paste, select_all]`.
type LabelSet = [&'static str; 4];

/// The four labels of the active UI catalog, in `LabelSet` order. Allocation-free.
fn current_labels() -> LabelSet {
    [
        t!("shell.text_selection.cut_button"),
        t!("shell.text_selection.copy_button"),
        t!("shell.text_selection.paste_button"),
        t!("shell.text_selection.select_all_button"),
    ]
}

/// Stores the localized touch-selection bar labels into the window's context whenever the
/// active UI catalog yields different labels than the ones stored last (and on the first call).
#[derive(Debug, Default)]
pub(super) struct TextSelectionLabelSync {
    /// The labels stored last; `None` before the first store.
    stored: Option<LabelSet>,
}

impl TextSelectionLabelSync {
    /// Stores the labels of the active UI catalog into `ctx` if they changed since the last store.
    /// Cheap enough for every frame (see the file header).
    pub(super) fn sync(&mut self, ctx: &egui::Context) {
        self.sync_with(ctx, current_labels());
    }

    /// [`Self::sync`] with the labels given, so the change rule is testable without switching the
    /// process-global locale.
    fn sync_with(&mut self, ctx: &egui::Context, labels: LabelSet) {
        if self.stored == Some(labels) {
            return;
        }
        let [cut, copy, paste, select_all] = labels;
        TouchSelectionLabels { cut: cut.to_owned(), copy: copy.to_owned(), paste: paste.to_owned(), select_all: select_all.to_owned() }.store(ctx);
        self.stored = Some(labels);
    }
}

#[cfg(test)]
mod tests {
    use super::{LabelSet, TextSelectionLabelSync};
    use egui::text_selection::touch::TouchSelectionLabels;

    const RU: LabelSet = ["Вырезать", "Копировать", "Вставить", "Выделить всё"];
    const EN: LabelSet = ["Cut", "Copy", "Paste", "Select all"];

    fn labels(set: LabelSet) -> TouchSelectionLabels {
        TouchSelectionLabels { cut: set[0].to_owned(), copy: set[1].to_owned(), paste: set[2].to_owned(), select_all: set[3].to_owned() }
    }

    #[test]
    fn the_first_sync_stores_the_labels_in_set_order() {
        let ctx = egui::Context::default();
        let mut sync = TextSelectionLabelSync::default();
        sync.sync_with(&ctx, RU);
        assert_eq!(TouchSelectionLabels::load(&ctx), labels(RU));
    }

    #[test]
    fn unchanged_labels_are_not_stored_again_and_a_change_is() {
        let ctx = egui::Context::default();
        let mut sync = TextSelectionLabelSync::default();
        sync.sync_with(&ctx, RU);
        // A foreign value in the context proves whether the next call wrote.
        labels(EN).store(&ctx);
        sync.sync_with(&ctx, RU);
        assert_eq!(TouchSelectionLabels::load(&ctx), labels(EN), "same labels: no store");
        sync.sync_with(&ctx, EN);
        sync.sync_with(&ctx, RU);
        assert_eq!(TouchSelectionLabels::load(&ctx), labels(RU), "changed labels: stored");
    }

    #[test]
    fn the_english_catalog_has_all_four_labels() {
        // The active catalog is process-global: hold the lock the locale-switching tests take.
        let _guard = crate::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(err) = ms_i18n::set_locale(&ms_i18n::LocaleTag::english()) {
            panic!("the embedded English catalog must load: {err}");
        }
        for label in super::current_labels() {
            assert!(!label.starts_with("shell.text_selection."), "missing catalog key: {label}");
        }
    }
}
