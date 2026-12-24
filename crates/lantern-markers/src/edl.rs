//! DaVinci Resolve's marker EDL ("Timeline Markers to EDL…", imported again with "Timeline Markers
//! from EDL…"), written and read.
//!
//! The format, as Resolve 20.3 writes it (see `tests/fixtures`):
//!
//! ```text
//! TITLE: Timeline 10
//! FCM: NON-DROP FRAME
//!
//! 001  001      V     C        00:00:12:04 00:00:12:05 00:00:12:04 00:00:12:05
//! the comment |C:ResolveColorRed |M:the name |D:1
//!
//! ```
//!
//! UTF-8, CRLF. One event per marker, sorted by time, one frame long; the length of a range marker
//! is `D:` (frames). The comment comes first on the second line and may span several lines (bare
//! LF inside). **Tags are not escaped**, so they are read from the right. `FCM: DROP FRAME` files
//! still write `:` in their timecodes.

use lantern_core::Timecode;

use crate::model::{Colour, Marker};

/// What the EDL's timecodes are relative to.
#[derive(Clone, Debug, PartialEq)]
pub struct EdlSettings {
    /// The `TITLE:` line (Resolve uses the file name).
    pub title: String,
    pub fps: f64,
    pub drop_frame: bool,
    /// Timecode of frame 0 of the markers' media (the timeline start, in Resolve's terms).
    pub start: Timecode,
}

impl EdlSettings {
    fn start_frames(&self) -> i64 {
        Timecode { drop_frame: self.drop_frame, ..self.start }.to_frames(self.fps)
    }

    /// Timecode of a marker frame.
    pub fn tc_of(&self, frame: i64) -> Timecode {
        Timecode::from_frames(self.start_frames() + frame, self.fps, self.drop_frame)
    }

    /// Frame of a timecode (negative: before the media's start). Timecode is a clock of one day, so
    /// the answer is the one nearest the start (a start just before midnight still works).
    pub fn frame_of(&self, tc: Timecode) -> i64 {
        let nominal = self.fps.round().max(1.0) as u8;
        let day = Timecode { hours: 23, minutes: 59, seconds: 59, frames: nominal - 1, drop_frame: self.drop_frame }.to_frames(self.fps) + 1;
        let d = (Timecode { drop_frame: self.drop_frame, ..tc }.to_frames(self.fps) - self.start_frames()).rem_euclid(day);
        if d > day / 2 { d - day } else { d }
    }
}

fn fmt_tc(tc: Timecode) -> String {
    format!("{:02}:{:02}:{:02}:{:02}", tc.hours, tc.minutes, tc.seconds, tc.frames)
}

/// Write markers as a Resolve marker EDL (sorted by frame, as Resolve does).
pub fn write(markers: &[Marker], s: &EdlSettings) -> String {
    let mut sorted: Vec<&Marker> = markers.iter().collect();
    sorted.sort_by_key(|m| (m.frame, m.id));
    let mut out = String::new();
    out.push_str(&format!("TITLE: {}\r\n", s.title));
    out.push_str(if s.drop_frame { "FCM: DROP FRAME\r\n\r\n" } else { "FCM: NON-DROP FRAME\r\n\r\n" });
    for (i, m) in sorted.iter().enumerate() {
        let tc_in = fmt_tc(s.tc_of(m.frame));
        let tc_out = fmt_tc(s.tc_of(m.frame + 1));
        out.push_str(&format!("{:03}  001      V     C        {tc_in} {tc_out} {tc_in} {tc_out}  \r\n", i + 1));
        let comment = m.comment.replace("\r\n", "\n");
        let name = m.name.replace(['\r', '\n'], " ");
        out.push_str(&format!("{comment} |C:ResolveColor{} |M:{name} |D:{}\r\n\r\n", m.colour.name(), m.duration.max(1)));
    }
    out
}

/// One marker as the EDL has it: a timecode, not yet a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdlMarker {
    pub tc: Timecode,
    pub colour: Colour,
    pub name: String,
    pub comment: String,
    pub duration: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Parsed {
    pub title: String,
    pub drop_frame: bool,
    pub markers: Vec<EdlMarker>,
}

impl EdlMarker {
    /// The marker at the frame its timecode has in `s`'s media.
    pub fn to_marker(&self, s: &EdlSettings) -> Marker {
        Marker {
            id: 0,
            frame: s.frame_of(self.tc),
            duration: self.duration.max(1),
            name: self.name.clone(),
            comment: self.comment.clone(),
            colour: self.colour,
            created: 0,
            modified: 0,
        }
    }
}

