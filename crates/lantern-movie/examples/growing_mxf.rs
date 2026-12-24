//! Check how Lantern sees an MXF that is (or looks) still being written, or play the writer.
//!
//! `cargo run --release -p lantern-movie --example growing_mxf -- <file.mxf>`
//!   reads the header, counts the whole frames from the file size, opens FFmpeg on the cut view
//!   and decodes the first and last frame.
//!
//! `cargo run --release -p lantern-movie --example growing_mxf -- --write <src.mxf> <dst.mxf> [--fps N] [--frames N] [--open-header]`
//!   writes `src` to `dst` the way a scanner records: header first, then frame after frame at
//!   `--fps` (default 5) in pieces, stopping after `--frames` (default all), then the rest
//!   (footer) and the final header. With `--open-header` the header is written as "open,
//!   incomplete" with durations 0 until the end, like a writer that fills them in last.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use lantern_movie::{ByteSource, FileBytes, GrowingMxf, Input, MovieDecoder, MxfLayout};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--write") {
        write(&args[1..]);
        return;
    }
    let path = PathBuf::from(args.first().expect("usage: growing_mxf <file.mxf> | --write <src> <dst> [--fps N] [--frames N] [--open-header]"));
    let src = FileBytes::open(&path).expect("open");
    let t = Instant::now();
    let Some(mut layout) = MxfLayout::read(&src).expect("read") else {
        println!("not an MXF (or no frame after its header)");
        return;
    };
    layout.measure_edit_unit(&src).expect("measure");
    println!(
        "{}: {} bytes; header {:?}, footer at {}, essence from {}, {} bytes per frame, header says {:?} frames  ({:.1} ms)",
        path.display(),
        src.len(),
        layout.status,
        layout.footer,
        layout.essence_start,
        layout.edit_unit.map_or("varying".into(), |u| u.to_string()),
        layout.declared,
        t.elapsed().as_secs_f64() * 1000.0
    );
    let Some(n) = layout.frames_in(&src, src.len()).expect("count") else {
        println!("frames vary in size: no count from the file size");
        return;
    };
    println!("whole frames in the file: {n}; finished: {}", layout.finished(src.len()));
    if n == 0 {
        return;
    }
    let view = std::sync::Arc::new(GrowingMxf::new(&path, &layout, n).expect("view"));
    let t = Instant::now();
    let mut d = MovieDecoder::open(Input::bytes(view), None, 8).expect("FFmpeg open of the view");
    println!("FFmpeg on the view: {} frames, opened in {:.1} ms", d.frame_count(), t.elapsed().as_secs_f64() * 1000.0);
    for f in [0, n / 2, n - 1] {
        let t = Instant::now();
        let img = d.decode(f, &|| false).expect("decode");
        println!(
            "  frame {f}: {}x{} TC {:?} in {:.1} ms",
            img.info.layout.width,
            img.info.layout.height,
            img.info.timecode.map(|t| t.to_string()),
            t.elapsed().as_secs_f64() * 1000.0
        );
    }
    match d.decode(n, &|| false) {
        Ok(_) => println!("  frame {n} (past the end) decoded: unexpected"),
        Err(e) => println!("  frame {n} (past the end): {e}"),
    }
}

fn write(args: &[String]) {
    let (src, dst) = (PathBuf::from(&args[0]), PathBuf::from(&args[1]));
    let mut fps = 5.0f64;
    let mut stop = usize::MAX;
    let mut open_header = false;
    let mut it = args[2..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--fps" => fps = it.next().and_then(|v| v.parse().ok()).expect("--fps N"),
            "--frames" => stop = it.next().and_then(|v| v.parse().ok()).expect("--frames N"),
            "--open-header" => open_header = true,
            _ => panic!("unknown argument {a}"),
        }
    }
    let bytes = FileBytes::open(&src).expect("open source");
    let mut layout = MxfLayout::read(&bytes).expect("read").expect("an MXF");
    layout.measure_edit_unit(&bytes).expect("measure");
    let unit = layout.edit_unit.expect("constant frame size (CBE) needed to cut frames");
    let total = layout.frames_in(&bytes, bytes.len()).expect("count").expect("count");
    let start = layout.essence_start;
    let mut input = std::fs::File::open(&src).expect("open source");
    let mut head = vec![0u8; start as usize];
    input.read_exact(&mut head).expect("header");
    let final_head = head.clone();
    if open_header {
        // As a writer that fills the header in at the end: open, incomplete, durations 0.
        head[14] = 1;
        for tag in [[0x02u8, 0x02, 0, 8], [0x30, 0x02, 0, 8], [0x3f, 0x0d, 0, 8]] {
            let mut i = 0;
            while let Some(p) = head[i..].windows(4).position(|w| w == tag) {
                let at = i + p + 4;
                head[at..at + 8].fill(0);
                i = at;
            }
        }
    }
    let mut out = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(&dst).expect("create destination");
    out.write_all(&head).expect("write header");
    out.flush().expect("flush");
    let frames = total.min(stop);
    println!("writing {frames} of {total} frames of {unit} bytes at {fps} fps to {}", dst.display());
    let period = Duration::from_secs_f64(1.0 / fps);
    let mut buf = vec![0u8; unit as usize];
    let t0 = Instant::now();
    for f in 0..frames {
        input.read_exact(&mut buf).expect("read frame");
        // In two pieces, as a frame arrives: a reader may see half a frame.
        let half = buf.len() / 2;
        out.write_all(&buf[..half]).expect("write");
        out.flush().expect("flush");
        std::thread::sleep(period / 3);
        out.write_all(&buf[half..]).expect("write");
        out.flush().expect("flush");
        let due = t0 + period * (f as u32 + 1);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if f % 25 == 0 {
            println!("  {f} frames");
        }
    }
    if frames == total {
        // The rest (footer, index, RIP) and the final header.
        std::io::copy(&mut input, &mut out).expect("copy footer");
        out.seek(SeekFrom::Start(0)).expect("seek");
        out.write_all(&final_head).expect("final header");
        println!("finished: footer and final header written");
    } else {
        println!("stopped after {frames} frames (no footer)");
    }
}
