//! OpenEXR reader (basic): the RGB(A) or Y(A) channels of the first part, as half or float.
//!
//! Uses the `exr` crate's block API (scanline and tiled; NONE, RLE, ZIPS, ZIP, PIZ, PXR24, B44(A),
//! DWAA, DWAB). Blocks are decompressed on our own threads, band by band, and each block's chosen
//! channels go straight into one interleaved buffer (half stays half; a mix with float becomes
//! float). The crate's own image reader is not used: it builds a new thread pool (one thread per
//! core) for every file, which slowed start-up and playback. The data window is placed in the
//! display window. Other parts and channel groups are listed in the metadata only.

use std::collections::HashSet;
use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

use exr::block::chunk::{Chunk, CompressedBlock};
use exr::block::UncompressedBlock;
use exr::meta::attribute::{AttributeValue, IntegerBounds, SampleType as ExrSample, Text};
use exr::meta::header::Header;
use exr::meta::{BlockDescription, MetaData};
use exr::prelude::{Vec2, f16};
use lantern_core::{ChannelLayout, ImageInfo, Metadata, PixelLayout, RawImage, SampleType, Timecode, Transfer};

use crate::IoError;

pub fn sniff(b: &[u8]) -> bool {
    b.starts_with(&[0x76, 0x2f, 0x31, 0x01])
}

fn err(e: exr::error::Error) -> IoError {
    IoError::Unsupported(format!("EXR: {e}"))
}

/// Metadata keys must be `'static`; EXR attribute names are not. Each distinct name is leaked
/// once (there are few), so decoding frame after frame does not grow memory.
fn intern(s: &str) -> &'static str {
    static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut names = NAMES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = names.get(s) {
        return n;
    }
    let n: &'static str = Box::leak(s.to_owned().into_boxed_str());
    names.insert(n);
    n
}

/// Which channels to show: the layout and the index of each, in layout order.
fn choose(names: &[String]) -> Option<(ChannelLayout, Vec<usize>, String)> {
    // Channel groups by prefix ("" for plain R, G, B; "beauty." for beauty.R ...), in file order.
    let mut prefixes: Vec<String> = Vec::new();
    for n in names {
        let p = n.rfind('.').map_or("", |i| &n[..=i]).to_string();
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    }
    // Plain channels first.
    prefixes.sort_by_key(|p| !p.is_empty());
    let find = |p: &str, c: &str| names.iter().position(|n| n.len() == p.len() + c.len() && n.starts_with(p) && n[p.len()..].eq_ignore_ascii_case(c));
    for p in &prefixes {
        let a = find(p, "A");
        if let (Some(r), Some(g), Some(b)) = (find(p, "R"), find(p, "G"), find(p, "B")) {
            return Some(match a {
                Some(a) => (ChannelLayout::Rgba, vec![r, g, b, a], p.clone()),
                None => (ChannelLayout::Rgb, vec![r, g, b], p.clone()),
            });
        }
        if let Some(y) = find(p, "Y") {
            return Some(match a {
                Some(a) => (ChannelLayout::LumaAlpha, vec![y, a], p.clone()),
                None => (ChannelLayout::Luma, vec![y], p.clone()),
            });
        }
    }
    None
}

