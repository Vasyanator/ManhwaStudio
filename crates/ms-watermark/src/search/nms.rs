//! Non-maximum suppression of search candidates (`G:nms2d`, `G:74-85`), over the candidates
//! only: a candidate is a PEAK when no other candidate within `|dy| ≤ ry`, `|dx| ≤ rx` has a
//! strictly smaller rms (equivalent to `maximum_filter` of `−rms` with every non-candidate at
//! −∞); peaks are then taken greedily, smallest rms first (ties by `y`, then `x`), each kept
//! only when every kept one is farther than `ry` rows OR `rx` columns away.

use std::collections::HashMap;

/// One candidate: window position and fit rms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Candidate {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) rms: f64,
}

/// Bucket grid over candidates with cells of `(ry + 1) × (rx + 1)`, so every neighbour within
/// the radii lies in the 3 × 3 cells around a candidate's own.
struct Grid {
    ry: usize,
    rx: usize,
    cells: HashMap<(usize, usize), Vec<usize>>,
}

impl Grid {
    fn new(ry: usize, rx: usize) -> Self {
        Self { ry, rx, cells: HashMap::new() }
    }

    fn cell(&self, c: &Candidate) -> (usize, usize) {
        (c.y / (self.ry + 1), c.x / (self.rx + 1))
    }

    fn insert(&mut self, c: &Candidate, index: usize) {
        let cell = self.cell(c);
        self.cells.entry(cell).or_default().push(index);
    }

    /// Indices of the inserted candidates within the radii of `c` (including `c` itself when
    /// inserted).
    fn near<'a>(&'a self, c: &Candidate, all: &'a [Candidate]) -> impl Iterator<Item = usize> + 'a {
        let (cy, cx) = self.cell(c);
        let (y, x, ry, rx) = (c.y, c.x, self.ry, self.rx);
        (cy.saturating_sub(1)..=cy + 1)
            .flat_map(move |gy| (cx.saturating_sub(1)..=cx + 1).map(move |gx| (gy, gx)))
            .filter_map(|key| self.cells.get(&key))
            .flatten()
            .copied()
            .filter(move |&i| all[i].y.abs_diff(y) <= ry && all[i].x.abs_diff(x) <= rx)
    }
}

/// The kept candidates, best (smallest rms) first.
pub(crate) fn suppress(candidates: &[Candidate], ry: usize, rx: usize) -> Vec<Candidate> {
    let mut grid = Grid::new(ry, rx);
    for (i, c) in candidates.iter().enumerate() {
        grid.insert(c, i);
    }
    let mut peaks: Vec<Candidate> = candidates.iter().filter(|c| grid.near(c, candidates).all(|i| candidates[i].rms >= c.rms)).copied().collect();
    peaks.sort_by(|a, b| a.rms.total_cmp(&b.rms).then(a.y.cmp(&b.y)).then(a.x.cmp(&b.x)));
    let mut kept_grid = Grid::new(ry, rx);
    let mut kept: Vec<Candidate> = Vec::new();
    for peak in peaks {
        if kept_grid.near(&peak, &kept).next().is_none() {
            kept_grid.insert(&peak, kept.len());
            kept.push(peak);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_of_a_neighbourhood_wins_and_far_candidates_survive() {
        let c = |x, y, rms| Candidate { x, y, rms };
        let kept = suppress(&[c(10, 10, 2.0), c(12, 11, 1.0), c(30, 10, 3.0), c(10, 40, 0.5)], 5, 5);
        assert_eq!(kept, vec![c(10, 40, 0.5), c(12, 11, 1.0), c(30, 10, 3.0)]);
    }

    #[test]
    fn equal_scores_keep_the_first_in_reading_order() {
        let c = |x, y| Candidate { x, y, rms: 1.0 };
        assert_eq!(suppress(&[c(5, 3), c(4, 3), c(4, 2)], 2, 2), vec![c(4, 2)]);
    }
}
