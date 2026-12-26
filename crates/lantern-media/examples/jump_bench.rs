//! Time jumps to random frames of a movie, as clicks in the timeline: the time until the frame is
//! there, while the loader is busy reading ahead from the jump before.
//!
//! `cargo run --release -p lantern-media --example jump_bench -- <movie> [--jumps 20] [--pause MS]
//!  [--threads 4] [--budget-mb 8192] [--cpu]`

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_media::{FrameState, Loader, LoaderConfig, Session};

fn main() {
    let (mut path, mut jumps, mut pause, mut threads, mut budget) = (None, 20usize, 500u64, 4usize, 8192usize);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut number = || args.next().and_then(|v| v.parse::<usize>().ok()).expect("a number");
        match a.as_str() {
            "--jumps" => jumps = number(),
            "--pause" => pause = number() as u64,
            "--threads" => threads = number(),
            "--budget-mb" => budget = number(),
            "--cpu" => lantern_media::set_hw_decode(false),
            _ => path = Some(PathBuf::from(a)),
        }
    }
    let path = path.expect("usage: jump_bench <movie> [--jumps N] [--pause MS] [--threads N] [--budget-mb M] [--cpu]");
    let loader = Arc::new(Loader::new(LoaderConfig { threads, budget_bytes: budget << 20 }));
    let session = Session::open(&path, &loader);
    let wait = |f: i64| {
        let t = Instant::now();
        while !matches!(loader.get(f), FrameState::Ready(_)) {
            assert!(t.elapsed() < Duration::from_secs(20), "frame {f}: timeout");
            std::thread::sleep(Duration::from_micros(500));
        }
        t.elapsed().as_secs_f64() * 1000.0
    };
    wait(0);
    while !session.scan_info().done {
        std::thread::sleep(Duration::from_millis(1));
    }
    let count = session.scan_info().count as u64;
    // The same frames in every run.
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut times = Vec::new();
    for _ in 0..jumps {
        std::thread::sleep(Duration::from_millis(pause));
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let f = (seed % count) as i64;
        loader.set_playhead(f, 0);
        let ms = wait(f);
        println!("  frame {f:>7} {ms:>7.1} ms");
        times.push(ms);
    }
    times.sort_by(f64::total_cmp);
    println!("{jumps} jumps: median {:.0} ms, slowest {:.0} ms, mean {:.0} ms", times[jumps / 2], times[jumps - 1], times.iter().sum::<f64>() / jumps as f64);
    if let Some(s) = session.decoder_status() {
        println!("{s}");
    }
}
