//! Candidates of the matched map (`G:nms2d`, `G:74-85`): positions with `mm > MATCH_MIN` that
//! are the maximum of their `(2·ry + 1) × (2·rx + 1)` neighbourhood (outside the map and below
//! the threshold count as −∞; equal values are all peaks), then greedy suppression best first:
//! a peak is kept unless a kept one lies within `ry` rows AND `rx` columns.
//!
//! Implementation: separable sliding maximum, raw peaks collected per column task (fallible,
//! at most one per origin), parallel sort, then a linear bucket-grid greedy pass; `cancel` is
//! checked throughout.
//!
//! Tie order: the prototype sorts by value with numpy's unstable quicksort; here equal values
//! keep row-major order (explore-algo A.4: both stable orders give the same final copies on all
//! golden chapters).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;

use super::matched::{MatchedMap, try_zeroed};
use super::DetectError;

/// Map columns of one peak-collection task (cancel is checked per task).
const COLUMNS_PER_TASK: usize = 16;

/// Sorted peaks suppressed between two cancel checks.
const SUPPRESS_CHUNK: usize = 1 << 16;

/// One kept candidate: map row / column (= window origin) and its value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Peak {
    pub(crate) y: usize,
    pub(crate) x: usize,
    pub(crate) value: f32,
}

/// The suppression score: the value where it passes `threshold`, −∞ elsewhere (NaN included).
fn score(value: f32, threshold: f32) -> f32 {
    if value > threshold { value } else { f32::NEG_INFINITY }
}

/// Appends `item`, growing `list` fallibly (doubling).
pub(crate) fn try_push<T>(list: &mut Vec<T>, item: T) -> Result<(), DetectError> {
    if list.len() == list.capacity() {
        let more = list.capacity().max(64);
        list.try_reserve(more).map_err(|_| DetectError::OutOfMemory { bytes: (list.len() + more).saturating_mul(size_of::<T>()) })?;
    }
    list.push(item);
    Ok(())
}

/// Sliding maximum of radius `radius` over `input` (entries outside count as −∞) into `out`.
fn sliding_max(input: &[f32], radius: usize, out: &mut [f32], deque: &mut VecDeque<usize>) {
    deque.clear();
    let n = input.len();
    let mut next = 0;
    for (i, o) in out.iter_mut().enumerate() {
        let end = (i + radius + 1).min(n);
        while next < end {
            while deque.back().is_some_and(|&j| input[j] <= input[next]) {
                deque.pop_back();
            }
            deque.push_back(next);
            next += 1;
        }
        while deque.front().is_some_and(|&j| j + radius < i) {
            deque.pop_front();
        }
        *o = deque.front().map_or(f32::NEG_INFINITY, |&j| input[j]);
    }
}

/// The raw peaks of columns `x0..x1`: positions above `threshold` that are the maximum of their
/// box (ties included), column by column, rows ascending. Every buffer is allocated fallibly;
/// `cancel` is checked per column.
fn column_peaks(map: &MatchedMap, row_max: &[f32], x0: usize, x1: usize, ry: usize, threshold: f32, cancel: &AtomicBool) -> Result<Vec<Peak>, DetectError> {
    let rows = map.rows;
    let cols = map.cols;
    let mut column = try_zeroed::<f32>(rows)?;
    let mut maxima = try_zeroed::<f32>(rows)?;
    let mut deque = VecDeque::new();
    deque.try_reserve(rows).map_err(|_| DetectError::OutOfMemory { bytes: rows.saturating_mul(size_of::<usize>()) })?;
    let mut peaks = Vec::new();
    for x in x0..x1 {
        if cancel.load(Ordering::Relaxed) {
            return Err(DetectError::Cancelled);
        }
        for (y, c) in column.iter_mut().enumerate() {
            *c = row_max[y * cols + x];
        }
        sliding_max(&column, ry, &mut maxima, &mut deque);
        for (y, &max) in maxima.iter().enumerate() {
            let value = map.values[y * cols + x];
            let s = score(value, threshold);
            if s > f32::NEG_INFINITY && s >= max {
                try_push(&mut peaks, Peak { y, x, value })?;
            }
        }
    }
    Ok(peaks)
}

