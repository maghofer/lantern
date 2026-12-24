//! Following media while it is written: a sequence whose folder fills up (frames written in
//! pieces, rescanned, deleted) and an MXF that grows frame by frame, then gets its footer.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_core::{ChannelLayout, Packing, PixelLayout, Timecode};
use lantern_io::dpx;
use lantern_media::{FrameState, Loader, LoaderConfig, Session};
use lantern_movie::{ByteSource, FileBytes, MxfLayout};

/// A small DPX frame whose timecode tells which frame (and which take of it) it is.
fn frame_bytes(tc: Timecode) -> Vec<u8> {
    let layout = PixelLayout::interleaved(16, 8, ChannelLayout::Rgb, 10, Packing::FilledA, true, PixelLayout::natural_stride(16, ChannelLayout::Rgb, 10, Packing::FilledA));
    let opts = dpx::WriteOptions { layout, timecode: Some(tc), frame_rate: Some(24.0), keycode: None, creator: "test" };
    dpx::write(&opts, |_, _, _| 0)
}

fn tc_of(f: i64) -> Timecode {
    Timecode::new(1, 0, 0, 0).offset(f, 24.0)
}

fn path(dir: &Path, f: i64) -> PathBuf {
    dir.join(format!("scan.{f:07}.dpx"))
}

/// Write a frame as a scanner does: the first half, a pause, the rest.
fn write_slowly(dir: &Path, f: i64, tc: Timecode) {
    let data = frame_bytes(tc);
    let mut out = std::fs::File::create(path(dir, f)).unwrap();
    out.write_all(&data[..data.len() / 2]).unwrap();
    out.flush().unwrap();
    std::thread::sleep(Duration::from_millis(40));
    out.write_all(&data[data.len() / 2..]).unwrap();
}

