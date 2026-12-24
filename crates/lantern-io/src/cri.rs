//! Blackmagic Cintel raw image files (`.cri`), written by the Cintel film scanner.
//!
//! A file is a list of key / length / value entries (little-endian `u32` key and length). Known
//! keys (from FFmpeg's `cri` decoder and the files themselves):
//!
//! | key | value |
//! |---|---|
//! | 1 | `DVCC` (magic) |
//! | 100 | width, height, colour model (Bayer phase and bit depth), 1 |
//! | 102 | codec name, `cintel_craw` when compressed |
//! | 103 | the picture data |
//! | 105 / 106 | horizontal / vertical flip (one byte) |
//! | 107 | frame rate (`f32`) |
//! | 109 | 3 x 3 colour matrix (`f32`, column by column; each column sums to 1) |
//! | 112 | another 3 x 3 matrix (meaning unknown; shown in the metadata only) |
//! | 110 | timecode `HH:MM:SS:FF:rate` |
//! | 119 | the four tile sizes (`u64`) of compressed data |
//!
//! Compressed pictures are four lossless JPEG tiles (`ljpeg.rs`), decoded on up to four threads.
//! Tile `t` is the vertical strip of columns `t * w/4 .. (t + 1) * w/4`; each of its JPEG lines
//! holds two image lines of the strip side by side. The flips are applied while placing lines,
//! so the frame comes out the right way up. The result is the 16-bit Bayer plane, which the GPU
//! demosaics and puts through key 109's matrix ([`lantern_core::PlanarColor::Bayer`]). That
//! matrix is read as sensor RGB to the RGB shown, `r' = m0 r + m1 g + m2 b` with `m0 m1 m2` the
//! first, fourth and seventh values: so it keeps white white (its stored columns sum to 1). The
//! same reading is not confirmed against Blackmagic's software yet. Pixels match FFmpeg's decode exactly (one
//! real 4K scan, every sample; FFmpeg scales them to 16 bits).
//!
//! Uncompressed files are refused until a real one confirms their bit order.

use lantern_core::{Cfa, ColorMatrix, ImageInfo, Metadata, PixelLayout, RawImage, Timecode, Transfer};

use crate::{IoError, ljpeg};

pub fn sniff(b: &[u8]) -> bool {
    b.len() >= 12 && b[0..8] == [1, 0, 0, 0, 4, 0, 0, 0] && &b[8..12] == b"DVCC"
}

fn err(msg: impl Into<String>) -> IoError {
    IoError::Unsupported(format!("Cintel raw: {}", msg.into()))
}

/// The entries of a file.
#[derive(Debug, Default)]
struct Entries<'a> {
    width: u32,
    height: u32,
    color_model: u32,
    codec: Option<&'a [u8]>,
    data: Option<&'a [u8]>,
    hflip: bool,
    vflip: bool,
    frame_rate: Option<f32>,
    timecode: Option<&'a [u8]>,
    tile_sizes: Option<[u64; 4]>,
    /// Key 109 as stored (column by column).
    matrix: Option<[f32; 9]>,
    /// The other entries, for the metadata panel.
    other: Vec<(u32, &'a [u8])>,
}

fn le32(s: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(s[i..i + 4].try_into().unwrap())
}

fn entries(b: &[u8]) -> Result<Entries<'_>, IoError> {
    let mut e = Entries::default();
    let mut at = 0usize;
    while at + 8 <= b.len() {
        let (key, len) = (le32(b, at), le32(b, at + 4) as usize);
        if key == 0 && len == 0 {
            break; // zero padding after the picture
        }
        at += 8;
        let v = b.get(at..at + len).ok_or(IoError::Truncated { need: at + len, have: b.len() })?;
        at += len;
        match key {
            1 | 101 | 1000 => {} // magic, a constant 0, padding
            100 if len >= 16 => {
                e.width = le32(v, 0);
                e.height = le32(v, 4);
                e.color_model = le32(v, 8);
            }
            102 => e.codec = Some(v),
            103 => e.data = Some(v),
            105 if len >= 1 => e.hflip = v[0] != 0,
            106 if len >= 1 => e.vflip = v[0] != 0,
            107 if len == 4 => e.frame_rate = Some(f32::from_le_bytes(v.try_into().unwrap())),
            110 => e.timecode = Some(v),
            109 if len == 36 => {
                e.matrix = Some(std::array::from_fn(|i| f32::from_le_bytes(v[i * 4..i * 4 + 4].try_into().unwrap())));
                e.other.push((key, v));
            }
            119 if len == 32 => e.tile_sizes = Some(std::array::from_fn(|i| u64::from_le_bytes(v[i * 8..i * 8 + 8].try_into().unwrap()))),
            _ => e.other.push((key, v)),
        }
    }
    Ok(e)
}

