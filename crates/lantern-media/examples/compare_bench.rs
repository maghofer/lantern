//! Headless A/B loading benchmark: A and B read at the same time, as when comparing in the app.
//!
//! cargo run --release -p lantern-media --example compare_bench -- <A frame> <B frame> [--threads 4]
//!     [--b-threads N] [--frames 48] [--budget-mb M] [--jump F]
//!
//! Opens A, then B against A's clicked frame (each with its own loader, half of `--budget-mb` each,
//! as the app does before the frame sizes are known), drives both the way the app's UI pass does,
//! and reports: first frame of each, how B was synced, the time and throughput to pre-read N
//! frames on both sides, and with `--jump F` the time until A frame F and its B frame are both in.
//! As with `open_bench`: use frames Windows has not cached yet, and on short sequences keep the
//! budget near what the frames measured need.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_media::compare::Compare;
use lantern_media::{FrameState, Loader, LoaderConfig, Session};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut paths: Vec<PathBuf> = Vec::new();
    let (mut threads, mut b_threads, mut frames) = (4usize, None, 48i64);
    let mut budget = 32usize << 30;
    let mut jump: Option<i64> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--threads" => threads = args.next().unwrap().parse().unwrap(),
            "--b-threads" => b_threads = Some(args.next().unwrap().parse().unwrap()),
            "--frames" => frames = args.next().unwrap().parse().unwrap(),
            "--budget-mb" => budget = args.next().unwrap().parse::<usize>().unwrap() << 20,
            "--jump" => jump = Some(args.next().unwrap().parse().unwrap()),
            _ => paths.push(PathBuf::from(a)),
        }
    }
    let [a_path, b_path] = <[PathBuf; 2]>::try_from(paths).expect("usage: compare_bench <A frame> <B frame> [options]");
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let deadline = Duration::from_secs(600);

    let t0 = Instant::now();
    let a_loader = Arc::new(Loader::new(LoaderConfig { threads, budget_bytes: budget / 2 }));
    let a = Session::open(&a_path, &a_loader);
    let start = a.start_frame;
    let mut b = Compare::open(&b_path, start, LoaderConfig { threads: b_threads.unwrap_or(threads), budget_bytes: budget / 2 }, None, || {});

    // One "UI pass": A's playhead, B synced and following, frames observed.
    let pass = |b: &mut Compare, at: i64| {
        a_loader.set_playhead(at, 0);
        if let FrameState::Ready(img) = a_loader.get(at) {
            b.observe_a(at, &img.info, 24.0);
        }
        let info = a.scan_info();
        b.update(info.done.then_some((info.first, info.last)));
        b.follow(at, 0, 1);
        if let (bf, FrameState::Ready(img)) = b.get(at) {
            b.observe_b(bf, &img.info, 24.0);
        }
    };
    let ready = |l: &Loader, f: i64| !matches!(l.get(f), FrameState::Loading | FrameState::NotCached);

    let (mut a_first, mut b_first) = (None, None);
    let (mut a_bytes0, mut b_bytes0) = (0usize, 0usize);
    loop {
        pass(&mut b, start);
        let el = t0.elapsed();
        match (a_loader.get(start), b.get(start)) {
            (FrameState::Missing | FrameState::Failed(_), _) => panic!("A frame {start} cannot be read"),
            (_, (bf, FrameState::Missing | FrameState::Failed(_))) if b.mapping().by != lantern_media::compare::SyncBy::Provisional => {
                panic!("B frame {bf} (for A {start}) cannot be read: pick an A frame B has")
            }
            _ => {}
        }
        if a_first.is_none()
            && let FrameState::Ready(img) = a_loader.get(start)
        {
            a_first = Some(el);
            a_bytes0 = img.byte_size();
            println!("A first frame {:>8.1} ms  ({:.1} MB)", ms(el), img.byte_size() as f64 / 1e6);
        }
        if b_first.is_none()
            && let (bf, FrameState::Ready(img)) = b.get(start)
        {
            b_first = Some(el);
            b_bytes0 = img.byte_size();
            println!("B first frame {:>8.1} ms  ({:.1} MB, B frame {bf})", ms(el), img.byte_size() as f64 / 1e6);
        }
        if a_first.is_some() && b_first.is_some() && a.scan_info().done && b.session.scan_info().done {
            break;
        }
        assert!(el < deadline, "timeout waiting for the first frames");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Settle the sync (it may move B once both are listed).
    for _ in 0..3 {
        pass(&mut b, start);
    }
    let m = b.mapping();
    println!("B synced      {}  (A {start} -> B {})", m.by.label(), b.b_frame(start));

    // Pre-read N frames on both sides.
    let tp = Instant::now();
    let a_info = a.scan_info();
    let last = (start + frames).min(a_info.last);
    let (mut a_done, mut b_done) = (None, None);
    while a_done.is_none() || b_done.is_none() {
        pass(&mut b, start);
        if a_done.is_none() && (start..=last).all(|f| ready(&a_loader, f)) {
            a_done = Some(tp.elapsed());
        }
        if b_done.is_none() && (start..=last).all(|f| b.outside(b.b_frame(f)) || ready(b.loader(), b.b_frame(f))) {
            b_done = Some(tp.elapsed());
        }
        assert!(tp.elapsed() < deadline, "timeout pre-reading");
        std::thread::sleep(Duration::from_millis(1));
    }
    let report = |side: &str, l: &Loader, bytes0: usize, took: Duration| {
        let s = l.stats();
        let mb = s.bytes.saturating_sub(bytes0) as f64 / 1e6;
        let n = s.frames.saturating_sub(1);
        let secs = took.as_secs_f64().max(1e-6);
        println!("{side} pre-read  {:>8.1} ms  -> {:.0} MB/s, {:.1} frames/s ({n} frames)", ms(took), mb / secs, n as f64 / secs);
        mb
    };
    let a_mb = report("A", &a_loader, a_bytes0, a_done.unwrap());
    let b_mb = report("B", b.loader(), b_bytes0, b_done.unwrap());
    let both = a_done.unwrap().max(b_done.unwrap()).as_secs_f64();
    println!("together      {:>8.1} ms  -> {:.0} MB/s (threads A {threads}, B {})", both * 1000.0, (a_mb + b_mb) / both, b_threads.unwrap_or(threads));

    if let Some(target) = jump {
        let tj = Instant::now();
        let (mut ta, mut tb) = (None, None);
        while ta.is_none() || tb.is_none() {
            pass(&mut b, target);
            if ta.is_none() && ready(&a_loader, target) {
                ta = Some(tj.elapsed());
            }
            let bf = b.b_frame(target);
            if tb.is_none() && (b.outside(bf) || ready(b.loader(), bf)) {
                tb = Some(tj.elapsed());
            }
            assert!(tj.elapsed() < deadline, "timeout jumping");
            std::thread::sleep(Duration::from_millis(1));
        }
        println!(
            "jump to {target}  A {:.1} ms, B {:.1} ms ({} + {} stale reads cancelled)",
            ms(ta.unwrap()),
            ms(tb.unwrap()),
            a_loader.stats().cancelled,
            b.loader().stats().cancelled
        );
    }
}
