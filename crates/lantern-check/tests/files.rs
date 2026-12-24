//! The check on real files: DPX written with `lantern_io::dpx::write`, with defects put in.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use lantern_check::{Control, Kind, Level, run};
use lantern_core::{ChannelLayout, Packing, PixelLayout, Timecode};
use lantern_io::dpx::{WriteOptions, write};
use lantern_seq::SeqPattern;

fn layout(w: u32, h: u32) -> PixelLayout {
    let stride = PixelLayout::natural_stride(w, ChannelLayout::Rgb, 10, Packing::FilledA);
    PixelLayout::interleaved(w, h, ChannelLayout::Rgb, 10, Packing::FilledA, true, stride)
}

fn frame(w: u32, tc: Option<Timecode>, key: Option<[&'static str; 5]>) -> Vec<u8> {
    write(&WriteOptions { layout: layout(w, 8), timecode: tc, frame_rate: Some(24.0), keycode: key, creator: "test" }, |x, y, c| (x * 7 + y * 3 + c) & 1023)
}

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("lantern-check-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn control<'a>(cancelled: &'a (dyn Fn() -> bool + Sync), progress: &'a (dyn Fn(usize, usize) + Sync), pause: &'a (dyn Fn() + Sync)) -> Control<'a> {
    Control { cancelled, pause, progress, init: &|| {} }
}

#[test]
fn a_sequence_with_defects_put_in_is_reported_frame_by_frame() {
    let dir = Dir::new("defects");
    // 40 frames at 24 fps, 16 mm keycode (20 frames a foot); then the defects.
    for f in 1..=40i64 {
        if (13..=15).contains(&f) {
            continue; // missing
        }
        let n = (f - 1) as u8;
        // A jump in the timecode from frame 30 on: +1 s.
        let tc = Timecode::new(1, 0, if f >= 30 { 1 } else { 0 } + n / 24, n % 24);
        let count = format!("{}", 100 + (f - 1) / 20);
        let perf = format!("{:02}", (f - 1) % 20);
        let key: [&'static str; 5] = ["12", "45", Box::leak(perf.into_boxed_str()), "123456", Box::leak(count.into_boxed_str())];
        std::fs::write(dir.0.join(format!("scan.{f:04}.dpx")), frame(if f == 22 { 24 } else { 16 }, Some(tc), Some(key))).unwrap();
    }
    // Frame 5: empty. Frame 8: cut off. (Frame 22 was written with another width above.)
    std::fs::write(dir.0.join("scan.0005.dpx"), []).unwrap();
    let mut cut = std::fs::read(dir.0.join("scan.0008.dpx")).unwrap();
    cut.truncate(cut.len() - 40);
    std::fs::write(dir.0.join("scan.0008.dpx"), cut).unwrap();

    let (pattern, _) = SeqPattern::from_path(&dir.0.join("scan.0001.dpx")).unwrap();
    let progressed = AtomicUsize::new(0);
    let report = run(&pattern, Level::Full, 2, &control(&|| false, &|d, _| progressed.store(d, Ordering::Relaxed), &|| {})).unwrap();
    let got: Vec<(Kind, i64, i64)> = report.findings.iter().map(|f| (f.kind, f.first, f.last)).collect();
    for expect in [
        (Kind::ZeroByte, 5, 5),
        (Kind::Truncated, 8, 8),
        (Kind::Missing, 13, 15),
        (Kind::SizeOutlier, 22, 22),
        (Kind::FormatChange, 22, 22),
        (Kind::TimecodeJump, 30, 30),
    ] {
        assert!(got.contains(&expect), "{expect:?} not in {got:?}");
    }
    assert!(!got.iter().any(|k| k.0 == Kind::KeycodeJump), "keycodes are continuous: {got:?}");
    assert_eq!(report.files, 37);
    assert_eq!(report.headers, 37);
    assert_eq!(progressed.load(Ordering::Relaxed), 37);
    // Sorted by frame.
    assert!(report.findings.windows(2).all(|w| w[0].first <= w[1].first));

    // Quick: the listing only (no header findings, no header reads).
    let quick = run(&pattern, Level::Quick, 2, &control(&|| false, &|_, _| {}, &|| {})).unwrap();
    let qk: Vec<Kind> = quick.findings.iter().map(|f| f.kind).collect();
    assert_eq!(quick.headers, 0);
    assert!(qk.contains(&Kind::Missing) && qk.contains(&Kind::ZeroByte) && qk.contains(&Kind::SizeOutlier));
    assert!(!qk.contains(&Kind::TimecodeJump) && !qk.contains(&Kind::Truncated));
}

#[test]
fn a_clean_sequence_reports_nothing_and_cancelling_stops_the_check() {
    let dir = Dir::new("clean");
    for f in 1..=30i64 {
        let n = (f - 1) as u8;
        std::fs::write(dir.0.join(format!("a_{f:03}.dpx")), frame(16, Some(Timecode::new(1, 0, n / 24, n % 24)), None)).unwrap();
    }
    let (pattern, _) = SeqPattern::from_path(&dir.0.join("a_001.dpx")).unwrap();
    let report = run(&pattern, Level::Full, 1, &control(&|| false, &|_, _| {}, &|| {})).unwrap();
    assert!(report.findings.is_empty(), "{:?}", report.findings);
    assert_eq!(report.headers, 30);
    // Cancelled: an error, not a report.
    assert_eq!(run(&pattern, Level::Full, 1, &control(&|| true, &|_, _| {}, &|| {})).unwrap_err(), "cancelled");
    // Pausing is called for each file read.
    let pauses = AtomicUsize::new(0);
    run(&pattern, Level::Full, 2, &control(&|| false, &|_, _| {}, &|| {
        pauses.fetch_add(1, Ordering::Relaxed);
    }))
    .unwrap();
    assert_eq!(pauses.load(Ordering::Relaxed), 30);
}
