//! DPX (SMPTE 268M) reader and a small writer for test data.
//!
//! The reader only parses the 2048-byte header. Pixels stay in the file buffer as they are, and
//! the GPU unpacks them (see `lantern_core::PixelLayout::sample` for the reference semantics).

use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, RawImage, Timecode, Transfer};

use crate::IoError;

const MAGIC_BE: u32 = 0x5344_5058; // "SDPX"
const MAGIC_LE: u32 = 0x5850_4453; // "XPDS"
pub const HEADER_SIZE: usize = 2048;
/// The part of the header every file has. The film and TV headers after it are optional: FFmpeg
/// leaves them out, and its pixels start here.
const GENERIC_HEADER_SIZE: usize = 1664;

pub fn sniff(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && matches!(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]), MAGIC_BE | MAGIC_LE)
}

/// Endian-aware accessor for header fields. DPX marks undefined fields with all bits set.
struct Header<'a> {
    b: &'a [u8],
    be: bool,
    /// Where the pixels start. Fields that reach past it are not in the file.
    data_offset: usize,
}

impl<'a> Header<'a> {
    fn new(b: &'a [u8], be: bool) -> Self {
        let mut h = Header { b, be, data_offset: HEADER_SIZE };
        // Prefer the image element's own offset, fall back to the file header's.
        h.data_offset = h.u32(780 + 28).filter(|&o| o != 0).or(h.u32(4)).unwrap_or(HEADER_SIZE as u32) as usize;
        h
    }
    fn has(&self, o: usize, len: usize) -> bool {
        o + len <= self.data_offset.max(GENERIC_HEADER_SIZE)
    }
    fn u8(&self, o: usize) -> Option<u8> {
        Some(self.b[o]).filter(|&v| v != 0xff && self.has(o, 1))
    }
    fn u16(&self, o: usize) -> Option<u16> {
        let a = [self.b[o], self.b[o + 1]];
        Some(if self.be { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) }).filter(|&v| v != u16::MAX && self.has(o, 2))
    }
    fn u32_raw(&self, o: usize) -> u32 {
        let a = [self.b[o], self.b[o + 1], self.b[o + 2], self.b[o + 3]];
        if self.be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
    }
    fn u32(&self, o: usize) -> Option<u32> {
        Some(self.u32_raw(o)).filter(|&v| v != u32::MAX && self.has(o, 4))
    }
    fn f32(&self, o: usize) -> Option<f32> {
        let raw = self.u32_raw(o);
        let v = f32::from_bits(raw);
        (raw != u32::MAX && v.is_finite() && self.has(o, 4)).then_some(v)
    }
    fn str(&self, o: usize, len: usize) -> Option<String> {
        let s = &self.b[o..o + len];
        let end = s.iter().position(|&c| c == 0 || c == 0xff).unwrap_or(len);
        let text = String::from_utf8_lossy(&s[..end]).trim().to_string();
        (!text.is_empty() && self.has(o, len)).then_some(text)
    }
}

fn descriptor_name(d: u8) -> &'static str {
    match d {
        0 => "User defined",
        1 => "Red",
        2 => "Green",
        3 => "Blue",
        4 => "Alpha",
        6 => "Luma (Y)",
        7 => "Color difference",
        8 => "Depth",
        50 => "RGB",
        51 => "RGBA",
        52 => "ABGR",
        100 => "CbYCrY 4:2:2",
        102 => "CbYCr 4:4:4",
        _ => "Other",
    }
}

fn transfer_name(t: u8) -> &'static str {
    match t {
        0 => "User defined",
        1 => "Printing density",
        2 => "Linear",
        3 => "Logarithmic",
        4 => "Unspecified video",
        5 => "SMPTE 274M",
        6 => "ITU-R 709-4",
        7 => "ITU-R 601-5 B/G",
        8 => "ITU-R 601-5 M",
        9 => "NTSC composite",
        10 => "PAL composite",
        11 => "Z linear",
        12 => "Z homogeneous",
        13 => "SMPTE ADX",
        _ => "Other",
    }
}

/// What a DPX transfer code says about the values (a hint for the default view).
fn transfer_hint(t: u8) -> Transfer {
    match t {
        1 | 3 | 13 => Transfer::Log,
        2 => Transfer::Linear,
        4..=10 => Transfer::Video,
        _ => Transfer::Unknown,
    }
}

