/*
File: crates/ms-launcher/src/new_project/quick_download/sites/mod.rs

Purpose:
Module map of the per-site chapter resolvers. One file per supported site; this file declares
them and owns the user-visible list of supported hosts.

Key constants:
- SUPPORTED_SITE_HOSTS - the hosts shown to the user as supported (display data, not dispatch)

Key submodules:
- naver, webtoons, mangadex, readcomiconline, comicfury, kuaikan, bato
- manganelo (mirror family with Cloudflare fallback), mangapark (mirror family), weebdex, mangataro, dankefuerslesen
- dynastyscans, kaliscan, hentai2read, tcbscans, rawkuma, mangafreak, dandadan
- hiperdex, komikcast, mangaread, senmanga, weebcentral

Notes:
Site knowledge (hosts, endpoints, markers, decoders, ordering) must stay inside these files.
Dispatch to them happens in `plan.rs`; see MODULE_README.md.
*/

/// The hosts the New Project window lists as supported by the quick downloader, in display
/// order: the sole source of that list (tooltip and the collapsible list). Hostnames are
/// identifiers, not text, so they live here rather than in a locale catalog
/// (`dev-docs/i18n_exclusions.md`). This is display data: dispatch is decided by
/// `plan::site_plan_for_host`, and a test there checks that every entry reaches a site. A
/// `*.` prefix marks a family served on any subdomain. Adding a site appends its host here.
pub(crate) const SUPPORTED_SITE_HOSTS: &[&str] = &[
    "comic.naver.com",
    "webtoons.com",
    "m.webtoons.com",
    "mangadex.org",
    "readcomiconline.li",
    "comicfury.com",
    "*.thecomicseries.com",
    "kuaikanmanhua.com",
    "bato.to",
    "nelomanga.net",
    "natomanga.com",
    "manganami.com",
    "manganato.gg",
    "mangakakalot.gg",
    "kakamanga.com",
    "mangapark.net",
    "mpark.to",
    "weebdex.org",
    "mangataro.org",
    "danke.moe",
    "dynasty-scans.com",
    "kaliscan.me",
    "hentai2read.com",
    "tcbscans.com",
    "onepiecechapters.com",
    "rawkuma.net",
    "mangafreak.me",
    "dandadan.net",
    "hiperdex.com",
    "komikcast.li",
    "mangaread.org",
    "raw.senmanga.com",
    "weebcentral.com",
];

pub(super) mod bato;
pub(super) mod comicfury;
pub(super) mod dandadan;
pub(super) mod dankefuerslesen;
pub(super) mod dynastyscans;
pub(super) mod hentai2read;
pub(super) mod hiperdex;
pub(super) mod kaliscan;
pub(super) mod komikcast;
pub(super) mod kuaikan;
pub(super) mod mangadex;
pub(super) mod mangafreak;
pub(super) mod manganelo;
pub(super) mod mangapark;
pub(super) mod mangaread;
pub(super) mod mangataro;
pub(super) mod naver;
pub(super) mod rawkuma;
pub(super) mod readcomiconline;
pub(super) mod senmanga;
pub(super) mod tcbscans;
pub(super) mod webtoons;
pub(super) mod weebcentral;
pub(super) mod weebdex;
