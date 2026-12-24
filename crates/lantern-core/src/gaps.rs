//! Missing frame numbers, kept as runs.

/// Frame numbers that are missing. Kept as runs, so what it takes depends on the files that are
/// there, not on the numbers between them (two pictures named by date and time can be billions apart).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gaps {
    /// First and last number of each run; sorted, with at least one frame between two runs.
    runs: Vec<(i64, i64)>,
    /// How many numbers the runs before each one hold.
    before: Vec<i64>,
}

impl Gaps {
    /// Nothing missing.
    pub const fn new() -> Gaps {
        Gaps { runs: Vec::new(), before: Vec::new() }
    }

    /// From runs `(first, last)` in any order, which may touch or overlap.
    pub fn from_runs(mut list: Vec<(i64, i64)>) -> Gaps {
        list.retain(|r| r.0 <= r.1);
        list.sort_unstable();
        let mut runs: Vec<(i64, i64)> = Vec::with_capacity(list.len());
        for (a, b) in list {
            match runs.last_mut() {
                Some(r) if a <= r.1.saturating_add(1) => r.1 = r.1.max(b),
                _ => runs.push((a, b)),
            }
        }
        let mut n = 0;
        let before = runs
            .iter()
            .map(|r| {
                let b = n;
                n += r.1 - r.0 + 1;
                b
            })
            .collect();
        Gaps { runs, before }
    }

    /// What is missing between the first and last of `there` (sorted, no duplicates).
    pub fn between(there: &[i64]) -> Gaps {
        Gaps::from_runs(there.windows(2).filter(|w| w[1] - w[0] > 1).map(|w| (w[0] + 1, w[1] - 1)).collect())
    }

    /// These and `more`.
    pub fn with(&self, more: impl IntoIterator<Item = (i64, i64)>) -> Gaps {
        Gaps::from_runs(self.runs.iter().copied().chain(more).collect())
    }

    /// The part inside `range`, every number moved by `by`.
    pub fn moved_within(&self, range: (i64, i64), by: i64) -> Gaps {
        Gaps::from_runs(self.runs.iter().map(|r| (r.0.max(range.0), r.1.min(range.1))).filter(|r| r.0 <= r.1).map(|r| (r.0 + by, r.1 + by)).collect())
    }

    pub fn runs(&self) -> &[(i64, i64)] {
        &self.runs
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// How many numbers are missing.
    pub fn len(&self) -> i64 {
        self.runs.last().map_or(0, |r| self.before[self.before.len() - 1] + r.1 - r.0 + 1)
    }

    /// The run `frame` is in, if it is missing. O(log runs), as the others below.
    pub fn run_at(&self, frame: i64) -> Option<(i64, i64)> {
        let i = self.runs.partition_point(|r| r.1 < frame);
        self.runs.get(i).copied().filter(|r| r.0 <= frame)
    }

    pub fn contains(&self, frame: i64) -> bool {
        self.run_at(frame).is_some()
    }

    /// How many missing numbers are smaller than `frame`.
    pub fn below(&self, frame: i64) -> i64 {
        let i = self.runs.partition_point(|r| r.1 < frame);
        match self.runs.get(i) {
            Some(r) => self.before[i] + (frame - r.0).max(0),
            None => self.len(),
        }
    }

    /// The numbers in `range` that are not missing.
    pub fn present(&self, range: (i64, i64)) -> impl Iterator<Item = i64> + '_ {
        let mut f = range.0;
        std::iter::from_fn(move || {
            if let Some(r) = self.run_at(f) {
                f = r.1 + 1;
            }
            f += 1;
            (f - 1 <= range.1).then_some(f - 1)
        })
    }
}

/// From single frame numbers in any order.
impl FromIterator<i64> for Gaps {
    fn from_iter<T: IntoIterator<Item = i64>>(frames: T) -> Gaps {
        Gaps::from_runs(frames.into_iter().map(|f| (f, f)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_missing_between_frames() {
        let g = Gaps::between(&[1, 2, 5, 6, 8]);
        assert_eq!((g.runs(), g.len()), ([(3, 4), (7, 7)].as_slice(), 3));
        assert_eq!((1..=9).filter(|f| g.contains(*f)).collect::<Vec<_>>(), [3, 4, 7]);
        assert_eq!([0, 3, 4, 5, 7, 8, 100].map(|f| g.below(f)), [0, 0, 1, 2, 2, 3, 3]);
        assert_eq!(g.present((2, 9)).collect::<Vec<_>>(), [2, 5, 6, 8, 9]);
        assert_eq!(g.present((3, 4)).count(), 0);
        assert!(Gaps::between(&[3]).is_empty() && Gaps::between(&[]).is_empty());
        assert_eq!(Gaps::new().len(), 0);
    }

    #[test]
    fn runs_are_joined_moved_and_cut() {
        let g: Gaps = [9, 3, 4, 4, 5].into_iter().collect();
        assert_eq!(g.runs(), [(3, 5), (9, 9)]);
        assert_eq!(g.with([(6, 7), (1, 1)]).runs(), [(1, 1), (3, 7), (9, 9)]);
        assert_eq!(g.with([(8, 8), (4, 6)]).runs(), [(3, 6), (8, 9)]);
        assert_eq!(g.moved_within((4, 8), 100).runs(), [(104, 105)]);
    }

    #[test]
    fn numbers_far_apart_take_no_room() {
        let g = Gaps::between(&[1, 100_000_000_000_000, 999_999_999_999_999]);
        assert_eq!((g.runs().len(), g.len()), (2, 999_999_999_999_996));
        assert_eq!(g.present((1, 999_999_999_999_999)).collect::<Vec<_>>(), [1, 100_000_000_000_000, 999_999_999_999_999]);
    }
}