/// Parse a DPX file held in `bytes` (the buffer is kept as the frame's storage).
pub fn decode(bytes: Vec<u8>) -> Result<RawImage, IoError> {
    decode_at(bytes, 0)
}

/// Parse a DPX file whose bytes are `bytes[start..]` (the buffer is kept as the frame's storage;
/// unbuffered reads leave a few bytes before the file for sector alignment).
pub fn decode_at(mut bytes: Vec<u8>, start: usize) -> Result<RawImage, IoError> {
    let file_len = bytes.len() - start;
    let file = &bytes[start..];
    if file.len() < HEADER_SIZE {
        return Err(if sniff(file) {
            IoError::Truncated { need: HEADER_SIZE, have: file.len() }
        } else {
            IoError::BadMagic("DPX")
        });
    }
    let magic = u32::from_be_bytes([file[0], file[1], file[2], file[3]]);
    let be = match magic {
        MAGIC_BE => true,
        MAGIC_LE => false,
        _ => return Err(IoError::BadMagic("DPX")),
    };
    let h = Header::new(file, be);

    let width = h.u32(772).unwrap_or(0);
    let height = h.u32(776).unwrap_or(0);
    // Image element 0 starts at 780.
    let e = 780;
    let descriptor = h.b[e + 20];
    let transfer = h.b[e + 21];
    let colorimetric = h.b[e + 22];
    let bit_depth = h.b[e + 23];
    let packing_raw = h.u16(e + 24).unwrap_or(0);
    let encoding = h.u16(e + 26).unwrap_or(0);
    let eol_padding = h.u32(e + 32).unwrap_or(0);

    if width == 0 || height == 0 || width > 65536 || height > 65536 {
        return Err(IoError::Unsupported(format!("image size {width}x{height}")));
    }
    let channels = match descriptor {
        6 | 1 | 2 | 3 => ChannelLayout::Luma,
        4 => ChannelLayout::Alpha,
        50 => ChannelLayout::Rgb,
        51 => ChannelLayout::Rgba,
        52 => ChannelLayout::Abgr,
        d => return Err(IoError::Unsupported(format!("descriptor {d} ({})", descriptor_name(d)))),
    };
    if encoding != 0 {
        return Err(IoError::Unsupported("RLE-encoded DPX".into()));
    }
    let packing = match packing_raw {
        1 => Packing::FilledA,
        2 => Packing::FilledB,
        _ => Packing::Packed,
    };
    crate::pixel_bytes(width as u64, height as u64, 1)?;
    let stride = PixelLayout::natural_stride(width, channels, bit_depth, packing).saturating_add(eol_padding);
    let layout = PixelLayout::interleaved(width, height, channels, bit_depth, packing, be, stride);
    if !layout.is_supported() {
        return Err(IoError::Unsupported(format!("{bit_depth}-bit, packing {packing_raw}")));
    }

    let data_offset = h.data_offset;
    let need = data_offset.saturating_add(layout.data_len());
    if file_len < need {
        return Err(IoError::Truncated { need, have: file_len });
    }

    let mut md = Metadata::default();
    let g = "File";
    md.push(g, "Endianness", if be { "Big (SDPX)" } else { "Little (XPDS)" });
    md.push_opt(g, "Version", h.str(8, 8));
    md.push_opt(g, "File size", h.u32(16));
    md.push_opt(g, "Image offset", Some(data_offset));
    md.push_opt(g, "File name", h.str(36, 100));
    md.push_opt(g, "Created", h.str(136, 24));
    md.push_opt(g, "Creator", h.str(160, 100));
    md.push_opt(g, "Project", h.str(260, 200));
    md.push_opt(g, "Copyright", h.str(460, 200));

    let g = "Image";
    md.push(g, "Size", format!("{width} x {height}"));
    md.push_opt(g, "Orientation", h.u16(768));
    md.push_opt(g, "Elements", h.u16(770));
    md.push(g, "Descriptor", format!("{descriptor} ({})", descriptor_name(descriptor)));
    md.push(g, "Transfer", format!("{transfer} ({})", transfer_name(transfer)));
    md.push(g, "Colorimetric", format!("{colorimetric} ({})", transfer_name(colorimetric)));
    md.push(g, "Bit depth", bit_depth.to_string());
    md.push(g, "Packing", format!("{packing_raw} ({packing:?})"));
    md.push_opt(g, "Ref low data", h.u32(e + 4));
    md.push_opt(g, "Ref high data", h.u32(e + 12));
    md.push_opt(g, "EOL padding", Some(eol_padding).filter(|&p| p != 0));
    md.push_opt(g, "Description", h.str(e + 40, 32));

    let g = "Source";
    md.push_opt(g, "X offset", h.u32(1408));
    md.push_opt(g, "Y offset", h.u32(1412));
    md.push_opt(g, "Original size", h.u32(1424).zip(h.u32(1428)).map(|(x, y)| format!("{x} x {y}")));
    md.push_opt(g, "Source file", h.str(1432, 100));
    md.push_opt(g, "Source created", h.str(1532, 24));
    md.push_opt(g, "Input device", h.str(1556, 32));
    md.push_opt(g, "Input serial", h.str(1588, 32));
    let par = h.u32(1628).zip(h.u32(1632)).filter(|&(a, b)| a > 0 && b > 0);
    md.push_opt(g, "Pixel aspect", par.map(|(a, b)| format!("{a}:{b}")));

    // Film header: keycode (KeyKode edge code) and film info.
    let g = "Film";
    let keycode = match (h.str(1664, 2), h.str(1666, 2), h.str(1670, 6), h.str(1676, 4)) {
        (Some(mfg), Some(ty), Some(prefix), Some(count)) => {
            let perf = h.str(1668, 2).unwrap_or_else(|| "00".into());
            Some(format!("{mfg} {ty} {prefix} {count}+{perf}"))
        }
        _ => None,
    }
    // ARRISCAN writes all zeros when it read no edge code.
    .filter(|k| k.chars().any(|c| c.is_ascii_alphanumeric() && c != '0'));
    md.push_opt(g, "Keycode", keycode);
    md.push_opt(g, "Format", h.str(1680, 32));
    md.push_opt(g, "Frame position", h.u32(1712));
    md.push_opt(g, "Sequence length", h.u32(1716));
    md.push_opt(g, "Held count", h.u32(1720));
    let film_fps = h.f32(1724).filter(|&f| f > 0.0);
    md.push_opt(g, "Frame rate", film_fps);
    md.push_opt(g, "Shutter angle", h.f32(1728).filter(|&f| f > 0.0));
    md.push_opt(g, "Frame ID", h.str(1732, 32));
    md.push_opt(g, "Slate", h.str(1764, 100));

    // TV header: SMPTE timecode.
    let g = "TV";
    let timecode = h.u32(1920).and_then(Timecode::from_bcd);
    md.push_opt(g, "Timecode", timecode);
    md.push_opt(g, "User bits", h.u32(1924).map(|u| format!("{u:08X}")));
    md.push_opt(g, "Interlace", h.u8(1928));
    md.push_opt(g, "Field", h.u8(1929));
    md.push_opt(g, "Video signal", h.u8(1930).filter(|&v| v != 0));
    let tv_fps = h.f32(1940).filter(|&f| f > 0.0);
    md.push_opt(g, "Frame rate", tv_fps);
    md.push_opt(g, "Gamma", h.f32(1948).filter(|&f| f > 0.0));

    let frame_rate = tv_fps.or(film_fps).map(f64::from);
    let pixel_aspect = par.map_or(1.0, |(a, b)| a as f64 / b as f64);

    let data_offset = start + data_offset;
    crate::pad_for_gpu(&mut bytes, data_offset, layout.data_len());
    Ok(RawImage {
        info: ImageInfo { layout, timecode, frame_rate, pixel_aspect, transfer: transfer_hint(transfer), metadata: md },
        bytes,
        file_start: start,
        file_len,
        data_offset,
    })
}

