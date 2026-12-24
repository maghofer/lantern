//! DPX reader against crops of real scans (see `fixtures/README.md`).
//!
//! Each fixture is a 64x64 crop of a real frame: the original header (size fields patched,
//! names and serial numbers replaced) and the original packed pixel bytes. The expected pixels are FFmpeg's decode of
//! the same crop, stored as planar little-endian 12-bit (`gbrp12le` / `gbrap12le` / `gray12le` / `gbrp10le`).

use lantern_core::{ChannelLayout, Packing, Timecode};
use lantern_io::dpx;

/// Compare every sample to FFmpeg's planar output (planes are G, B, R[, A], or one gray plane).
fn assert_matches_ffmpeg(img: &lantern_core::RawImage, reference: &[u8]) {
    let l = &img.info.layout;
    let (w, h) = (l.width as usize, l.height as usize);
    let n = l.channels.count() as usize;
    assert_eq!(reference.len(), w * h * n * 2);
    // R, G, B, A -> FFmpeg plane; mono has a single plane.
    let plane_of_channel: &[usize] = if n == 1 { &[0] } else { &[2, 0, 1, 3] };
    for y in 0..h {
        for x in 0..w {
            for (c, &plane) in plane_of_channel.iter().enumerate().take(n) {
                let i = (plane * w * h + y * w + x) * 2;
                let want = u16::from_le_bytes([reference[i], reference[i + 1]]) as u32;
                let got = l.sample(img.data(), x as u32, y as u32, c as u32);
                assert_eq!(got, want, "pixel ({x},{y}) channel {c}");
            }
        }
    }
}

#[test]
fn diamant_rgb_12bit_packed() {
    let img = dpx::decode(include_bytes!("fixtures/diamant_rgb12_packed_be.dpx").to_vec()).unwrap();
    let l = img.info.layout;
    assert_eq!((l.width, l.height), (64, 64));
    assert_eq!(l.channels, ChannelLayout::Rgb);
    assert_eq!((l.bit_depth, l.packing, l.big_endian), (12, Packing::Packed, true));
    assert_eq!(l.line_stride, 64 * 3 * 3 / 2);
    assert_eq!(img.data_offset, 8192);
    assert_eq!(img.info.timecode, Some(Timecode::new(1, 0, 4, 23)));
    assert_eq!(img.info.frame_rate, Some(25.0));
    assert_eq!(img.info.pixel_aspect, 1.0);
    let md = &img.info.metadata;
    assert_eq!(md.get("File", "Creator"), Some("HS-Art Digital Service GmbH, Graz, Austria"));
    assert_eq!(md.get("Image", "Transfer"), Some("3 (Logarithmic)"));
    assert_eq!(md.get("Film", "Frame position"), Some("90123"));
    assert_eq!(md.get("Film", "Keycode"), None);
    assert_eq!(md.get("TV", "Video signal"), None);
    assert_matches_ffmpeg(&img, include_bytes!("fixtures/diamant_rgb12_packed_be.ffmpeg.gbrp12le"));
}

#[test]
fn arriscan_rgba_12bit_packed() {
    let img = dpx::decode(include_bytes!("fixtures/arriscan_rgba12_packed_be.dpx").to_vec()).unwrap();
    let l = img.info.layout;
    assert_eq!((l.width, l.height), (64, 64));
    assert_eq!(l.channels, ChannelLayout::Rgba);
    assert_eq!((l.bit_depth, l.packing, l.big_endian), (12, Packing::Packed, true));
    assert_eq!(img.info.timecode, Some(Timecode::new(1, 0, 0, 10)));
    assert_eq!(img.info.frame_rate, Some(25.0));
    let md = &img.info.metadata;
    assert_eq!(md.get("File", "Creator"), Some("ARRISCAN XT"));
    // 16 mm KeyKode: the offset counts frames (0..19), not perfs.
    assert_eq!(md.get("Film", "Keycode"), Some("12 45 123456 1939+13"));
    assert_eq!(md.get("Source", "Pixel aspect"), Some("1:1"));
    // ARRISCAN writes 0 rather than "undefined" into unused fields; these must not show.
    for (g, k) in [("Film", "Frame rate"), ("Film", "Shutter angle"), ("TV", "Gamma"), ("TV", "Video signal")] {
        assert_eq!(md.get(g, k), None, "{g}/{k}");
    }
    assert_matches_ffmpeg(&img, include_bytes!("fixtures/arriscan_rgba12_packed_be.ffmpeg.gbrap12le"));
}

#[test]
fn arriscan_mono_12bit_packed() {
    let img = dpx::decode(include_bytes!("fixtures/arriscan_mono12_packed_be.dpx").to_vec()).unwrap();
    let l = img.info.layout;
    assert_eq!((l.width, l.height), (64, 64));
    assert_eq!(l.channels, ChannelLayout::Luma);
    assert_eq!((l.bit_depth, l.packing, l.big_endian), (12, Packing::Packed, true));
    assert_eq!(l.line_stride, 64 * 3 / 2);
    assert_eq!(img.info.timecode, Some(Timecode::new(1, 0, 0, 9)));
    assert_eq!(img.info.frame_rate, Some(25.0));
    let md = &img.info.metadata;
    assert_eq!(md.get("File", "Creator"), Some("ARRISCAN XT"));
    assert_eq!(md.get("Image", "Descriptor"), Some("6 (Luma (Y))"));
    // The scanner read no edge code and wrote zeros; that is no keycode.
    assert_eq!(md.get("Film", "Keycode"), None);
    assert_matches_ffmpeg(&img, include_bytes!("fixtures/arriscan_mono12_packed_be.ffmpeg.gray12le"));
}

#[test]
fn diamant_rgb_10bit_method_a_both_byte_orders() {
    let reference = include_bytes!("fixtures/diamant_rgb10_filleda.ffmpeg.gbrp10le");
    for (bytes, big_endian) in [
        (&include_bytes!("fixtures/diamant_rgb10_filleda_be.dpx")[..], true),
        (&include_bytes!("fixtures/diamant_rgb10_filleda_le.dpx")[..], false),
    ] {
        let img = dpx::decode(bytes.to_vec()).unwrap();
        let l = img.info.layout;
        assert_eq!((l.width, l.height), (64, 64));
        assert_eq!(l.channels, ChannelLayout::Rgb);
        assert_eq!((l.bit_depth, l.packing, l.big_endian), (10, Packing::FilledA, big_endian));
        assert_eq!(l.line_stride, 64 * 4);
        assert_eq!(img.info.timecode, Some(Timecode::new(0, 59, 58, 0)));
        assert_eq!(img.info.frame_rate, Some(25.0));
        assert_eq!(img.info.metadata.get("File", "Creator"), Some("DIAMANT-Film Restoration V17.1.0"));
        assert_matches_ffmpeg(&img, reference);
    }
}