/// Read a marker EDL. Tolerant: CRLF or LF, events that are not markers (no Resolve colour tag) are
/// skipped, missing `M:` / `D:` tags default to an empty name and one frame.
pub fn parse(text: &str) -> Parsed {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parsed = Parsed::default();
    let mut current: Option<(Timecode, Vec<&str>)> = None;

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(tc) = event_record_in(line) {
            flush(&mut parsed, current.take());
            current = Some((tc, Vec::new()));
            continue;
        }
        match &mut current {
            None => header(&mut parsed, line),
            Some((_, lines)) => {
                if lines.is_empty() && line.trim().is_empty() {
                    continue;
                }
                lines.push(line);
                if ends_with_duration_tag(line) {
                    flush(&mut parsed, current.take());
                }
            }
        }
    }
    flush(&mut parsed, current.take());
    // The FCM line decides how the timecodes are read.
    if parsed.drop_frame {
        for m in &mut parsed.markers {
            m.tc.drop_frame = true;
        }
    }
    parsed
}

fn header(p: &mut Parsed, line: &str) {
    if let Some(t) = line.strip_prefix("TITLE:") {
        p.title = t.trim().to_string();
    } else if let Some(f) = line.strip_prefix("FCM:") {
        p.drop_frame = f.trim().eq_ignore_ascii_case("DROP FRAME");
    }
}

fn flush(p: &mut Parsed, cur: Option<(Timecode, Vec<&str>)>) {
    let Some((tc, lines)) = cur else { return };
    let mut text = lines.join("\n");
    while text.ends_with('\n') {
        text.pop();
    }
    if let Some((colour, name, comment, duration)) = tags(&text) {
        p.markers.push(EdlMarker { tc, colour, name, comment, duration });
    }
}

/// `001  001  V  C  tc tc tc tc`: the record-in timecode of an event line.
fn event_record_in(line: &str) -> Option<Timecode> {
    let t: Vec<&str> = line.split_whitespace().collect();
    if t.len() != 8 || !t[0].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let tcs: Vec<Timecode> = t[4..].iter().map(|s| parse_tc(s)).collect::<Option<_>>()?;
    Some(tcs[2])
}

fn parse_tc(s: &str) -> Option<Timecode> {
    let parts: Vec<&str> = s.split([':', ';']).collect();
    if parts.len() != 4 {
        return None;
    }
    let n: Vec<u8> = parts.iter().map(|p| p.parse::<u8>().ok()).collect::<Option<_>>()?;
    Some(Timecode::new(n[0], n[1], n[2], n[3]))
}

