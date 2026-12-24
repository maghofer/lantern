//! WebP reader (lossy and lossless) via `image-webp`: 8-bit RGB or RGBA, decoded on the CPU.
//! Animated files show their first frame (the frame count is in the metadata).

use std::io::Cursor;

use image_webp::WebPDecoder;
use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, RawImage, Transfer};

use crate::IoError;

pub fn sniff(b: &[u8]) -> bool {
    b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP"
}

fn err(e: image_webp::DecodingError) -> IoError {
    IoError::Unsupported(format!("WebP: {e}"))
}

pub fn decode(bytes: &[u8]) -> Result<RawImage, IoError> {
    let mut d = WebPDecoder::new(Cursor::new(bytes)).map_err(err)?;
    let (w, h) = d.dimensions();
    let channels = if d.has_alpha() { ChannelLayout::Rgba } else { ChannelLayout::Rgb };
    let size = d.output_buffer_size().ok_or_else(|| IoError::Unsupported("WebP too large".into()))?;
    if size as u64 > crate::MAX_PIXEL_BYTES {
        return Err(IoError::Unsupported("WebP too large".into()));
    }
    let mut pixels = crate::zeroed(size)?;
    d.read_image(&mut pixels).map_err(err)?;

    let mut md = Metadata::default();
    md.push("File", "Format", "WebP");
    let g = "Image";
    md.push(g, "Size", format!("{w} x {h}"));
    md.push(g, "Compression", if d.is_lossy() { "lossy" } else { "lossless" });
    md.push(g, "Alpha", if d.has_alpha() { "yes" } else { "no" });
    if d.is_animated() {
        md.push(g, "Animated", format!("{} frames (showing the first)", d.num_frames()));
    }
    md.push(g, "ICC profile", match d.icc_profile().ok().flatten() {
        Some(p) => format!("yes, {} bytes (not applied)", p.len()),
        None => "no".into(),
    });
    if let Some(exif) = d.exif_metadata().ok().flatten() {
        crate::exif::read_into(&exif, &mut md);
    }
    let layout = PixelLayout::interleaved(w, h, channels, 8, Packing::Packed, false, w * channels.count());
    let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Srgb, metadata: md };
    Ok(RawImage::decoded(info, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lossless(w: u32, h: u32, data: &[u8], color: image_webp::ColorType) -> Vec<u8> {
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out).encode(data, w, h, color).unwrap();
        out
    }

    #[test]
    fn rgb_and_rgba_lossless_round_trip() {
        let rgb: Vec<u8> = (0..5 * 3 * 3).map(|i| (i * 17) as u8).collect();
        let img = decode(&lossless(5, 3, &rgb, image_webp::ColorType::Rgb8)).unwrap();
        let l = img.info.layout;
        assert_eq!((l.width, l.height, l.channels), (5, 3, ChannelLayout::Rgb));
        assert_eq!(&img.data()[..rgb.len()], &rgb[..]);
        assert_eq!(img.info.metadata.get("Image", "Compression"), Some("lossless"));

        let rgba: Vec<u8> = (0..4 * 2 * 4).map(|i| (i * 29 + 3) as u8).collect();
        let img = decode(&lossless(4, 2, &rgba, image_webp::ColorType::Rgba8)).unwrap();
        assert_eq!(img.info.layout.channels, ChannelLayout::Rgba);
        assert_eq!(img.info.layout.sample(img.data(), 3, 1, 3), rgba[(4 + 3) * 4 + 3] as u32);
    }

    #[test]
    fn sniffs() {
        assert!(sniff(b"RIFF\x10\0\0\0WEBPVP8 "));
        assert!(!sniff(b"RIFF\x10\0\0\0WAVEfmt "));
    }
}