/// What the header of a DPX file says about its image, without the pixels (for checking a sequence).
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub descriptor: u8,
    pub packing: u16,
    pub big_endian: bool,
    /// Where the pixels start, and how many bytes they take: the file must be at least their sum.
    pub data_offset: usize,
    pub data_len: usize,
    pub timecode: Option<Timecode>,
    pub frame_rate: Option<f32>,
    /// The film edge code: (manufacturer, type, prefix) and the count and perforation.
    pub keycode: Option<([String; 3], u32, u32)>,
}

/// Read what matters for a check from the first `HEADER_SIZE` bytes of a DPX file.
pub fn probe_header(file: &[u8]) -> Result<Probe, IoError> {
    if file.len() < HEADER_SIZE {
        return Err(if sniff(file) { IoError::Truncated { need: HEADER_SIZE, have: file.len() } } else { IoError::BadMagic("DPX") });
    }
    let be = match u32::from_be_bytes([file[0], file[1], file[2], file[3]]) {
        MAGIC_BE => true,
        MAGIC_LE => false,
        _ => return Err(IoError::BadMagic("DPX")),
    };
    let h = Header::new(file, be);
    let (width, height) = (h.u32(772).unwrap_or(0), h.u32(776).unwrap_or(0));
    let e = 780;
    let (descriptor, bit_depth) = (h.b[e + 20], h.b[e + 23]);
    let packing_raw = h.u16(e + 24).unwrap_or(0);
    if width == 0 || height == 0 || width > 65536 || height > 65536 {
        return Err(IoError::Unsupported(format!("image size {width}x{height}")));
    }
    let channels = match descriptor {
        6 | 1 | 2 | 3 => ChannelLayout::Luma,
        4 => ChannelLayout::Alpha,
        50 => ChannelLayout::Rgb,
        51 => ChannelLayout::Rgba,
        52 => ChannelLayout::Abgr,
        d => return Err(IoError::Unsupported(format!("descriptor {d}"))),
    };
    let packing = match packing_raw {
        1 => Packing::FilledA,
        2 => Packing::FilledB,
        _ => Packing::Packed,
    };
    let stride = PixelLayout::natural_stride(width, channels, bit_depth, packing) + h.u32(e + 32).unwrap_or(0);
    let layout = PixelLayout::interleaved(width, height, channels, bit_depth, packing, be, stride);
    let keycode = match (h.str(1664, 2), h.str(1666, 2), h.str(1670, 6), h.str(1676, 4)) {
        (Some(m), Some(t), Some(p), Some(count)) => {
            let perf = h.str(1668, 2).unwrap_or_else(|| "0".into());
            let n = count.trim().parse::<u32>().ok().zip(perf.trim().parse::<u32>().ok());
            n.filter(|_| [&m, &t, &p].iter().any(|s| s.chars().any(|c| c.is_ascii_alphanumeric() && c != '0'))).map(|(c, pf)| ([m, t, p], c, pf))
        }
        _ => None,
    };
    Ok(Probe {
        width,
        height,
        bit_depth,
        descriptor,
        packing: packing_raw,
        big_endian: be,
        data_offset: h.data_offset,
        data_len: layout.data_len(),
        timecode: h.u32(1920).and_then(Timecode::from_bcd),
        frame_rate: h.f32(1940).filter(|&f| f > 0.0).or(h.f32(1724).filter(|&f| f > 0.0)),
        keycode,
    })
}

