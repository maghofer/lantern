//! Headless open/pre-read benchmark, e.g. against a network share.
//!
//! cargo run --release -p lantern-media --example open_bench -- <frame path> [--threads 4] [--frames 48]
//!     [--jump F] [--play N [--play-eager]] [--budget-mb M] [--cpu] [--ssd DIR [--copy-to-ssd]]
//!
//! `--ssd DIR` reads through an SSD cache in DIR (network files only) and reports its hits and
//! writes; `--copy-to-ssd` instead times copying the whole sequence into it.
//!
//! Reports: time to the clicked frame, time until the folder scan finishes, and the time and
//! throughput to pre-read the next N frames. Throughput counts every frame the loader read
//! (including the few behind the start), so it is the real network rate. Note: Windows caches
//! file data, so repeat runs on the same frames measure that cache, not the network. Use fresh
//! frames (or a fresh boot of the server-side cache) for honest numbers. On short sequences, set
//! `--budget-mb` to about (frames + 1) x frame size x 4/3 so the loader reads no frames beyond
//! those measured (the window is 3/4 ahead, 1/4 behind) and later runs still find unread frames.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_media::{DiskCache, FrameState, Loader, LoaderConfig, Session};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path: Option<PathBuf> = None;
    let (mut threads, mut frames) = (4usize, 48i64);
    let mut eager = false;
    let mut play: Option<i64> = None;
    let mut jump: Option<i64> = None;
    let mut budget_bytes = 32usize << 30;
    let mut ssd: Option<PathBuf> = None;
    let mut copy_to_ssd = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--ssd" => ssd = args.next().map(PathBuf::from),
            "--copy-to-ssd" => copy_to_ssd = true,
            // Movies: decode on the CPU only (hardware decoding is on by default).
            "--cpu" => lantern_media::set_hw_decode(false),
            "--threads" => threads = args.next().unwrap().parse().unwrap(),
            "--frames" => frames = args.next().unwrap().parse().unwrap(),
            "--budget-mb" => budget_bytes = args.next().unwrap().parse::<usize>().unwrap() << 20,
            // After the first frame and 1 s of pre-reading, jump to this frame and time it.
            // Play N frames from the start as fast as they load (see below).
            // With --play: step onto each frame before it is loaded, like "start now" when frames
            // are late.
            "--play-eager" => eager = true,
            "--play" => play = Some(args.next().unwrap().parse().unwrap()),
            "--jump" => jump = Some(args.next().unwrap().parse().unwrap()),
            _ => path = Some(PathBuf::from(a)),
        }
    }
    let path = path.expect("usage: open_bench <frame path> [--threads N] [--frames N]");

    let loader = Arc::new(Loader::new(LoaderConfig { threads, budget_bytes }));
    let t0 = Instant::now();
    let disk = ssd.map(|d| Arc::new(DiskCache::open(d, 1 << 40).expect("open SSD cache")));
    let session = Session::open_cached(&path, &loader, disk.as_ref());
    if copy_to_ssd {
        while !session.scan_info().done {
            std::thread::sleep(Duration::from_millis(1));
        }
        let info = session.scan_info();
        let tc = Instant::now();
        let p = session.copy_to_ssd((info.first, info.last)).expect("a network path and --ssd");
        while !p.finished.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let gb = p.copied_bytes.load(std::sync::atomic::Ordering::SeqCst) as f64 / 1e9;
        let secs = tc.elapsed().as_secs_f64();
        println!("copy to SSD   {} frames, {gb:.1} GB copied in {secs:.1} s -> {:.0} MB/s", p.total, gb * 1000.0 / secs);
        return;
    }
    let start = session.start_frame;
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;

    let mut first = None;
    let mut scanned = None;
    let mut bytes_at_first = 0usize;
    let deadline = Duration::from_secs(600);
    loop {
        let elapsed = t0.elapsed();
        if first.is_none() {
            match loader.get(start) {
                FrameState::Ready(img) => {
                    first = Some(elapsed);
                    bytes_at_first = img.byte_size();
                    println!("first frame   {:>8.1} ms  ({:.1} MB)", ms(elapsed), img.byte_size() as f64 / 1e6);
                }
                FrameState::Failed(e) => panic!("cannot read {}: {e}", path.display()),
                FrameState::Missing => panic!("{} not found", path.display()),
                _ => {}
            }
        }
        // Playback as fast as frames arrive: the playhead moves on once the next frame is in. With a
        // budget smaller than the run, the cache evicts as it goes (as in real playback).
        if let (Some(n), Some(_)) = (play, first) {
            let tp = Instant::now();
            let pool = lantern_core::buffers::stats();
            // Like play-through: step onto a frame once it is loaded (stepping onto a frame still
            // loading makes the loader read only that one, a seek).
            for fr in start + 1..=start + n {
                if eager {
                    loader.set_playhead(fr, 1);
                }
                while !matches!(loader.get(fr), FrameState::Ready(_)) {
                    assert!(tp.elapsed() < deadline, "timeout at frame {fr}");
                    std::thread::sleep(Duration::from_micros(200));
                }
                loader.set_playhead(fr, 1);
            }
            let s = tp.elapsed().as_secs_f64();
            let p = lantern_core::buffers::stats();
            println!(
                "played {n:>6} {:>8.1} ms  -> {:.1} frames/s ({} reads cancelled; pool: {} reused, {} new, {:.0} MB held)",
                s * 1000.0,
                n as f64 / s,
                loader.stats().cancelled,
                p.reused - pool.reused,
                p.fresh - pool.fresh,
                p.held_bytes as f64 / 1e6
            );
            if let Some(d) = session.decoder_status() {
                println!("decoder       {d}");
            }
            return;
        }
        if let (Some(target), Some(f)) = (jump, first)
            && elapsed > f + Duration::from_secs(1)
        {
            let stats = loader.stats();
            println!("jump to {target} with {} reads in flight", stats.in_flight);
            let tj = Instant::now();
            loader.set_playhead(target, 0);
            while !matches!(loader.get(target), FrameState::Ready(_)) {
                assert!(tj.elapsed() < deadline, "timeout");
                std::thread::sleep(Duration::from_millis(1));
            }
            println!("jumped frame  {:>8.1} ms  ({} stale reads cancelled)", ms(tj.elapsed()), loader.stats().cancelled);
            if let Some(s) = session.decoder_status() {
                println!("decoder       {s}");
            }
            return;
        }
        let scan = session.scan_info();
        if scanned.is_none() && scan.done {
            scanned = Some(elapsed);
            println!("folder scan   {:>8.1} ms  ({} frames, {} missing)", ms(elapsed), scan.count, scan.gaps.len());
        }
        let target_last = (start + frames).min(scan.last);
        let ready = (start..=target_last).filter(|f| matches!(loader.get(*f), FrameState::Ready(_))).count() as i64;
        let wanted = (start..=target_last).filter(|f| !scan.gaps.contains(*f)).count() as i64;
        if let Some(f) = first
            && scanned.is_some()
            && ready >= wanted
            && jump.is_none()
        {
            let after_first = elapsed - f;
            // Everything read since the first frame, including frames behind the start.
            let stats = loader.stats();
            let read_frames = stats.frames.saturating_sub(1);
            let mb = stats.bytes.saturating_sub(bytes_at_first) as f64 / 1e6;
            println!(
                "pre-read {:>3} {:>8.1} ms  -> {:.0} MB/s, {:.1} frames/s ({read_frames} frames read, threads {threads})",
                ready,
                ms(elapsed),
                mb / after_first.as_secs_f64(),
                read_frames as f64 / after_first.as_secs_f64()
            );
            if let Some(s) = session.decoder_status() {
                println!("decoder       {s}");
            }
            break;
        }
        assert!(elapsed < deadline, "timeout");
        std::thread::sleep(Duration::from_millis(1));
    }
    if let Some(d) = &disk {
        // Let the background writer finish so the counts are complete.
        let tw = Instant::now();
        while d.stats().queued_bytes > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let s = d.stats();
        println!(
            "SSD cache     hits {}  misses {}  writes {}  skipped {}  errors {}  (writer done {:.0} ms later)",
            s.hits,
            s.misses,
            s.writes,
            s.dropped,
            s.errors,
            ms(tw.elapsed())
        );
    }
}
