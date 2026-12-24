//! TIFF reader: 8/16-bit integer, 16/32-bit float; grey, grey + alpha, RGB, RGBA.
//!
//! **Uncompressed chunky TIFF stored in contiguous strips is zero-copy**, like DPX: the layout
//! points into the file bytes (byte order as in the file). Everything else (LZW, Deflate,
//! PackBits, JPEG-in-TIFF, tiles, planar) is decoded with the `tiff` crate into a native-endian
//! buffer. Planar RGB stays planar (the GPU's planar G, B, R path), so nothing is reshuffled on
//! the CPU.

use std::io::Cursor;

use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, Planar, PlanarColor, Range, RawImage, SampleType, Transfer};
use tiff::decoder::{Decoder, Limits};
use tiff::tags::Tag;
use tiff::{ColorType, TiffError};

use crate::{FileBytes, IoError};

pub fn sniff(b: &[u8]) -> bool {
    matches!(b.get(..4), Some([b'I', b'I', 42 | 43, 0] | [b'M', b'M', 0, 42 | 43]))
}

fn err(e: TiffError) -> IoError {
    match e {
        TiffError::UnsupportedError(u) => IoError::Unsupported(format!("TIFF: {u}")),
        TiffError::IoError(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => IoError::Unsupported("TIFF is truncated".into()),
        e => IoError::Unsupported(format!("TIFF: {e}")),
    }
}

/// What a file of `file_len` bytes can need: its tags are no larger than itself.
fn limits(file_len: usize) -> Limits {
    let mut l = Limits::unlimited();
    l.ifd_value_size = file_len;
    l.decoding_buffer_size = crate::MAX_PIXEL_BYTES as usize;
    l.intermediate_buffer_size = crate::MAX_PIXEL_BYTES as usize;
    l
}

/// What the tags say, before any pixel is read.
struct Shape {
    width: u32,
    height: u32,
    channels: ChannelLayout,
    bits: u8,
    sample: SampleType,
    big_endian: bool,
    compression: u16,
    photometric: u16,
    planar: bool,
    tiled: bool,
}

/// Decode a TIFF held in `file`. Returns the frame, and the file bytes when the frame does not
/// keep them (decoded rather than zero-copy), so the caller can still store them on the SSD.
pub fn decode(file: FileBytes) -> Result<(RawImage, Option<FileBytes>), IoError> {
    let bytes = file.bytes();
    let file_len = bytes.len();
    let mut d = Decoder::new(Cursor::new(bytes)).map_err(err)?.with_limits(limits(file_len));
    let s = shape(&mut d)?;
    let md = metadata(&mut d, &s);
    let transfer = if s.sample == SampleType::UInt { Transfer::Unknown } else { Transfer::Linear };
    let bps = s.bits as u32 / 8;
    let total = crate::pixel_bytes(s.width as u64, s.height as u64, (s.channels.count() * bps) as u64)?;
    let stride = s.width * s.channels.count() * bps;

    // Zero-copy: uncompressed, chunky, strips one after another.
    if s.compression == 1 && !s.planar && !s.tiled && s.photometric != 0
        && let Some(offset) = contiguous_strips(&mut d, stride as u64 * s.height as u64)?
    {
        let layout = interleaved(&s, s.big_endian, stride);
        let FileBytes { mut buf, start } = file;
        let data_offset = start + offset;
        crate::pad_for_gpu(&mut buf, data_offset, layout.data_len());
        let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer, metadata: md };
        return Ok((RawImage { info, bytes: buf, file_start: start, file_len, data_offset }, None));
    }

    // Decoded: samples come out in native byte order.
    let native_be = cfg!(target_endian = "big");
    let plane = (s.width * bps) as usize * s.height as usize;
    let layout = if s.planar {
        // TIFF planes are R, G, B (, A); the planar path wants G, B, R (, A).
        let p = |i: usize| (plane * i) as u32;
        let row = s.width * bps;
        let (offsets, strides) = match s.channels {
            ChannelLayout::Luma => ([0, 0, 0, 0], [row, 0, 0, 0]),
            ChannelLayout::Rgb => ([p(1), p(2), p(0), 0], [row, row, row, 0]),
            ChannelLayout::Rgba => ([p(1), p(2), p(0), p(3)], [row; 4]),
            c => return Err(IoError::Unsupported(format!("planar TIFF with {} channels", c.name()))),
        };
        if s.sample != SampleType::UInt {
            return Err(IoError::Unsupported("planar float TIFF".into()));
        }
        let planar = Planar { color: PlanarColor::Gbr, range: Range::Full, chroma_shift: (0, 0), chroma_interleaved: false, offsets, strides };
        let mut l = PixelLayout::planar(s.width, s.height, s.channels, s.bits, planar);
        l.big_endian = native_be;
        l
    } else {
        interleaved(&s, native_be, stride)
    };
    if !layout.is_supported() {
        return Err(IoError::Unsupported(format!("TIFF {}", layout.describe())));
    }
    let mut pixels = crate::zeroed(total)?;
    if s.planar {
        d.read_image_bytes(&mut pixels).map_err(err)?;
    } else {
        read_chunky(bytes, &mut d, &mut pixels, &s, stride as usize)?;
    }
    let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer, metadata: md };
    Ok((RawImage::decoded(info, pixels), Some(file)))
}