fn ends_with_duration_tag(line: &str) -> bool {
    let l = line.trim_end();
    match l.rfind("|D:") {
        Some(i) => l.len() > i + 3 && l[i + 3..].bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Split `<comment> |C:ResolveColorX |M:<name> |D:<n>` from the right (nothing is escaped).
fn tags(text: &str) -> Option<(Colour, String, String, i64)> {
    let (end, duration) = match text.rfind("|D:") {
        Some(i) if text[i + 3..].trim().bytes().all(|b| b.is_ascii_digit()) && !text[i + 3..].trim().is_empty() => {
            (i, text[i + 3..].trim().parse::<i64>().unwrap_or(1))
        }
        _ => (text.len(), 1),
    };
    let m_idx = text[..end].rfind("|M:");
    let c_idx = text[..m_idx.unwrap_or(end)].rfind("|C:")?;
    let colour_text = text[c_idx + 3..m_idx.unwrap_or(end)].trim();
    if !colour_text.starts_with("ResolveColor") {
        return None;
    }
    let colour = Colour::from_name(colour_text).unwrap_or_default();
    let one_space = |s: &str| s.strip_suffix(' ').unwrap_or(s).to_string();
    let comment = one_space(&text[..c_idx]);
    let name = m_idx.map(|m| one_space(&text[m + 3..end])).unwrap_or_default();
    Some((colour, name, comment, duration.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(fps: f64, df: bool, start: Timecode) -> EdlSettings {
        EdlSettings { title: "t".into(), fps, drop_frame: df, start }
    }

    fn m(frame: i64, colour: Colour, name: &str, comment: &str, duration: i64) -> Marker {
        Marker { id: 0, frame, duration, name: name.into(), comment: comment.into(), colour, created: 0, modified: 0 }
    }

    #[test]
    fn tags_are_read_from_the_right() {
        let (c, n, k, d) = tags("note with | pipe and |M:fake |D:99 |C:ResolveColorRed tags |C:ResolveColorYellow |M:Pipe | in name |D:1").unwrap();
        assert_eq!(c, Colour::Yellow);
        assert_eq!(n, "Pipe | in name");
        assert_eq!(k, "note with | pipe and |M:fake |D:99 |C:ResolveColorRed tags");
        assert_eq!(d, 1);
        // Empty comment: the line starts with one space.
        let (_, n, k, _) = tags(" |C:ResolveColorBlue |M:Empty note |D:1").unwrap();
        assert_eq!((n.as_str(), k.as_str()), ("Empty note", ""));
        // A name that contains a colour tag.
        let (c, n, _, _) = tags("x |C:ResolveColorRed |M:a |C:ResolveColorBlue b |D:3").unwrap();
        assert_eq!((c, n.as_str()), (Colour::Red, "a |C:ResolveColorBlue b"));
        // Not a marker.
        assert!(tags("* FROM CLIP NAME: x.mp4").is_none());
        // Tolerant: no D, no M.
        let (c, n, k, d) = tags("hello |C:ResolveColorGreen").unwrap();
        assert_eq!((c, n.as_str(), k.as_str(), d), (Colour::Green, "", "hello", 1));
    }

    #[test]
    fn write_then_parse() {
        let s = settings(25.0, false, Timecode::new(1, 0, 0, 0));
        let ms = vec![
            m(300, Colour::Purple, "range", "long\nnote with | pipe", 9617),
            m(0, Colour::Red, "first", "", 1),
            m(25, Colour::Cream, "Ünï", "tab\there", 1),
        ];
        let text = write(&ms, &s);
        assert!(text.starts_with("TITLE: t\r\nFCM: NON-DROP FRAME\r\n\r\n001  001      V     C        01:00:00:00 01:00:00:01 01:00:00:00 01:00:00:01  \r\n"));
        let p = parse(&text);
        assert_eq!(p.title, "t");
        assert_eq!(p.markers.len(), 3);
        let back: Vec<Marker> = p.markers.iter().map(|e| e.to_marker(&s)).collect();
        assert_eq!(back[0], ms[1]);
        assert_eq!(back[1], ms[2]);
        assert_eq!(back[2], ms[0]);
    }

    #[test]
    fn drop_frame_writes_colons_and_reads_back() {
        let s = settings(29.97, true, Timecode::new(1, 0, 0, 0));
        // Across a dropped minute boundary: frame 1800 of the media is 01:01:00;02.
        let ms = vec![m(1799, Colour::Blue, "a", "", 1), m(1800, Colour::Green, "b", "", 1)];
        let text = write(&ms, &s);
        assert!(text.contains("FCM: DROP FRAME"));
        assert!(text.contains("01:00:59:29") && text.contains("01:01:00:02"), "{text}");
        let p = parse(&text);
        assert!(p.drop_frame);
        let back: Vec<Marker> = p.markers.iter().map(|e| e.to_marker(&s)).collect();
        assert_eq!(back[0].frame, 1799);
        assert_eq!(back[1].frame, 1800);
    }

    #[test]
    fn a_start_just_before_midnight_still_maps_back() {
        // Frame 0 is 23:59:59:24 (the media starts one frame before midnight).
        let s = settings(25.0, false, Timecode::new(23, 59, 59, 24));
        for f in [0, 1, 9, 400, 90_000] {
            assert_eq!(s.frame_of(s.tc_of(f)), f);
        }
        assert_eq!(s.frame_of(Timecode::new(23, 59, 59, 20)), -4);
    }

    #[test]
    fn lf_files_and_foreign_events_are_tolerated() {
        let text = "TITLE: x\nFCM: NON-DROP FRAME\n\n001  AX  V  C  00:00:00:00 00:00:12:00 01:00:00:00 01:00:12:00\n* FROM CLIP NAME: a.mp4\n\n002  001      V     C        01:00:00:05 01:00:00:06 01:00:00:05 01:00:00:06\nhi |C:ResolveColorSky |M:n |D:2\n";
        let p = parse(text);
        assert_eq!(p.markers.len(), 1);
        assert_eq!(p.markers[0].colour, Colour::Sky);
        assert_eq!(p.markers[0].duration, 2);
        assert_eq!(p.markers[0].tc, Timecode::new(1, 0, 0, 5));
    }
}
