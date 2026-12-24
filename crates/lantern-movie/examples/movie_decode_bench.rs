//! Time opening a movie, decoding its first frame, a jump, and a run, for a few thread counts;
//! then several decoders decoding different runs at once, as the loader does.
//!
//! `cargo run --release -p lantern-movie --example movie_decode_bench -- <movie> [--jump N] [--threads 1,4,8]
//!  [--hw] [--parallel 1,2,4] [--frames N] [--from F]`
//!
//! `--hw` decodes on the GPU (D3D11VA, frames copied back). `--parallel` decoders (with the first
//! of `--threads` threads each) share out the runs covering the first `--frames` frames.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use lantern_movie::{Hw, MovieDecoder};

fn main() {
    let mut path = None;
    let mut jump = 230usize;
    let mut from = 0usize;
    let mut threads = vec![1usize, 4, 8, 16];
    let mut hw = false;
    let mut parallel: Vec<usize> = Vec::new();
    let mut frames = 600usize;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--from" => from = args.next().and_then(|v| v.parse().ok()).expect("--from F"),
            "--jump" => jump = args.next().and_then(|v| v.parse().ok()).expect("--jump N"),
            "--threads" => threads = list(args.next()),
            "--hw" => hw = true,
            "--parallel" => parallel = list(args.next()),
            "--frames" => frames = args.next().and_then(|v| v.parse().ok()).expect("--frames N"),
            _ => path = Some(PathBuf::from(a)),
        }
    }
    let path = path.expect("usage: movie_decode_bench <movie> [--jump N] [--threads 1,4,8] [--hw] [--parallel 1,2,4] [--frames N] [--from F]");
    let t = Instant::now();
    if hw && let Some(why) = lantern_movie::hw_unavailable() {
        println!("no hardware decoding: {why}");
    }
    let gpu_mode = if hw { Hw::On } else { Hw::Off };
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    if hw {
        println!("D3D11 video device: {:.1} ms", ms(t));
    }
    let t = Instant::now();
    let first = MovieDecoder::open(&path, None, 1).expect("open");
    let meta = first.meta().clone();
    println!(
        "{}: {} frames, long-GOP {}, {} keyframes; first open {:.1} ms; {}",
        path.display(),
        meta.frame_count,
        meta.long_gop,
        meta.keyframes.len(),
        ms(t),
        if hw { "GPU" } else { "CPU" }
    );
    for &n in &threads {
        let t = Instant::now();
        let mut d = MovieDecoder::open_with(&path, Some(meta.clone()), n, gpu_mode).expect("open");
        let open = ms(t);
        let t = Instant::now();
        d.decode(0, &|| false).expect("frame 0");
        let f0 = ms(t);
        let gpu = d.on_gpu() == Some(true);
        let t = Instant::now();
        d.decode(jump, &|| false).expect("jump");
        let j = ms(t);
        let run = meta.run_of(jump);
        let t = Instant::now();
        let mut count = 0;
        d.decode_run(run, &|| false, &mut |_, _| count += 1).expect("run");
        let r = ms(t);
        println!(
            "  threads {n:>2}{}: open {open:>6.1} ms, frame 0 {f0:>6.1} ms, jump to {jump} {j:>6.1} ms, run {run:?} {r:>7.1} ms ({:.0} fps, {count} frames)",
            if gpu { " GPU" } else { "" },
            count as f64 / (r / 1000.0)
        );
    }

    // Runs covering `frames` frames from `from`, shared out among `p` decoders.
    let mut runs = Vec::new();
    let mut at = from;
    while at < (from + frames).min(meta.frame_count) {
        let r = meta.run_of(at);
        runs.push(r);
        at = r.1 + 1;
    }
    let per = threads[0];
    for &p in &parallel {
        let next = AtomicUsize::new(0);
        let decoded = AtomicUsize::new(0);
        let gpu = Mutex::new(0usize);
        let t = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..p {
                s.spawn(|| {
                    let mut d = MovieDecoder::open_with(&path, Some(meta.clone()), per, gpu_mode).expect("open");
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&run) = runs.get(i) else { break };
                        d.decode_run(run, &|| false, &mut |_, _| {
                            decoded.fetch_add(1, Ordering::Relaxed);
                        })
                        .expect("run");
                    }
                    *gpu.lock().unwrap() += (d.on_gpu() == Some(true)) as usize;
                });
            }
        });
        let total = ms(t);
        let n = decoded.load(Ordering::Relaxed);
        println!(
            "  parallel {p:>2} x {per} threads: {n} frames in {total:>7.1} ms = {:>6.1} fps ({} of {p} on the GPU)",
            n as f64 / (total / 1000.0),
            gpu.lock().unwrap()
        );
    }
}

fn list(v: Option<String>) -> Vec<usize> {
    v.expect("a list like 1,4,8").split(',').map(|t| t.parse().expect("number")).collect()
}
