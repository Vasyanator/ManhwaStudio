# Module: crates/ms-launcher/src/new_project/quick_download

## Purpose
Direct ("quick") chapter downloader of the New Project launcher: it takes one chapter or series URL,
resolves the page image URLs for the supported sites, downloads and decodes them off the GUI thread,
and hands ribbon pages back to `window/`.

## Architecture
Four layers, dependencies point downwards only:

```text
controller.rs      worker thread, progress events, ordered parallel download
      |
plan.rs            SiteDownloadPlan / QuickDownloadError + the host dispatch chain
      |
sites/*.rs         one file per supported site: URL shapes, endpoints, markers, decoders
      |
http.rs  url_util.rs  html.rs  base64.rs      site-agnostic primitives
```

`window/` only sees `mod.rs`. It calls `QuickDownloadController::begin_download(url)`, drains
`QuickDownloadEvent`s in `poll(ctx)` and calls `cancel()` when the window closes; everything below
the controller runs on the worker thread.
A site module never downloads images itself — it returns a `SiteDownloadPlan` (pages in reading
order plus the optional `Referer` that site's CDN requires) and the controller does the fetching.
Each page is a site-agnostic `PlannedImage`: a primary `url`, ordered `fallbacks` (the same image
on another origin) and an optional expected `sha256`. Sites without a mirror origin wrap their URL
list with `PlannedImage::from_urls`.

## Files and submodules
- `mod.rs`: module map and the launcher-facing re-exports (`QuickDownloadController`,
  `QuickDownloadEvent`) plus `supported_site_hosts()` (`sites::SUPPORTED_SITE_HOSTS`, in its
  sorted display order).
- `controller.rs`: `QuickDownloadController`, the UI/worker event types, `spawn_quick_download`,
  `load_quick_download`, `download_images_ordered`, and the per-page retry/fallback state machine
  `fetch_page_with_fallbacks` over a per-download `PageFetcher` (attempt budgets, backoff,
  hedging, `DeadHosts`, digest check, decode), the run's cancel flag with `cancellable_sleep`
  and the typed `QuickDownloadAbort` (cancelled vs failed). Edit it for progress, threading,
  cancel, the retry policy, or the ribbon handoff.
- `plan.rs`: `SiteDownloadPlan`, `PlannedImage`, `QuickDownloadError`, the digest hex helpers, and
  `build_site_download_plan` over the pure `site_plan_for_host` — the single host switch of the
  module; its test checks that every `SUPPORTED_SITE_HOSTS` entry is dispatched.
- `http.rs`: `execute_request` and the fetch entry points on top of it — `fetch_text`/
  `fetch_json_value` (default headers), `fetch_text_with_headers`/`fetch_json_with_headers`/
  `post_json_value` for sites needing custom headers, a fixed cookie, or a JSON POST, and
  `fetch_image_bytes`, whose `ImageFetchFailure` carries a `FetchFailureKind` (transient vs
  permanent, rule in `classify_status`/`classify_transport`), and `fetch_page`, which returns the
  body with the final URL after redirects and a `PageFetchFailure` whose `PageFetchFailureKind`
  says whether the site answered with a Cloudflare challenge (rule: `is_cloudflare_challenge`). Owns the shared timeout and
  User-Agent, `HttpSession` (one `ureq` agent per download run, the first parameter of every
  fetch entry point), `DOWNLOAD_PARALLELISM` and the pool
  `install_on_download_pool` runs the image download on, and the wasm stubs.
- `url_util.rs`: URL normalization, host/query/path extraction, relative link resolution,
  `dedupe_preserve`, `looks_like_image_url`. Unit-tested.
- `html.rs`: tolerant tag scanner (`HtmlTag`, `extract_html_tags`), `get_html_attr`,
  `html_unescape`, the anchor/URL collectors, and the JS-literal scanners
  `find_js_array_literal`/`find_js_string_literal` used by sites that embed their page list in an
  inline script. Unit-tested.
- `base64.rs`: standard-alphabet `base64_decode`. Unit-tested.
- `sites/`: per-site chapter resolvers. See `sites/MODULE_README.md`.

## Contracts and invariants
- **Placement rule (the reason this package exists): nothing outside `sites/` may know a host name.**
  URL patterns, API endpoints, HTML markers, per-site decoders and per-site ordering live in exactly
  one file under `sites/`. The host switch in `build_site_download_plan` is the single sanctioned
  exception — it is the dispatch table, not site logic. A helper that names a host belongs in
  `sites/`; a helper that is a generic primitive (base64, percent-decoding, tag scanning) belongs in
  the shared layer even when only one site currently calls it.
- **Adding a site = one file in `sites/` + one arm in `site_plan_for_host` (`plan.rs`) + its host
  in `sites::SUPPORTED_SITE_HOSTS`, at its sorted place.** No other file and no locale catalog changes.
- **The user-visible list of supported sites is code, not a locale string.**
  `sites::SUPPORTED_SITE_HOSTS` is its only owner, of the entries and of their order (hostnames
  are identifiers, see `dev-docs/i18n_exclusions.md`). The const is kept sorted by name
  (case-insensitive, ignoring a leading `www.` / `*.`; a test in `sites/mod.rs` enforces it), so
  every view shows it as is and none sorts on its own. The window reads it through
  `supported_site_hosts()`, draws it itself (header keys are the window's) and never parses text. It is display data:
  dispatch stays in `site_plan_for_host`, and `every_displayed_supported_host_is_dispatched` keeps
  the two from drifting (a `*.` entry is a family served on any subdomain).
- **A Cloudflare challenge is its own failure.** A 403/503 with `cf-mitigated: challenge`, or with
  `server: cloudflare` and a challenge-page body marker, is reported with
  `cloudflare_challenge_error` (it names the advanced downloader's section through
  `{downloader}`), never as a bare status, by every fetch helper; the log marks it and keeps the
  body excerpt. `fetch_page` exposes the classification so a site with mirrors can retry
  elsewhere (`sites/manganelo.rs`); the other sites only see the message.
- **A new site should not need a new i18n key.** The shared failure keys (`invalid_url_error`,
  `no_chapters_error`, `no_chapter_images_error`, `unexpected_json_error`, `connect_error`,
  `read_response_error`, `site_error_status`, `cloudflare_challenge_error`) cover the normal cases; adding a key costs five catalog
  edits and is enforced in both directions by `crates/ms-i18n/tests/key_validation.rs` (every `t!`
  key must exist in `en.json`, and every `en.json` key must be referenced from source).
- Nothing here may run on the GUI thread except `QuickDownloadController::poll`, which is
  non-blocking (`try_recv`) by contract.
- **Downloads run on the module's own thread pool, never on the global rayon one.** They are
  network-bound and block on sockets: occupying the global pool would stall the app's compute
  work and cap the fan-out at the core count. `DOWNLOAD_PARALLELISM` is that pool's size.
- **One `HttpSession` per run.** Every request of a run (the site plan's pages and APIs, every
  image, every hedge lane) goes through the run's `HttpSession`, one `ureq` agent, so TCP/TLS
  connections and the cookie jar survive between the plan and the pages of a chapter. Sites
  receive it as the first argument of their plan function and pass it to every `http` call; a
  request made outside it could not be aborted by cancel. Runs share nothing: each starts with
  an empty jar and pool.
- Every failure carries both a localized `user_message` and a technical `log_message`
  (`QuickDownloadError`); no silent fallbacks and no placeholder pages.
- Images are decoded from the downloaded bytes, never from the URL extension
  (`looks_like_image_url` is only a link filter).
- **Text GETs** (pages, JSON: `http::get_text`) are sent once more, at once, only when the
  connection was found closed under them (`is_stale_connection`; ureq 2 did this by itself for
  a reused pooled connection); any other failure of a text GET, and every POST, is final.
- **Per-page retry and fallback** (project "Network downloads" rule, applied to whole small
  images): `fetch_page_with_fallbacks` walks a page's URLs in order. A `Transient` failure
  (DNS / connect / timeout / reset, garbled response, body cut short, HTTP 408/429/5xx) is
  retried on the same URL with exponential backoff — 2 attempts while another URL remains, 3 on
  the last one (so the longest wait is 1 s); a `Permanent` failure (404, other 4xx, bad URL, a
  TLS failure such as a rejected certificate, an unknown ureq error), a SHA-256 mismatch, or
  undecodable bytes moves to the next URL immediately. Every retry/fallback is logged (page
  number, URL, error; error bodies cut to 512 bytes); the final error keeps the last failure's
  user message and its log message lists every attempt and skip. No HTTP `Range` resume: pages
  are fetched whole and a cut transfer is simply retried. Fetch, sleep and the hedge delay are
  injected, so the tests never touch the network or wait on the clock.
- **Cancel.** Every run owns one cancel flag (`Arc<AtomicBool>`) and its own channel.
  `begin_download` cancels the run still in flight before starting the next, `cancel()` (called
  by `window/` when the window closes) and dropping the controller cancel too, and the
  controller forgets the run at once, so a cancelled run's events can never reach a later
  receiver. The worker checks the flag after resolving the plan, before every page, before every
  attempt, inside the backoff wait (the injected sleep takes the flag; production
  `cancellable_sleep` polls it every `CANCEL_POLL_INTERVAL`) and inside both hedge waits. A
  cancelled run ends `QuickDownloadAbort::Cancelled`: logged at info level, no event, no pages
  (the downloader writes no files, so nothing is staged or left behind). The controller sets the
  flag FIRST and then shuts the run's `HttpSession` down (`ureq::Agent::shutdown`), which fails
  every request of the run waiting on the server (response head or a stalled body) at once; a
  step that fails while the flag is set counts as the cancel (`abort_unless_cancelled`,
  `fetch_page_with_fallbacks`), never as a failure. Residual: a name lookup or TCP connect in
  progress is not interrupted by ureq; it ends within its 20 s timeout, its result dropped.
- **Hedging** (the official MangaDex reader's scheme): an attempt on a URL that still has a later
  candidate runs on its own thread; if it has not finished within `HEDGE_DELAY` (5 s), the rest
  of the page's candidates start on a second thread and the first validated image wins. The
  loser's request is not interrupted while the run goes on (it shares the run's session) — it
  ends within the socket timeouts and its result is dropped; a cancel of the run ends it at once
  through the session shutdown. These
  lanes are dedicated short-lived threads, NEVER tasks on the download pool: the pool's workers
  block waiting for them, so lanes queued on the same fixed-size pool could deadlock.
- **Dead hosts** (`DeadHosts`, one per `download_images_ordered` run): once a host has failed 3
  whole pages (every attempt on its URL spent, any failure kind — including a hedged loser
  failing after the page returned), later pages skip that host's URLs without a request while
  they still have another candidate. A page's LAST candidate is always tried.
- `download_images_ordered` is still all-or-nothing at chapter level: the first page that failed on
  every URL aborts the chapter, and the returned vector is re-sorted into plan order regardless of
  completion order.
- The native HTTP client (`ureq`) is not built for wasm. `http.rs` keeps a `#[cfg]` pair for every
  fetch entry point, and the wasm stub returns a clear "unsupported on web" error instead of a fake
  response. Keep both branches in sync.
- The unit tests in `url_util.rs`, `html.rs` and `base64.rs` pin CURRENT behavior including its
  quirks (extension matched anywhere in a URL, `<br/>` parsed with the slash in the tag name,
  `&amp;` unescaped last). Changing a quirk is a behavior change: update the test deliberately, do
  not "fix" it in passing.

## Editing map
- To add or fix a supported site, edit (or add) the file in `sites/` and, for a new site, add one
  arm to `site_plan_for_host` in `plan.rs` and its host to `sites::SUPPORTED_SITE_HOSTS`.
- To change how a Cloudflare challenge is recognized or reported, edit `is_cloudflare_challenge` /
  `classify_request_error` in `http.rs`.
- To change progress reporting, threading, parallelism use, the retry/fallback policy, or the
  ribbon handoff, edit `controller.rs` (what counts as transient: `http.rs`).
- To give a site mirror origins or expected digests, fill `PlannedImage::fallbacks` / `sha256` in
  its `sites/` file (example: `sites/mangadex.rs`); the controller needs no change.
- To change timeouts, headers, or the web-build behavior, edit `http.rs`.
- To change URL/HTML/base64 primitives, edit `url_util.rs` / `html.rs` / `base64.rs` and their tests.
- To change what the launcher can call, edit the re-exports in `mod.rs` (and check
  `../window/`).
