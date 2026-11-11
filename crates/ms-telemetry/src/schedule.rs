/*
File: crates/ms-telemetry/src/schedule.rs

Purpose:
The pure rule of WHICH events are due: given the counted-event record
(`ms_config::telemetry::TelemetryState`) and today's UTC date, the events to send now, in the
order install, monthly, daily; and the record mark of each counted event.

Key items:
- Event          : install / monthly / daily, with its wire name
- due_events()   : the rule (see its comment for the clock-going-backwards case)
- sent_mark()    : the `ms_config::telemetry::SentMark` recording one counted event
- day_key() / month_key() : the stored spellings `"YYYY-MM-DD"` / `"YYYY-MM"`

Notes:
Pure; no clock, no I/O, no logging: the worker passes today's UTC date in.
*/

use chrono::{Datelike, NaiveDate};
use ms_config::telemetry::{SentMark, TelemetryState};

/// One countable event. The declaration order is the send order of [`due_events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Once per data directory (a copy of the program, or a user on macOS / Android).
    Install,
    /// Once per UTC calendar month the program ran.
    Monthly,
    /// Once per UTC calendar day the program ran.
    Daily,
}

impl Event {
    /// The server's name of the event (`event` field of the ping).
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Event::Install => "install",
            Event::Monthly => "monthly",
            Event::Daily => "daily",
        }
    }
}

/// The events due on `today` (UTC) for the record `state`, in send order: install, monthly,
/// daily.
///
/// - `install` is due while `install_sent` is false.
/// - `monthly` is due unless the recorded month EQUALS today's month; `daily` likewise with the
///   day. So it is due when nothing is recorded, the record is unreadable, or the record is
///   earlier than today.
/// - A record LATER than today is due too: the clock was wrong when it was written, or has been
///   set back since. Trusting it would suppress the event until the calendar caught up (months,
///   if a wrong clock ran far ahead); sending costs at most one duplicate per clock correction,
///   and the new count overwrites the record with today.
/// - An unparsable record counts as "never sent" (one extra count beats never counting again).
#[must_use]
pub fn due_events(state: &TelemetryState, today: NaiveDate) -> Vec<Event> {
    let mut due = Vec::with_capacity(3);
    if !state.install_sent {
        due.push(Event::Install);
    }
    let this_month = (today.year(), today.month());
    if state.last_monthly.as_deref().and_then(parse_month) != Some(this_month) {
        due.push(Event::Monthly);
    }
    if state.last_daily.as_deref().and_then(parse_day) != Some(today) {
        due.push(Event::Daily);
    }
    due
}

/// The record mark of `event` counted on `today` (UTC).
#[must_use]
pub fn sent_mark(event: Event, today: NaiveDate) -> SentMark {
    match event {
        Event::Install => SentMark::Install,
        Event::Monthly => SentMark::Monthly(month_key(today)),
        Event::Daily => SentMark::Daily(day_key(today)),
    }
}

