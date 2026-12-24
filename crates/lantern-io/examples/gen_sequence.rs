//! Generate a synthetic "film scan" DPX sequence for testing Lantern.
//!
//! cargo run --release -p lantern-io --example gen_sequence -- <out_dir> [--count 240] [--start 86400]
//!     [--size 4096x3112] [--bits 10|12|16] [--packed] [--mono] [--alpha] [--le] [--skip 5,17]
//!     [--format dpx|tif|tif-lzw|tif-deflate|png|jpg|exr|exr-zip|exr-piz|exr-dwaa|exr-dwab]
//!
//! EXR frames are half-float RGB(A), the codes turned into scene-linear values (2.2 gamma undone).
//!
//! Formats other than DPX are 8 or 16 bits (JPEG 8) and get film-like grain, so compressed sizes
//! and decode times are realistic rather than those of flat gradients.
//!
//! Each frame has an overscan border with perforations, a content area with a gradient, colour
//! bars, a bar that moves from frame to frame, and an alpha ramp. Header timecode starts at
//! 01:00:00:00 and the keycode counts up.

use std::path::PathBuf;

use lantern_core::{ChannelLayout, Packing, PixelLayout, Timecode};
use lantern_io::dpx;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out: Option<PathBuf> = None;
    let (mut count, mut start, mut w, mut h, mut bits) = (240i64, 86400i64, 4096u32, 3112u32, 10u8);
    let (mut mono, mut alpha, mut le, mut packed) = (false, false, false, false);
    let mut skip: Vec<i64> = Vec::new();
    let mut format = String::from("dpx");
    while let Some(a) = args.next() {
        let mut val = || args.next().expect("missing value");
        match a.as_str() {
            "--count" => count = val().parse().unwrap(),
            "--start" => start = val().parse().unwrap(),
            "--bits" => bits = val().parse().unwrap(),
            "--size" => {
                let v = val();
                let (a, b) = v.split_once('x').expect("WxH");
                (w, h) = (a.parse().unwrap(), b.parse().unwrap());
            }
            "--skip" => skip = val().split(',').map(|s| s.trim().parse().unwrap()).collect(),
            "--mono" => mono = true,
            "--alpha" => alpha = true,
            "--le" => le = true,
            "--packed" => packed = true,
            "--format" => format = val(),
            _ => out = Some(PathBuf::from(a)),
        }
    }
    let out = out.expect("usage: gen_sequence <out_dir> [options]");
    std::fs::create_dir_all(&out).unwrap();

    let channels = match (mono, alpha) {
        (true, _) => ChannelLayout::Luma,
        (false, true) => ChannelLayout::Rgba,
        _ => ChannelLayout::Rgb,
    };
    // --packed: DPX packing 0 (tight 12-bit), as written by ARRISCAN and DIAMANT.
    let packing = if packed && bits == 12 { Packing::Packed } else { Packing::FilledA };
    let bits = if format == "dpx" { bits } else if format == "jpg" || bits <= 8 { 8 } else { 16 };
    let layout = PixelLayout::interleaved(w, h, channels, bits, packing, !le, PixelLayout::natural_stride(w, channels, bits, packing));
    let max = layout.max_code() as f32;

    // Content area inside the overscan (like a 1.33 image inside a full scan).
    let (cx0, cy0) = (w / 12, h / 14);
    let (cx1, cy1) = (w - w / 20, h - h / 14);

    let frames: Vec<i64> = (start..start + count).filter(|f| !skip.contains(&(f - start))).collect();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let t0 = std::time::Instant::now();
    std::thread::scope(|s| {
        for chunk in frames.chunks(frames.len().div_ceil(threads).max(1)) {
            let (out, format) = (&out, &format);
            s.spawn(move || {
                for &frame in chunk {
                    let i = frame - start;
                    let bar_x = cx0 + ((i as u32 * 37) % (cx1 - cx0));
                    let opts = dpx::WriteOptions {
                        layout,
                        timecode: Some(Timecode::new(1, 0, 0, 0).offset(i, 24.0)),
                        frame_rate: Some(24.0),
                        keycode: Some(["KU", "35", "00", "123456", Box::leak(format!("{:04}", 1000 + i / 16).into_boxed_str())]),
                        creator: "lantern gen_sequence",
                    };
                    let pixel = |x: u32, y: u32, c: u32| {
                        let content = x >= cx0 && x < cx1 && y >= cy0 && y < cy1;
                        let v: f32 = if !content {
                            // Overscan: film base with bright perforations on the left.
                            let perf = x > w / 60 && x < w / 60 + w / 40 && (y % (h / 4)) < h / 10;
                            if perf { 0.85 } else { 0.09 }
                        } else if c == 3 {
                            // Alpha: a horizontal ramp.
                            (x - cx0) as f32 / (cx1 - cx0) as f32
                        } else if x >= bar_x && x < bar_x + w / 64 {
                            0.95
                        } else if y < cy0 + (cy1 - cy0) / 3 {
                            // Colour bars.
                            let bar = ((x - cx0) * 7 / (cx1 - cx0)) as usize;
                            let bars = [[0.75, 0.75, 0.75], [0.75, 0.75, 0.0], [0.0, 0.75, 0.75], [0.0, 0.75, 0.0], [0.75, 0.0, 0.75], [0.75, 0.0, 0.0], [0.0, 0.0, 0.75]];
                            if mono { 0.1 + 0.1 * bar as f32 } else { bars[bar][c as usize] }
                        } else {
                            // Gradient: R across, G down, B diagonal.
                            let fx = (x - cx0) as f32 / (cx1 - cx0) as f32;
                            let fy = (y - cy0) as f32 / (cy1 - cy0) as f32;
                            match c {
                                0 => fx,
                                1 => fy,
                                _ => 1.0 - (fx + fy) / 2.0,
                            }
                        };
                        (v.clamp(0.0, 1.0) * max) as u32
                    };
                    if format == "dpx" {
                        let data = dpx::write(&opts, pixel);
                        std::fs::write(out.join(format!("scan.{frame:07}.dpx")), data).unwrap();
                    } else {
                        let ext = format.split('-').next().unwrap();
                        let path = out.join(format!("scan.{frame:07}.{ext}"));
                        write_other(format, &path, &layout, |x, y, c| grain(pixel(x, y, c), max, (x, y, c), i));
                    }
                }
            });
        }
    });
    let bytes: u64 = std::fs::read_dir(&out).unwrap().filter_map(|e| e.ok()?.metadata().ok()).map(|m| m.len()).sum();
    println!("wrote {} frames to {} in {:.1}s ({:.0} MB in the folder)", frames.len(), out.display(), t0.elapsed().as_secs_f64(), bytes as f64 / 1e6);
}

