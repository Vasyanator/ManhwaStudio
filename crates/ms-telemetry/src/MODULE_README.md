# Module: crates/ms-telemetry/src

## Purpose
The anonymous launch counter. Once per process the root calls `ms_telemetry::start`; a detached
worker then tells `https://telemetry.vasyanator.com/v1/ping` that the program ran: one `install`
per data directory, one `monthly` per UTC month, one `daily` per UTC day, each only while a main
window is open. The body is exactly
`{"event","version","os","arch"}`; nothing identifying is sent or stored. GUI-free, no i18n
(log lines only). Native-only: `lib.rs` is `#![cfg(not(target_arch = "wasm32"))]`.

Level: next to `ms-sysprobe` (deps `ms-config`, `ms-log`, `ms-platform`, `chrono`, `serde`,
`serde_json`, `ureq`). Only consumer: the root (`src/startup/mod.rs::run_main_window`).

## Architecture
```text
startup::run_main_window -> start(TelemetryConfig { .. }) -> SessionGuard (dropped after shell::run)
  first call only -> thread "telemetry": StaticGates::probe -> disabled_by()  (one info line; exit if closed)
       sleep 90 s, then every hour:
         run_check(CheckFiles { user_config, lock: <data_dir>/telemetry.lock }, version, today UTC,
                   UreqTransport, session active && ms_config::telemetry::current)
           -> File::try_lock (busy: skip this check)
           -> ms_config::telemetry::read_state
           -> schedule::due_events (install, monthly, daily)
           -> per event: switch still on? -> POST -> classify -> persist_sent_mark after 204
```

## Files
- `lib.rs` — crate root, re-exports `start`, `SessionGuard`, `TelemetryConfig`, `StaticGates`,
  `DisabledBy`.
- `gates.rs` — the static gates, decided once per process: `PlatformFeature::Telemetry`,
  `--no-telemetry`, repository build (`ms_config::repo_build_root` of the executable), source
  checkout (`ms_config::is_source_checkout(program_dir())`), version grammar, known OS.
- `schedule.rs` — pure `due_events(state, today)` and `sent_mark(event, today)`; stored
  spellings `day_key` / `month_key`.
- `payload.rs` — `Ping` (serde body), `is_valid_version` (the server's grammar mirrored),
  `os_name` / `arch_name`.
- `transport.rs` — `Transport` seam, production `UreqTransport`, `PING_URL`, `classify`.
- `worker.rs` — `start` / `SessionGuard` (once-per-process worker, session flag), the thread
  loop and `run_check` (the tested unit of one check, with its lock).

## Contracts and invariants
- **One worker, sessions.** Only the first `start` of a process spawns the worker; every
  `start` activates the session flag and its `SessionGuard` clears it on drop. Checks and events
  run only while the flag is set, so a process outliving its window (a cached Android process,
  the update window) counts no further day; a re-created Android Activity re-activates the same
  worker.
- **Cross-process lock.** A check holds a non-blocking exclusive `File::try_lock` on
  `<data_dir>/telemetry.lock` from reading the record to the last record write; busy means
  another copy is checking, and the check is skipped. The file is created on first use and never
  deleted; the static gates run before it, so a source checkout never creates it.
- **Gates.** Static gates close the counter for the whole process; the user switch
  (`ms_config::telemetry::current`, `Telemetry.enabled`) is read before every check and before
  every event, so unticking it in Settings › General stops sending at once.
- **Schedule.** Due unless the record equals today's day / month (UTC). A record LATER than
  today (written by a wrong clock, or the clock was set back) is due as well and gets
  overwritten with today: at most one duplicate per clock correction instead of months of
  undercount. An unparsable record counts as never sent.
- **Recording.** An event is recorded only after `204`, one `user_config` update per event. A
  record write that fails after a `204` stops the counter for this process (a resend in the same
  process would count twice); the next process resends it (one extra count, accepted).
- **Failures.** Transport error, `429`, `503` or an unexpected status: the check stops, nothing is
  recorded, the next hourly check retries; no retry inside a check (the server does not
  de-duplicate). `400` / `413` / `415`: a client bug, warned once, the counter stops for this
  process. An unreadable `user_config` skips the check without sending.
- **HTTP.** A fresh ureq agent per ping (the workspace enables ureq cookies; a reused agent
  would replay a server- or CDN-set cookie and link the pings), rustls with bundled roots, 5 s resolve/connect, 10 s overall; only
  `Content-Type: application/json` and ureq's default user agent; proxy from the environment
  (ureq default). Logs carry the event and the status or error, never a body.
- **Lifetime.** The worker is detached and only sleeps between checks: process exit never waits
  for it; a kill mid-check is safe (atomic config write).
- **Tests** never touch the network (scripted `Transport`) nor the real `user_config` (scratch
  documents under a temp dir).

## Editing map
- Which events and when: `schedule.rs` (and its tests).
- A gate: `gates.rs`; the platform answer itself is `ms_platform::PlatformFeature::Telemetry`;
  the repository-build / source-checkout rules are `ms_config::runtime_root`.
- The body or the version grammar (server contract; the server rejects unknown fields):
  `payload.rs`.
- Status meanings, timeouts, endpoint: `transport.rs`.
- Check cadence, failure policy, logging: `worker.rs`.
- The stored keys and the user switch: `ms_config::telemetry` (`crates/ms-config/src/telemetry.rs`);
  the checkbox: `ms-settings-ui` `general_settings_panel.rs`.
