//! A movie opened as a session: the extent comes from the movie, frames load through the loader.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_media::{FrameState, Loader, LoaderConfig, Session};

#[test]
fn movie_session_loads_frames_and_learns_the_count() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/prores_hq.mov");
    assert!(lantern_media::is_image_path(&path), "movies open without a folder lookup");
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 2, budget_bytes: 64 << 20 }));
    let session = Session::open(&path, &loader);
    assert_eq!((session.start_frame, session.display_name().as_str()), (0, "prores_hq.mov"));
    let t = Instant::now();
    while !session.scan_info().done || !matches!(loader.get(4), FrameState::Ready(_)) {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out: {:?}", session.scan_info());
        loader.set_playhead(4, 0);
        std::thread::sleep(Duration::from_millis(5));
    }
    let scan = session.scan_info();
    assert_eq!((scan.count, scan.first, scan.last, scan.error), (5, 0, 4, None));
    let FrameState::Ready(img) = loader.get(4) else { unreachable!() };
    assert_eq!(img.info.timecode.map(|t| t.to_string()), Some("01:00:00:04".into()));
    // Past the end: missing, not an error.
    loader.set_playhead(7, 0);
    assert!(!matches!(loader.get(7), FrameState::Ready(_)));
}

#[test]
fn long_gop_movie_plays_through_the_loader_in_runs() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/h264_gop12_bf2.mp4");
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 3, budget_bytes: 256 << 20 }));
    let session = Session::open(&path, &loader);
    let t = Instant::now();
    // Jump into the middle of a GOP once the movie is open, then expect the rest to fill in.
    while !session.scan_info().done {
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(session.scan_info().count, 60);
    loader.set_playhead(31, 0);
    while !(0..60).all(|f| matches!(loader.get(f), FrameState::Ready(_))) {
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", loader.stats());
        std::thread::sleep(Duration::from_millis(5));
    }
    let FrameState::Ready(img) = loader.get(31) else { unreachable!() };
    assert_eq!(img.info.layout.width, 256);
}

#[test]
fn gpu_decoder_joins_the_cpu_ones() {
    // Creates the shared D3D11 device (a movie open does that in the background).
    if let Some(why) = lantern_media::hw_unavailable() {
        eprintln!("skipped: {why}");
        return;
    }
    // The device exists now, so a run that no open decoder reads next gets the GPU one.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/hevc10_gop16.mkv");
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 3, budget_bytes: 256 << 20 }));
    let session = Session::open(&path, &loader);
    let all_ready = |what: &str| {
        let t = Instant::now();
        while !session.scan_info().done || !(0..60).all(|f| matches!(loader.get(f), FrameState::Ready(_))) {
            assert!(t.elapsed() < Duration::from_secs(10), "{what}: {:?}", loader.stats());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    all_ready("first read");
    // Usually the GPU decoder has joined by now, but not always: the first read is frame 0, and
    // when the open's CPU decoder (positioned at 0) is back in the pool before it, that decoder
    // may read on through the whole file. Then a jump into the middle needs a new decoder.
    loader.refresh(&(16..32).collect::<Vec<i64>>());
    loader.set_playhead(16, 0);
    all_ready("after the jump");
    // A run's frames are counted once the whole run is decoded, a moment after they are ready.
    let t = Instant::now();
    loop {
        let status = session.decoder_status().unwrap();
        if status.starts_with("hevc: GPU (D3D11VA) + CPU") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{status}");
        std::thread::sleep(Duration::from_millis(5));
    }
    // P010 from the GPU, 10-bit planar from the CPU: either way 10-bit 256 x 144.
    for f in [0, 16, 59] {
        let FrameState::Ready(img) = loader.get(f) else { unreachable!() };
        assert_eq!((img.info.layout.width, img.info.layout.height, img.info.layout.bit_depth), (256, 144, 10), "frame {f}");
    }
}

#[test]
fn intra_movie_keeps_one_decoder_per_thread() {
    // With the D3D11 device ready (as in the app), an intra codec used to open a new decoder for
    // nearly every frame that no idle decoder was positioned for: RAM grew by a decoder per frame.
    let _ = lantern_media::hw_unavailable();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/prores_hq.mov");
    // A budget of about two frames (9 KB each), so frames keep being evicted and decoded again.
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 3, budget_bytes: 20_000 }));
    let session = Session::open(&path, &loader);
    let t = Instant::now();
    for round in 0..40 {
        let f = [4, 0, 2, 1, 3][round % 5];
        loader.set_playhead(f, 0);
        while !matches!(loader.get(f), FrameState::Ready(_)) {
            assert!(t.elapsed() < Duration::from_secs(20), "{:?}", loader.stats());
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let status = session.decoder_status().unwrap();
    let open: usize = status.rsplit("; ").next().and_then(|s| s.split(' ').next()).and_then(|n| n.parse().ok()).expect(&status);
    // One per loader thread, plus the one the movie-open thread opened.
    assert!(open <= 4, "{status}");
}
