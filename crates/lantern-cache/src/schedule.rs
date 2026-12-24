//! Pure scheduling policy (no threads, no I/O), so it can be unit tested.
//!
//! `stride` is 1 for normal reading. Drop-frame playback sets it to k so only every k-th frame
//! (counted from the playhead) is read: the share then keeps up with the clock.

/// Eviction/priority score: lower is more important. Frames behind the playhead (relative to
/// the play direction) count three times their distance.
pub fn distance_score(frame: i64, playhead: i64, direction: i64) -> i64 {
    let d = frame - playhead;
    if direction == 0 || d * direction.signum() >= 0 { d.abs() } else { d.abs() * 3 }
}

/// Is `frame` inside the read window that [`order`] walks (ignoring the extent)?
pub fn in_window(frame: i64, playhead: i64, direction: i64, ahead: usize, behind: usize, stride: i64) -> bool {
    let dir = if direction < 0 { -1 } else { 1 };
    let stride = stride.max(1);
    let d = (frame - playhead) * dir;
    if d % stride != 0 {
        return false;
    }
    let steps = d / stride;
    if steps >= 0 { steps as u64 <= ahead as u64 } else { (-steps) as u64 <= behind as u64 }
}

/// Frames in read order: the playhead first, then `ahead` steps forward interleaved with
/// `behind` steps backward (about three ahead for each one behind), each step `stride` frames,
/// all clamped to `extent`.
pub fn order(
    playhead: i64,
    direction: i64,
    extent: (i64, i64),
    ahead: usize,
    behind: usize,
    stride: i64,
) -> impl Iterator<Item = i64> {
    let dir = if direction < 0 { -1 } else { 1 };
    let stride = stride.max(1);
    let (lo, hi) = (extent.0.min(playhead), extent.1.max(playhead));
    let in_range = move |f: &i64| *f >= lo && *f <= hi;
    // Steps past the extent give nothing: stop there rather than walk the whole window (with
    // tiny frames the budget allows billions of them).
    let room = |to: i64| usize::try_from(to / stride).unwrap_or(0);
    let (fwd, back) = if dir > 0 { (room(hi - playhead), room(playhead - lo)) } else { (room(playhead - lo), room(hi - playhead)) };
    let (ahead, behind) = (ahead.min(fwd), behind.min(back));
    let mut a = 1usize;
    let mut b = 1usize;
    let mut first = true;
    std::iter::from_fn(move || {
        if first {
            first = false;
            return Some(playhead);
        }
        // Three forward steps per backward step while both still have room.
        let take_behind = b <= behind && (a > ahead || a > 3 * b);
        if take_behind {
            b += 1;
            Some(playhead - dir * stride * (b as i64 - 1))
        } else if a <= ahead {
            a += 1;
            Some(playhead + dir * stride * (a as i64 - 1))
        } else {
            None
        }
    })
    .filter(in_range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_forward() {
        let v: Vec<_> = order(10, 1, (0, 100), 6, 2, 1).collect();
        assert_eq!(v, vec![10, 11, 12, 13, 9, 14, 15, 16, 8]);
    }

    #[test]
    fn order_backward_and_clamped() {
        let v: Vec<_> = order(2, -1, (0, 100), 4, 1, 1).collect();
        assert_eq!(v, vec![2, 1, 0, 3]);
    }

    #[test]
    fn order_with_stride() {
        let v: Vec<_> = order(10, 1, (0, 100), 4, 1, 3).collect();
        assert_eq!(v, vec![10, 13, 16, 19, 7, 22]);
        let v: Vec<_> = order(10, -1, (0, 100), 3, 0, 2).collect();
        assert_eq!(v, vec![10, 8, 6, 4]);
    }

    #[test]
    fn a_huge_window_stops_at_the_extent() {
        // Tiny frames (a sound file's): the budget fits billions, the extent has a few.
        let v: Vec<_> = order(2, 1, (0, 5), usize::MAX / 2, usize::MAX / 2, 1).collect();
        assert_eq!(v, vec![2, 3, 4, 5, 1, 0]);
        let v: Vec<_> = order(4, -1, (0, 9), 3_000_000_000, 3_000_000_000, 2).collect();
        assert_eq!(v, vec![4, 2, 0, 6, 8]);
        // The same order as an unbounded walk would give, filtered.
        let small: Vec<_> = order(10, 1, (0, 14), 1000, 1000, 1).collect();
        let mut want = vec![10, 11, 12, 13, 9, 14];
        want.extend((0..9).rev());
        assert_eq!(small, want);
    }

    #[test]
    fn nothing_known_yet() {
        let v: Vec<_> = order(500, 1, (500, 500), 0, 0, 1).collect();
        assert_eq!(v, vec![500]);
    }

    #[test]
    fn window_membership_matches_order() {
        for (ph, dir, ahead, behind, stride) in [(10, 1, 6, 2, 1), (10, -1, 5, 3, 1), (0, 1, 0, 0, 1), (10, 1, 5, 2, 3), (10, -1, 4, 1, 2)] {
            let listed: Vec<_> = order(ph, dir, (-100, 100), ahead, behind, stride).collect();
            for f in -20..40 {
                assert_eq!(in_window(f, ph, dir, ahead, behind, stride), listed.contains(&f), "{f} {ph} {dir} {stride}");
            }
        }
    }

    #[test]
    fn scores() {
        assert_eq!(distance_score(12, 10, 1), 2);
        assert_eq!(distance_score(8, 10, 1), 6);
        assert_eq!(distance_score(8, 10, -1), 2);
    }
}
