//! Decode cost of image files, without the read: each file is read into memory once, then
//! decoded several times; prints the layout, whether the frame is zero-copy, the best decode time
//! and the metadata.
//!
//! `cargo run --release -p lantern-io --example decode_bench -- <file>... [--runs N] [--quiet]`

use std::path::PathBuf;
use std::time::{Duration, Instant};

use lantern_io::{FileBytes, decode_keep_file, read_file_buffered};

fn main() {
    let mut files = Vec::new();
    let (mut runs, mut quiet) = (5, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--runs" => runs = args.next().and_then(|n| n.parse().ok()).expect("--runs N"),
            "--quiet" => quiet = true,
            _ => files.push(PathBuf::from(a)),
        }
    }
    for path in files {
        let bytes = read_file_buffered(&path, &|| false).expect("read");
        let mut best = Duration::MAX;
        let mut last = None;
        for _ in 0..runs {
            // Like a real read: a little spare capacity for the GPU padding.
            let mut buf = Vec::with_capacity(bytes.len() + 8);
            buf.extend_from_slice(&bytes);
            let file = FileBytes::from_vec(buf);
            let t = Instant::now();
            let r = decode_keep_file(&path, file);
            best = best.min(t.elapsed());
            last = Some(r);
        }
        println!("{}  ({:.1} MB)", path.display(), bytes.len() as f64 / 1e6);
        match last.expect("one run") {
            Err(e) => println!("  error: {e}"),
            Ok((img, spare)) => {
                let l = img.info.layout;
                println!(
                    "  {} x {}, {}, {}, decode {:.2} ms, {:.1} MB in RAM",
                    l.width,
                    l.height,
                    l.describe(),
                    if spare.is_none() { "zero-copy" } else { "decoded" },
                    best.as_secs_f64() * 1000.0,
                    img.byte_size() as f64 / 1e6
                );
                if !quiet {
                    for e in &img.info.metadata.entries {
                        println!("    {:<8} {:<14} {}", e.group, e.key, e.value);
                    }
                }
            }
        }
    }
}
