//! Playback policy: what to read and show when storage is too slow.
//!
//! Pure functions (no threads, no clock of their own), so the decisions are unit tested. The UI
//! feeds in the loader's measurements each frame and acts on the answer.

use std::time::Duration;

/// Reads are planned with this share of the measured rate, as a safety margin.
const RATE_MARGIN: f64 = 0.9;

/// Realtime playback reads every frame while at least this much is buffered ahead: a buffer the
/// user waited for plays without dropping a frame, and reading on extends it.
const BUFFER_SECS: f64 = 1.0;

/// The slower of two read rates (A and B playing together; one not measured yet: the other).
pub fn slower(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

/// The most pictures a second realtime playback shows; faster clocks (shuttling at 8×, 32×)
/// show every k-th frame and read only those.
pub const MAX_SHOWN_FPS: f64 = 60.0;

/// The fewest frames realtime playback moves on per picture at `fps`: 1 up to
/// [`MAX_SHOWN_FPS`], more above.
pub fn shown_stride(fps: f64) -> i64 {
    ((fps / MAX_SHOWN_FPS).ceil() as i64).max(1)
}

/// Realtime playback reads every k-th frame so storage keeps up with the clock: k = 1 while
/// `buffered` frames ahead of the clock cover [`BUFFER_SECS`], else from the measured read rate;
/// never below [`shown_stride`], and at most 12 times that.
pub fn drop_stride(fps: f64, read_fps: Option<f64>, buffered: usize) -> i64 {
    let min = shown_stride(fps);
    if min == 1 && buffered as f64 >= fps * BUFFER_SECS {
        return 1;
    }
    match read_fps.filter(|r| *r > 0.0) {
        None => min,
        Some(r) => ((fps / (r * RATE_MARGIN)).ceil() as i64).clamp(min, 12 * min),
    }
}

/// Frames to look ahead for [`drop_stride`]'s buffer test (none when it does not apply).
pub fn buffer_probe(fps: f64) -> usize {
    if shown_stride(fps) > 1 { 0 } else { (fps * BUFFER_SECS).ceil() as usize }
}

/// One press of a shuttle key (J: `press` −1, L: +1) on the speed ladder
/// −2^max … −2× −1× | 1× 2× … 2^max×. `now` is (direction, n) for 2^n× in that direction, `None`
/// when stopped. Pressing towards the way it plays doubles the speed (up to 2^max); pressing
/// against it halves it, and at 1× turns round to 1× the other way. Stopped: 1× towards `press`.
pub fn shuttle_step(now: Option<(i64, u8)>, press: i64, max: u8) -> (i64, u8) {
    let press = if press < 0 { -1 } else { 1 };
    match now {
        None => (press, 0),
        Some((dir, n)) if dir.signum() == press => (press, (n + 1).min(max)),
        Some((dir, n)) if n > 0 => (dir.signum(), n - 1),
        Some(_) => (press, 0),
    }
}

/// The frame the clock is at: `elapsed` after `origin`, looping inside `range`.
pub fn clock_frame(origin: i64, elapsed: Duration, fps: f64, direction: i64, range: (i64, i64)) -> i64 {
    let (lo, hi) = range;
    let len = (hi - lo + 1).max(1);
    let steps = (elapsed.as_secs_f64() * fps).floor() as i64;
    lo + (origin - lo + direction.signum() * steps).rem_euclid(len)
}

/// How long until the clock reaches its next frame, `position` being where it is now, in frames
/// (with the fraction). Rates above [`MAX_SHOWN_FPS`] are shown at that rate.
pub fn until_next_frame(position: f64, fps: f64) -> Duration {
    if fps > MAX_SHOWN_FPS {
        return Duration::from_secs_f64(1.0 / MAX_SHOWN_FPS);
    }
    let left = 1.0 - (position - position.floor());
    // A little past the edge, so the clock has surely moved on.
    Duration::from_secs_f64(left / fps.max(0.1)) + Duration::from_micros(200)
}

/// First frame of the read grid (`origin` + multiples of `stride`) at or after `target` in the
/// play direction.
pub fn grid_at_or_after(target: i64, origin: i64, stride: i64, direction: i64) -> i64 {
    let k = stride.max(1);
    let dir = if direction < 0 { -1 } else { 1 };
    let d = (target - origin) * dir;
    let steps = d.div_euclid(k) + i64::from(d.rem_euclid(k) != 0);
    origin + dir * steps * k
}

/// Drop-frame display: the newest frame at or before `target` that is `ready` (its picture is in, or
/// it is known to be missing or unreadable, which is shown too), looking back at most `lookback` frames; `None` if there is none (keep showing what is on screen).
pub fn newest_ready(target: i64, direction: i64, lookback: i64, range: (i64, i64), ready: impl Fn(i64) -> bool) -> Option<i64> {
    let dir = if direction < 0 { -1 } else { 1 };
    (0..=lookback.max(0)).map(|i| target - dir * i).take_while(|f| *f >= range.0 && *f <= range.1).find(|f| ready(*f))
}

// --- Skipping gaps ----------------------------------------------------------------------------
//
// With "skip gaps" on, playback and stepping treat the frames that are missing (`gaps`) as not there, so a gapped sequence plays as one continuous one.
// Frame numbers, timecode and keycode stay the real ones.

/// The frame played after `current` in `dir`, looping inside `range` and passing over the gaps
/// (`current` itself if nothing else in the range is there).
pub fn next_present(current: i64, dir: i64, range: (i64, i64), gaps: &Gaps) -> i64 {
    let dir = if dir < 0 { -1 } else { 1 };
    let mut f = current + dir;
    // A gap, the wrap to the other end, and a gap there: after that nothing in the range is there.
    for _ in 0..3 {
        if f > range.1 {
            f = range.0;
        } else if f < range.0 {
            f = range.1;
        }
        match gaps.run_at(f) {
            None => return f,
            Some((a, b)) => f = if dir > 0 { b + 1 } else { a - 1 },
        }
    }
    current
}

pub use lantern_core::{Dense, Gaps};

/// `n` frames that are there after (or, negative, before) `current`, staying inside `bounds` (no
/// looping): stepping with the arrow keys. From a gap, the first step lands on the nearest
/// frame in that direction.
pub fn step_present(current: i64, n: i64, bounds: (i64, i64), gaps: &Gaps) -> i64 {
    let d = Dense { first: bounds.0, gaps };
    let Some((lo, hi)) = d.index_range(bounds) else { return current };
    let base = d.index(current);
    let i = match (gaps.contains(current), n.signum()) {
        (true, 1) => base + n - 1,
        (true, -1) => base + n,
        _ => base + n,
    };
    d.frame(i.clamp(lo, hi))
}

/// `frame` if it is there, else the nearest frame that is, looking first in `dir` and then the
/// other way (inside `bounds`).
pub fn nearest_present(frame: i64, dir: i64, bounds: (i64, i64), gaps: &Gaps) -> i64 {
    let Some((a, b)) = gaps.run_at(frame) else { return frame };
    let (before, after) = (a - 1, b + 1);
    let there = |f: &i64| (bounds.0..=bounds.1).contains(f);
    let order = if dir < 0 { [before, after] } else { [after, before] };
    order.into_iter().find(there).unwrap_or(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stride_for_drop_frames() {
        assert_eq!(drop_stride(25.0, None, 0), 1);
        assert_eq!(drop_stride(25.0, Some(40.0), 0), 1);
        assert_eq!(drop_stride(25.0, Some(11.6), 0), 3); // 25 / 10.44 = 2.4
        assert_eq!(drop_stride(25.0, Some(0.5), 0), 12);
        // A second buffered ahead: every frame, however slow the storage.
        assert_eq!(drop_stride(25.0, Some(0.5), 24), 12);
        assert_eq!(drop_stride(25.0, Some(0.5), 25), 1);
        assert_eq!(buffer_probe(25.0), 25);
        assert_eq!(buffer_probe(23.976), 24);
        assert_eq!(slower(Some(30.0), Some(12.0)), Some(12.0));
        assert_eq!(slower(None, Some(12.0)), Some(12.0));
        assert_eq!(slower(None, None), None);
    }

    #[test]
    fn fast_clocks_show_every_kth_frame() {
        assert_eq!(shown_stride(25.0), 1);
        assert_eq!(shown_stride(60.0), 1);
        assert_eq!(shown_stride(48.0 * 2.0), 2);
        assert_eq!(shown_stride(24.0 * 32.0), 13);
        // Fast storage: just the pictures shown; buffered frames do not bring it down to 1.
        assert_eq!(drop_stride(768.0, Some(2000.0), 10_000), 13);
        assert_eq!(drop_stride(768.0, None, 0), 13);
        // Slow storage: coarser still, up to 12 × the shown stride.
        assert_eq!(drop_stride(768.0, Some(11.6), 0), 74);
        assert_eq!(drop_stride(768.0, Some(0.5), 0), 156);
        assert_eq!(buffer_probe(768.0), 0);
        assert_eq!(buffer_probe(50.0), 50);
    }

    #[test]
    fn shuttle_walks_one_ladder() {
        let (j, l) = (-1, 1);
        assert_eq!(shuttle_step(None, l, 5), (1, 0));
        assert_eq!(shuttle_step(None, j, 5), (-1, 0));
        // L from 1× forward up to 32×, and no further.
        let mut s = (1, 0);
        for n in 1..=5 {
            s = shuttle_step(Some(s), l, 5);
            assert_eq!(s, (1, n));
        }
        assert_eq!(shuttle_step(Some(s), l, 5), (1, 5));
        // J from 4× forward: 2×, 1×, then 1× back, 2× back ...
        let mut s = (1, 2);
        let mut seen = Vec::new();
        for _ in 0..5 {
            s = shuttle_step(Some(s), j, 5);
            seen.push(s);
        }
        assert_eq!(seen, [(1, 1), (1, 0), (-1, 0), (-1, 1), (-1, 2)]);
        // And L takes it back the same way.
        assert_eq!(shuttle_step(Some((-1, 1)), l, 5), (-1, 0));
        assert_eq!(shuttle_step(Some((-1, 0)), l, 5), (1, 0));
    }

    #[test]
    fn clock_loops_in_range() {
        let s = Duration::from_secs;
        assert_eq!(clock_frame(100, s(0), 25.0, 1, (0, 999)), 100);
        assert_eq!(clock_frame(100, s(2), 25.0, 1, (0, 999)), 150);
        assert_eq!(clock_frame(190, s(1), 25.0, 1, (100, 199)), 115);
        assert_eq!(clock_frame(105, s(1), 25.0, -1, (100, 199)), 180);
        assert_eq!(clock_frame(100, Duration::from_millis(39), 25.0, 1, (0, 999)), 100);
    }

    #[test]
    fn grid_and_newest_ready() {
        assert_eq!(grid_at_or_after(100, 100, 3, 1), 100);
        assert_eq!(grid_at_or_after(101, 100, 3, 1), 103);
        assert_eq!(grid_at_or_after(103, 100, 3, 1), 103);
        assert_eq!(grid_at_or_after(98, 100, 3, -1), 97);
        let ready = |f: i64| f % 3 == 1; // 100, 103, 106 ...
        assert_eq!(newest_ready(105, 1, 6, (0, 999), ready), Some(103));
        assert_eq!(newest_ready(105, 1, 1, (0, 999), ready), None);
        assert_eq!(newest_ready(101, -1, 6, (0, 999), ready), Some(103));
        assert_eq!(newest_ready(1, 1, 6, (0, 999), |_| false), None);
    }

    #[test]
    fn wakes_when_the_next_frame_is_due() {
        let ms = |p, fps| until_next_frame(p, fps).as_secs_f64() * 1000.0;
        // 24 fps, half way through frame 10: half a frame left, not a whole one.
        assert!((ms(10.5, 24.0) - 20.83).abs() < 0.5);
        assert!((ms(10.0, 24.0) - 41.67).abs() < 0.5);
        assert!(ms(10.999, 24.0) < 1.0);
        // Shuttling at 32x: as often as pictures are shown.
        assert!((ms(3.2, 768.0) - 1000.0 / MAX_SHOWN_FPS).abs() < 0.1);
    }
    #[test]
    fn next_present_passes_gaps_and_loops() {
        let gaps: Gaps = [3, 4, 9].into_iter().collect();
        let r = (1, 10);
        assert_eq!(next_present(2, 1, r, &gaps), 5);
        assert_eq!(next_present(5, -1, r, &gaps), 2);
        assert_eq!(next_present(8, 1, r, &gaps), 10);
        assert_eq!(next_present(10, 1, r, &gaps), 1, "loops to the in point");
        assert_eq!(next_present(1, -1, r, &gaps), 10);
        // The range ends on gaps: the loop lands on frames that are there.
        assert_eq!(next_present(8, 1, (3, 9), &gaps), 5);
        assert_eq!(next_present(5, -1, (3, 9), &gaps), 8, "from the first frame there back to the last there");
        // Nothing there but the current frame: it stays.
        assert_eq!(next_present(3, 1, (3, 4), &Gaps::from_runs(vec![(3, 4)])), 3);
        // No gaps: plain stepping.
        assert_eq!(next_present(4, 1, r, &Gaps::new()), 5);
    }

    #[test]
    fn dense_indices_map_both_ways() {
        let gaps: Gaps = [3, 4, 9].into_iter().collect();
        let d = Dense { first: 1, gaps: &gaps };
        // Frames 1 2 5 6 7 8 10 are there: indices 0..=6.
        let there = [1, 2, 5, 6, 7, 8, 10];
        for (i, f) in there.iter().enumerate() {
            assert_eq!(d.index(*f), i as i64, "index of {f}");
            assert_eq!(d.frame(i as i64), *f, "frame {i}");
        }
        assert_eq!(d.index(3), 2, "a gap has the index of the next frame there");
        assert_eq!(d.index_range((1, 10)), Some((0, 6)));
        assert_eq!(d.index_range((3, 9)), Some((2, 5)), "5..=8");
        assert_eq!(d.index_range((3, 4)), None);
        let none = Dense::NONE;
        assert_eq!((none.index(7), none.frame(7)), (7, 7));
        // A first frame other than 0, and gaps below it are ignored.
        let d = Dense { first: 100, gaps: &[50, 102].into_iter().collect() };
        assert_eq!((d.index(103), d.frame(2)), (2, 103));
    }

    #[test]
    fn a_gap_of_any_length_is_passed_at_once() {
        let end = 900_000_000_000_000;
        let gaps = Gaps::between(&[1, 2, end]);
        let r = (1, end);
        assert_eq!((next_present(2, 1, r, &gaps), next_present(end, -1, r, &gaps), next_present(end, 1, r, &gaps)), (end, 2, 1));
        assert_eq!((step_present(1, 2, r, &gaps), nearest_present(77, -1, r, &gaps)), (end, 2));
    }

    #[test]
    fn stepping_counts_frames_that_are_there() {
        let gaps: Gaps = [3, 4, 9].into_iter().collect();
        let b = (1, 10);
        assert_eq!(step_present(2, 1, b, &gaps), 5);
        assert_eq!(step_present(5, -1, b, &gaps), 2);
        assert_eq!(step_present(1, 10, b, &gaps), 10, "clamped at the end, no looping");
        assert_eq!(step_present(1, -1, b, &gaps), 1);
        assert_eq!(step_present(2, 3, b, &gaps), 7);
        assert_eq!(step_present(10, -4, b, &gaps), 5);
        // From a gap the first step goes to the nearest frame in that direction.
        assert_eq!(step_present(3, 1, b, &gaps), 5);
        assert_eq!(step_present(3, -1, b, &gaps), 2);
        assert_eq!(step_present(9, 1, b, &gaps), 10);
        assert_eq!(step_present(5, 0, b, &gaps), 5);
        assert_eq!(nearest_present(4, 1, b, &gaps), 5);
        assert_eq!(nearest_present(4, -1, b, &gaps), 2);
        assert_eq!(nearest_present(7, 1, b, &gaps), 7);
        assert_eq!(nearest_present(10, 1, b, &Gaps::from_runs(vec![(10, 10)])), 9, "nothing ahead: looks back");
    }
}