/// Film-like grain: a few percent of hash noise, different per pixel, channel and frame.
fn grain(v: u32, max: f32, (x, y, c): (u32, u32, u32), frame: i64) -> u32 {
    let mut h = x.wrapping_mul(0x9e37_79b9) ^ y.wrapping_mul(0x85eb_ca6b) ^ c.wrapping_mul(0xc2b2_ae35) ^ (frame as u32).wrapping_mul(0x27d4_eb2f);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    let n = (h & 0xffff) as f32 / 65535.0 - 0.5;
    (v as f32 + n * 0.04 * max).clamp(0.0, max) as u32
}

/// Write one frame as TIFF (uncompressed, LZW or Deflate), PNG or JPEG.
fn write_other(format: &str, path: &std::path::Path, l: &PixelLayout, px: impl Fn(u32, u32, u32) -> u32) {
    use tiff::encoder::{Compression, DeflateLevel, TiffEncoder, colortype};
    let n = l.channels.count();
    let samples = (0..l.height).flat_map(|y| (0..l.width).flat_map(move |x| (0..n).map(move |c| (x, y, c))));
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let (w, h) = (l.width, l.height);
    match format {
        "tif" | "tif-lzw" | "tif-deflate" => {
            let comp = match format {
                "tif-lzw" => Compression::Lzw,
                "tif-deflate" => Compression::Deflate(DeflateLevel::Balanced),
                _ => Compression::Uncompressed,
            };
            let mut e = TiffEncoder::new(file).unwrap().with_compression(comp);
            macro_rules! put {
                ($ct:ty, $t:ty) => {{
                    let v: Vec<$t> = samples.map(|(x, y, c)| px(x, y, c) as $t).collect();
                    e.write_image::<$ct>(w, h, &v).unwrap()
                }};
            }
            match (l.channels, l.bit_depth) {
                (ChannelLayout::Luma, 8) => put!(colortype::Gray8, u8),
                (ChannelLayout::Luma, _) => put!(colortype::Gray16, u16),
                (ChannelLayout::Rgb, 8) => put!(colortype::RGB8, u8),
                (ChannelLayout::Rgb, _) => put!(colortype::RGB16, u16),
                (_, 8) => put!(colortype::RGBA8, u8),
                _ => put!(colortype::RGBA16, u16),
            }
        }
        "png" => {
            let mut e = png::Encoder::new(file, w, h);
            e.set_color(match l.channels {
                ChannelLayout::Luma => png::ColorType::Grayscale,
                ChannelLayout::Rgb => png::ColorType::Rgb,
                _ => png::ColorType::Rgba,
            });
            e.set_depth(if l.bit_depth == 8 { png::BitDepth::Eight } else { png::BitDepth::Sixteen });
            let data: Vec<u8> = if l.bit_depth == 8 {
                samples.map(|(x, y, c)| px(x, y, c) as u8).collect()
            } else {
                samples.flat_map(|(x, y, c)| (px(x, y, c) as u16).to_be_bytes()).collect()
            };
            e.write_header().unwrap().write_image_data(&data).unwrap();
        }
        "jpg" => {
            let data: Vec<u8> = samples.map(|(x, y, c)| px(x, y, c) as u8).collect();
            let color = match l.channels {
                ChannelLayout::Luma => jpeg_encoder::ColorType::Luma,
                ChannelLayout::Rgb => jpeg_encoder::ColorType::Rgb,
                _ => jpeg_encoder::ColorType::Rgba,
            };
            jpeg_encoder::Encoder::new(file, 95).encode(&data, w as u16, h as u16, color).unwrap();
        }
        f if f.starts_with("exr") => write_exr(f, file, l, px),
        f => panic!("unknown --format {f}"),
    }
}

