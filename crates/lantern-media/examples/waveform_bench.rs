//! How long a sound file's waveform takes to read, and what it holds.
//!
//! `cargo run --release -p lantern-media --example waveform_bench -- <sound file> [--stream N]`
//! (use a file not read before: Windows caches file data).

use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: waveform_bench <sound file> [--stream N]");
        std::process::exit(2);
    };
    let mut stream = 0;
    while let Some(a) = args.next() {
        if a == "--stream" {
            stream = args.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    let t = Instant::now();
    let w = lantern_media::waveform::Waveform::start(lantern_movie::Input::file(std::path::Path::new(&path)), stream, Arc::new(|| {}));
    let mut last_print = Instant::now();
    loop {
        let p = w.peaks();
        if p.done {
            break;
        }
        if last_print.elapsed() > Duration::from_secs(1) {
            println!("{:6.1} s  {:5.1} %  ({:.0} s of sound)", t.elapsed().as_secs_f64(), p.progress().unwrap_or(0.0) * 100.0, p.duration());
            last_print = Instant::now();
        }
        drop(p);
        std::thread::sleep(Duration::from_millis(20));
    }
    let secs = t.elapsed().as_secs_f64();
    let p = w.peaks();
    if let Some(e) = &p.error {
        println!("error: {e}");
    }
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    println!(
        "read in {secs:.2} s ({:.0} MB/s, {:.0}x realtime): {} Hz, {} channels [{}], {:.3} s, {} samples per entry",
        size as f64 / 1e6 / secs,
        p.duration() / secs,
        p.rate,
        p.channels(),
        p.names.join(" "),
        p.duration(),
        p.bucket
    );
    for c in 0..p.channels() {
        let db = 20.0 * p.peak[c].max(1e-9).log10();
        println!("  {}: peak {db:.2} dBFS, {} samples at full scale", p.names[c], p.clipped[c]);
    }
}