/// Bayer pattern of FFmpeg's colour models (45: 10-bit, 76–79: 12-bit, 88–91: 16-bit).
fn cfa_of(model: u32) -> Option<Cfa> {
    Some(match model {
        76 | 88 => Cfa::Bggr,
        77 | 89 => Cfa::Gbrg,
        78 | 90 => Cfa::Rggb,
        45 | 79 | 91 => Cfa::Grbg,
        _ => return None,
    })
}

/// `HH:MM:SS:FF[:rate]`.
fn parse_timecode(v: &[u8]) -> Option<Timecode> {
    let s = std::str::from_utf8(v).ok()?.trim_end_matches('\0');
    let f: Vec<u8> = s.split(':').take(4).map(|p| p.trim().parse().ok()).collect::<Option<_>>()?;
    (f.len() == 4).then(|| Timecode::new(f[0], f[1], f[2], f[3]))
}

/// Raw pointer to the output plane, shared by the tile threads. Each tile writes only its own
/// columns, so no two threads ever touch the same sample.
#[derive(Clone, Copy)]
struct Plane(*mut u16);
unsafe impl Send for Plane {}
unsafe impl Sync for Plane {}

impl Plane {
    /// Through a method, so closures capture the whole `Plane` (which is `Sync`), not its field.
    fn ptr(self) -> *mut u16 {
        self.0
    }
}

pub fn decode(b: &[u8]) -> Result<RawImage, IoError> {
    let e = entries(b)?;
    let (w, h) = (e.width, e.height);
    let cfa = cfa_of(e.color_model).ok_or_else(|| err(format!("unknown colour model {}", e.color_model)))?;
    let data = e.data.ok_or_else(|| err("no picture data"))?;
    if e.codec.is_none_or(|c| !c.starts_with(b"cintel_craw")) {
        return Err(err("uncompressed files are not supported yet"));
    }
    let sizes = e.tile_sizes.ok_or_else(|| err("tile sizes missing"))?;
    if sizes.iter().try_fold(0u64, |sum, s| sum.checked_add(*s)) != Some(data.len() as u64) {
        return Err(err("tile sizes do not add up to the picture data"));
    }
    if w == 0 || h == 0 || !w.is_multiple_of(8) || !h.is_multiple_of(2) || w > 1 << 16 || h > 1 << 16 {
        return Err(err(format!("unexpected size {w} x {h}")));
    }
    // Every sample takes at least one bit: a wrong size is noticed before memory is taken for it.
    if u64::from(w) * u64::from(h) / 8 > data.len() as u64 {
        return Err(err(format!("too little data for {w} x {h}")));
    }
    let mut tiles = Vec::with_capacity(4);
    let mut at = 0usize;
    for s in sizes {
        tiles.push(&data[at..at + s as usize]);
        at += s as usize;
    }
    // Every tile must be a quarter strip at the same precision before anything is written.
    let (sw, sh) = (w as usize / 4, h as usize);
    let mut bits = 0u8;
    for t in &tiles {
        let hd = ljpeg::header(t)?;
        if hd.width as usize != sw * 2 || hd.height as usize * 2 != sh {
            return Err(err(format!("tile of {} x {} in a {w} x {h} picture", hd.width, hd.height)));
        }
        if bits != 0 && hd.precision != bits {
            return Err(err("tiles differ in bit depth"));
        }
        bits = hd.precision;
    }

    let (wu, hu) = (w as usize, h as usize);
    let mut out = lantern_core::buffers::take(wu * hu * 2);
    out.resize(wu * hu * 2, 0);
    // SAFETY: `out` holds w * h u16 samples (the buffer is u8, but `buffers::take` returns
    // allocations from the global allocator whose alignment is at least 8; checked below).
    assert!(out.as_ptr().align_offset(2) == 0);
    let plane = Plane(out.as_mut_ptr().cast::<u16>());
    let (hflip, vflip) = (e.hflip, e.vflip);
    let decode_tile = |t: usize| -> Result<(), IoError> {
        ljpeg::decode_lines(tiles[t], |y, line| {
            for (half, part) in line.chunks_exact(sw).enumerate() {
                let row = 2 * y + half;
                let row = if vflip { hu - 1 - row } else { row };
                // SAFETY: row < h and the columns t*sw..(t+1)*sw (or their mirror) lie inside
                // the line; tiles cover disjoint columns, so threads never share a sample.
                unsafe {
                    let dst = plane.ptr().add(row * wu);
                    if hflip {
                        let base = wu - (t + 1) * sw;
                        for (i, &v) in part.iter().enumerate() {
                            *dst.add(base + sw - 1 - i) = v.to_le();
                        }
                    } else {
                        let d = std::slice::from_raw_parts_mut(dst.add(t * sw), sw);
                        for (o, &v) in d.iter_mut().zip(part) {
                            *o = v.to_le();
                        }
                    }
                }
            }
        })
        .map(|_| ())
    };
    let threads = crate::decode_threads(4);
    if threads <= 1 {
        (0..4).try_for_each(decode_tile)?;
    } else {
        std::thread::scope(|scope| {
            let decode_tile = &decode_tile;
            let handles: Vec<_> = (0..4).map(|t| scope.spawn(move || decode_tile(t))).collect();
            handles.into_iter().try_for_each(crate::joined)
        })?;
    }

    let cfa_shown = cfa.flipped(hflip, vflip, w, h);
    // Stored column by column: transpose into rows. Only a matrix that keeps white is used.
    let matrix = e.matrix.map(|m| [m[0], m[3], m[6], m[1], m[4], m[7], m[2], m[5], m[8]]).filter(|m| m.iter().all(|v| v.is_finite()) && m.chunks(3).all(|row| (row.iter().sum::<f32>() - 1.0).abs() < 0.01));
    let layout = PixelLayout::bayer(w, h, bits, cfa_shown, matrix.map_or(ColorMatrix::IDENTITY, ColorMatrix::new));
    let timecode = e.timecode.and_then(parse_timecode);
    let mut md = Metadata::default();
    md.push("File", "Format", "Blackmagic Cintel raw (CRI)");
    let g = "Image";
    md.push(g, "Size", format!("{w} x {h}"));
    md.push(g, "Pixels", format!("{bits}-bit Bayer {} as stored (colour model {})", cfa.name(), e.color_model));
    md.push(g, "Compression", "lossless JPEG, 4 tiles");
    md.push(g, "Flip", match (hflip, vflip) {
        (false, false) => "none",
        (true, false) => "horizontal (applied)",
        (false, true) => "vertical (applied)",
        (true, true) => "both (applied)",
    });
    md.push(g, "Demosaic", "Malvar-He-Cutler");
    md.push(g, "Colour matrix", match (matrix, e.matrix) {
        (Some(_), _) => "key 109, applied",
        (None, Some(_)) => "key 109 does not keep white; not applied",
        (None, None) => "none in the file",
    });
    let g = "Cintel";
    md.push_opt(g, "Timecode", timecode);
    if let Some(tc) = e.timecode {
        md.push(g, "Timecode field", String::from_utf8_lossy(tc).trim_end_matches('\0').to_string());
    }
    md.push_opt(g, "Frame rate", e.frame_rate);
    for (key, v) in &e.other {
        md.push(g, key_name(*key), describe_value(v));
    }
    let info = ImageInfo { layout, timecode, frame_rate: e.frame_rate.map(f64::from), pixel_aspect: 1.0, transfer: Transfer::Linear, metadata: md };
    Ok(RawImage::decoded(info, out))
}