/// Write one frame as half-float EXR (`exr`, `exr-zip`, `exr-piz`, `exr-dwaa`, `exr-dwab`).
fn write_exr(format: &str, file: impl std::io::Write + std::io::Seek, l: &PixelLayout, px: impl Fn(u32, u32, u32) -> u32) {
    use exr::prelude::*;
    let compression = match format {
        "exr-zip" => Compression::ZIP16,
        "exr-piz" => Compression::PIZ,
        "exr-dwaa" => Compression::DWAA(None),
        "exr-dwab" => Compression::DWAB(None),
        _ => Compression::Uncompressed,
    };
    let (w, h) = (l.width as usize, l.height as usize);
    let max = l.max_code() as f32;
    let names = ["R", "G", "B", "A"];
    let n = l.channels.count().min(4) as usize;
    let list: Vec<AnyChannel<FlatSamples>> = (0..n)
        .map(|c| {
            let v: Vec<f16> = (0..w * h)
                .map(|i| {
                    let code = px((i % w) as u32, (i / w) as u32, c as u32) as f32 / max;
                    f16::from_f32(if c == 3 { code } else { code.powf(2.2) })
                })
                .collect();
            AnyChannel::new(names[c], FlatSamples::F16(v))
        })
        .collect();
    let channels = AnyChannels::sort(list.into());
    let layer = Layer::new((w, h), LayerAttributes::named("scan"), Encoding { compression, blocks: Blocks::ScanLines, line_order: LineOrder::Increasing }, channels);
    Image::from_layer(layer).write().to_buffered(file).unwrap();
}
