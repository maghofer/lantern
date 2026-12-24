//! Check a sequence from the command line: `check <frame> [--full] [--threads N] [--all]`.
//! Prints the findings (the first 40 unless `--all`) and how long it took.

use lantern_check::{Control, Level, run};
use lantern_seq::SeqPattern;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.iter().find(|a| !a.starts_with("--") && args.iter().position(|x| x == *a).is_some_and(|i| i == 0 || args[i - 1] != "--threads")) else {
        eprintln!("usage: check <frame> [--full] [--threads N] [--all]");
        return;
    };
    let level = if args.iter().any(|a| a == "--full") { Level::Full } else { Level::Quick };
    let threads = args.iter().position(|a| a == "--threads").and_then(|i| args.get(i + 1)).and_then(|n| n.parse().ok()).unwrap_or(2);
    let (pattern, _) = SeqPattern::from_path(std::path::Path::new(path)).expect("not a frame of a sequence");
    let report = run(&pattern, level, threads, &Control { cancelled: &|| false, pause: &|| {}, progress: &|d, t| eprint!("\r{d}/{t}"), init: &|| {} }).expect("check failed");
    eprintln!();
    println!("{:?}: {} files, {} headers read, {} findings, {:.2} s", level, report.files, report.headers, report.findings.len(), report.elapsed.as_secs_f64());
    let shown = if args.iter().any(|a| a == "--all") { usize::MAX } else { 40 };
    for f in report.findings.iter().take(shown) {
        println!("{:>7?} {:>7}–{:<7} {:?}: {}", f.severity, f.first, f.last, f.kind, f.text);
    }
}