/// Decode an interleaved image into `out` band by band, on several threads. A band is one strip,
/// or one row of tiles; each thread has its own decoder over the same file bytes.
fn read_chunky(bytes: &[u8], d: &mut Decoder<Cursor<&[u8]>>, out: &mut [u8], s: &Shape, stride: usize) -> Result<(), IoError> {
    let (cw, ch) = d.chunk_dimensions();
    if cw == 0 || ch == 0 {
        return Err(IoError::Unsupported("TIFF with empty tiles or strips".into()));
    }
    let across = if s.tiled { s.width.div_ceil(cw) } else { 1 };
    let bands = s.height.div_ceil(ch);
    let chunks = if s.tiled { d.tile_count() } else { d.strip_count() }.map_err(err)?;
    if (chunks as u64) < across as u64 * bands as u64 {
        return Err(IoError::Unsupported(format!("TIFF has {chunks} chunks for {across} x {bands}")));
    }
    let pixel = stride / s.width as usize;
    let mut work: Vec<(u32, &mut [u8])> = out.chunks_mut(ch as usize * stride).enumerate().map(|(i, b)| (i as u32, b)).collect();
    let threads = crate::decode_threads(work.len());
    let per = work.len().div_ceil(threads.max(1));

    let decode_bands = |d: &mut Decoder<Cursor<&[u8]>>, bands: &mut [(u32, &mut [u8])]| -> Result<(), IoError> {
        let mut tmp = Vec::new();
        for (b, out) in bands.iter_mut() {
            for t in 0..across {
                let chunk = *b * across + t;
                let (w, h) = d.chunk_data_dimensions(chunk);
                if across == 1 && w == s.width {
                    d.read_chunk_bytes(chunk, out).map_err(err)?;
                    continue;
                }
                let row = w as usize * pixel;
                tmp.resize(row * h as usize, 0);
                d.read_chunk_bytes(chunk, &mut tmp).map_err(err)?;
                let x0 = (t * cw) as usize * pixel;
                for (y, src) in tmp.chunks_exact(row).enumerate() {
                    out[y * stride + x0..][..row].copy_from_slice(src);
                }
            }
        }
        Ok(())
    };

    if threads <= 1 {
        return decode_bands(d, &mut work);
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = work
            .chunks_mut(per)
            .map(|group| {
                scope.spawn(|| {
                    let mut d = Decoder::new(Cursor::new(bytes)).map_err(err)?.with_limits(limits(bytes.len()));
                    decode_bands(&mut d, group)
                })
            })
            .collect();
        handles.into_iter().try_for_each(crate::joined)
    })
}

fn interleaved(s: &Shape, big_endian: bool, stride: u32) -> PixelLayout {
    match s.sample {
        SampleType::UInt => PixelLayout::interleaved(s.width, s.height, s.channels, s.bits, Packing::Packed, big_endian, stride),
        t => PixelLayout::interleaved_float(s.width, s.height, s.channels, t, big_endian, stride),
    }
}

fn tag_u16(d: &mut Decoder<Cursor<&[u8]>>, tag: Tag, default: u16) -> Result<u16, IoError> {
    // Per-sample tags (BitsPerSample, SampleFormat) may hold one value per sample: take the first.
    Ok(d.find_tag_unsigned_vec::<u16>(tag).map_err(err)?.and_then(|v| v.first().copied()).unwrap_or(default))
}

