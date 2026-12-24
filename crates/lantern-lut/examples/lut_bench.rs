//! Time loading a LUT file and applying it on the CPU.
//!
//! `cargo run --release -p lantern-lut --example lut_bench -- <file.cube|file.3dl>`

use std::path::PathBuf;
use std::time::Instant;

use lantern_lut::Lut;

fn main() {
    let path = PathBuf::from(std::env::args().nth(1).expect("usage: lut_bench <lut file>"));
    let mut times = Vec::new();
    let mut lut = None;
    for _ in 0..5 {
        let t = Instant::now();
        lut = Some(Lut::load(&path).unwrap_or_else(|e| panic!("{e}")));
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let lut = lut.expect("loaded");
    println!("title: {:?}", lut.title);
    println!("shaper: {:?}", lut.shaper.as_ref().map(|s| (s.size, s.domain_min, s.domain_max)));
    println!("cube: {:?}", lut.cube.as_ref().map(|c| (c.size, c.domain_min, c.domain_max)));
    println!("load ms (5 runs, first includes reading the file cold): {times:.1?}");

    let n = 1_000_000;
    let t = Instant::now();
    let mut acc = 0.0f32;
    for i in 0..n {
        let x = i as f32 / n as f32;
        acc += lut.apply([x, 1.0 - x, (x * 7.0).fract()])[1];
    }
    println!("apply: {:.1} ns per pixel (checksum {acc:.3})", t.elapsed().as_secs_f64() * 1e9 / n as f64);
    for v in [[0.0, 0.0, 0.0], [0.5, 0.5, 0.5], [1.0, 1.0, 1.0], [0.391, 0.391, 0.391]] {
        println!("{v:?} -> {:?}", lut.apply(v));
    }
}
