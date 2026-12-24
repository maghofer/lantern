//! A second source (B) opened next to A: synced by timecode or first frame, following A's
//! playhead through its own loader.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_core::{ChannelLayout, Packing, PixelLayout, Timecode};
use lantern_io::dpx;
use lantern_media::compare::{Compare, SyncBy};
use lantern_media::{FrameState, Loader, LoaderConfig, Session};

/// A small DPX sequence `name.NNNNNNN.dpx`, frames `first..first + count`, TC from `tc0` (or none).
fn sequence(dir: &Path, name: &str, first: i64, count: i64, tc0: Option<Timecode>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let layout = PixelLayout::interleaved(16, 8, ChannelLayout::Rgb, 10, Packing::FilledA, true, PixelLayout::natural_stride(16, ChannelLayout::Rgb, 10, Packing::FilledA));
    for i in 0..count {
        let opts = dpx::WriteOptions { layout, timecode: tc0.map(|t| t.offset(i, 24.0)), frame_rate: Some(24.0), keycode: None, creator: "test" };
        // Each frame's first sample is its frame number, so the test can tell frames apart.
        let frame = first + i;
        let data = dpx::write(&opts, |x, y, _| if x == 0 && y == 0 { frame as u32 % 1024 } else { 0 });
        std::fs::write(dir.join(format!("{name}.{frame:07}.dpx")), data).unwrap();
    }
    dir.join(format!("{name}.{first:07}.dpx"))
}

fn scratch(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lantern-compare-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn wait(mut cond: impl FnMut() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn cfg() -> LoaderConfig {
    LoaderConfig { threads: 2, budget_bytes: 64 << 20 }
}

/// Drive A and B the way the app does each UI frame, until `done` says stop.
fn drive(a: &Session, a_loader: &Loader, b: &mut Compare, a_frame: i64, mut done: impl FnMut(&Compare) -> bool) {
    wait(|| {
        a_loader.set_playhead(a_frame, 0);
        if let FrameState::Ready(img) = a_loader.get(a_frame) {
            b.observe_a(a_frame, &img.info, 24.0);
        }
        let info = a.scan_info();
        b.update(info.done.then_some((info.first, info.last)));
        b.follow(a_frame, 0, 1);
        if let (bf, FrameState::Ready(img)) = b.get(a_frame) {
            b.observe_b(bf, &img.info, 24.0);
        }
        done(b)
    });
}

#[test]
fn timecode_sync_and_b_follows_a() {
    let dir = scratch("tc");
    // A: frames 1000..1039 from 01:00:00:00. B (restored, renumbered): frames 1..60 from 00:59:59:00,
    // i.e. B frame 1 + 24 = 25 has A's first timecode.
    let a_path = sequence(&dir.join("a"), "scan", 1000, 40, Some(Timecode::new(1, 0, 0, 0)));
    let b_path = sequence(&dir.join("b"), "rest", 1, 60, Some(Timecode::new(0, 59, 59, 0)));
    let a_loader = Arc::new(Loader::new(cfg()));
    let a = Session::open(&a_path, &a_loader);
    let mut b = Compare::open(&b_path, 1000, cfg(), None, || {});
    drive(&a, &a_loader, &mut b, 1000, |b| b.mapping().by == SyncBy::Timecode);
    assert_eq!(b.b_frame(1000), 25);
    assert_eq!(b.b_frame(1039), 64);
    // B's own loader reads B's frame for A's playhead.
    drive(&a, &a_loader, &mut b, 1010, |b| matches!(b.get(1010).1, FrameState::Ready(_)));
    let (bf, FrameState::Ready(img)) = b.get(1010) else { unreachable!() };
    assert_eq!(bf, 35);
    assert_eq!(img.info.timecode.map(|t| t.to_string()), Some("01:00:00:10".into()));
    // Past B's last frame (60) once listed: missing, not loading forever.
    drive(&a, &a_loader, &mut b, 1039, |b| b.session.scan_info().done);
    assert!(matches!(b.get(1039).1, FrameState::Missing));
    // Ready run over all of A (1000..1039): B's frames 25..60 once read, then A 1036..1039 have
    // no B frame and count as ready. Backwards too.
    drive(&a, &a_loader, &mut b, 1000, |b| b.ready_run(1000, 1, 1039, 100) == 40);
    assert_eq!(b.ready_run(1039, -1, 1000, 100), 40);
    assert_eq!(b.ready_run(1030, 1, 1039, 4), 4, "limit");
    assert!(b.ready(1039) && b.ready(1010));
    // The timeline in A's numbers: B covers A 976..1035 (B 1..60); B's cached frames map back.
    let (cached, missing, extent) = b.timeline();
    assert_eq!(extent, Some((976, 1035)));
    assert!(cached.contains(&1000) && cached.contains(&1035) && cached.iter().all(|a| (976..=1035).contains(a)), "{cached:?}");
    assert!(missing.is_empty(), "{missing:?}");
    // The offset moves B against A.
    b.nudge(-2);
    assert_eq!(b.b_frame(1010), 33);
    // A replaced: synced again, the offset kept.
    b.resync(1000);
    assert_eq!(b.mapping().by, SyncBy::Provisional);
    drive(&a, &a_loader, &mut b, 1000, |b| b.mapping().by == SyncBy::Timecode);
    assert_eq!(b.b_frame(1000), 23);
    drop(b);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_timecode_pairs_first_frames() {
    let dir = scratch("first");
    let a_path = sequence(&dir.join("a"), "scan", 86_400, 20, Some(Timecode::new(1, 0, 0, 0)));
    let b_path = sequence(&dir.join("b"), "copy", 0, 20, None);
    let a_loader = Arc::new(Loader::new(cfg()));
    let a = Session::open(&a_path.with_file_name("scan.0086405.dpx"), &a_loader);
    // B picked at its frame 7 while A shows 86 405: provisional until both are listed.
    let mut b = Compare::open(&b_path.with_file_name("copy.0000007.dpx"), 86_405, cfg(), None, || {});
    assert_eq!((b.b_frame(86_405), b.mapping().by), (7, SyncBy::Provisional));
    drive(&a, &a_loader, &mut b, 86_405, |b| b.mapping().by == SyncBy::FirstFrame);
    assert_eq!(b.b_frame(86_400), 0);
    assert_eq!(b.b_frame(86_405), 5);
    drop(b);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_still_b_goes_with_every_frame() {
    let dir = scratch("still");
    let a_path = sequence(&dir.join("a"), "scan", 0, 10, None);
    // A single image with no frame number in its name.
    let numbered = sequence(&dir.join("b"), "ref", 3, 1, None);
    let b_path = numbered.with_file_name("ref.dpx");
    std::fs::rename(&numbered, &b_path).unwrap();
    let a_loader = Arc::new(Loader::new(cfg()));
    let a = Session::open(&a_path, &a_loader);
    let mut b = Compare::open(&b_path, 0, cfg(), None, || {});
    drive(&a, &a_loader, &mut b, 4, |b| b.mapping().by == SyncBy::Still && matches!(b.get(4).1, FrameState::Ready(_)));
    assert_eq!(b.b_frame(4), b.b_frame(9));
    drop(b);
    let _ = std::fs::remove_dir_all(&dir);
}
