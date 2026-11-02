/*
File: crates/ms-sysprobe/src/ai_models/store_revision.rs

Purpose:
Process-wide revision of the on-disk model store: one counter that moves whenever something
changes which model files exist, so every cached status view knows when to ask again.

Key items:
- `current()`: the revision to remember next to a cached status.
- `bump()`: announces that the store changed.

Notes:
- Lock-free and free of I/O: safe on the GUI thread. A moved revision says only "ask again",
  never what changed, and the store is not re-read here.
*/

use std::sync::atomic::{AtomicU64, Ordering};

/// The revision counter; only ever incremented.
static REVISION: AtomicU64 = AtomicU64::new(0);

/// The current revision. Two equal reads mean no [`bump`] happened between them.
#[must_use]
pub fn current() -> u64 {
    REVISION.load(Ordering::Acquire)
}

/// Moves the revision. Called AFTER the files changed, so a reader that sees the new revision
/// also sees the new files.
pub fn bump() {
    REVISION.fetch_add(1, Ordering::AcqRel);
}

#[cfg(test)]
mod tests {
    use super::{bump, current};

    /// Other tests of this process may bump too, so the assertion is "moved", not "+1".
    #[test]
    fn bump_moves_the_revision() {
        let before = current();
        bump();
        assert!(current() > before);
    }
}