/// Options for [`write`] (test data and the sample generator).
#[derive(Clone, Debug)]
pub struct WriteOptions {
    pub layout: PixelLayout,
    pub timecode: Option<Timecode>,
    pub frame_rate: Option<f32>,
    pub keycode: Option<[&'static str; 5]>,
    pub creator: &'static str,
}

/// Write a DPX file. `sample(x, y, c)` returns the integer code value of each channel.
pub fn write(opts: &WriteOptions, mut sample: impl FnMut(u32, u32, u32) -> u32) -> Vec<u8> {
    let l = &opts.layout;
    let be = l.big_endian;
    let mut out = vec![0u8; HEADER_SIZE + l.data_len()];
    // Mark everything undefined first, then fill in what we know.
    out[..HEADER_SIZE].fill(0xff);
    {
        let mut put32 = |o: usize, v: u32| out[o..o + 4].copy_from_slice(&if be { v.to_be_bytes() } else { v.to_le_bytes() });
        put32(0, if be { MAGIC_BE } else { u32::from_le_bytes(*b"XPDS") });
        put32(4, HEADER_SIZE as u32);
        put32(16, (HEADER_SIZE + l.data_len()) as u32);
        put32(20, 1);
        put32(24, 1664);
        put32(28, 384);
        put32(32, 0);
        put32(772, l.width);
        put32(776, l.height);
        put32(780, 0); // data sign
        put32(780 + 4, 0);
        put32(780 + 12, l.max_code());
        put32(780 + 28, HEADER_SIZE as u32);
        put32(780 + 32, 0);
        put32(780 + 36, 0);
        if let Some(tc) = opts.timecode {
            put32(1920, tc.to_bcd());
        }
        if let Some(fps) = opts.frame_rate {
            put32(1724, fps.to_bits());
            put32(1940, fps.to_bits());
        }
    }
    let mut put16 = |o: usize, v: u16| out[o..o + 2].copy_from_slice(&if be { v.to_be_bytes() } else { v.to_le_bytes() });
    put16(768, 0);
    put16(770, 1);
    put16(780 + 24, l.packing.shader_id() as u16);
    put16(780 + 26, 0);
    let mut put_str = |o: usize, len: usize, s: &str| {
        out[o..o + len].fill(0);
        out[o..o + s.len().min(len)].copy_from_slice(&s.as_bytes()[..s.len().min(len)]);
    };
    put_str(8, 8, "V2.0");
    put_str(160, 100, opts.creator);
    if let Some([mfg, ty, perf, prefix, count]) = opts.keycode {
        put_str(1664, 2, mfg);
        put_str(1666, 2, ty);
        put_str(1668, 2, perf);
        put_str(1670, 6, prefix);
        put_str(1676, 4, count);
    }
    out[780 + 20] = match l.channels {
        ChannelLayout::Luma => 6,
        ChannelLayout::Alpha => 4,
        ChannelLayout::Rgb => 50,
        ChannelLayout::Rgba => 51,
        ChannelLayout::Abgr => 52,
        ChannelLayout::LumaAlpha => panic!("DPX has no grey + alpha descriptor"),
    };
    out[780 + 21] = 1; // printing density
    out[780 + 22] = 1;
    out[780 + 23] = l.bit_depth;

    let n = l.channels.count();
    let data = &mut out[HEADER_SIZE..];
    for y in 0..l.height {
        let line = &mut data[(y * l.line_stride) as usize..((y + 1) * l.line_stride) as usize];
        let mut samples = Vec::with_capacity((l.width * n) as usize);
        for x in 0..l.width {
            for c in 0..n {
                samples.push(sample(x, y, c) & l.max_code());
            }
        }
        match l.bit_depth {
            8 => {
                for (i, &s) in samples.iter().enumerate() {
                    line[i] = s as u8;
                }
            }
            10 => {
                for (wi, chunk) in samples.chunks(3).enumerate() {
                    let mut w = 0u32;
                    for (i, &s) in chunk.iter().enumerate() {
                        let shift = if l.packing == Packing::FilledB { 20 - 10 * i } else { 22 - 10 * i };
                        w |= s << shift;
                    }
                    line[wi * 4..wi * 4 + 4].copy_from_slice(&if be { w.to_be_bytes() } else { w.to_le_bytes() });
                }
            }
            12 if l.packing == Packing::Packed => {
                // LSB-first bit stream in 32-bit words (see `Packing::Packed`).
                let mut words = Vec::with_capacity(line.len() / 4);
                let (mut acc, mut nbits) = (0u64, 0);
                for &s in &samples {
                    acc |= (s as u64) << nbits;
                    nbits += 12;
                    if nbits >= 32 {
                        words.push(acc as u32);
                        acc >>= 32;
                        nbits -= 32;
                    }
                }
                if nbits > 0 {
                    words.push(acc as u32);
                }
                for (wi, w) in words.into_iter().enumerate() {
                    line[wi * 4..wi * 4 + 4].copy_from_slice(&if be { w.to_be_bytes() } else { w.to_le_bytes() });
                }
            }
            bits => {
                for (i, &s) in samples.iter().enumerate() {
                    let v = if bits == 12 && l.packing != Packing::FilledB { s << 4 } else { s } as u16;
                    line[i * 2..i * 2 + 2].copy_from_slice(&if be { v.to_be_bytes() } else { v.to_le_bytes() });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(w: u32, h: u32, ch: ChannelLayout, bits: u8, packing: Packing, be: bool) -> PixelLayout {
        PixelLayout::interleaved(w, h, ch, bits, packing, be, PixelLayout::natural_stride(w, ch, bits, packing))
    }

    /// Deterministic pseudo-random code values that exercise every bit.
    fn pattern(bits: u8) -> impl Fn(u32, u32, u32) -> u32 {
        move |x, y, c| {
            let v = x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503) ^ c.wrapping_mul(97);
            v % (1 << bits)
        }
    }

    #[test]
    fn roundtrip_all_supported_variants() {
        use ChannelLayout::*;
        use Packing::*;
        let cases = [
            (Rgb, 10, FilledA),
            (Rgb, 10, FilledB),
            (Rgba, 10, FilledA),
            (Luma, 10, FilledA),
            (Rgb, 12, FilledA),
            (Rgb, 12, FilledB),
            (Rgba, 12, FilledA),
            (Luma, 12, FilledA),
            (Rgb, 12, Packed),
            (Rgba, 12, Packed),
            (Luma, 12, Packed),
            (Rgb, 16, FilledA),
            (Rgba, 8, Packed),
            (Luma, 8, Packed),
            (Abgr, 16, FilledA),
        ];
        for (ch, bits, packing) in cases {
            for be in [true, false] {
                // Odd width exercises line padding for mono / 3-per-word packing.
                let l = layout(7, 3, ch, bits, packing, be);
                let tc = Timecode::new(10, 0, 0, 12);
                let opts = WriteOptions {
                    layout: l,
                    timecode: Some(tc),
                    frame_rate: Some(24.0),
                    keycode: Some(["KU", "35", "12", "123456", "7890"]),
                    creator: "lantern-test",
                };
                let p = pattern(bits);
                let img = decode(write(&opts, &p)).unwrap_or_else(|e| panic!("{ch:?} {bits} {packing:?} be={be}: {e}"));
                assert_eq!(img.info.layout, l, "{ch:?} {bits} {packing:?} be={be}");
                assert_eq!(img.info.timecode, Some(tc));
                assert_eq!(img.info.frame_rate, Some(24.0));
                assert_eq!(img.info.metadata.get("Film", "Keycode"), Some("KU 35 123456 7890+12"));
                assert_eq!(img.data().len() % 4, 0);
                for y in 0..l.height {
                    for x in 0..l.width {
                        for c in 0..ch.count() {
                            assert_eq!(l.sample(img.data(), x, y, c), p(x, y, c), "{ch:?} {bits} {packing:?} be={be} ({x},{y},{c})");
                        }
                    }
                }
            }
        }
    }

    /// FFmpeg writes no film and TV headers: its pixels start at 1664, where the keycode, frame rate
    /// and timecode would be. They must not be read as such.
    #[test]
    fn pixels_right_after_the_generic_header_are_not_metadata() {
        for be in [true, false] {
            let l = layout(64, 16, ChannelLayout::Rgb, 8, Packing::Packed, be);
            // In front of the pixels: a full header, to be sure the values below would be read.
            let opts = WriteOptions {
                layout: l,
                timecode: Some(Timecode::new(1, 2, 3, 4)),
                frame_rate: Some(18.0),
                keycode: Some(["KU", "35", "12", "123456", "7890"]),
                creator: "lantern-test",
            };
            let full = write(&opts, |x, _, _| x);
            let p = probe_header(&full).unwrap();
            assert!(p.timecode.is_some() && p.frame_rate.is_some() && p.keycode.is_some());

            // The same bytes, but now those after 1664 are pixels.
            let mut short = full;
            let offset = 1664u32;
            let offset = if be { offset.to_be_bytes() } else { offset.to_le_bytes() };
            short[4..8].copy_from_slice(&offset);
            short[780 + 28..780 + 32].copy_from_slice(&offset);
            short.truncate(1664 + l.data_len());

            let p = probe_header(&short).unwrap();
            assert_eq!((p.timecode, p.frame_rate, p.keycode), (None, None, None), "be={be}");
            assert_eq!((p.data_offset, p.data_len), (1664, l.data_len()));
            let img = decode(short.clone()).unwrap();
            assert_eq!((img.info.timecode, img.info.frame_rate), (None, None), "be={be}");
            assert_eq!(img.info.metadata.get("Film", "Keycode"), None);
            assert_eq!(img.info.metadata.get("TV", "User bits"), None);
            assert_eq!(img.info.metadata.get("File", "Creator"), Some("lantern-test"));
            assert_eq!(&img.data()[..l.data_len()], &short[1664..]);
        }
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert!(matches!(decode(vec![0; 4096]), Err(IoError::BadMagic(_))));
        let l = layout(16, 16, ChannelLayout::Rgb, 10, Packing::FilledA, true);
        let opts = WriteOptions { layout: l, timecode: None, frame_rate: None, keycode: None, creator: "" };
        let mut f = write(&opts, |_, _, _| 0);
        f.truncate(f.len() - 10);
        assert!(matches!(decode(f), Err(IoError::Truncated { .. })));
    }
}
