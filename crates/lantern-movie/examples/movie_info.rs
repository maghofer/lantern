//! Print what `lantern_movie::probe` reads from movie files, and how long it took.
//!
//! `cargo run --release -p lantern-movie --example movie_info -- <file>... [--quiet]`
//! A folder argument probes every movie in it (not recursive; macOS `._` files are skipped).

use std::path::PathBuf;
use std::time::Instant;

fn main() {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut quiet = false;
    for a in std::env::args().skip(1) {
        if a == "--quiet" {
            quiet = true;
            continue;
        }
        let p = PathBuf::from(a);
        if p.is_dir() {
            let mut list: Vec<PathBuf> = std::fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| lantern_movie::is_movie_path(p)).collect();
            list.sort();
            files.extend(list);
        } else {
            files.push(p);
        }
    }
    let t = Instant::now();
    match lantern_movie::ffmpeg() {
        Ok(f) => println!("FFmpeg {} ({}), loaded in {:.1} ms", f.version, f.license, t.elapsed().as_secs_f64() * 1000.0),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
    for path in files {
        let t = Instant::now();
        let r = lantern_movie::probe_media(&path);
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        println!("\n{}  ({ms:.1} ms)", path.display());
        match r {
            Err(e) => println!("  error: {e}"),
            Ok(info) => {
                if let Some(v) = &info.video {
                    println!(
                        "  {} {} {}x{} {} {:.3} fps, {} frames{}, TC {}, {}",
                        info.container,
                        v.codec,
                        v.width,
                        v.height,
                        v.pixel_format,
                        v.fps().unwrap_or(0.0),
                        v.frame_count.map_or("?".into(), |n| n.to_string()),
                        if v.frame_count_estimated { " (est.)" } else { "" },
                        info.timecode.map_or("-".into(), |t| t.to_string()),
                        v.color_matrix
                    );
                }
                for a in &info.audio {
                    println!("  audio {} {} Hz {} ch [{}], {:.3} s", a.codec, a.sample_rate, a.channels, a.channel_names.join(" "), info.duration.unwrap_or(0.0));
                }
                if !quiet {
                    for e in &info.metadata.entries {
                        println!("    {:<16} {:<18} {}", e.group, e.key, e.value);
                    }
                }
            }
        }
    }
}