fn shape(d: &mut Decoder<Cursor<&[u8]>>) -> Result<Shape, IoError> {
    let (width, height) = d.dimensions().map_err(err)?;
    let photometric = tag_u16(d, Tag::PhotometricInterpretation, 1)?;
    let compression = tag_u16(d, Tag::Compression, 1)?;
    let format = tag_u16(d, Tag::SampleFormat, 1)?;
    let planar = tag_u16(d, Tag::PlanarConfiguration, 1)? == 2;
    let tiled = d.find_tag(Tag::TileWidth).map_err(err)?.is_some();
    let ct = d.colortype().map_err(err)?;
    let channels = match ct {
        ColorType::Gray(_) => ChannelLayout::Luma,
        ColorType::GrayA(_) => ChannelLayout::LumaAlpha,
        ColorType::Multiband { num_samples: 2, .. } if photometric <= 1 => ChannelLayout::LumaAlpha,
        ColorType::RGB(_) => ChannelLayout::Rgb,
        ColorType::RGBA(_) => ChannelLayout::Rgba,
        c => return Err(IoError::Unsupported(format!("TIFF colour type {c:?}"))),
    };
    let bits = ct.bit_depth();
    let sample = match (format, bits) {
        (1, 8 | 16) => SampleType::UInt,
        (3, 16) => SampleType::Half,
        (3, 32) => SampleType::Float,
        (f, b) => {
            let kind = match f {
                1 => "unsigned",
                2 => "signed",
                3 => "float",
                _ => "other",
            };
            return Err(IoError::Unsupported(format!("{b}-bit {kind} TIFF samples")));
        }
    };
    let big_endian = matches!(d.byte_order(), tiff::tags::ByteOrder::BigEndian);
    Ok(Shape { width, height, channels, bits, sample, big_endian, compression, photometric, planar, tiled })
}

/// The file offset of the pixel data if the strips follow one another and hold at least `need`
/// bytes; else `None`.
fn contiguous_strips(d: &mut Decoder<Cursor<&[u8]>>, need: u64) -> Result<Option<usize>, IoError> {
    let offsets = d.get_tag_u64_vec(Tag::StripOffsets).map_err(err)?;
    let Some(counts) = d.find_tag(Tag::StripByteCounts).map_err(err)? else { return Ok(None) };
    let counts = counts.into_u64_vec().map_err(err)?;
    if offsets.is_empty() || offsets.len() != counts.len() {
        return Ok(None);
    }
    let mut end = offsets[0];
    for (o, c) in offsets.iter().zip(&counts) {
        if *o != end {
            return Ok(None);
        }
        end = end.saturating_add(*c);
    }
    let file_len = d.inner().get_ref().len() as u64;
    let enough = end - offsets[0] >= need && offsets[0].saturating_add(need) <= file_len;
    Ok(enough.then_some(offsets[0] as usize))
}

fn compression_name(c: u16) -> String {
    let n = match c {
        1 => "none",
        2 => "CCITT RLE",
        3 => "CCITT fax 3",
        4 => "CCITT fax 4",
        5 => "LZW",
        6 | 7 => "JPEG",
        8 | 0x80b2 => "Deflate",
        0x8005 => "PackBits",
        0xc350 => "Zstandard",
        _ => "other",
    };
    format!("{c} ({n})")
}

fn photometric_name(p: u16) -> &'static str {
    match p {
        0 => "white is zero",
        1 => "black is zero",
        2 => "RGB",
        3 => "palette",
        5 => "CMYK",
        6 => "YCbCr",
        _ => "other",
    }
}

