//! Open a disc title through the loader and jump around in it:
//! `title_bench <disc folder or .iso> <title index (0-based)> [frames...]`
//! (default frames: first, middle, every segment boundary, last). Prints the time each frame
//! took, its size, and the sound tracks found.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lantern_media::disc::Disc;
use lantern_media::{FrameState, Loader, LoaderConfig, Session};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let disc = Disc::open(Path::new(&args[0])).expect("disc");
    let titles = disc.titles();
    let title = &titles[args.get(1).and_then(|a| a.parse().ok()).unwrap_or(0)];
    let n = title.frames() as i64;
    let mut frames: Vec<i64> = args.iter().skip(2).filter_map(|a| a.parse().ok()).collect();
    if frames.is_empty() {
        frames.push(0);
        let mut at = 0i64;
        for s in &title.segments[..title.segments.len() - 1] {
            at += s.frames as i64;
            frames.extend([at - 1, at]);
        }
        frames.extend([n / 2, n - 1]);
    }
    println!("{}: {} frames in {} segments", title.name, n, title.segments.len());
    let loader = Arc::new(Loader::new(LoaderConfig { threads: 4, budget_bytes: 2 << 30 }));
    let t = Instant::now();
    let session = Session::open_title(title, &disc.name(), &disc.fs.origin, &loader);
    for f in frames {
        let t0 = Instant::now();
        loader.set_playhead(f, 0);
        let state = loop {
            match loader.get(f) {
                FrameState::Ready(img) => break Ok(img),
                FrameState::Missing => break Err("missing".to_string()),
                FrameState::Failed(e) => break Err(e),
                _ => std::thread::sleep(Duration::from_millis(2)),
            }
            if t0.elapsed() > Duration::from_secs(30) {
                break Err("timeout".into());
            }
        };
        match state {
            Ok(img) => {
                let sum: u64 = img.data().iter().step_by(97).map(|&b| b as u64).sum();
                println!("frame {f:>7}: {:>6.0?}  {}x{}  sum {sum}", t0.elapsed(), img.info.layout.width, img.info.layout.height);
            }
            Err(e) => println!("frame {f:>7}: {e}"),
        }
    }
    while !session.scan_info().done {
        std::thread::sleep(Duration::from_millis(5));
    }
    let info = session.scan_info();
    println!("sound: {:?}; {:?}; total {:.0?}", info.audio.iter().map(|t| &t.label).collect::<Vec<_>>(), session.decoder_status(), t.elapsed());
    // Sound across the segment boundaries: 1 s before each to 1 s after.
    if let Some(track) = info.audio.first() {
        let mut at = 0usize;
        for seg in &title.segments[..title.segments.len() - 1] {
            at += seg.frames;
            let t = at as f64 / title.fps - 1.0;
            let mut src = (track.opener())(48_000, 2).expect("sound");
            src.seek(t);
            let mut buf = Vec::new();
            while buf.len() < 2 * 48_000 * 2 && src.read(&mut buf) {}
            let rms = |s: &[f32]| (s.iter().map(|v| v * v).sum::<f32>() / s.len().max(1) as f32).sqrt();
            let half = buf.len().min(2 * 48_000 * 2) / 2;
            println!("sound around frame {at}: {} samples, rms before {:.4}, after {:.4}", buf.len() / 2, rms(&buf[..half]), rms(&buf[half..2 * half]));
        }
    }
    if let Some(e) = info.error {
        println!("error: {e}");
    }
}
