//! SMPTE timecode.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Timecode {
    pub hours: u8,
    pub minutes: u8,
    pub seconds: u8,
    pub frames: u8,
    pub drop_frame: bool,
}

impl Timecode {
    pub fn new(hours: u8, minutes: u8, seconds: u8, frames: u8) -> Self {
        Self { hours, minutes, seconds, frames, drop_frame: false }
    }

    /// Decode the 32-bit BCD form used by DPX/SMPTE 12M (`0xHHMMSSFF`, flag bits masked).
    /// Returns `None` for the "undefined" pattern or invalid digits.
    pub fn from_bcd(v: u32) -> Option<Self> {
        if v == u32::MAX {
            return None;
        }
        let byte = |shift: u32, tens_mask: u32| -> Option<u8> {
            let b = (v >> shift) & 0xff;
            let tens = (b >> 4) & tens_mask;
            let units = b & 0x0f;
            (units <= 9).then_some((tens * 10 + units) as u8)
        };
        let tc = Self {
            hours: byte(24, 0x3)?,
            minutes: byte(16, 0x7)?,
            seconds: byte(8, 0x7)?,
            frames: byte(0, 0x3)?,
            drop_frame: (v & 0x40) != 0,
        };
        (tc.hours < 24 && tc.minutes < 60 && tc.seconds < 60).then_some(tc)
    }

    pub fn to_bcd(self) -> u32 {
        let enc = |n: u8| -> u32 { (((n / 10) as u32) << 4) | (n % 10) as u32 };
        (enc(self.hours) << 24)
            | (enc(self.minutes) << 16)
            | (enc(self.seconds) << 8)
            | enc(self.frames)
            | if self.drop_frame { 0x40 } else { 0 }
    }

    /// Nominal integer frame rate used for counting (e.g. 23.976 -> 24, 29.97 -> 30).
    fn nominal(fps: f64) -> u32 {
        (fps.round() as u32).max(1)
    }

    /// Total frame count since 00:00:00:00 (non-drop counting; drop frame is applied when flagged).
    pub fn to_frames(self, fps: f64) -> i64 {
        let n = Self::nominal(fps) as i64;
        let total_minutes = self.hours as i64 * 60 + self.minutes as i64;
        let mut frames = ((total_minutes * 60) + self.seconds as i64) * n + self.frames as i64;
        if self.drop_frame && n % 30 == 0 {
            let drop = 2 * (n / 30);
            frames -= drop * (total_minutes - total_minutes / 10);
        }
        frames
    }

    pub fn from_frames(frames: i64, fps: f64, drop_frame: bool) -> Self {
        let n = Self::nominal(fps) as i64;
        let day = 24 * 3600 * n;
        let mut f = frames.rem_euclid(day);
        if drop_frame && n % 30 == 0 {
            let drop = 2 * (n / 30);
            let per_10min = 10 * 60 * n - 9 * drop;
            let per_min = 60 * n - drop;
            let d = f / per_10min;
            let m = f % per_10min;
            f += 9 * drop * d + if m > drop { drop * ((m - drop) / per_min) } else { 0 };
        }
        Self {
            hours: (f / (3600 * n)) as u8,
            minutes: ((f / (60 * n)) % 60) as u8,
            seconds: ((f / n) % 60) as u8,
            frames: (f % n) as u8,
            drop_frame,
        }
    }

    /// Read `HH:MM:SS:FF` as typed or pasted. `;` (or `.` / `,`) before the frames marks drop
    /// frame, as [`Display`](fmt::Display) writes it; `:` and `;` also count between the other
    /// fields. Fields may have one or two digits; the frames are not checked against a rate.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let mut fields = [0u8; 4];
        let mut drop_frame = false;
        let mut rest = text;
        for (i, field) in fields.iter_mut().enumerate() {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=2).contains(&digits) {
                return None;
            }
            *field = rest[..digits].parse().ok()?;
            rest = &rest[digits..];
            if i < 3 {
                let sep = rest.chars().next()?;
                match sep {
                    ':' => {}
                    ';' | '.' | ',' if i == 2 => drop_frame = true,
                    ';' => {}
                    _ => return None,
                }
                rest = &rest[1..];
            }
        }
        let [hours, minutes, seconds, frames] = fields;
        (rest.is_empty() && hours < 24 && minutes < 60 && seconds < 60).then_some(Self { hours, minutes, seconds, frames, drop_frame })
    }

    /// This timecode shifted by `delta` frames.
    pub fn offset(self, delta: i64, fps: f64) -> Self {
        Self::from_frames(self.to_frames(fps) + delta, fps, self.drop_frame)
    }
}

impl fmt::Display for Timecode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sep = if self.drop_frame { ';' } else { ':' };
        write!(
            f,
            "{:02}:{:02}:{:02}{sep}{:02}",
            self.hours, self.minutes, self.seconds, self.frames
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcd_roundtrip() {
        let tc = Timecode::new(1, 2, 3, 4);
        assert_eq!(tc.to_bcd(), 0x01020304);
        assert_eq!(Timecode::from_bcd(0x01020304), Some(tc));
        assert_eq!(Timecode::from_bcd(u32::MAX), None);
        assert_eq!(tc.to_string(), "01:02:03:04");
    }

    #[test]
    fn parses_typed_timecode() {
        assert_eq!(Timecode::parse("01:02:03:04"), Some(Timecode::new(1, 2, 3, 4)));
        assert_eq!(Timecode::parse(" 1:2:3:4\n"), Some(Timecode::new(1, 2, 3, 4)));
        let df = Timecode::parse("00:01:00;02").unwrap();
        assert!(df.drop_frame);
        assert_eq!(df.to_string(), "00:01:00;02");
        assert!(Timecode::parse("00;01;00;02").unwrap().drop_frame);
        assert!(Timecode::parse("10:00:00.12").unwrap().drop_frame);
        for bad in ["", "1234", "01:02:03", "01:02:03:04:05", "24:00:00:00", "00:60:00:00", "001:02:03:04", "01:02:03:04x", "a1:02:03:04"] {
            assert_eq!(Timecode::parse(bad), None, "{bad:?}");
        }
        for tc in [Timecode::new(23, 59, 59, 23), Timecode { drop_frame: true, ..Timecode::new(0, 9, 0, 2) }] {
            assert_eq!(Timecode::parse(&tc.to_string()), Some(tc));
        }
    }

    #[test]
    fn frame_math_24() {
        let tc = Timecode::new(1, 0, 0, 0);
        assert_eq!(tc.to_frames(24.0), 86400);
        assert_eq!(tc.offset(25, 24.0), Timecode::new(1, 0, 1, 1));
        assert_eq!(Timecode::new(0, 0, 0, 0).offset(-1, 24.0), Timecode::new(23, 59, 59, 23));
    }

    #[test]
    fn drop_frame_2997() {
        let fps = 29.97;
        // 00:00:59;29 + 1 frame -> 00:01:00;02 (frames 00 and 01 are dropped)
        let tc = Timecode { drop_frame: true, ..Timecode::new(0, 0, 59, 29) };
        let next = tc.offset(1, fps);
        assert_eq!((next.minutes, next.seconds, next.frames), (1, 0, 2));
        // Minute 10 is not dropped.
        let tc10 = Timecode { drop_frame: true, ..Timecode::new(0, 9, 59, 29) };
        let n10 = tc10.offset(1, fps);
        assert_eq!((n10.minutes, n10.seconds, n10.frames), (10, 0, 0));
        for f in [0i64, 1799, 1800, 17982, 17983, 107892] {
            assert_eq!(Timecode::from_frames(f, fps, true).to_frames(fps), f);
        }
    }
}