/// The stored spelling of a day: `"YYYY-MM-DD"`.
#[must_use]
pub fn day_key(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

/// The stored spelling of a day's month: `"YYYY-MM"`.
#[must_use]
pub fn month_key(day: NaiveDate) -> String {
    day.format("%Y-%m").to_string()
}

/// Parses a stored `"YYYY-MM-DD"`; `None` when it is anything else.
fn parse_day(text: &str) -> Option<NaiveDate> {
    // `parse_from_str` accepts unpadded numbers; requiring the exact length keeps the stored
    // spelling canonical.
    if text.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

/// Parses a stored `"YYYY-MM"` into `(year, month)`; `None` when it is anything else.
fn parse_month(text: &str) -> Option<(i32, u32)> {
    if text.len() != 7 {
        return None;
    }
    // Validated as a real calendar month through its first day.
    let first = NaiveDate::parse_from_str(&format!("{text}-01"), "%Y-%m-%d").ok()?;
    Some((first.year(), first.month()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No event due (typed, so a failing assertion prints the due list).
    const NOTHING: [Event; 0] = [];

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap_or(NaiveDate::MIN)
    }

    fn state(install_sent: bool, daily: Option<&str>, monthly: Option<&str>) -> TelemetryState {
        TelemetryState { install_sent, last_daily: daily.map(str::to_owned), last_monthly: monthly.map(str::to_owned) }
    }

    #[test]
    fn first_run_sends_all_three_in_order() {
        assert_eq!(due_events(&TelemetryState::default(), date(2026, 11, 10)), vec![Event::Install, Event::Monthly, Event::Daily]);
    }

    #[test]
    fn same_day_sends_nothing() {
        assert_eq!(due_events(&state(true, Some("2026-11-10"), Some("2026-11")), date(2026, 11, 10)), NOTHING);
    }

    #[test]
    fn new_day_of_the_same_month_sends_daily() {
        assert_eq!(due_events(&state(true, Some("2026-11-09"), Some("2026-11")), date(2026, 11, 10)), vec![Event::Daily]);
    }

    #[test]
    fn new_month_sends_monthly_and_daily() {
        assert_eq!(due_events(&state(true, Some("2026-11-30"), Some("2026-11")), date(2026, 12, 1)), vec![Event::Monthly, Event::Daily]);
        // Across a year boundary.
        assert_eq!(due_events(&state(true, Some("2026-12-31"), Some("2026-12")), date(2027, 1, 1)), vec![Event::Monthly, Event::Daily]);
    }

    #[test]
    fn install_is_sent_once() {
        assert!(!due_events(&state(true, None, None), date(2026, 11, 10)).contains(&Event::Install));
        assert_eq!(due_events(&state(false, Some("2026-11-10"), Some("2026-11")), date(2026, 11, 10)), vec![Event::Install]);
    }

    #[test]
    fn a_record_later_than_today_is_due() {
        // The record was written with a wrong clock (or the clock was set back): both are sent
        // again and the new count overwrites the future record with today.
        assert_eq!(due_events(&state(true, Some("2027-03-01"), Some("2027-03")), date(2026, 11, 10)), vec![Event::Monthly, Event::Daily]);
        // Only the day is in the future.
        assert_eq!(due_events(&state(true, Some("2026-11-11"), Some("2026-11")), date(2026, 11, 10)), vec![Event::Daily]);
    }

    #[test]
    fn an_unreadable_record_counts_as_never_sent() {
        for bad in ["", "2026-11", "2026-1-10", "2026-13-01", "2026-02-30", "yesterday", "2026/11/10"] {
            assert!(due_events(&state(true, Some(bad), Some("2026-11")), date(2026, 11, 10)).contains(&Event::Daily), "{bad}");
        }
        for bad in ["", "2026-1", "2026-13", "2026-11-10", "2026/11"] {
            assert!(due_events(&state(true, Some("2026-11-10"), Some(bad)), date(2026, 11, 10)).contains(&Event::Monthly), "{bad}");
        }
    }

    #[test]
    fn marks_and_keys_round_trip_through_the_rule() {
        let today = date(2026, 3, 7);
        assert_eq!(day_key(today), "2026-03-07");
        assert_eq!(month_key(today), "2026-03");
        assert_eq!(sent_mark(Event::Install, today), SentMark::Install);
        assert_eq!(sent_mark(Event::Daily, today), SentMark::Daily("2026-03-07".into()));
        assert_eq!(sent_mark(Event::Monthly, today), SentMark::Monthly("2026-03".into()));
        // What the worker records makes the event not due again the same day.
        assert_eq!(due_events(&state(true, Some(&day_key(today)), Some(&month_key(today))), today), NOTHING);
        assert_eq!(Event::Install.wire_name(), "install");
        assert_eq!(Event::Monthly.wire_name(), "monthly");
        assert_eq!(Event::Daily.wire_name(), "daily");
    }
}