pub fn decode(bytes: &[u8]) -> Result<RawImage, IoError> {
    let reader = exr::block::read(Cursor::new(bytes), false).map_err(err)?;
    let meta = reader.meta_data().clone();
    let header = meta.headers.first().ok_or_else(|| IoError::Unsupported("EXR without parts".into()))?;
    if header.deep {
        return Err(IoError::Unsupported("deep EXR".into()));
    }
    if let Some(c) = header.channels.list.iter().find(|c| c.sampling.x() != 1 || c.sampling.y() != 1) {
        return Err(IoError::Unsupported(format!("EXR with subsampled channel {} (luminance/chroma)", c.name)));
    }
    let names: Vec<String> = header.channels.list.iter().map(|c| c.name.to_string()).collect();
    let (channels, pick, prefix) = choose(&names).ok_or_else(|| IoError::Unsupported(format!("EXR without R, G, B or Y channels ({})", names.join(", "))))?;
    let types: Vec<ExrSample> = header.channels.list.iter().map(|c| c.sample_type).collect();
    if pick.iter().any(|&i| types[i] == ExrSample::U32) {
        return Err(IoError::Unsupported("EXR with 32-bit integer colour channels".into()));
    }
    let md = metadata(&meta, header, &names, (&pick, &prefix));
    let half = pick.iter().all(|&i| types[i] == ExrSample::F16);
    let bytes_per = if half { 2 } else { 4 };
    let n = channels.count() as usize;

    // Decode the data window (part 0, full resolution) into an interleaved buffer.
    let data = header.data_window();
    let (dw, dh) = (data.size.x(), data.size.y());
    let stride = dw * n * bytes_per;
    let mut out = crate::zeroed(crate::pixel_bytes(dw as u64, dh as u64, (n * bytes_per) as u64)?)?;
    let band_rows = match header.blocks {
        BlockDescription::ScanLines => header.compression.scan_lines_per_block(),
        BlockDescription::Tiles(t) => t.tile_size.y(),
    }
    .max(1);
    let chunks: Vec<Chunk> =
        reader.filter_chunks(false, |_, _, b| b.layer == 0 && b.level == Vec2(0, 0)).map_err(err)?.collect::<Result<_, _>>().map_err(err)?;
    // Which band of `band_rows` lines each chunk belongs to (before decompressing it).
    let band_of = |c: &Chunk| match &c.compressed_block {
        CompressedBlock::ScanLine(b) => (b.y_coordinate as i64 - data.position.y() as i64).max(0) as usize / band_rows,
        CompressedBlock::Tile(t) => t.coordinates.tile_index.y(),
        _ => usize::MAX,
    };
    let bands = dh.div_ceil(band_rows);
    let mut per_band: Vec<Vec<Chunk>> = (0..bands).map(|_| Vec::new()).collect();
    for c in chunks {
        let b = band_of(&c);
        if b < bands {
            per_band[b].push(c);
        }
    }
    let mut work: Vec<(Vec<Chunk>, &mut [u8])> = per_band.into_iter().zip(out.chunks_mut(band_rows * stride)).collect();
    let threads = crate::decode_threads(work.len());
    let per = work.len().div_ceil(threads).max(1);
    let place = |band: &mut [u8], band_y: usize, block: UncompressedBlock| {
        let (bx, by) = (block.index.pixel_position.x(), block.index.pixel_position.y());
        let (bw, bh) = (block.index.pixel_size.x(), block.index.pixel_size.y());
        let line_bytes: usize = types.iter().map(|t| t.bytes_per_sample() * bw).sum();
        for (ly, line) in block.data.chunks_exact(line_bytes).take(bh).enumerate() {
            let row = &mut band[(by + ly - band_y) * stride..][..stride];
            let mut at = 0;
            for (ci, t) in types.iter().enumerate() {
                let len = t.bytes_per_sample() * bw;
                let src = &line[at..at + len];
                at += len;
                let Some(c) = pick.iter().position(|&p| p == ci) else { continue };
                let dst = |x: usize| (bx + x) * n * bytes_per + c * bytes_per;
                match (t, half) {
                    (ExrSample::F16, true) | (ExrSample::F32, false) => {
                        for (x, s) in src.chunks_exact(bytes_per).enumerate() {
                            row[dst(x)..dst(x) + bytes_per].copy_from_slice(s);
                        }
                    }
                    (ExrSample::F16, false) => {
                        for (x, s) in src.as_chunks::<2>().0.iter().enumerate() {
                            let v = f16::from_bits(u16::from_ne_bytes(*s)).to_f32();
                            row[dst(x)..dst(x) + 4].copy_from_slice(&v.to_ne_bytes());
                        }
                    }
                    _ => unreachable!("U32 refused, F32 never mixed into half"),
                }
            }
        }
    };
    let decode_bands = |group: &mut [(Vec<Chunk>, &mut [u8])], first: usize| -> Result<(), IoError> {
        for (i, (chunks, band)) in group.iter_mut().enumerate() {
            for c in std::mem::take(chunks) {
                let block = UncompressedBlock::decompress_chunk(c, &meta, false).map_err(err)?;
                place(band, (first + i) * band_rows, block);
            }
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let handles: Vec<_> = work
            .chunks_mut(per)
            .enumerate()
            .map(|(g, group)| {
                let decode_bands = &decode_bands;
                scope.spawn(move || decode_bands(group, g * per))
            })
            .collect();
        handles.into_iter().try_for_each(crate::joined)
    })?;

    // The display window is the image; place the data window in it (usually they are equal).
    let display = header.shared_attributes.display_window;
    let (w, h) = (display.size.x(), display.size.y());
    if w == 0 || h == 0 {
        return Err(IoError::Unsupported("EXR with an empty display window".into()));
    }
    let (out, stride) = if display == data {
        (out, stride)
    } else {
        let dstride = w * n * bytes_per;
        let mut shown = crate::zeroed(crate::pixel_bytes(w as u64, h as u64, (n * bytes_per) as u64)?)?;
        let dx = data.position.x() as i64 - display.position.x() as i64;
        let dy = data.position.y() as i64 - display.position.y() as i64;
        let (x0, x1) = (dx.max(0), (dx + dw as i64).min(w as i64));
        if x0 < x1 {
            for y in dy.max(0)..(dy + dh as i64).min(h as i64) {
                let src = &out[(y - dy) as usize * stride + (x0 - dx) as usize * n * bytes_per..][..(x1 - x0) as usize * n * bytes_per];
                shown[y as usize * dstride + x0 as usize * n * bytes_per..][..src.len()].copy_from_slice(src);
            }
        }
        (shown, dstride)
    };

    let sample = if half { SampleType::Half } else { SampleType::Float };
    let layout = PixelLayout::interleaved_float(w as u32, h as u32, channels, sample, cfg!(target_endian = "big"), stride as u32);
    let attrs = &header.shared_attributes;
    let timecode = attrs.time_code.map(|t| Timecode::new(t.hours, t.minutes, t.seconds, t.frame));
    let frame_rate = header.own_attributes.frames_per_second.filter(|r| r.1 != 0 && r.0 > 0).map(|r| r.0 as f64 / r.1 as f64);
    let pixel_aspect = if attrs.pixel_aspect > 0.0 { attrs.pixel_aspect as f64 } else { 1.0 };
    let info = ImageInfo { layout, timecode, frame_rate, pixel_aspect, transfer: Transfer::Linear, metadata: md };
    Ok(RawImage::decoded(info, out))
}