fn metadata(d: &mut Decoder<Cursor<&[u8]>>, s: &Shape) -> Metadata {
    let mut md = Metadata::default();
    let ascii = |d: &mut Decoder<Cursor<&[u8]>>, tag: Tag| -> Option<String> {
        d.find_tag(tag).ok().flatten().and_then(|v| v.into_string().ok()).map(|v| v.trim_matches(['\0', ' ']).to_string())
    };
    let g = "File";
    md.push(g, "Format", "TIFF");
    md.push(g, "Byte order", if s.big_endian { "big-endian (MM)" } else { "little-endian (II)" });
    md.push_opt(g, "Creator", ascii(d, Tag::Software));
    md.push_opt(g, "Created", ascii(d, Tag::DateTime));
    md.push_opt(g, "Description", ascii(d, Tag::ImageDescription));
    md.push_opt(g, "Artist", ascii(d, Tag::Artist));
    md.push_opt(g, "Copyright", ascii(d, Tag::Copyright));
    let make = ascii(d, Tag::Make);
    let model = ascii(d, Tag::Model);
    let device = [make, model].into_iter().flatten().collect::<Vec<_>>().join(" ");
    md.push_opt("Source", "Input device", Some(device));

    let g = "Image";
    md.push(g, "Size", format!("{} x {}", s.width, s.height));
    let kind = match s.sample {
        SampleType::UInt => "unsigned",
        SampleType::Half => "half float",
        SampleType::Float => "float",
    };
    md.push(g, "Samples", format!("{} x {}-bit {kind}", s.channels.count(), s.bits));
    md.push(g, "Photometric", format!("{} ({})", s.photometric, photometric_name(s.photometric)));
    md.push(g, "Compression", compression_name(s.compression));
    if let Ok(Some(p)) = d.find_tag_unsigned::<u16>(Tag::Predictor)
        && p != 1
    {
        md.push(g, "Predictor", if p == 2 { "2 (horizontal)" } else if p == 3 { "3 (float)" } else { "other" });
    }
    md.push(g, "Storage", match (s.tiled, s.planar) {
        (true, true) => "tiles, planar",
        (true, false) => "tiles",
        (false, true) => "strips, planar",
        (false, false) => "strips",
    });
    if let Ok(Some(o)) = d.find_tag_unsigned::<u16>(Tag::Orientation)
        && o != 1
    {
        md.push(g, "Orientation", format!("{o} (not applied)"));
    }
    let res = |d: &mut Decoder<Cursor<&[u8]>>, tag: Tag| d.find_tag(tag).ok().flatten().and_then(|v| v.into_f64().ok());
    if let (Some(x), Some(y)) = (res(d, Tag::XResolution), res(d, Tag::YResolution)) {
        let unit = match d.find_tag_unsigned::<u16>(Tag::ResolutionUnit).ok().flatten().unwrap_or(2) {
            2 => " dpi",
            3 => " per cm",
            _ => "",
        };
        md.push(g, "Resolution", if x == y { format!("{x:.0}{unit}") } else { format!("{x:.0} x {y:.0}{unit}") });
    }
    let icc = d.find_tag(Tag::IccProfile).ok().flatten().and_then(|v| v.into_u8_vec().ok());
    md.push(g, "ICC profile", match icc {
        Some(p) => format!("yes, {} bytes (not applied)", p.len()),
        None => "no".into(),
    });
    md
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tiff::encoder::{TiffEncoder, colortype};

    /// A tiny TIFF written by the `tiff` crate (uncompressed unless `compression` says otherwise).
    pub fn write_rgb16(w: u32, h: u32, deflate: bool) -> (Vec<u8>, Vec<u16>) {
        let px: Vec<u16> = (0..w * h * 3).map(|i| (i * 977 % 65536) as u16).collect();
        let mut out = Cursor::new(Vec::new());
        let mut enc = TiffEncoder::new(&mut out).unwrap();
        if deflate {
            enc = enc.with_compression(tiff::encoder::Compression::Deflate(tiff::encoder::DeflateLevel::Fast));
        }
        enc.write_image::<colortype::RGB16>(w, h, &px).unwrap();
        (out.into_inner(), px)
    }

    fn open(bytes: Vec<u8>) -> (RawImage, Option<FileBytes>) {
        decode(FileBytes::from_vec(bytes)).unwrap()
    }

    #[test]
    fn uncompressed_is_zero_copy() {
        let (bytes, px) = write_rgb16(37, 11, false);
        let (img, spare) = open(bytes.clone());
        assert!(spare.is_none(), "keeps the file bytes");
        assert_eq!(img.file_bytes(), &bytes[..]);
        let l = img.info.layout;
        assert_eq!((l.channels, l.bit_depth, l.big_endian), (ChannelLayout::Rgb, 16, false));
        assert!(img.data_offset > 0);
        for (i, v) in px.iter().enumerate() {
            let (x, y, c) = ((i as u32 / 3) % 37, (i as u32 / 3) / 37, i as u32 % 3);
            assert_eq!(l.sample(img.data(), x, y, c), *v as u32);
        }
        assert_eq!(img.info.metadata.get("Image", "Compression"), Some("1 (none)"));
    }

    #[test]
    fn deflate_is_decoded_and_returns_the_file() {
        let (bytes, px) = write_rgb16(37, 11, true);
        let (img, spare) = open(bytes.clone());
        assert_eq!(spare.unwrap().bytes(), &bytes[..]);
        assert!(img.file_bytes().is_empty());
        let l = img.info.layout;
        for (i, v) in px.iter().enumerate() {
            let (x, y, c) = ((i as u32 / 3) % 37, (i as u32 / 3) / 37, i as u32 % 3);
            assert_eq!(l.sample(img.data(), x, y, c), *v as u32);
        }
    }

    #[test]
    fn grey8_float32_and_rgba8() {
        let mut out = Cursor::new(Vec::new());
        let grey: Vec<u8> = (0..15u8).collect();
        TiffEncoder::new(&mut out).unwrap().write_image::<colortype::Gray8>(5, 3, &grey).unwrap();
        let (img, _) = open(out.into_inner());
        assert_eq!(img.info.layout.channels, ChannelLayout::Luma);
        assert_eq!(img.info.layout.sample(img.data(), 4, 2, 0), 14);

        let mut out = Cursor::new(Vec::new());
        let f: Vec<f32> = (0..12).map(|i| i as f32 * 0.25 - 1.0).collect();
        TiffEncoder::new(&mut out).unwrap().write_image::<colortype::RGB32Float>(2, 2, &f).unwrap();
        let (img, _) = open(out.into_inner());
        let l = img.info.layout;
        assert_eq!((l.sample, img.info.transfer), (SampleType::Float, Transfer::Linear));
        assert_eq!(l.rgba(img.data(), 1, 1), [1.25, 1.5, 1.75, 1.0]);

        let mut out = Cursor::new(Vec::new());
        let rgba: Vec<u8> = (0..16u8).collect();
        TiffEncoder::new(&mut out)
            .unwrap()
            .with_compression(tiff::encoder::Compression::Lzw)
            .write_image::<colortype::RGBA8>(2, 2, &rgba)
            .unwrap();
        let (img, spare) = open(out.into_inner());
        assert!(spare.is_some());
        assert_eq!(img.info.layout.channels, ChannelLayout::Rgba);
        assert_eq!(img.info.layout.sample(img.data(), 1, 1, 3), 15);
    }

    #[test]
    fn many_strips_decode_in_parallel() {
        // 300 x 200 RGB16 is ~360 KB: the encoder writes many strips, so several threads decode.
        let (bytes, px) = write_rgb16(300, 200, true);
        let (img, _) = open(bytes);
        let l = img.info.layout;
        for (i, v) in px.iter().enumerate().step_by(7) {
            let (x, y, c) = ((i as u32 / 3) % 300, (i as u32 / 3) / 300, i as u32 % 3);
            assert_eq!(l.sample(img.data(), x, y, c), *v as u32);
        }
    }

    #[test]
    fn tiles_are_assembled() {
        // Hand-made LE TIFF: 20 x 18 RGB 8-bit in 16 x 16 tiles (2 x 2, cropped at the edges).
        let (w, h, t) = (20u32, 18u32, 16u32);
        let val = |x: u32, y: u32, c: u32| ((x * 7 + y * 13 + c * 50) % 256) as u8;
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, w),
            (257, 4, 1, h),
            (258, 3, 3, 400),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (277, 3, 1, 3),
            (322, 4, 1, t),
            (323, 4, 1, t),
            (324, 4, 4, 410),
            (325, 4, 4, 430),
        ];
        b.extend((entries.len() as u16).to_le_bytes());
        for (tag, typ, count, v) in entries {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(count.to_le_bytes());
            b.extend(v.to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b.resize(400, 0);
        for _ in 0..3 {
            b.extend(8u16.to_le_bytes());
        }
        b.resize(410, 0);
        let tile_bytes = t * t * 3;
        for i in 0..4 {
            b.extend((500 + i * tile_bytes).to_le_bytes());
        }
        b.resize(430, 0);
        for _ in 0..4 {
            b.extend(tile_bytes.to_le_bytes());
        }
        b.resize(500, 0);
        for (tx, ty) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            for y in 0..t {
                for x in 0..t {
                    for c in 0..3 {
                        b.push(val(tx * t + x, ty * t + y, c));
                    }
                }
            }
        }
        let (img, spare) = open(b);
        assert!(spare.is_some(), "tiles are decoded");
        let l = img.info.layout;
        assert_eq!((l.width, l.height), (w, h));
        for y in 0..h {
            for x in 0..w {
                for c in 0..3 {
                    assert_eq!(l.sample(img.data(), x, y, c), val(x, y, c) as u32, "{x},{y},{c}");
                }
            }
        }
        assert_eq!(img.info.metadata.get("Image", "Storage"), Some("tiles"));
    }

    #[test]
    fn planar_rgb16_uses_the_planar_path() {
        // Hand-made LE TIFF: 3 x 2 RGB 16-bit, planar configuration (one strip per plane).
        let (w, h) = (3u32, 2u32);
        let val = |x: u32, y: u32, c: u32| (x * 1000 + y * 100 + c * 20000 + 7) as u16;
        let mut b = b"II*\0\x08\0\0\0".to_vec();
        let plane = w * h * 2;
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, w),
            (257, 4, 1, h),
            (258, 3, 3, 300),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 3, 310),
            (277, 3, 1, 3),
            (278, 4, 1, h),
            (279, 4, 3, 330),
            (284, 3, 1, 2),
        ];
        b.extend((entries.len() as u16).to_le_bytes());
        for (tag, typ, count, v) in entries {
            b.extend(tag.to_le_bytes());
            b.extend(typ.to_le_bytes());
            b.extend(count.to_le_bytes());
            b.extend(v.to_le_bytes());
        }
        b.extend(0u32.to_le_bytes());
        b.resize(300, 0);
        for _ in 0..3 {
            b.extend(16u16.to_le_bytes());
        }
        b.resize(310, 0);
        for i in 0..3 {
            b.extend((400 + i * plane).to_le_bytes());
        }
        b.resize(330, 0);
        for _ in 0..3 {
            b.extend(plane.to_le_bytes());
        }
        b.resize(400, 0);
        for c in 0..3 {
            for y in 0..h {
                for x in 0..w {
                    b.extend(val(x, y, c).to_le_bytes());
                }
            }
        }
        let (img, _) = open(b);
        let l = img.info.layout;
        assert!(matches!(l.planes, lantern_core::Planes::Planar(_)));
        assert_eq!(img.info.metadata.get("Image", "Storage"), Some("strips, planar"));
        for y in 0..h {
            for x in 0..w {
                let rgb = l.rgba(img.data(), x, y);
                for c in 0..3 {
                    assert_eq!((rgb[c as usize] * 65535.0).round() as u16, val(x, y, c), "{x},{y},{c}");
                }
            }
        }
    }

    #[test]
    fn big_endian_uncompressed_is_zero_copy() {
        // Hand-made MM TIFF: 2 x 1 RGB 16-bit, one strip.
        let mut b = b"MM\0\x2a\0\0\0\x08".to_vec();
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 3, 1, 2 << 16),   // width (SHORT, left-justified in the value field)
            (257, 3, 1, 1 << 16),   // height
            (258, 3, 3, 200),       // bits per sample at 200
            (259, 3, 1, 1 << 16),   // no compression
            (262, 3, 1, 2 << 16),   // RGB
            (273, 4, 1, 300),       // strip offset
            (277, 3, 1, 3 << 16),   // samples per pixel
            (278, 4, 1, 1),         // rows per strip
            (279, 4, 1, 12),        // strip bytes
        ];
        b.extend((entries.len() as u16).to_be_bytes());
        for (tag, typ, count, v) in entries {
            b.extend(tag.to_be_bytes());
            b.extend(typ.to_be_bytes());
            b.extend(count.to_be_bytes());
            b.extend(v.to_be_bytes());
        }
        b.extend(0u32.to_be_bytes());
        b.resize(200, 0);
        for _ in 0..3 {
            b.extend(16u16.to_be_bytes());
        }
        b.resize(300, 0);
        for v in [1u16, 2, 3, 0xfffe, 0x1234, 0x8000] {
            b.extend(v.to_be_bytes());
        }
        let (img, spare) = open(b);
        assert!(spare.is_none());
        let l = img.info.layout;
        assert!(l.big_endian);
        assert_eq!((0..3).map(|c| l.sample(img.data(), 1, 0, c)).collect::<Vec<_>>(), [0xfffe, 0x1234, 0x8000]);
    }

    #[test]
    fn sniffs() {
        assert!(sniff(b"II*\0rest"));
        assert!(sniff(b"MM\0*rest"));
        assert!(sniff(b"II+\0bigtiff"));
        assert!(!sniff(b"SDPX"));
    }
}
