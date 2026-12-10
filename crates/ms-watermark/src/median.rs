/*
File: crates/ms-watermark/src/median.rs

Purpose:
The one background-median rule of the engine: the per-channel median of a set of RGB pixels,
computed exactly from a u8 histogram with numpy's convention (an even count averages the two
middle values, `F:bg_of`). Used for a copy's offered background (median over the template's
outside mask) and for a pick's background (median over its border ring).

Notes:
Exact for any count: the histogram holds u64 counters, and the result is a u8 value or the
mean of two, so it is representable in f64 without rounding.
*/

/// Per-channel exact median of `pixels`, or `None` when there is none.
#[must_use]
pub(crate) fn channel_medians<'a>(pixels: impl IntoIterator<Item = &'a [u8; 3]>) -> Option<[f64; 3]> {
    let mut histograms = [[0u64; 256]; 3];
    let mut count = 0u64;
    for pixel in pixels {
        for (histogram, &value) in histograms.iter_mut().zip(pixel) {
            histogram[usize::from(value)] += 1;
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some(histograms.map(|histogram| histogram_median(&histogram, count)))
}

/// The median of `count` (> 0) values given as a u8 histogram (numpy convention).
fn histogram_median(histogram: &[u64; 256], count: u64) -> f64 {
    // Zero-based ranks of the middle value(s): equal for an odd count.
    let upper = count / 2;
    let lower = (count - 1) / 2;
    let value_at = |rank: u64| -> f64 {
        let mut seen = 0u64;
        for (value, &n) in (0u8..=255).zip(histogram) {
            seen += n;
            if seen > rank {
                return f64::from(value);
            }
        }
        // Unreachable: the histogram counts exactly `count` values and `rank < count`.
        255.0
    };
    f64::midpoint(value_at(lower), value_at(upper))
}

#[cfg(test)]
mod tests {
    use super::channel_medians;

    #[test]
    fn odd_count_takes_the_middle_and_even_count_averages() {
        let odd = [[1, 10, 0], [3, 30, 0], [2, 20, 255]];
        assert_eq!(channel_medians(&odd), Some([2.0, 20.0, 0.0]));
        let even = [[1, 10, 0], [4, 40, 255], [2, 20, 0], [3, 30, 255]];
        assert_eq!(channel_medians(&even), Some([2.5, 25.0, 127.5]));
    }

    #[test]
    fn no_pixel_has_no_median() {
        assert_eq!(channel_medians(&[] as &[[u8; 3]]), None);
    }
}
