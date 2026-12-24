//! Headless playback test: what do realtime and all-frames playback show? Uses the same loader
//! and policy as the app.
//!
//! cargo run --release -p lantern-media --example play_bench -- <frame> --frames N
//!     [--fps 25] [--all-frames] [--wait S] [--threads 4] [--budget-mb M] [--compare <B frame>]
//!
//! Plays frames <frame> .. <frame>+N-1 once (no loop). `--wait S`: let the loader buffer around
//! the playhead for S seconds before Play, as a user waiting for the green on the timeline would.
//! Realtime (default) reports how many frames were shown; `--all-frames` how long it took and how
//! often it waited for a frame. With `--compare`, B is opened against A as in the app (its own
//! loader, half the budget, synced by timecode or first frame) and a frame counts as ready only
//! when A and B both have it. Use frames not read before: Windows caches file data, so a repeat
//! run measures RAM, not the storage.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_media::compare::{Compare, SyncBy};
use lantern_media::playback;
use lantern_media::{FrameState, Loader, LoaderConfig, Session};

/// A and, optionally, B, driven the way the app's UI pass drives them.
struct Sides {
    a: Session,
    loader: Arc<Loader>,
    b: Option<Compare>,
}

impl Sides {
    fn a_ready(&self, f: i64) -> bool {
        matches!(self.loader.get(f), FrameState::Ready(_) | FrameState::Missing | FrameState::Failed(_))
    }

    fn ready(&self, f: i64) -> bool {
        self.a_ready(f) && self.b.as_ref().is_none_or(|b| b.ready(f))
    }

    /// Playhead at `f` (and B's, through the mapping), B synced with what is known.
    fn pass(&mut self, f: i64, dir: i64, stride: i64) {
        self.loader.set_playhead(f, dir);
        self.loader.set_stride(stride);
        let Some(b) = &mut self.b else { return };
        if let FrameState::Ready(img) = self.loader.get(f) {
            b.observe_a(f, &img.info, 25.0);
        }
        let info = self.a.scan_info();
        b.update(info.done.then_some((info.first, info.last)));
        b.follow(f, dir, stride);
        if let (bf, FrameState::Ready(img)) = b.get(f) {
            b.observe_b(bf, &img.info, 25.0);
        }
    }

    /// Frames both sides have from `from` on (at most `limit`, not past `end`).
    fn buffered(&self, from: i64, end: i64, limit: usize) -> usize {
        let a = self.loader.ready_run(from, 1, end, limit);
        self.b.as_ref().map_or(a, |b| a.min(b.ready_run(from, 1, end, limit)))
    }

    fn read_fps(&self) -> Option<f64> {
        let a = self.loader.stats().read_fps;
        self.b.as_ref().map_or(a, |b| playback::slower(a, b.loader().stats().read_fps))
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path: Option<PathBuf> = None;
    let mut b_path: Option<PathBuf> = None;
    let (mut frames, mut fps, mut threads, mut budget_mb, mut wait) = (100i64, 25.0f64, 4usize, 32usize << 10, 0.0f64);
    let mut all_frames = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--frames" => frames = args.next().unwrap().parse().unwrap(),
            "--fps" => fps = args.next().unwrap().parse().unwrap(),
            "--threads" => threads = args.next().unwrap().parse().unwrap(),
            "--budget-mb" => budget_mb = args.next().unwrap().parse().unwrap(),
            "--wait" => wait = args.next().unwrap().parse().unwrap(),
            "--all-frames" => all_frames = true,
            "--compare" => b_path = args.next().map(PathBuf::from),
            _ => path = Some(PathBuf::from(a)),
        }
    }
    let path = path.expect("usage: play_bench <frame> --frames N [--fps F] [--all-frames] [--wait S] [--compare <B frame>]");
    let budget = budget_mb << 20;
    let a_budget = if b_path.is_some() { budget / 2 } else { budget };
    let loader = Arc::new(Loader::new(LoaderConfig { threads, budget_bytes: a_budget }));
    let t0 = Instant::now();
    let a = Session::open(&path, &loader);
    let start = a.start_frame;
    let end = start + frames - 1;
    let b = b_path.map(|p| Compare::open(&p, start, LoaderConfig { threads, budget_bytes: budget - a_budget }, None, || {}));
    let mut s = Sides { a, loader, b };
    let secs = |d: Duration| d.as_secs_f64();

    // Wait for the clicked frame (and B's) and the folder scans, as the app would (the user
    // presses Play on a frame that is on screen).
    loop {
        s.pass(start, 0, 1);
        let b_settled = s.b.as_ref().is_none_or(|b| b.session.scan_info().done && b.mapping().by != SyncBy::Provisional);
        if s.ready(start) && s.a.scan_info().done && b_settled {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    s.loader.set_extent(start, end.min(s.a.scan_info().last));
    let what = match &s.b {
        Some(b) => format!(" with B ({}, A {start} -> B {})", b.mapping().by.label(), b.b_frame(start)),
        None => String::new(),
    };
    println!("first frame on screen after {:.2} s; playing {frames} frames at {fps} fps{what}", secs(t0.elapsed()));
    if wait > 0.0 {
        let t = Instant::now();
        while secs(t.elapsed()) < wait {
            s.pass(start, 0, 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("waited {wait:.1} s: {} frames buffered ahead", s.buffered(start + 1, end, frames as usize));
    }

    if !all_frames {
        let t_play = Instant::now();
        let (mut shown, mut current, mut max_k) = (vec![start], start, 1);
        let total = Duration::from_secs_f64(frames as f64 / fps);
        while t_play.elapsed() < total {
            let k = playback::drop_stride(fps, s.read_fps(), s.buffered(current, end, playback::buffer_probe(fps)));
            max_k = max_k.max(k);
            let target = playback::clock_frame(start, t_play.elapsed(), fps, 1, (start, end));
            let both = |f: i64| matches!(s.loader.get(f), FrameState::Ready(_)) && s.b.as_ref().is_none_or(|b| b.ready(f));
            if let Some(f) = playback::newest_ready(target, 1, 2 * k, (start, end), both)
                && f != current
            {
                current = f;
                shown.push(f);
            }
            s.pass(playback::grid_at_or_after(target, start, k, 1).min(end), 1, k);
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("realtime: {} of {frames} frames shown in {:.2} s, stride up to {max_k}, storage {:.1} fr/s", shown.len(), secs(total), s.read_fps().unwrap_or(0.0));
        return;
    }

    // All frames: on the clock, holding whenever a frame is late.
    let t_play = Instant::now();
    let period = Duration::from_secs_f64(1.0 / fps);
    let (mut holds, mut held) = (0, Duration::ZERO);
    let mut due = Instant::now();
    for next in start + 1..=end {
        let now = Instant::now();
        if now < due {
            std::thread::sleep(due - now);
        }
        s.pass(next, 1, 1);
        if !s.ready(next) {
            holds += 1;
            let t = Instant::now();
            while !s.ready(next) {
                std::thread::sleep(Duration::from_millis(1));
                s.pass(next, 1, 1);
            }
            held += t.elapsed();
            due = Instant::now();
        }
        due += period;
    }
    println!(
        "all frames: {frames} frames in {:.2} s (realtime {:.2} s); waited for a frame {holds} times ({:.2} s), storage {:.1} fr/s",
        secs(t_play.elapsed()),
        frames as f64 / fps,
        secs(held),
        s.read_fps().unwrap_or(0.0)
    );
}
