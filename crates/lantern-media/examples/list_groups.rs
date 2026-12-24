//! Time the Open browser's folder listing: one directory listing, sequences collapsed.
//!
//! `cargo run --release -p lantern-media --example list_groups -- <folder> [<folder> ...]`
//!
//! Only reads the directory (no file is opened). Run twice to see cold vs. cached listing.

use std::path::Path;
use std::time::Instant;

fn main() {
    let dirs: Vec<String> = std::env::args().skip(1).collect();
    if dirs.is_empty() {
        eprintln!("usage: list_groups <folder> [<folder> ...]");
        std::process::exit(2);
    }
    for dir in &dirs {
        let t = Instant::now();
        let mut first_update = None;
        let listed = lantern_seq::list_folder(Path::new(dir), lantern_io::is_supported_name, 512, |_| {
            first_update.get_or_insert_with(|| t.elapsed());
            true
        });
        let took = t.elapsed();
        match listed {
            Ok(l) => {
                println!(
                    "{dir}: {} entries in {:.1} ms (first update after {:.1} ms): {} folders, {} groups, {} other files",
                    l.listed,
                    took.as_secs_f64() * 1e3,
                    first_update.unwrap_or(took).as_secs_f64() * 1e3,
                    l.folders.len(),
                    l.groups.len(),
                    l.others.len()
                );
                for g in l.groups.iter().filter(|g| g.count > 1).take(10) {
                    println!("  {}  {} files, {} missing, {:.1} GB", g.label(), g.count, g.missing(), g.bytes as f64 / 1e9);
                }
            }
            Err(e) => println!("{dir}: error {e}"),
        }
    }
}
