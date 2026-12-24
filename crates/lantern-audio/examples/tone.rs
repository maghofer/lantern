//! Play a quiet tone and compare the audio clock with the wall clock.
//!
//! `cargo run --release -p lantern-audio --example tone -- [seconds] [--volume 0.2]`
//!
//! Prints the time until sound starts, then the clock against elapsed time once a second. The
//! clock should advance exactly with real time (the device's crystal and the system clock can
//! differ by a few parts per million).

use std::time::{Duration, Instant};

use lantern_audio::{AudioSource, Player};

struct Tone {
    rate: f64,
    channels: usize,
    t: u64,
}

impl AudioSource for Tone {
    fn seek(&mut self, seconds: f64) {
        self.t = (seconds * self.rate) as u64;
    }

    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        for _ in 0..480 {
            let v = (self.t as f64 / self.rate * 440.0 * std::f64::consts::TAU).sin() as f32 * 0.5;
            out.extend(std::iter::repeat_n(v, self.channels));
            self.t += 1;
        }
        true
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut secs = 3.0;
    let mut volume = 0.2;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--volume" => volume = args.next().and_then(|v| v.parse().ok()).expect("--volume 0..1"),
            s => secs = s.parse().expect("seconds"),
        }
    }
    let t0 = Instant::now();
    let mut p = Player::new();
    p.set_volume(volume);
    p.set_source(Some(Box::new(|rate, channels| Ok(Box::new(Tone { rate: rate as f64, channels: channels as usize, t: 0 }) as Box<dyn AudioSource>))));
    while p.format().is_none() {
        assert!(p.error().is_none(), "{:?}", p.error());
        std::thread::sleep(Duration::from_millis(1));
    }
    println!("device open after {:.1} ms: {:?}", t0.elapsed().as_secs_f64() * 1000.0, p.format().unwrap());
    while !p.has_source() {
        std::thread::sleep(Duration::from_millis(1));
    }
    let tp = Instant::now();
    p.play_from(0.0);
    while p.position().is_none() {
        std::thread::sleep(Duration::from_millis(1));
    }
    let started = tp.elapsed();
    println!("clock running {:.1} ms after play", started.as_secs_f64() * 1000.0);
    let t1 = Instant::now();
    let p1 = p.position().unwrap();
    while t1.elapsed().as_secs_f64() < secs {
        std::thread::sleep(Duration::from_secs(1));
        let pos = p.position().unwrap() - p1;
        let wall = t1.elapsed().as_secs_f64();
        println!("  wall {wall:7.3} s  audio {pos:7.3} s  difference {:+6.1} ms", (pos - wall) * 1000.0);
    }
    p.pause();
    let held = p.position().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    println!("paused: clock moved {:.1} ms in 300 ms", (p.position().unwrap() - held) * 1000.0);
}
