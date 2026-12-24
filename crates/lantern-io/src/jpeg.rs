//! JPEG reader (baseline and progressive, 8-bit) via `zune-jpeg`: grey stays grey, everything
//! else is converted to RGB on the CPU. EXIF basics go to the metadata.

use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, RawImage, Transfer};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::IoError;

pub fn sniff(b: &[u8]) -> bool {
    b.starts_with(&[0xff, 0xd8, 0xff])
}

fn err(e: impl std::fmt::Display) -> IoError {
    IoError::Unsupported(format!("JPEG: {e}"))
}

pub fn decode(bytes: &[u8]) -> Result<RawImage, IoError> {
    let opts = DecoderOptions::default().set_max_width(1 << 16).set_max_height(1 << 16);
    let mut d = JpegDecoder::new_with_options(ZCursor::new(bytes), opts);
    d.decode_headers().map_err(err)?;
    let input = d.input_colorspace().ok_or_else(|| err("no colour space"))?;
    let (out, channels) = match input {
        ColorSpace::Luma => (ColorSpace::Luma, ChannelLayout::Luma),
        _ => (ColorSpace::RGB, ChannelLayout::Rgb),
    };
    d.set_options(opts.jpeg_set_out_colorspace(out));
    let pixels = d.decode().map_err(err)?;
    let info = d.info().ok_or_else(|| err("no header"))?;
    let (w, h) = (info.width as u32, info.height as u32);
    let layout = PixelLayout::interleaved(w, h, channels, 8, Packing::Packed, false, w * channels.count());
    let mut md = Metadata::default();
    md.push("File", "Format", "JPEG");
    let g = "Image";
    md.push(g, "Size", format!("{w} x {h}"));
    md.push(g, "Stored as", format!("{input:?}, {} components", info.components));
    // `SOFMarkers` is not exported by zune-jpeg, so match on its name.
    md.push(g, "Progressive", if format!("{:?}", info.sof).contains("Progressive") { "yes" } else { "no" });
    md.push(g, "ICC profile", match d.icc_profile() {
        Some(p) => format!("yes, {} bytes (not applied)", p.len()),
        None => "no".into(),
    });
    if let Some(exif) = d.exif() {
        crate::exif::read_into(exif, &mut md);
    }
    let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Srgb, metadata: md };
    Ok(RawImage::decoded(info, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(w: u16, h: u16, data: &[u8], color: jpeg_encoder::ColorType, progressive: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = jpeg_encoder::Encoder::new(&mut out, 100);
        e.set_progressive(progressive);
        e.encode(data, w, h, color).unwrap();
        out
    }

    #[test]
    fn rgb_baseline_and_progressive() {
        // Flat colour blocks survive JPEG almost exactly.
        let (w, h) = (32u16, 16u16);
        let data: Vec<u8> = (0..w as usize * h as usize).flat_map(|i| if i % 32 < 16 { [200, 40, 90] } else { [20, 180, 240] }).collect();
        for progressive in [false, true] {
            let img = decode(&encode(w, h, &data, jpeg_encoder::ColorType::Rgb, progressive)).unwrap();
            let l = img.info.layout;
            assert_eq!((l.width, l.height, l.channels), (32, 16, ChannelLayout::Rgb));
            for (x, want) in [(4, [200, 40, 90]), (27, [20, 180, 240])] {
                for c in 0..3 {
                    let got = l.sample(img.data(), x, 8, c) as i32;
                    assert!((got - want[c as usize]).abs() <= 3, "progressive {progressive}: {got} vs {want:?}");
                }
            }
            assert_eq!(img.info.metadata.get("Image", "Progressive"), Some(if progressive { "yes" } else { "no" }));
        }
    }

    #[test]
    fn grey_stays_grey() {
        let img = decode(&encode(8, 8, &[128; 64], jpeg_encoder::ColorType::Luma, false)).unwrap();
        assert_eq!(img.info.layout.channels, ChannelLayout::Luma);
        assert!((img.info.layout.sample(img.data(), 3, 3, 0) as i32 - 128).abs() <= 1);
    }

    #[test]
    fn exif_is_read() {
        let mut jpg = encode(8, 8, &[128; 64], jpeg_encoder::ColorType::Luma, false);
        let exif = crate::exif::tests::sample();
        let mut app1 = vec![0xff, 0xe1];
        app1.extend(((exif.len() + 2) as u16).to_be_bytes());
        app1.extend(&exif);
        jpg.splice(2..2, app1);
        let img = decode(&jpg).unwrap();
        assert_eq!(img.info.metadata.get("EXIF", "Make"), Some("Canon"));
    }

    #[test]
    fn sniffs() {
        assert!(sniff(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(!sniff(b"\x89PNG"));
    }
}