/// Metadata keys need `'static` names.
fn key_name(key: u32) -> &'static str {
    match key {
        108 => "Key 108",
        109 => "Matrix (key 109)",
        111 => "Key 111",
        112 => "Matrix (key 112)",
        117 => "Key 117",
        120 => "Key 120",
        121 => "Key 121",
        122 => "Key 122",
        124 => "Key 124",
        _ => "Other key",
    }
}

/// Bytes shown as floats when they look like them (multiples of 4), else as numbers or hex.
fn describe_value(v: &[u8]) -> String {
    match v.len() {
        0 => String::new(),
        1 => v[0].to_string(),
        n if n.is_multiple_of(4) && n <= 64 => {
            let f: Vec<String> = v.as_chunks::<4>().0.iter().map(|c| format!("{:.5}", f32::from_le_bytes(*c))).collect();
            f.join(" ")
        }
        n if n <= 32 => v.iter().map(|b| format!("{b:02x}")).collect(),
        n => format!("{n} bytes"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ljpeg::tests::encode;

    fn entry(out: &mut Vec<u8>, key: u32, v: &[u8]) {
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(v);
    }

    /// A compressed CRI file of `img` (w x h samples), laid out as the Cintel scanner does.
    fn make_cri(img: &[u16], w: usize, h: usize, model: u32, hflip: bool, vflip: bool) -> Vec<u8> {
        let sw = w / 4;
        let tiles: Vec<Vec<u8>> = (0..4)
            .map(|t| {
                let mut s = Vec::new();
                for y in (0..h).step_by(2) {
                    for r in [y, y + 1] {
                        s.extend_from_slice(&img[r * w + t * sw..r * w + (t + 1) * sw]);
                    }
                }
                encode(&s, sw * 2, h / 2, 12, 6)
            })
            .collect();
        let mut f = Vec::new();
        entry(&mut f, 1, b"DVCC");
        let dims: Vec<u8> = [w as u32, h as u32, model, 1].iter().flat_map(|v| v.to_le_bytes()).collect();
        entry(&mut f, 100, &dims);
        entry(&mut f, 101, &[0; 4]);
        entry(&mut f, 107, &24f32.to_le_bytes());
        entry(&mut f, 110, b"01:00:17:13:24");
        entry(&mut f, 105, &[hflip as u8]);
        entry(&mut f, 106, &[vflip as u8]);
        // Rows (0.8 0.1 0.1) (0.2 0.7 0.1) (0 0 1), stored column by column.
        let m: Vec<u8> = [0.8f32, 0.2, 0.0, 0.1, 0.7, 0.0, 0.1, 0.1, 1.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        entry(&mut f, 109, &m);
        entry(&mut f, 102, b"cintel_craw");
        let sizes: Vec<u8> = tiles.iter().flat_map(|t| (t.len() as u64).to_le_bytes()).collect();
        entry(&mut f, 119, &sizes);
        entry(&mut f, 1000, &[0; 100]);
        entry(&mut f, 103, &tiles.concat());
        f.extend_from_slice(&[0; 64]);
        f
    }

    pub(crate) fn sample() -> Vec<u8> {
        let img: Vec<u16> = (0..16 * 6).map(|i| (i * 37 % 4096) as u16).collect();
        make_cri(&img, 16, 6, 91, false, false)
    }

    #[test]
    fn tiles_flips_and_metadata() {
        let (w, h) = (16, 6);
        let img: Vec<u16> = (0..w * h).map(|i| (i * 37 % 4096) as u16).collect();
        for (hflip, vflip) in [(false, false), (true, false), (false, true), (true, true)] {
            let f = make_cri(&img, w, h, 91, hflip, vflip);
            assert!(sniff(&f));
            let out = decode(&f).unwrap();
            let l = out.info.layout;
            assert_eq!((l.width, l.height, l.bit_depth), (16, 6, 12));
            let want_cfa = Cfa::Grbg.flipped(hflip, vflip, 16, 6);
            let want_m = ColorMatrix::new([0.8, 0.1, 0.1, 0.2, 0.7, 0.1, 0.0, 0.0, 1.0]);
            assert_eq!(l.planes, PixelLayout::bayer(16, 6, 12, want_cfa, want_m).planes);
            assert_eq!(out.info.metadata.get("Image", "Colour matrix"), Some("key 109, applied"));
            for y in 0..h {
                for x in 0..w {
                    let (sx, sy) = (if hflip { w - 1 - x } else { x }, if vflip { h - 1 - y } else { y });
                    let i = (y * w + x) * 2;
                    let got = u16::from_le_bytes([out.data()[i], out.data()[i + 1]]);
                    assert_eq!(got, img[sy * w + sx], "flip {hflip} {vflip} at ({x}, {y})");
                }
            }
            assert_eq!(out.info.timecode, Some(Timecode::new(1, 0, 17, 13)));
            assert_eq!(out.info.frame_rate, Some(24.0));
            assert_eq!(out.info.metadata.get("Image", "Pixels"), Some("12-bit Bayer GRBG as stored (colour model 91)"));
        }
        assert_eq!(Cfa::Grbg.flipped(false, true, 16, 6), Cfa::Bggr);
        assert_eq!(Cfa::Grbg.flipped(true, false, 16, 6), Cfa::Rggb);
        assert_eq!(Cfa::Grbg.flipped(false, true, 16, 5), Cfa::Grbg);
    }

    #[test]
    fn refuses_what_it_cannot_read() {
        let (w, h) = (16, 6);
        let img = vec![100u16; w * h];
        let mut f = make_cri(&img, w, h, 91, false, false);
        // Unknown colour model.
        let model_at = f.windows(4).position(|x| x == 91u32.to_le_bytes()).unwrap();
        f[model_at] = 92;
        assert!(decode(&f).unwrap_err().to_string().contains("colour model 92"));
        f[model_at] = 91;
        // Uncompressed.
        let name_at = f.windows(11).position(|x| x == b"cintel_craw").unwrap();
        f[name_at] = b'x';
        assert!(decode(&f).unwrap_err().to_string().contains("uncompressed"));
        assert!(!sniff(b"DVCC"));
    }

    #[test]
    fn timecode_field() {
        assert_eq!(parse_timecode(b"01:02:30:00:24"), Some(Timecode::new(1, 2, 30, 0)));
        assert_eq!(parse_timecode(b"01:02:30"), None);
        assert_eq!(parse_timecode(b"xx"), None);
    }
}