/// The candidates of `map`, in greedy (kept) order: value descending, ties row-major.
///
/// Memory: the row-maximum map (4 bytes per origin) and the raw peaks (at most one per origin,
/// e.g. a plateau above the threshold), all allocated with `try_reserve`. Suppression uses a
/// grid of `(ry + 1) × (rx + 1)` buckets, each holding at most one kept peak (two kept peaks are
/// more than `ry` rows or `rx` columns apart), so it is linear in the raw peaks.
///
/// # Errors
/// [`DetectError::Cancelled`] when `cancel` is set (checked per map row of the row pass, per
/// column of the peak test, before and after the sort and per 65536 suppressed peaks);
/// [`DetectError::OutOfMemory`] when a buffer cannot be allocated.
pub(crate) fn candidates(map: &MatchedMap, ry: usize, rx: usize, threshold: f32, cancel: &AtomicBool) -> Result<Vec<Peak>, DetectError> {
    let (rows, cols) = (map.rows, map.cols);
    if rows == 0 || cols == 0 {
        return Ok(Vec::new());
    }
    // Row pass of the separable maximum filter (max is associative, so the 2-D box maximum is
    // the column maximum of the row maxima).
    let mut row_max = try_zeroed::<f32>(rows.saturating_mul(cols))?;
    row_max.par_chunks_mut(cols).zip(map.values.par_chunks(cols)).try_for_each_init(
        || (Vec::new(), VecDeque::new()),
        |(scores, deque): &mut (Vec<f32>, VecDeque<usize>), (out, values)| {
            if cancel.load(Ordering::Relaxed) {
                return Err(DetectError::Cancelled);
            }
            scores.clear();
            scores.try_reserve(cols).map_err(|_| DetectError::OutOfMemory { bytes: cols.saturating_mul(4) })?;
            scores.extend(values.iter().map(|&v| score(v, threshold)));
            sliding_max(scores, rx, out, deque);
            Ok(())
        },
    )?;
    let parts: Vec<Result<Vec<Peak>, DetectError>> =
        (0..cols.div_ceil(COLUMNS_PER_TASK)).into_par_iter().map(|task| column_peaks(map, &row_max, task * COLUMNS_PER_TASK, ((task + 1) * COLUMNS_PER_TASK).min(cols), ry, threshold, cancel)).collect();
    drop(row_max);
    let mut total = 0usize;
    for part in &parts {
        match part {
            Ok(peaks) => total += peaks.len(),
            Err(error) => return Err(*error),
        }
    }
    let mut peaks: Vec<Peak> = Vec::new();
    peaks.try_reserve_exact(total).map_err(|_| DetectError::OutOfMemory { bytes: total.saturating_mul(size_of::<Peak>()) })?;
    for part in parts.into_iter().flatten() {
        peaks.extend(part);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(DetectError::Cancelled);
    }
    peaks.par_sort_unstable_by(|a, b| b.value.total_cmp(&a.value).then(a.y.cmp(&b.y)).then(a.x.cmp(&b.x)));
    if cancel.load(Ordering::Relaxed) {
        return Err(DetectError::Cancelled);
    }
    suppress(&peaks, rows, cols, ry, rx, cancel)
}