fn scratch(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lantern-live-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn shown_tc(loader: &Loader, f: i64) -> Option<String> {
    loader.set_playhead(f, 0);
    match loader.get(f) {
        FrameState::Ready(img) => img.info.timecode.map(|t| t.to_string()),
        _ => None,
    }
}

#[test]
fn growing_sequence_is_followed() {
    let dir = scratch("seq");
    for f in 1..=5 {
        std::fs::write(path(&dir, f), frame_bytes(tc_of(f))).unwrap();
    }
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 2, budget_bytes: 64 << 20 }));
    let session = Session::open(&path(&dir, 1), &loader);
    // Switched on by hand (the global watch mode is left alone: tests share the process).
    session.set_watching(Some(true));
    wait_for("the listing", || session.scan_info().done);
    session.set_watching(Some(true));
    wait_for("watching", || session.watching());
    assert_eq!(session.scan_info().last, 5);

    // The scanner writes frames 6..=12.
    for f in 6..=12 {
        write_slowly(&dir, f, tc_of(f));
    }
    wait_for("frame 12", || session.scan_info().last == 12);
    let info = session.scan_info();
    assert_eq!((info.count, info.first), (12, 1));
    assert!(info.live.growing && info.live.watching, "{:?}", info.live);
    assert!(info.gaps.is_empty());
    wait_for("frame 12's image", || shown_tc(&loader, 12).is_some());
    assert_eq!(shown_tc(&loader, 12), Some(tc_of(12).to_string()));

    // A rescan rewrites frame 3 (another take: its timecode an hour later).
    wait_for("frame 3's image", || shown_tc(&loader, 3).is_some());
    let retake = Timecode::new(2, 0, 0, 0);
    write_slowly(&dir, 3, retake);
    wait_for("the rescanned frame 3", || shown_tc(&loader, 3) == Some(retake.to_string()));
    assert_eq!(session.scan_info().live.replaced, 1);

    // Frame 8 is deleted: a gap.
    std::fs::remove_file(path(&dir, 8)).unwrap();
    wait_for("the gap at 8", || session.scan_info().gaps.runs() == [(8, 8)]);
    loader.set_playhead(8, 0);
    wait_for("8 missing", || matches!(loader.get(8), FrameState::Missing));

    // Watching off: new frames are not picked up any more.
    session.set_watching(Some(false));
    wait_for("watching stopped", || !session.watching());
    write_slowly(&dir, 13, tc_of(13));
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(session.scan_info().last, 12);
    // ...and on again: it is.
    session.set_watching(Some(true));
    wait_for("frame 13", || session.scan_info().last == 13);
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sequence without leading zeros, opened in the middle: every frame is found, whether it is read
/// before the folder is listed or after.
#[test]
fn a_sequence_without_padding_shows_all_its_frames() {
    let dir = scratch("unpadded");
    for f in 1..=120 {
        std::fs::write(dir.join(format!("frame_{f}.dpx")), frame_bytes(tc_of(f))).unwrap();
    }
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 2, budget_bytes: 64 << 20 }));
    let session = Session::open(&dir.join("frame_100.dpx"), &loader);
    for f in [100, 99, 9, 1, 120] {
        wait_for("a frame", || shown_tc(&loader, f) == Some(tc_of(f).to_string()));
    }
    wait_for("the listing", || session.scan_info().done);
    let info = session.scan_info();
    assert_eq!((info.first, info.last, info.count, info.gaps.len()), (1, 120, 120, 0));
    assert_eq!(session.display_name(), "frame_#.dpx");
    assert_eq!(session.path_for(7), dir.join("frame_7.dpx"));
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Files named by the time of day are pictures on their own: only the opened one is shown, and the
/// numbers between them are not taken for missing frames.
#[test]
fn files_named_by_time_open_as_single_pictures() {
    let dir = scratch("by-time");
    for t in ["093012345", "153012345", "153013001"] {
        std::fs::write(dir.join(format!("PXL_20231224_{t}.dpx")), frame_bytes(tc_of(1))).unwrap();
    }
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 2, budget_bytes: 64 << 20 }));
    let session = Session::open(&dir.join("PXL_20231224_153012345.dpx"), &loader);
    wait_for("the listing", || session.scan_info().done);
    let info = session.scan_info();
    assert_eq!((info.first, info.last, info.count, info.gaps.len(), info.single), (153_012_345, 153_012_345, 1, 0, true));
    assert!(!session.is_sequence() && !session.can_watch());
    assert_eq!(session.display_name(), "PXL_20231224_153012345.dpx");
    wait_for("the picture", || shown_tc(&loader, 153_012_345).is_some());
    drop(session);

    // Numbers far apart that still count as one sequence: listed at once, however many are missing.
    std::fs::write(dir.join("scan_0000001.dpx"), frame_bytes(tc_of(1))).unwrap();
    std::fs::write(dir.join("scan_0900000.dpx"), frame_bytes(tc_of(2))).unwrap();
    let session = Session::open(&dir.join("scan_0000001.dpx"), &loader);
    wait_for("the listing", || session.scan_info().done);
    let info = session.scan_info();
    assert_eq!((info.count, info.gaps.runs(), info.single), (2, [(2, 899_999)].as_slice(), false));
    wait_for("a missing frame", || matches!(loader.get(500_000), FrameState::Missing));
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn half_written_frame_is_not_shown_before_it_is_complete() {
    let dir = scratch("partial");
    for f in 1..=3 {
        std::fs::write(path(&dir, f), frame_bytes(tc_of(f))).unwrap();
    }
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 2, budget_bytes: 64 << 20 }));
    let session = Session::open(&path(&dir, 1), &loader);
    session.set_watching(Some(true));
    wait_for("watching", || session.watching());
    // Frame 4 stays half written for a while.
    let data = frame_bytes(tc_of(4));
    let mut out = std::fs::File::create(path(&dir, 4)).unwrap();
    out.write_all(&data[..data.len() / 2]).unwrap();
    out.flush().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(session.scan_info().last, 3, "a frame still being written is not in the range yet");
    out.write_all(&data[data.len() / 2..]).unwrap();
    drop(out);
    wait_for("frame 4", || session.scan_info().last == 4);
    wait_for("frame 4's image", || shown_tc(&loader, 4).is_some());
    assert_eq!(shown_tc(&loader, 4), Some(tc_of(4).to_string()));
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Write `src` (a finished MXF of constant frame size) to `dst` as a recorder would: the header
/// marked open with durations 0, `first` frames, then the rest one by one when `more` is
/// called, and at the end the footer and the final header.
struct Recorder {
    input: std::fs::File,
    out: std::fs::File,
    unit: usize,
    left: usize,
    final_head: Vec<u8>,
}

