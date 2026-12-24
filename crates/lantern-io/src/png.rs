//! PNG reader: 8 and 16 bits, grey, grey + alpha, RGB, RGBA. Palette and low-bit images are
//! expanded to 8 bits, and transparency chunks to alpha. 16-bit samples stay big-endian as PNG
//! stores them (the GPU swaps them).

use std::io::Cursor;

use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, RawImage, Transfer};
use png::{BitDepth, ColorType, Decoder, Limits, Transformations};

use crate::IoError;

pub fn sniff(b: &[u8]) -> bool {
    b.starts_with(b"\x89PNG\r\n\x1a\n")
}

fn err(e: png::DecodingError) -> IoError {
    IoError::Unsupported(format!("PNG: {e}"))
}

pub fn decode(bytes: &[u8]) -> Result<RawImage, IoError> {
    let mut d = Decoder::new_with_limits(Cursor::new(bytes), Limits { bytes: usize::MAX });
    d.set_transformations(Transformations::EXPAND);
    let mut r = d.read_info().map_err(err)?;
    let (color, depth) = r.output_color_type();
    let channels = match color {
        ColorType::Grayscale => ChannelLayout::Luma,
        ColorType::GrayscaleAlpha => ChannelLayout::LumaAlpha,
        ColorType::Rgb => ChannelLayout::Rgb,
        ColorType::Rgba => ChannelLayout::Rgba,
        ColorType::Indexed => return Err(IoError::Unsupported("PNG palette was not expanded".into())),
    };
    let bits = match depth {
        BitDepth::Eight => 8,
        BitDepth::Sixteen => 16,
        d => return Err(IoError::Unsupported(format!("PNG {d:?} bits after expansion"))),
    };
    let size = r.output_buffer_size().ok_or_else(|| IoError::Unsupported("PNG too large".into()))?;
    if size as u64 > crate::MAX_PIXEL_BYTES {
        return Err(IoError::Unsupported("PNG too large".into()));
    }
    let mut pixels = crate::zeroed(size)?;
    let out = r.next_frame(&mut pixels).map_err(err)?;
    pixels.truncate(out.buffer_size());
    let layout = PixelLayout::interleaved(out.width, out.height, channels, bits, Packing::Packed, true, out.line_size as u32);
    if !layout.is_supported() {
        return Err(IoError::Unsupported(format!("PNG {}", layout.describe())));
    }
    let md = metadata(r.info());
    let pixel_aspect = r
        .info()
        .pixel_dims
        .filter(|p| p.xppu > 0 && p.yppu > 0 && p.xppu != p.yppu)
        .map_or(1.0, |p| p.yppu as f64 / p.xppu as f64);
    let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect, transfer: Transfer::Srgb, metadata: md };
    Ok(RawImage::decoded(info, pixels))
}

/// Well-known text keywords; others are listed as "Text" with their keyword.
fn text_key(keyword: &str) -> Option<&'static str> {
    Some(match keyword {
        "Title" => "Title",
        "Author" => "Author",
        "Description" => "Description",
        "Copyright" => "Copyright",
        "Creation Time" => "Created",
        "Software" => "Creator",
        "Comment" => "Comment",
        "Source" => "Source",
        _ => return None,
    })
}

fn metadata(info: &png::Info) -> Metadata {
    let mut md = Metadata::default();
    md.push("File", "Format", "PNG");
    let mut texts: Vec<(String, String)> = Vec::new();
    texts.extend(info.uncompressed_latin1_text.iter().map(|t| (t.keyword.clone(), t.text.clone())));
    texts.extend(info.compressed_latin1_text.iter().filter_map(|t| Some((t.keyword.clone(), t.get_text().ok()?))));
    texts.extend(info.utf8_text.iter().filter_map(|t| Some((t.keyword.clone(), t.get_text().ok()?))));
    for (k, v) in &texts {
        match text_key(k) {
            Some(key) => md.push("File", key, v.trim()),
            None => md.push("File", "Text", format!("{k}: {}", v.trim())),
        }
    }

    let g = "Image";
    md.push(g, "Size", format!("{} x {}", info.width, info.height));
    md.push(g, "Stored as", format!("{:?}, {} bits", info.color_type, info.bit_depth as u8));
    md.push(g, "Interlaced", if info.interlaced { "yes (Adam7)" } else { "no" });
    if info.srgb.is_some() {
        md.push(g, "Colour", "sRGB chunk");
    }
    if let Some(gamma) = info.gama_chunk {
        md.push(g, "Gamma", format!("{:.5}", gamma.into_value()));
    }
    md.push(g, "ICC profile", match &info.icc_profile {
        Some(p) => format!("yes, {} bytes (not applied)", p.len()),
        None => "no".into(),
    });
    if let Some(p) = info.pixel_dims
        && p.unit == png::Unit::Meter
    {
        md.push(g, "Resolution", format!("{:.0} dpi", p.xppu as f64 * 0.0254));
    }
    if let Some(exif) = &info.exif_metadata {
        crate::exif::read_into(exif, &mut md);
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(w: u32, h: u32, color: ColorType, depth: BitDepth, data: &[u8], text: Option<(&str, &str)>) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut e = png::Encoder::new(&mut out, w, h);
            e.set_color(color);
            e.set_depth(depth);
            if let Some((k, v)) = text {
                e.add_text_chunk(k.into(), v.into()).unwrap();
            }
            let mut wr = e.write_header().unwrap();
            wr.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn rgb16_is_big_endian_codes() {
        let data: Vec<u8> = (0..3 * 2 * 3 * 2).map(|i| (i * 37) as u8).collect();
        let img = decode(&write(3, 2, ColorType::Rgb, BitDepth::Sixteen, &data, Some(("Software", "Lantern test")))).unwrap();
        let l = img.info.layout;
        assert_eq!((l.channels, l.bit_depth, l.big_endian), (ChannelLayout::Rgb, 16, true));
        let at = |x: u32, y: u32, c: u32| {
            let i = ((y * 3 + x) * 3 + c) as usize * 2;
            u16::from_be_bytes([data[i], data[i + 1]]) as u32
        };
        for (x, y, c) in [(0, 0, 0), (2, 1, 2), (1, 1, 1)] {
            assert_eq!(l.sample(img.data(), x, y, c), at(x, y, c));
        }
        assert_eq!(img.info.metadata.get("File", "Creator"), Some("Lantern test"));
        assert_eq!(img.info.transfer, Transfer::Srgb);
    }

    #[test]
    fn grey_alpha_and_palette() {
        let img = decode(&write(2, 1, ColorType::GrayscaleAlpha, BitDepth::Eight, &[10, 20, 30, 40], None)).unwrap();
        assert_eq!(img.info.layout.channels, ChannelLayout::LumaAlpha);
        assert_eq!(img.info.layout.sample(img.data(), 1, 0, 1), 40);

        let mut out = Vec::new();
        {
            let mut e = png::Encoder::new(&mut out, 3, 1);
            e.set_color(ColorType::Indexed);
            e.set_depth(BitDepth::Two);
            e.set_palette(vec![0, 0, 0, 255, 0, 0, 0, 255, 0]);
            let mut wr = e.write_header().unwrap();
            wr.write_image_data(&[0b00_01_10_00]).unwrap();
        }
        let img = decode(&out).unwrap();
        let l = img.info.layout;
        assert_eq!((l.channels, l.bit_depth), (ChannelLayout::Rgb, 8));
        assert_eq!(l.rgba(img.data(), 1, 0), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(l.rgba(img.data(), 2, 0), [0.0, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn sniffs() {
        assert!(sniff(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!sniff(b"II*\0"));
    }
}
