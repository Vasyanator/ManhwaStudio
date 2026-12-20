/*
File: src/launcher/new_project/intake_decode.rs

Purpose:
The New Project window's intake admission: ONE memory budget shared by every source-image
decode of the process (imports, downloads, Reline output), and the localized refusal when an
image does not fit. The decode is owned by `ms_page_ops::page_decode` (`open_intake_image` /
`decode_intake_image` / `decode_intake_reader`, no page limits); the budget rule by
`ms_memory::decode_budget`; the page-size gate of this window is the save into a project.

Key items:
- `admit_reserved()`: the admission every intake site passes to the decoder; reserves the
  image's import peak bytes for the duration of the decode (`IntakeReservation`, released on
  drop), so concurrent decodes (quick download decodes pages in parallel) share one budget.
- `intake_memory_budget()`: the budget the next decode sees (the rule over the current probe,
  minus every reservation still held); also what the window's clipboard paste is given.
- `exceeds_memory_message()`: the localized refusal of an `IntakeDecodeError::ExceedsMemory`.

Notes:
Reservations cover the decode only. A decoded image the window keeps is visible to the next
probe as used memory, so it shrinks later budgets through the probe instead. Worker-thread only:
the probe reads `/proc/meminfo` or makes one OS call.
*/

use std::sync::atomic::{AtomicU64, Ordering};

use ms_page_ops::page_decode::{IntakeDecodeError, IntakeSize};

/// Bytes reserved by intake decodes in flight, process-wide.
static RESERVED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Bytes per "MB" of the user-facing message (MiB).
const BYTES_PER_MB: u64 = 1 << 20;

/// A share of the intake budget held by one decode in flight; released on drop.
#[derive(Debug)]
pub(crate) struct IntakeReservation {
    /// The counter the bytes were added to.
    counter: &'static AtomicU64,
    /// Bytes this reservation added.
    bytes: u64,
}

impl Drop for IntakeReservation {
    fn drop(&mut self) {
        // Only this guard added `bytes` and it subtracts them once, so the counter cannot underflow.
        self.counter.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Atomically adds `needed_bytes` to `counter` when the total stays within `total_budget_bytes`.
///
/// # Errors
/// The budget still free (`total_budget_bytes` minus what `counter` holds) when the image does
/// not fit; nothing is reserved then.
fn try_reserve(counter: &'static AtomicU64, needed_bytes: u64, total_budget_bytes: u64) -> Result<IntakeReservation, u64> {
    let mut reserved = counter.load(Ordering::Acquire);
    loop {
        let free = total_budget_bytes.saturating_sub(reserved);
        if needed_bytes > free {
            return Err(free);
        }
        // `needed_bytes <= free <= total - reserved`, so the sum cannot overflow.
        match counter.compare_exchange_weak(reserved, reserved + needed_bytes, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(IntakeReservation { counter, bytes: needed_bytes }),
            Err(current) => reserved = current,
        }
    }
}

/// The admission of every intake decode of this window: reserves `size.needed_bytes` of the
/// shared budget (`ms_memory::decode_budget::current_decode_budget`, the rule over the current
/// probe) for as long as the returned guard lives; the decoder holds it across the decode.
///
/// # Errors
/// [`IntakeDecodeError::ExceedsMemory`] carrying the budget still free when the image does not fit.
pub(crate) fn admit_reserved(size: IntakeSize) -> Result<IntakeReservation, IntakeDecodeError> {
    try_reserve(&RESERVED_BYTES, size.needed_bytes, ms_memory::decode_budget::current_decode_budget()).map_err(|free| size.exceeds(free))
}

/// The intake budget the next decode would see: the rule over the current probe minus every
/// reservation still held. Given to the window's clipboard paste, whose decode is budgeted but
/// not reserved.
#[must_use]
pub(crate) fn intake_memory_budget() -> u64 {
    ms_memory::decode_budget::current_decode_budget().saturating_sub(RESERVED_BYTES.load(Ordering::Acquire))
}

/// The localized refusal of an image too large for the memory the import may use, or `None` when
/// `err` is another failure. `name` is the file name or URL shown to the user. Also logs the
/// refusal.
#[must_use]
pub(crate) fn exceeds_memory_message(err: &IntakeDecodeError, name: &str) -> Option<String> {
    match err {
        IntakeDecodeError::ExceedsMemory { width, height, needed_bytes, budget_bytes } => {
            ms_log::runtime_log::log_warn(format!("[new-project] source image '{name}' refused: {err}"));
            Some(
                tf!(
                    "launcher.new_project.open.image_exceeds_memory_error",
                    name = name,
                    width = width,
                    height = height,
                    need_mb = needed_bytes.div_ceil(BYTES_PER_MB),
                    avail_mb = budget_bytes / BYTES_PER_MB
                )
                .to_string(),
            )
        }
        IntakeDecodeError::Io(_) | IntakeDecodeError::Image(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_share_one_budget_and_release_on_drop() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let first = try_reserve(&COUNTER, 600, 1_000).unwrap_or_else(|free| panic!("first fits, free {free}"));
        assert_eq!(try_reserve(&COUNTER, 500, 1_000).map(|_| ()), Err(400), "the second sees only what the first left");
        let second = try_reserve(&COUNTER, 400, 1_000).unwrap_or_else(|free| panic!("exact fit, free {free}"));
        assert_eq!(COUNTER.load(Ordering::Acquire), 1_000);
        drop(first);
        drop(second);
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
        assert!(try_reserve(&COUNTER, 1_000, 1_000).is_ok());
        assert_eq!(COUNTER.load(Ordering::Acquire), 0, "a guard dropped at once releases at once");
    }

    #[test]
    fn concurrent_reservations_never_exceed_the_budget() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let admitted = std::thread::scope(|scope| {
            let handles = (0..8).map(|_| scope.spawn(|| try_reserve(&COUNTER, 300, 1_000).ok())).collect::<Vec<_>>();
            handles.into_iter().map(|handle| handle.join().unwrap_or_else(|_| panic!("reserve thread panicked"))).collect::<Vec<_>>()
        });
        assert_eq!(admitted.iter().filter(|guard| guard.is_some()).count(), 3);
        drop(admitted);
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn only_the_memory_refusal_has_a_message() {
        let err = IntakeSize { width: 1_000, height: 200_000, needed_bytes: 800_000_000 }.exceeds(100 * BYTES_PER_MB);
        // Unit tests run without a loaded catalog, so only the presence of the message is checked.
        assert!(exceeds_memory_message(&err, "big.png").is_some_and(|message| !message.is_empty()));
        let other = IntakeDecodeError::Io(std::io::Error::other("probe"));
        assert!(exceeds_memory_message(&other, "x.png").is_none());
    }
}
