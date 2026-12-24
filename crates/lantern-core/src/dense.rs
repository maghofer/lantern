//! Frames that are there, numbered without the gaps.

/// Frames that are there, numbered 0, 1, 2 … from `first`: the gaps (missing frame numbers, sorted,
/// no duplicates) take no number. Lets playback count in present frames and map back to frame
/// numbers, and the cache keep its read-ahead window in frames that exist.
#[derive(Clone, Copy, Debug)]
pub struct Dense<'a> {
    pub first: i64,
    pub gaps: &'a [i64],
}

impl Dense<'_> {
    /// No gaps: frame numbers are the indices (from 0).
    pub const NONE: Dense<'static> = Dense { first: 0, gaps: &[] };

    fn gaps_below_first(&self) -> usize {
        self.gaps.partition_point(|g| *g < self.first)
    }

    /// Index of `frame`; for a gap, the index of the next frame that is there. O(log gaps).
    pub fn index(&self, frame: i64) -> i64 {
        let before = self.gaps.partition_point(|g| *g < frame).saturating_sub(self.gaps_below_first());
        frame - self.first - before as i64
    }

    /// The frame with index `i`. O(log gaps) per run of gaps.
    pub fn frame(&self, i: i64) -> i64 {
        let base = self.gaps_below_first();
        let mut f = self.first + i;
        loop {
            let c = self.gaps.partition_point(|g| *g <= f).saturating_sub(base) as i64;
            let next = self.first + i + c;
            if next == f {
                return f;
            }
            f = next;
        }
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
        let gaps: Vec<i64> = (101..=5000).chain([5010, 5011]).collect();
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
