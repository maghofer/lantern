//! Sound start latency: from "play at frame f" to the clock running (the sound audible), for
//! a movie's audio or a sound file, at a few points in the file.
//!
//! `cargo run --release -p lantern-media --example audio_bench -- <movie or sound file> [--fps 25]`
//!
//! Plays a moment of sound at low volume at each point.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use lantern_audio::Player;
use lantern_media::audio::{AudioTrack, sidecar};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    let mut fps = 25.0;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--fps" => fps = args.next().and_then(|v| v.parse().ok()).expect("--fps N"),
            _ => path = Some(PathBuf::from(a)),
        }
    }
    let path = path.expect("usage: audio_bench <file> [--fps 25]");
    let t = Instant::now();
    // A movie's first stream, or the file on its own (frame 0 at its start).
    let track: AudioTrack = match lantern_movie::MovieDecoder::open(&path, None, 1) {
        Ok(d) => lantern_media::audio::movie_tracks(&path, d.meta()).into_iter().next().expect("the movie has no sound"),
        Err(_) => sidecar(&path, 0, None, fps).expect("a sound file"),
    };
    println!("{}: {} (read in {:.1} ms)", path.display(), track.label, t.elapsed().as_secs_f64() * 1000.0);

    let t = Instant::now();
    let mut p = Player::new();
    p.set_volume(0.15);
    p.set_source(Some(track.opener()));
    while !p.has_source() {
        assert!(p.error().is_none(), "{:?}", p.error());
        assert!(t.elapsed() < Duration::from_secs(10), "no source");
        std::thread::sleep(Duration::from_micros(200));
    }
    println!("device and decoder open after {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    for frame in [0i64, 7_500, 250, 14_000, 3_000] {
        let t = Instant::now();
        p.play_from(track.time_of(frame as f64, fps, 0.0));
        let started = loop {
            if p.position().is_some() {
                break t.elapsed();
            }
            assert!(t.elapsed() < Duration::from_secs(10), "did not start");
            std::thread::sleep(Duration::from_micros(200));
        };
        std::thread::sleep(Duration::from_millis(400));
        let heard = track.frame_at(p.position().unwrap(), fps, 0.0);
        println!("  play at frame {frame:>6}: sound after {:>5.1} ms; 0.4 s later hearing frame {heard:.2}", started.as_secs_f64() * 1000.0);
        p.stop();
    }
}