/// Greedy suppression of the sorted `peaks` over a `rows × cols` map: a peak is kept unless a
/// kept one lies within `ry` rows AND `rx` columns.
fn suppress(peaks: &[Peak], rows: usize, cols: usize, ry: usize, rx: usize, cancel: &AtomicBool) -> Result<Vec<Peak>, DetectError> {
    let (bucket_h, bucket_w) = (ry + 1, rx + 1);
    let (grid_rows, grid_cols) = (rows.div_ceil(bucket_h), cols.div_ceil(bucket_w));
    let mut grid = try_zeroed::<Option<(usize, usize)>>(grid_rows.saturating_mul(grid_cols))?;
    let mut kept: Vec<Peak> = Vec::new();
    for chunk in peaks.chunks(SUPPRESS_CHUNK) {
        if cancel.load(Ordering::Relaxed) {
            return Err(DetectError::Cancelled);
        }
        for &peak in chunk {
            let (gy, gx) = (peak.y / bucket_h, peak.x / bucket_w);
            // A kept peak within the box lies in this bucket or one of its 8 neighbours.
            let blocked = (gy.saturating_sub(1)..=(gy + 1).min(grid_rows - 1)).any(|by| {
                (gx.saturating_sub(1)..=(gx + 1).min(grid_cols - 1)).any(|bx| grid[by * grid_cols + bx].is_some_and(|(ky, kx)| ky.abs_diff(peak.y) <= ry && kx.abs_diff(peak.x) <= rx))
            });
            if !blocked {
                grid[gy * grid_cols + gx] = Some((peak.y, peak.x));
                try_push(&mut kept, peak)?;
            }
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(rows: usize, cols: usize, values: Vec<f32>) -> MatchedMap {
        MatchedMap { rows, cols, values }
    }

    #[test]
    fn sliding_max_matches_brute_force() {
        let input: Vec<f32> = [3.0, 1.0, f32::NEG_INFINITY, 7.0, 2.0, 2.0, 9.0, 0.5, 4.0].to_vec();
        for radius in 0..5 {
            let mut out = vec![0.0; input.len()];
            sliding_max(&input, radius, &mut out, &mut VecDeque::new());
            for (i, &o) in out.iter().enumerate() {
                let lo = i.saturating_sub(radius);
                let hi = (i + radius + 1).min(input.len());
                let expected = input[lo..hi].iter().copied().fold(f32::NEG_INFINITY, f32::max);
                assert_eq!(o, expected, "radius {radius} at {i}");
            }
        }
    }

    /// Peaks are neighbourhood maxima above the threshold; a lower peak inside a kept one's box
    /// is suppressed, one outside survives; ties keep row-major order.
    #[test]
    fn peaks_and_suppression() {
        let (rows, cols) = (10, 12);
        let mut values = vec![0.1f32; rows * cols];
        values[2 * cols + 2] = 0.9; // the best
        values[3 * cols + 4] = 0.6; // within (ry = 2, rx = 2) of the best: not a peak
        values[8 * cols + 10] = 0.5; // far: kept
        values[8 * cols + 6] = 0.5; // equal value, 4 columns away: kept (outside rx)
        values[0] = 0.2; // below the threshold
        let peaks = candidates(&map(rows, cols, values), 2, 2, 0.25, &AtomicBool::new(false)).expect("small map");
        let at: Vec<(usize, usize)> = peaks.iter().map(|p| (p.y, p.x)).collect();
        assert_eq!(at, vec![(2, 2), (8, 6), (8, 10)]);
    }

    /// Two equal values inside one box are both peaks; the row-major first is kept.
    #[test]
    fn plateau_keeps_the_row_major_first() {
        let (rows, cols) = (5, 9);
        let mut values = vec![0.0f32; rows * cols];
        values[2 * cols + 3] = 0.7;
        values[2 * cols + 5] = 0.7;
        let peaks = candidates(&map(rows, cols, values), 2, 3, 0.25, &AtomicBool::new(false)).expect("small map");
        assert_eq!(peaks.iter().map(|p| (p.y, p.x)).collect::<Vec<_>>(), vec![(2, 3)]);
    }

    /// The brute-force greedy suppression of `G:nms2d` (row-major tie order).
    fn brute_force(map: &MatchedMap, ry: usize, rx: usize, threshold: f32) -> Vec<(usize, usize)> {
        let at = |y: usize, x: usize| score(map.values[y * map.cols + x], threshold);
        let mut peaks = Vec::new();
        for y in 0..map.rows {
            for x in 0..map.cols {
                let s = at(y, x);
                let max = (y.saturating_sub(ry)..(y + ry + 1).min(map.rows)).flat_map(|yy| (x.saturating_sub(rx)..(x + rx + 1).min(map.cols)).map(move |xx| (yy, xx))).map(|(yy, xx)| at(yy, xx)).fold(f32::NEG_INFINITY, f32::max);
                if s > f32::NEG_INFINITY && s >= max {
                    peaks.push((s, y, x));
                }
            }
        }
        peaks.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut kept: Vec<(usize, usize)> = Vec::new();
        for (_, y, x) in peaks {
            if kept.iter().all(|&(ky, kx)| ky.abs_diff(y) > ry || kx.abs_diff(x) > rx) {
                kept.push((y, x));
            }
        }
        kept
    }

    /// The bucket-grid suppression equals the brute force on maps with many ties.
    #[test]
    fn grid_suppression_equals_brute_force() {
        let mut state = 5u64;
        for (rows, cols, ry, rx) in [(30, 41, 3, 2), (25, 25, 0, 0), (40, 17, 5, 7), (9, 60, 1, 4)] {
            let values: Vec<f32> = (0..rows * cols)
                .map(|_| {
                    state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    // Few distinct levels: plenty of ties and plateaus.
                    f32::from(u8::try_from((state >> 33) % 5).unwrap_or(0)) * 0.2
                })
                .collect();
            let map = map(rows, cols, values);
            let got: Vec<(usize, usize)> = candidates(&map, ry, rx, 0.25, &AtomicBool::new(false)).expect("small map").iter().map(|p| (p.y, p.x)).collect();
            assert_eq!(got, brute_force(&map, ry, rx, 0.25), "{rows}x{cols} r {ry},{rx}");
        }
    }

    /// A plateau above the threshold makes every origin a raw peak; the result is the packing
    /// of kept peaks, one per `(ry + 1) × (rx + 1)` step, in row-major order.
    #[test]
    fn plateau_is_suppressed_to_a_packing() {
        let (rows, cols) = (300, 400);
        let peaks = candidates(&map(rows, cols, vec![0.5; rows * cols]), 9, 19, 0.25, &AtomicBool::new(false)).expect("plateau");
        assert_eq!(peaks.len(), 30 * 20);
        assert_eq!((peaks[0].y, peaks[0].x), (0, 0));
        assert_eq!((peaks[1].y, peaks[1].x), (0, 20));
        assert_eq!((peaks[20].y, peaks[20].x), (10, 0));
    }

    #[test]
    fn cancel_stops_the_peak_search() {
        let peaks = candidates(&map(50, 50, vec![0.5; 2500]), 3, 3, 0.25, &AtomicBool::new(true));
        assert_eq!(peaks, Err(DetectError::Cancelled));
    }
}
