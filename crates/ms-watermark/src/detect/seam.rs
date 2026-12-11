//! The overlap rule between copies (`G:360-363`: two windows overlap when they are closer than
//! the frame in BOTH directions) and its use across a page seam: the earlier page wins.

use super::Detection;
use crate::geometry::Frame;

/// Whether windows at `(ay, ax)` and `(by, bx)` (same coordinate system) overlap:
/// `|Δy| < h` AND `|Δx| < w`.
pub(crate) fn overlaps(frame: Frame, a: (i64, i64), b: (i64, i64)) -> bool {
    (a.0 - b.0).abs() < i64::from(frame.h) && (a.1 - b.1).abs() < i64::from(frame.w)
}

/// Removes from `next` (the detections of the page right below) every copy that overlaps a copy
/// of `previous` (the detections of the page above, `previous_height` rows high), and returns
/// how many were removed. Coordinates are compared in one strip: a copy of `next` at `y` lies
/// at `previous_height + y`. The EARLIER page wins: its copies may extend below its last row
/// (found with the next page as context), and the next page's own scan can find the same mark
/// again a few rows off. A deviation from the prototype, whose single overlap pass over the
/// whole strip keeps the copy with more informative cells.
///
/// Contract for a chapter walk (pages `0, 1, …` in order, `frame` = the template's frame):
/// - `previous` is page `i`'s RAW list, exactly as `detect_page` returned it, never the list
///   this function already filtered against page `i − 1`: a copy dropped from page `i` as a
///   duplicate still blocks its own duplicates on page `i + 1`.
/// - Guarantee: after the walk no kept copy of page `i + 1` overlaps a copy of page `i`.
///   Only adjacent pages are compared. `detect_page` reads the next page alone as context, so a
///   copy's window never reaches past page `i + 1`; when page `i + 1` is shorter than the frame,
///   a copy of page `i` therefore cannot reach page `i + 2`, but a copy of page `i + 1` near its
///   top may still overlap one of page `i + 2`, which the next call (`i + 1` raw vs `i + 2`)
///   handles. No call compares pages two apart, and none is needed.
pub fn drop_seam_duplicates(frame: Frame, previous: &[Detection], previous_height: u32, next: &mut Vec<Detection>) -> usize {
    let before = next.len();
    let offset = i64::from(previous_height);
    // Only copies of the previous page that reach within one frame height of its bottom can
    // overlap anything below the seam.
    let reach: Vec<(i64, i64)> = previous
        .iter()
        .map(|d| (i64::from(d.y), i64::from(d.x)))
        .filter(|&(y, _)| y + i64::from(frame.h) > offset)
        .collect();
    if !reach.is_empty() {
        next.retain(|d| !reach.iter().any(|&p| overlaps(frame, p, (offset + i64::from(d.y), i64::from(d.x)))));
    }
    before - next.len()
}
