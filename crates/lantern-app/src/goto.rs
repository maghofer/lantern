//! Going to a frame number or timecode that was typed into the bottom bar or pasted (Ctrl+V).

use lantern_core::Timecode;

/// Where a typed or pasted text points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Frame(i64),
    Tc(Timecode),
}

/// Read a frame number (`1234`, `#1234`, `frame 1234`, `FR 1234`) or a timecode (`01:00:00:00`,
/// `TC 01:00:00;12`). Anything else, a sentence with a number in it included, is `None`, so a
/// paste of unrelated text never moves the playhead.
pub fn parse(text: &str) -> Option<Target> {
    let t = text.trim();
    let strip = |t: &'static str, s: &str| -> Option<String> {
        s.get(..t.len()).filter(|p| p.eq_ignore_ascii_case(t)).map(|_| s[t.len()..].trim_start().to_string())
    };
    if let Some(rest) = strip("tc", t) {
        return Timecode::parse(&rest).map(Target::Tc);
    }
    let t = strip("frame", t).or_else(|| strip("fr", t)).or_else(|| t.strip_prefix('#').map(str::to_string)).unwrap_or_else(|| t.to_string());
    if let Some(tc) = Timecode::parse(&t) {
        return Some(Target::Tc(tc));
    }
    let digits = t.strip_prefix('-').unwrap_or(&t);
    if digits.is_empty() || digits.len() > 12 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok().map(Target::Frame)
}

/// The frame a target is. A timecode is counted from `here` (a frame and its timecode), in the
/// timecode's counting (drop frame or not) of the media; `None` without timecode.
pub fn resolve(target: Target, here: Option<(i64, Timecode)>, fps: f64) -> Option<i64> {
    match target {
        Target::Frame(f) => Some(f),
        Target::Tc(tc) => {
            let (frame, now) = here?;
            let tc = Timecode { drop_frame: now.drop_frame, ..tc };
            Some(frame + tc.to_frames(fps) - now.to_frames(fps))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_frames_and_timecodes() {
        assert_eq!(parse("1234"), Some(Target::Frame(1234)));
        assert_eq!(parse("  86400\r\n"), Some(Target::Frame(86400)));
        assert_eq!(parse("#17"), Some(Target::Frame(17)));
        assert_eq!(parse("Frame 17"), Some(Target::Frame(17)));
        assert_eq!(parse("FR 17"), Some(Target::Frame(17)));
        assert_eq!(parse("-3"), Some(Target::Frame(-3)));
        assert_eq!(parse("01:00:00:00"), Some(Target::Tc(Timecode::new(1, 0, 0, 0))));
        assert_eq!(parse("TC 01:00:00:05"), Some(Target::Tc(Timecode::new(1, 0, 0, 5))));
        assert_eq!(parse("tc01:00:00:05"), Some(Target::Tc(Timecode::new(1, 0, 0, 5))));
        for bad in ["", "-", "abc", "12 frames", "1,234", "1.5", "frame", "TC 1234", "C:\\scans\\a_0001.dpx", "99999999999999"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn timecode_counts_from_the_frame_on_screen() {
        let here = Some((1000, Timecode::new(1, 0, 0, 0)));
        assert_eq!(resolve(Target::Tc(Timecode::new(1, 0, 1, 0)), here, 24.0), Some(1024));
        assert_eq!(resolve(Target::Tc(Timecode::new(0, 59, 59, 23)), here, 24.0), Some(999));
        assert_eq!(resolve(Target::Tc(Timecode::new(1, 0, 0, 0)), None, 24.0), None);
        assert_eq!(resolve(Target::Frame(5), None, 24.0), Some(5));
        // Drop frame media: a pasted non-drop timecode is counted as drop frame.
        let df = Some((0, Timecode { drop_frame: true, ..Timecode::new(0, 0, 59, 29) }));
        assert_eq!(resolve(Target::Tc(Timecode::new(0, 1, 0, 2)), df, 29.97), Some(1));
    }
}
