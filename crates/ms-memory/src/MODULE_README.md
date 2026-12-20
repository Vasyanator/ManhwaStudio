# Module: crates/ms-memory/src

## Purpose
The image-cache memory POLICY of the application, and only the policy: which profile the
user picked, how much of the machine is actually free, how much pressure that means, and
which cached resources should be dropped first. It never owns a pixel, a
`egui::TextureHandle`, or any tab state — cache owners keep their storage and ask this
crate what to evict.

Mostly one file (`lib.rs`) plus the `decode_budget` module. `src/lib.rs` mounts it with
`pub use ms_memory as memory_manager;`, so application call sites keep writing
`crate::memory_manager::…`.

## Architecture
Three layers, all pure except the middle one:

1. Profile — `MemoryProfile` (persisted in `user_config.json`) and `MemoryManager`, a small
   `RwLock`-backed handle so the profile can be hot-applied from the settings UI while
   workers read it.
2. Probe — `current_memory_availability()` reads what the OS reports as total and free
   physical memory (`/proc/meminfo` on Linux and Android, `GlobalMemoryStatusEx` on
   Windows, `sysctlbyname` + mach `host_statistics64` on macOS, `None` elsewhere). It never
   spawns a process, so it is safe for the 1 s pressure poll and probe workers alike. This is the crate's only side
   effect and its only failure mode (logged). It is the workspace's one RAM-total/available
   owner: a new consumer (e.g. the launcher's system report) calls it rather than probing
   memory itself.
3. Policy — `classify_memory_pressure()` turns availability + profile into a
   `MemoryPressure`, `MemoryBudget` derives per-profile limits, and
   `select_eviction_candidates()` orders `CacheResourceInfo` entries into a
   `CacheEvictionReport`. All pure functions with unit tests. `CacheEvictionReport::append`
  is the one place per-owner reports are summed (saturating byte total, resources in order).

## Files and submodules
- `decode_budget.rs`: the one owner of the memory budget of an unbounded source-image decode
  (`decode_budget_from_available` / `current_decode_budget`: available memory minus the larger
  of a quarter and 1 GiB, never below `DECODE_BUDGET_FLOOR_BYTES` = the page decoder's 1.6 GB),
  the bytes an import is counted as holding (`image_import_peak_bytes`: native + 2 x RGBA8) and
  the codec headroom once admitted (`decoder_max_alloc`). Pure numbers; consumers are
  `ms_page_ops::page_decode` (intake decoder), the launcher's New Project intake and
  `ms_sysprobe::paste_image`'s budgeted entry. Sharing the budget between concurrent decodes is
  the consumer's job.
- `lib.rs`: everything else above. Edit the profile enum for a new user-facing profile, the
  probe for a new OS, the thresholds for a new pressure rule, and the selector for a new
  eviction ordering.

## Contracts and invariants
- Position in the dependency order: this crate sits BELOW `config` — `crates/ms-config`
  imports `MemoryProfile` from it. It must never grow a dependency in the other direction.
- The probe returns `Option`: "the OS did not tell us" is a distinct answer from "there is
  no memory free", and callers must treat `None` as unknown, not as pressure.
- Eviction selection only ever proposes RECONSTRUCTABLE resources (`CacheReloadCost`), and
  never a page inside the pinned window (`pinned_page_window`). A cache owner is free to
  ignore the report, but must not evict something the report did not name.
- `MemoryProfile` is serialized into `user_config.json`, so its serde representation is a
  persisted format: renaming a variant breaks existing user configs.
- Crate boundary: dependencies are `ms-log`, `ms-i18n`, `serde`, `windows-sys` on Windows
  (the probe's two features) and `libc` on macOS (the probe's sysctl / mach calls). No egui, no image crate, no application layers — that is what keeps it a leaf that type-checks in parallel
  with the binary.

## Editing map
- To add or rename a memory profile, see `MemoryProfile` (and remember it is persisted).
- To support a new OS memory probe, see `current_memory_availability`.
- To change when the app considers itself under pressure, see `PressureThresholds` /
  `classify_memory_pressure`.
- To change how much memory one source-image decode may use, see `decode_budget.rs` (every
  consumer follows; never re-derive the rule at a call site).
- To change what gets dropped first, see `select_eviction_candidates` — and add the case to
  its tests, which are the only guard on the ordering.
