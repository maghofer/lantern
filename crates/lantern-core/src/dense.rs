//! Frames that are there, numbered without the gaps.

use crate::Gaps;

/// Frames that are there, numbered 0, 1, 2 … from `first`: the missing ones take no number. Lets
/// playback count in present frames and map back to frame numbers, and the cache keep its
/// read-ahead window in frames that exist.
#[derive(Clone, Copy, Debug)]
pub struct Dense<'a> {
    pub first: i64,
    pub gaps: &'a Gaps,
}

static NO_GAPS: Gaps = Gaps::new();

impl Dense<'_> {
    /// No gaps: frame numbers are the indices (from 0).
    pub const NONE: Dense<'static> = Dense { first: 0, gaps: &NO_GAPS };

    /// Index of `frame`; for a gap, the index of the next frame that is there. O(log runs).
    pub fn index(&self, frame: i64) -> i64 {
        let before = (self.gaps.below(frame) - self.gaps.below(self.first)).max(0);
        frame - self.first - before
    }

    /// The frame with index `i`. O(log² runs).
    pub fn frame(&self, i: i64) -> i64 {
        let base = self.gaps.below(self.first);
        // The runs that start before the frame: those with at most `i` frames there before them.
        let runs = self.gaps.runs();
        let n = runs.partition_point(|r| r.0 - self.first - (self.gaps.below(r.0) - base) <= i);
        let passed = n.checked_sub(1).map_or(0, |k| (self.gaps.below(runs[k].1 + 1) - base).max(0));
        self.first + i + passed
    }

    /// Index range of the frames that are there inside `range`; `None` if there are none.
    pub fn index_range(&self, range: (i64, i64)) -> Option<(i64, i64)> {
        let (lo, hi) = (self.index(range.0), self.index(range.1 + 1) - 1);
        (lo <= hi).then_some((lo, hi))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_map_both_ways_also_with_long_gaps() {
        let gaps: Gaps = (101..=5000).chain([5010, 5011]).collect();
        let d = Dense { first: 1, gaps: &gaps };
        // 1..=100 are indices 0..=99; 5001 is index 100, then 5002..=5009 (101..=108), 5012 is 109.
        for (i, f) in [(0, 1), (99, 100), (100, 5001), (108, 5009), (109, 5012), (110, 5013)] {
            assert_eq!(d.frame(i), f, "frame {i}");
            assert_eq!(d.index(f), i, "index of {f}");
        }
        assert_eq!(d.index(300), 100, "a gap has the index of the next frame there");
        assert_eq!(d.index_range((50, 6000)), Some((49, 1097)));
    }
}
