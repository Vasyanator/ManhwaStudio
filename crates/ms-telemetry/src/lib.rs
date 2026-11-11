/*
File: crates/ms-telemetry/src/lib.rs

Purpose:
Crate root of `ms-telemetry`, the anonymous launch counter. The root calls [`start`] when a
main window opens and holds the returned `SessionGuard` until it closes. The first call of the
process starts ONE detached worker thread; it decides the static gates, logs the decision once
and, when nothing forbids it, checks 90 s after start and then every hour while a session is
active, under a cross-process lock file: it reads
the live user switch and the counted-event record (`ms_config::telemetry`), computes the due
events (install, monthly, daily; UTC) and POSTs each one to the counting server, recording it
right after the server answered `204`.

Main responsibilities:
- `gates`: the static gates (platform, `--no-telemetry`, repository build, source checkout,
  version grammar, known OS) and the one log line naming the gate that disabled the counter.
- `schedule`: the pure due-event rule over the stored state and today's UTC date.
- `payload`: the ping body, the OS / architecture names and the version grammar the server
  enforces.
- `transport`: the HTTP seam (`Transport`, production `UreqTransport`) and the mapping of the
  server's status to what the worker does next.
- `worker`: one check (`run_check`) and the thread loop around it.

Contract:
- GUI-free, no i18n, no user-visible text. Never blocks the caller: `start` only spawns.
- Native-only: the whole crate is compiled out on wasm (no worker and no process to count).
- Nothing identifying is sent or stored: the body is exactly event, version, OS, architecture.
*/

#![cfg(not(target_arch = "wasm32"))]
#![warn(clippy::all)]
#![warn(clippy::pedantic)]
// Items are named after their module's subject (`schedule::ScheduleDate`...); the prefix is the
// reading aid, not a stutter.
#![allow(clippy::module_name_repetitions)]

pub mod gates;
pub mod payload;
pub mod schedule;
pub mod transport;
pub mod worker;

pub use gates::{DisabledBy, StaticGates};
pub use worker::{SessionGuard, TelemetryConfig, start};
