//! The markers code against real DaVinci Resolve 20.3 exports (`tests/fixtures`).

use lantern_core::Timecode;
use lantern_markers::edl::{self, EdlSettings};
use lantern_markers::{Colour, Marker};

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    String::from_utf8(std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))).unwrap()
}

fn read(name: &str, s: &EdlSettings) -> Vec<Marker> {
    edl::parse(&fixture(name)).markers.iter().map(|m| m.to_marker(s)).collect()
}

fn settings(title: &str, fps: f64, df: bool, start: Timecode) -> EdlSettings {
    EdlSettings { title: title.into(), fps, drop_frame: df, start }
}

/// What every generated fixture holds, as frames from the timeline start (25 markers).
fn check_generated(markers: &[Marker]) {
    assert_eq!(markers.len(), 25);
    let by_name = |n: &str| markers.iter().find(|m| m.name == n).unwrap_or_else(|| panic!("no marker named {n:?}"));
    // The 16 colours at frames 4, 12, 20, ... in the order of Resolve's dialog.
    for (i, c) in Colour::ALL.into_iter().enumerate() {
        let m = by_name(&format!("Colour {}", c.name()));
        assert_eq!((m.frame, m.colour, m.comment.as_str(), m.duration), (4 + 8 * i as i64, c, format!("note for {}", c.name()).as_str(), 1));
    }
    assert_eq!(by_name("At first frame").frame, 0);
    assert_eq!(by_name("At last frame").colour, Colour::Cocoa);
    let empty = by_name("Empty note");
    assert_eq!((empty.comment.as_str(), empty.colour, empty.frame), ("", Colour::Blue, 140));
    assert_eq!(by_name("Name, with comma; and semicolon").comment, "note, with comma; and semicolon");
    let pipe = by_name("Pipe | in name");
    assert_eq!(pipe.comment, "note with | pipe and |M:fake |D:99 |C:ResolveColorRed tags");
    assert_eq!(pipe.colour, Colour::Yellow);
    let quotes = by_name("Quotes \"x\" 'y'");
    assert_eq!(quotes.comment, "tab\there and backslash \\ and % & < >");
    assert_eq!(by_name("Umlaute \u{e4}\u{f6}\u{fc}\u{c4}\u{d6}\u{dc}\u{df}").comment, "\u{dc}n\u{ef}c\u{f6}d\u{e9}: \u{2713} \u{2192} \u{153} \u{65e5}\u{672c}\u{8a9e}");
    assert_eq!(by_name("Two-line note").comment, "line one\nline two");
    let range = by_name("Short range");
    assert_eq!((range.duration, range.end_frame(), range.colour), (25, range.frame + 24, Colour::Purple));
}

#[test]
fn the_three_generated_exports_read_as_expected_and_write_back_byte_for_byte() {
    let cases = [
        ("resolve-markers-25fps-start0100.edl", settings("resolve-markers-25fps-start0100", 25.0, false, Timecode::new(1, 0, 0, 0))),
        ("resolve-markers-2997df-start0100.edl", settings("resolve-markers-2997df-start0100", 29.97, true, Timecode::new(1, 0, 0, 0))),
        ("resolve-markers-24fps-start005812.edl", settings("resolve-markers-24fps-start005812", 24.0, false, Timecode::new(0, 59, 58, 12))),
    ];
    for (file, s) in cases {
        let markers = read(file, &s);
        check_generated(&markers);
        assert_eq!(edl::write(&markers, &s), fixture(file), "{file}: what Lantern writes must equal what Resolve wrote");
    }
}

#[test]
fn the_hand_made_export_with_a_range_marker() {
    let s = settings("Timeline 10", 25.0, false, Timecode::new(0, 0, 0, 0));
    let p = edl::parse(&fixture("resolve-markers-timeline10.edl"));
    assert_eq!((p.title.as_str(), p.drop_frame), ("Timeline 10", false));
    let markers: Vec<Marker> = p.markers.iter().map(|m| m.to_marker(&s)).collect();
    let got: Vec<(i64, Colour, &str, i64)> = markers.iter().map(|m| (m.frame, m.colour, m.name.as_str(), m.duration)).collect();
    assert_eq!(got, [(304, Colour::Red, "Marker 1", 1), (647, Colour::Green, "hello this is a test", 1), (39936, Colour::Purple, "range test", 9617)]);
    assert!(markers[1].comment.ends_with("AAAAAAAAAaSSS00099988\u{df}\u{df}\u{df}\u{df}\u{df}\u{df}\u{df}\u{df}"));
    assert_eq!(edl::write(&markers, &s), fixture("resolve-markers-timeline10.edl"));
}

#[test]
fn a_different_start_timecode_moves_the_frames_not_the_markers() {
    // The same 25 fps export read against a media that starts at 00:59:59:00: everything is 25 frames later.
    let a = read("resolve-markers-25fps-start0100.edl", &settings("x", 25.0, false, Timecode::new(1, 0, 0, 0)));
    let b = read("resolve-markers-25fps-start0100.edl", &settings("x", 25.0, false, Timecode::new(0, 59, 59, 0)));
    for (a, b) in a.iter().zip(&b) {
        assert_eq!(b.frame, a.frame + 25);
    }
}
