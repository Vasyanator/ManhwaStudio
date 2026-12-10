/*
File: crates/ms-watermark/src/test_fixture.rs

Purpose:
Synthetic watermark fixture shared by the crate's tests: a procedural mark (opacity at most
0.35, colour about 180) inside a frame with a 6 px clear margin, rendered over flat
backgrounds with a deterministic ±2 noise from a fixed LCG (no `rand`).

Notes:
Copies come in antithetic pairs (the second copy of a pair carries the negated noise of the
first), and a noise value that would push either copy of the pair past 0 or 255 is dropped, so
the noise cancels exactly in the regression sums (clipping would otherwise bias the opacity of
saturated backgrounds by about 0.005, enough to move pixels across `OUTSIDE_ALPHA`).
*/

use image::RgbImage;

use crate::geometry::{Frame, PageKey};
use crate::library::{CopyWindow, Library, LibraryConstants, RefKind};

/// The fixture frame.
pub(crate) const FRAME: Frame = Frame { w: 60, h: 40 };

/// The fixture backgrounds: white, black, mid grey and a dark red.
pub(crate) const BACKGROUNDS: [[u8; 3]; 4] = [[255, 255, 255], [0, 0, 0], [128, 128, 128], [111, 64, 64]];

/// Clear margin around the mark (no opacity).
const MARGIN: u32 = 6;

/// True opacity of pixel `(x, y)` channel `c` (0 inside the margin).
pub(crate) fn true_alpha(frame: Frame, x: u32, y: u32, channel: usize) -> f64 {
    if x < MARGIN || y < MARGIN || x >= frame.w - MARGIN || y >= frame.h - MARGIN {
        return 0.0;
    }
    // Stripes of full and half opacity, slightly different per channel.
    let base = if (x + 2 * y) % 7 < 4 { 0.35 } else { 0.175 };
    base * [1.0, 0.97, 0.94][channel]
}

/// True premultiplied mark colour of pixel `(x, y)` channel `c`.
pub(crate) fn true_mark(frame: Frame, x: u32, y: u32, channel: usize) -> f64 {
    true_alpha(frame, x, y, channel) * [180.0, 176.0, 172.0][channel]
}

/// A fixed LCG over `i32` noise in `-2..=2`.
struct Lcg(u64);

impl Lcg {
    /// The next noise value in `-2..=2`.
    fn next_noise(&mut self) -> i32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        i32::try_from((self.0 >> 33) % 5).unwrap_or(0) - 2
    }
}

/// The window of the mark over `bg`: `round(m + (1 − a)·bg) + sign·noise`, where a noise value
/// that would leave `0..=255` for either sign is replaced by 0.
pub(crate) fn render_window(frame: Frame, bg: [u8; 3], seed: u64, sign: i32) -> RgbImage {
    let mut lcg = Lcg(seed);
    RgbImage::from_fn(frame.w, frame.h, |x, y| {
        image::Rgb(std::array::from_fn(|channel| {
            let clean = true_mark(frame, x, y, channel) + (1.0 - true_alpha(frame, x, y, channel)) * f64::from(bg[channel]);
            let rounded = round_i32(clean);
            let noise = lcg.next_noise();
            let noise = if (0..=255).contains(&(rounded + noise)) && (0..=255).contains(&(rounded - noise)) { noise } else { 0 };
            u8::try_from((rounded + sign * noise).clamp(0, 255)).unwrap_or(u8::MAX)
        }))
    })
}

/// Rounds a fixture value (always within `0..=255`) to `i32`.
#[expect(clippy::cast_possible_truncation, reason = "fixture values lie in 0..=255")]
fn round_i32(value: f64) -> i32 {
    value.round() as i32
}

/// `per_bg` copies over every fixture background, on distinct pages of chapter `c1`.
pub(crate) fn fixture_copies(frame: Frame, per_bg: u32) -> Vec<CopyWindow> {
    let mut copies = Vec::new();
    for (bg_index, bg) in (0u32..).zip(BACKGROUNDS) {
        for copy in 0..per_bg {
            let page = bg_index * per_bg + copy;
            let sign = if copy % 2 == 0 { 1 } else { -1 };
            let window = render_window(frame, bg, u64::from(page / 2 + 1), sign);
            copies.push(CopyWindow { key: PageKey { chapter: "c1".to_owned(), page }, x: 10, y: 20, kind: RefKind::Auto, window, bg: bg.map(f64::from) });
        }
    }
    copies
}

/// A library of `per_bg` fixture copies per background.
pub(crate) fn library_from(frame: Frame, per_bg: u32) -> Library {
    let mut library = Library::new(frame, LibraryConstants::default()).expect("fixture frame is valid");
    for copy in fixture_copies(frame, per_bg) {
        library.offer(copy).expect("fixture copies match the frame");
    }
    library
}

/// The default fixture library: 8 copies on each of the 4 backgrounds.
pub(crate) fn fixture_library() -> Library {
    library_from(FRAME, 8)
}

/// A fixture library over another frame (2 copies per background).
pub(crate) fn fixture_library_with_frame(frame: Frame) -> Library {
    library_from(frame, 2)
}