impl Recorder {
    fn start(src: &Path, dst: &Path, first: usize) -> Recorder {
        let bytes = FileBytes::open(src).unwrap();
        let mut layout = MxfLayout::read(&bytes).unwrap().unwrap();
        layout.measure_edit_unit(&bytes).unwrap();
        let unit = layout.edit_unit.unwrap() as usize;
        let total = layout.frames_in(&bytes, bytes.len()).unwrap().unwrap();
        let mut input = std::fs::File::open(src).unwrap();
        let mut head = vec![0u8; layout.essence_start as usize];
        input.read_exact(&mut head).unwrap();
        let final_head = head.clone();
        head[14] = 1; // open, incomplete
        for tag in [[0x02u8, 0x02, 0, 8], [0x30, 0x02, 0, 8], [0x3f, 0x0d, 0, 8]] {
            let mut i = 0;
            while let Some(p) = head[i..].windows(4).position(|w| w == tag) {
                let at = i + p + 4;
                head[at..at + 8].fill(0);
                i = at;
            }
        }
        let mut out = std::fs::File::create(dst).unwrap();
        out.write_all(&head).unwrap();
        let mut r = Recorder { input, out, unit, left: total, final_head };
        for _ in 0..first {
            r.more();
        }
        r
    }

    fn more(&mut self) {
        let mut buf = vec![0u8; self.unit];
        self.input.read_exact(&mut buf).unwrap();
        self.out.write_all(&buf).unwrap();
        self.out.flush().unwrap();
        self.left -= 1;
    }

    fn finish(mut self) {
        while self.left > 0 {
            self.more();
        }
        std::io::copy(&mut self.input, &mut self.out).unwrap();
        self.out.seek(SeekFrom::Start(0)).unwrap();
        self.out.write_all(&self.final_head).unwrap();
    }
}

#[test]
fn growing_mxf_is_followed_until_finished() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/dnxhr_hq.mxf");
    let dir = scratch("mxf");
    let dst = dir.join("recording.mxf");
    let mut rec = Recorder::start(&fixture, &dst, 2);
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 2, budget_bytes: 64 << 20 }));
    let session = Session::open(&dst, &loader);
    session.set_watching(Some(true));
    wait_for("the first decoder", || session.scan_info().done);
    let info = session.scan_info();
    assert_eq!((info.count, info.last, &info.error), (2, 1, &None), "two whole frames so far");
    wait_for("frame 1", || matches!(loader.get(1), FrameState::Ready(_)) || {
        loader.set_playhead(1, 0);
        false
    });
    // Half a frame more: still two.
    rec.out.write_all(&vec![0u8; rec.unit / 2]).unwrap();
    rec.out.seek(SeekFrom::Current(-(rec.unit as i64 / 2))).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(session.scan_info().count, 2);
    rec.more();
    wait_for("frame 2", || session.scan_info().count == 3);
    assert!(session.scan_info().live.growing);
    wait_for("frame 2's image", || shown_tc(&loader, 2).is_some());
    assert_eq!(shown_tc(&loader, 2), Some("10:00:00:02".into()));
    rec.finish();
    wait_for("the finished file", || session.scan_info().count == 5 && !session.watching());
    assert_eq!(session.scan_info().live.note.as_deref(), Some("the writer has finished the file"));
    wait_for("frame 4's image", || shown_tc(&loader, 4).is_some());
    assert_eq!(shown_tc(&loader, 4), Some("10:00:00:04".into()));
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}