fn value_text(v: &AttributeValue) -> String {
    let s = match v {
        AttributeValue::Text(t) => t.to_string(),
        AttributeValue::TextVector(v) => v.iter().map(Text::to_string).collect::<Vec<_>>().join(", "),
        AttributeValue::F32(f) => format!("{f}"),
        AttributeValue::F64(f) => format!("{f}"),
        AttributeValue::I32(i) => format!("{i}"),
        AttributeValue::Rational((a, b)) => format!("{a}/{b}"),
        AttributeValue::TimeCode(t) => format!("{:02}:{:02}:{:02}:{:02}", t.hours, t.minutes, t.seconds, t.frame),
        v => format!("{v:?}"),
    };
    // Keep matrices and binary blobs readable in the panel.
    if s.chars().count() > 160 { s.chars().take(157).collect::<String>() + "..." } else { s }
}

fn bounds(b: IntegerBounds) -> String {
    format!("{} x {} at ({}, {})", b.size.x(), b.size.y(), b.position.x(), b.position.y())
}

fn metadata(meta: &MetaData, h: &Header, names: &[String], (pick, prefix): (&[usize], &str)) -> Metadata {
    let mut md = Metadata::default();
    let g = "File";
    md.push(g, "Format", "OpenEXR");
    md.push_opt(g, "Creator", h.own_attributes.software_name.as_ref());
    md.push_opt(g, "Created", h.own_attributes.capture_date.as_ref());
    md.push_opt(g, "Owner", h.own_attributes.owner.as_ref());
    md.push_opt(g, "Comments", h.own_attributes.comments.as_ref());
    if meta.headers.len() > 1 {
        let parts: Vec<String> =
            meta.headers.iter().enumerate().map(|(i, p)| p.own_attributes.layer_name.as_ref().map_or(format!("#{i}"), |n| n.to_string())).collect();
        md.push(g, "Parts", format!("{} (showing the first): {}", parts.len(), parts.join(", ")));
    }

    let g = "Image";
    let a = &h.shared_attributes;
    md.push(g, "Display window", bounds(a.display_window));
    md.push(g, "Data window", bounds(h.data_window()));
    md.push(g, "Compression", format!("{:?}", h.compression));
    md.push(g, "Storage", if h.blocks.has_tiles() { "tiles" } else { "scanlines" });
    md.push(g, "Shown", pick.iter().map(|&i| names[i].as_str()).collect::<Vec<_>>().join(", "));
    let list: Vec<String> = h.channels.list.iter().map(|c| format!("{} ({:?})", c.name, c.sample_type)).collect();
    md.push(g, "Channels", list.join(", "));
    let others: Vec<&str> = names.iter().filter(|n| !n.starts_with(prefix) || n[prefix.len()..].contains('.')).map(String::as_str).collect();
    if !others.is_empty() {
        md.push(g, "Not shown", others.join(", "));
    }
    if let Some(c) = a.chromaticities {
        md.push(
            g,
            "Chromaticities",
            format!("R {:.4} {:.4}, G {:.4} {:.4}, B {:.4} {:.4}, W {:.4} {:.4}", c.red.x(), c.red.y(), c.green.x(), c.green.y(), c.blue.x(), c.blue.y(), c.white.x(), c.white.y()),
        );
    }
    if let Some(t) = a.time_code {
        md.push(g, "Time code", value_text(&AttributeValue::TimeCode(t)));
    }
    if let Some(r) = h.own_attributes.frames_per_second {
        md.push(g, "Frames per second", format!("{}/{}", r.0, r.1));
    }
    if let Some(k) = h.own_attributes.film_key_code {
        md.push("Film", "Keycode", format!("{} {} {} {} {}", k.film_manufacturer_code, k.film_type, k.film_roll_prefix, k.count, k.perforation_offset));
    }

    // Everything else in the header, sorted by name.
    let mut other: Vec<(&Text, &AttributeValue)> = a.other.iter().chain(h.own_attributes.other.iter()).collect();
    other.sort_by_key(|(k, _)| k.to_string());
    for (k, v) in other {
        md.push("Attributes", intern(&k.to_string()), value_text(v));
    }
    md
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use exr::meta::attribute::TimeCode;
    use exr::prelude::*;
    use lantern_core::SampleType;

    fn write(img: &Image<Layer<AnyChannels<FlatSamples>>>) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        img.write().to_buffered(&mut out).unwrap();
        out.into_inner()
    }

    fn rgba_half(w: usize, h: usize, compression: Compression, blocks: Blocks) -> (Vec<u8>, impl Fn(usize, usize, usize) -> f32) {
        let val = |x: usize, y: usize, c: usize| (x as f32 * 0.25 + y as f32 * 0.5 + c as f32) - 2.0;
        let chan = |name: &str, c: usize| {
            let v: Vec<f16> = (0..w * h).map(|i| f16::from_f32(val(i % w, i / w, c))).collect();
            AnyChannel::new(name, FlatSamples::F16(v))
        };
        // exr sorts channels by name (A, B, G, R); the reader must find them by name.
        let channels = AnyChannels::sort(smallvec::smallvec![chan("R", 0), chan("G", 1), chan("B", 2), chan("A", 3)]);
        let layer = Layer::new((w, h), LayerAttributes::named("beauty"), Encoding { compression, blocks, line_order: LineOrder::Increasing }, channels);
        let mut img = Image::from_layer(layer);
        img.attributes.time_code = Some(TimeCode { hours: 1, minutes: 2, seconds: 3, frame: 4, ..TimeCode::default() });
        (write(&img), val)
    }

    pub(crate) fn sample() -> Vec<u8> {
        rgba_half(37, 21, Compression::ZIP16, Blocks::ScanLines).0
    }

    #[test]
    fn rgba_half_in_each_compression() {
        for comp in [Compression::Uncompressed, Compression::RLE, Compression::ZIP16, Compression::PIZ, Compression::PXR24, Compression::B44, Compression::DWAA(None), Compression::DWAB(None)] {
            for blocks in [Blocks::ScanLines, Blocks::Tiles(Vec2(16, 8))] {
                let (bytes, val) = rgba_half(37, 21, comp, blocks);
                let img = decode(&bytes).unwrap();
                let l = img.info.layout;
                assert_eq!((l.width, l.height, l.channels, l.sample), (37, 21, ChannelLayout::Rgba, SampleType::Half), "{comp:?}");
                // PXR24 drops mantissa bits; B44 and DWA code blocks coarsely (steep ramps lose most).
                let tol_rel = match comp {
                    Compression::PXR24 => 0.01,
                    Compression::B44 | Compression::DWAA(_) | Compression::DWAB(_) => 0.3,
                    _ => 0.0,
                };
                // Lossless: every pixel exact. Lossy: a few spots within tolerance.
                let all: Vec<(u32, u32)> = (0..21).flat_map(|y| (0..37).map(move |x| (x, y))).collect();
                let spots: &[(u32, u32)] = if tol_rel == 0.0 { &all } else { &[(0, 0), (36, 20), (11, 7)] };
                for &(x, y) in spots {
                    for (c, got) in l.rgba(img.data(), x, y).iter().enumerate() {
                        let want = f16::from_f32(val(x as usize, y as usize, c)).to_f32();
                        let tol = tol_rel * want.abs().max(1.0);
                        assert!((got - want).abs() <= tol, "{comp:?} {blocks:?} {x},{y},{c}: {got} vs {want}");
                    }
                }
                assert_eq!(img.info.transfer, Transfer::Linear);
                assert_eq!(img.info.timecode, Some(Timecode::new(1, 2, 3, 4)));
            }
        }
    }

    #[test]
    fn float_luma_and_display_window() {
        // Y float, data window 4 x 3 at (2, 1) inside a 8 x 5 display window at (0, 0).
        let v: Vec<f32> = (0..12).map(|i| i as f32 + 0.5).collect();
        let channels = AnyChannels::sort(smallvec::smallvec![AnyChannel::new("Y", FlatSamples::F32(v))]);
        let attrs = LayerAttributes { layer_position: Vec2(2, 1), ..LayerAttributes::default() };
        let layer = Layer::new((4, 3), attrs, Encoding::default(), channels);
        let mut img = Image::from_layer(layer);
        img.attributes.display_window = IntegerBounds::new((0, 0), (8, 5));
        let img = decode(&write(&img)).unwrap();
        let l = img.info.layout;
        assert_eq!((l.width, l.height, l.channels, l.sample), (8, 5, ChannelLayout::Luma, SampleType::Float));
        assert_eq!(l.rgba(img.data(), 0, 0)[0], 0.0, "outside the data window");
        assert_eq!(l.rgba(img.data(), 2, 1)[0], 0.5);
        assert_eq!(l.rgba(img.data(), 5, 3)[0], 11.5);
        assert_eq!(l.rgba(img.data(), 6, 3)[0], 0.0);
    }

    #[test]
    fn layered_channels_and_mixed_types() {
        // No plain RGB: the first group with R, G, B is shown; float + half mix becomes float.
        let n = 4;
        let ch = |name: &str, v: f32, half: bool| {
            AnyChannel::new(name, if half { FlatSamples::F16(vec![f16::from_f32(v); n]) } else { FlatSamples::F32(vec![v; n]) })
        };
        let channels = AnyChannels::sort(smallvec::smallvec![
            ch("diffuse.R", 1.0, true),
            ch("diffuse.G", 2.0, false),
            ch("diffuse.B", 3.0, true),
            ch("depth.Z", 9.0, false)
        ]);
        let img = Image::from_layer(Layer::new((2, 2), LayerAttributes::default(), Encoding::default(), channels));
        let img = decode(&write(&img)).unwrap();
        let l = img.info.layout;
        assert_eq!((l.channels, l.sample), (ChannelLayout::Rgb, SampleType::Float));
        assert_eq!(l.rgba(img.data(), 1, 1), [1.0, 2.0, 3.0, 1.0]);
        assert_eq!(img.info.metadata.get("Image", "Not shown"), Some("depth.Z"));
        assert_eq!(img.info.metadata.get("Image", "Shown"), Some("diffuse.R, diffuse.G, diffuse.B"));
    }

    #[test]
    fn choose_prefers_plain_channels() {
        let names: Vec<String> = ["A", "B", "G", "R", "diffuse.B", "diffuse.G", "diffuse.R"].iter().map(|s| s.to_string()).collect();
        let (l, idx, p) = choose(&names).unwrap();
        assert_eq!((l, idx, p.as_str()), (ChannelLayout::Rgba, vec![3, 2, 1, 0], ""));
        assert!(choose(&["Z".to_string()]).is_none());
    }

    #[test]
    fn sniffs() {
        assert!(sniff(&[0x76, 0x2f, 0x31, 0x01, 2, 0, 0, 0]));
        assert!(!sniff(b"SDPX"));
    }
}
