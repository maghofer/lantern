//! Where the timeline's ruler puts its ticks and what it writes at them: frame numbers or timecode.

use lantern_core::Timecode;

/// What the ruler counts in.
#[derive(Clone, Copy, Debug)]
pub enum Scale {
    Frames,
    /// Timecode: frame `frame` is `tc`, counted at `fps`.
    Tc { frame: i64, tc: Timecode, fps: f64 },
}

/// One tick: the frame it stands at, and its label for a major one.
#[derive(Clone, Debug, PartialEq)]
pub struct Tick {
    pub frame: i64,
    pub label: Option<String>,
    /// Halfway between two major ticks.
    pub half: bool,
}

/// Timecode's count of labels (`HH:MM:SS:FF` without drops, "nominal") against frames.
struct Count {
    n: i64,
    fps: f64,
    drop: bool,
}

impl Count {
    fn new(fps: f64, drop_frame: bool) -> Count {
        let n = (fps.round() as i64).max(1);
        Count { n, fps, drop: drop_frame && n % 30 == 0 }
    }

    fn day(&self) -> i64 {
        24 * 3600 * self.n
    }

    /// Frames in 24 hours.
    fn real_day(&self) -> i64 {
        if self.drop { self.day() - 2 * (self.n / 30) * 9 * 6 * 24 } else { self.day() }
    }

    fn nominal(&self, frames: i64) -> i64 {
        let tc = Timecode::from_frames(frames.rem_euclid(self.real_day()), self.fps, self.drop);
        frames.div_euclid(self.real_day()) * self.day() + Timecode { drop_frame: false, ..tc }.to_frames(self.fps)
    }

    /// The frame count and timecode at a nominal count; a dropped label moves to the next one there is.
    fn at(&self, nominal: i64) -> (i64, Timecode) {
        let mut tc = Timecode::from_frames(nominal.rem_euclid(self.day()), self.fps, false);
        if self.drop && !tc.minutes.is_multiple_of(10) && tc.seconds == 0 {
            tc.frames = tc.frames.max((2 * (self.n / 30)) as u8);
        }
        tc.drop_frame = self.drop;
        (nominal.div_euclid(self.day()) * self.real_day() + tc.to_frames(self.fps), tc)
    }
}

/// Tick distances to choose from, ascending.
fn steps(scale: &Scale) -> Vec<i64> {
    match scale {
        Scale::Frames => (0..12).flat_map(|e| [1, 2, 5].map(|m| m * 10i64.pow(e))).collect(),
        Scale::Tc { fps, .. } => {
            let n = (fps.round() as i64).max(1);
            let mut v: Vec<i64> = (1..n).filter(|d| n % d == 0).collect();
            v.extend([1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 14400, 21600, 43200, 86400].map(|s| s * n));
            v
        }
    }
}

/// Ticks for the frames `from..=to`, major ones at least `major` frames apart, minor ones at
/// least `minor` frames. Starts at the major tick before `from`, whose label may reach into view.
pub fn ticks(scale: &Scale, from: i64, to: i64, major: f64, minor: f64) -> Vec<Tick> {
    let steps = steps(scale);
    let big = steps.iter().copied().find(|&s| s as f64 >= major).unwrap_or(*steps.last().unwrap_or(&1));
    let small = steps.iter().copied().find(|&s| s as f64 >= minor && big % s == 0).unwrap_or(big).min(big);
    let half = |k: i64| big % 2 == 0 && k.rem_euclid(big) == big / 2;
    let mut out = Vec::new();
    match *scale {
        Scale::Frames => {
            let mut k = from.div_euclid(big) * big;
            while k <= to {
                out.push(Tick { frame: k, label: (k.rem_euclid(big) == 0).then(|| k.to_string()), half: half(k) });
                k += small;
            }
        }
        Scale::Tc { frame, tc, fps } => {
            let c = Count::new(fps, tc.drop_frame);
            // Frame numbers to counts since 00:00:00:00.
            let shift = tc.to_frames(fps) - frame;
            let mut k = c.nominal(from + shift).div_euclid(big) * big;
            loop {
                let (count, at) = c.at(k);
                if count - shift > to {
                    break;
                }
                out.push(Tick { frame: count - shift, label: (k.rem_euclid(big) == 0).then(|| at.to_string()), half: half(k) });
                k += small;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(t: &[Tick]) -> Vec<(i64, &str)> {
        t.iter().filter_map(|t| Some((t.frame, t.label.as_deref()?))).collect()
    }

    #[test]
    fn frames() {
        let t = ticks(&Scale::Frames, 86395, 86412, 7.0, 1.0);
        assert_eq!(labels(&t), [(86390, "86390"), (86400, "86400"), (86410, "86410")]);
        assert!(t.iter().any(|t| t.frame == 86405 && t.half));
        assert_eq!(ticks(&Scale::Frames, 0, 3, 0.5, 0.1).len(), 4, "one tick per frame at most");
        assert_eq!(labels(&ticks(&Scale::Frames, -5, 5, 5.0, 5.0)), [(-5, "-5"), (0, "0"), (5, "5")]);
    }

    #[test]
    fn timecode() {
        let s = Scale::Tc { frame: 1000, tc: Timecode::new(1, 0, 0, 12), fps: 24.0 };
        let t = ticks(&s, 1000, 1040, 20.0, 1.0);
        assert_eq!(labels(&t), [(988, "01:00:00:00"), (1012, "01:00:01:00"), (1036, "01:00:02:00")]);
        // Past midnight the count starts again.
        let s = Scale::Tc { frame: 0, tc: Timecode::new(23, 59, 59, 0), fps: 25.0 };
        assert_eq!(labels(&ticks(&s, 0, 30, 25.0, 25.0)), [(0, "23:59:59:00"), (25, "00:00:00:00")]);
    }

    #[test]
    fn drop_frame_labels_exist() {
        let s = Scale::Tc { frame: 0, tc: Timecode { drop_frame: true, ..Timecode::new(0, 0, 0, 0) }, fps: 29.97 };
        let t = ticks(&s, 0, 17990, 1700.0, 1700.0);
        let l = labels(&t);
        assert_eq!(l[..2], [(0, "00:00:00;00"), (1800, "00:01:00;02")]);
        assert_eq!(*l.last().unwrap(), (17982, "00:10:00;00"));
    }
}
