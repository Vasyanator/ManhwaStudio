/*
File: crates/ms-launcher/src/new_project/quick_download/sites/mod.rs

Purpose:
Module map of the per-site chapter resolvers. One file per supported site; this file declares
them and owns the user-visible list of supported hosts.

Key constants:
- SUPPORTED_SITE_HOSTS - the hosts shown to the user as supported, sorted (display data, not dispatch)

Key submodules:
- naver, webtoons, mangadex, readcomiconline, comicfury, kuaikan, bato
- manganelo (mirror family with Cloudflare fallback), mangapark (mirror family), weebdex, mangataro, dankefuerslesen
- dynastyscans, kaliscan, hentai2read, tcbscans, rawkuma, mangafreak, dandadan
- hiperdex, komikcast, mangaread, senmanga, weebcentral
- nhentai (v2 JSON API), hentaiera (gallery-page markers)

Notes:
Site knowledge (hosts, endpoints, markers, decoders, ordering) must stay inside these files.
Dispatch to them happens in `plan.rs`; see MODULE_README.md.
*/

/// The hosts the New Project window lists as supported by the quick downloader, in display
/// order: the sole source of that list and of its order (the hover card and the collapsible
/// list show it as is). Hostnames are identifiers, not text, so they live here rather than in a
/// locale catalog (`dev-docs/i18n_exclusions.md`). This is display data: dispatch is decided by
/// `plan::site_plan_for_host`, and a test there checks that every entry reaches a site. A `*.`
/// prefix marks a family served on any subdomain. The list is kept sorted alphabetically,
/// case-insensitively, ignoring a leading `www.` / `*.` (`tests::display_sort_key`; a test
/// fails otherwise): a new site is inserted at its sorted place.
pub(crate) const SUPPORTED_SITE_HOSTS: &[&str] = &[
    "bato.to",
    "comic.naver.com",
    "comicfury.com",
    "dandadan.net",
    "danke.moe",
    "dynasty-scans.com",
    "hentai2read.com",
    "hentaiera.com",
    "hiperdex.com",
    "kakamanga.com",
    "kaliscan.me",
    "komikcast.li",
    "kuaikanmanhua.com",
    "m.webtoons.com",
    "mangadex.org",
    "mangafreak.me",
    "mangakakalot.gg",
    "manganami.com",
    "manganato.gg",
    "mangapark.net",
    "mangaread.org",
    "mangataro.org",
    "mpark.to",
    "natomanga.com",
    "nelomanga.net",
    "nhentai.net",
    "onepiecechapters.com",
    "raw.senmanga.com",
    "rawkuma.net",
    "readcomiconline.li",
    "tcbscans.com",
    "*.thecomicseries.com",
    "webtoons.com",
    "weebcentral.com",
    "weebdex.org",
];

pub(super) mod bato;
pub(super) mod comicfury;
pub(super) mod dandadan;
pub(super) mod dankefuerslesen;
pub(super) mod dynastyscans;
pub(super) mod hentai2read;
pub(super) mod hentaiera;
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
pub(super) mod nhentai;
pub(super) mod rawkuma;
pub(super) mod readcomiconline;
pub(super) mod senmanga;
pub(super) mod tcbscans;
pub(super) mod webtoons;
pub(super) mod weebcentral;
pub(super) mod weebdex;

#[cfg(test)]
mod tests {
    use super::SUPPORTED_SITE_HOSTS;

    /// The display sort key of a listed host: lowercase, without a leading `www.` or `*.`.
    fn display_sort_key(host: &str) -> String {
        let lower = host.to_lowercase();
        let bare = lower
            .strip_prefix("www.")
            .or_else(|| lower.strip_prefix("*."))
            .unwrap_or(&lower);
        bare.to_owned()
    }

    #[test]
    fn supported_hosts_are_sorted_by_display_key() {
        for pair in SUPPORTED_SITE_HOSTS.windows(2) {
            assert!(
                display_sort_key(pair[0]) < display_sort_key(pair[1]),
                "SUPPORTED_SITE_HOSTS must stay sorted (and duplicate-free): {:?} before {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn display_sort_key_ignores_case_and_a_leading_www_or_wildcard() {
        assert_eq!(display_sort_key("*.TheComicSeries.com"), "thecomicseries.com");
        assert_eq!(display_sort_key("www.Example.org"), "example.org");
        assert_eq!(display_sort_key("m.webtoons.com"), "m.webtoons.com");
    }
}
