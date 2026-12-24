//! The metadata panel's summary (the most useful fields first) and its filter.

use lantern_core::{ImageInfo, Packing, Planes, SampleType, Transfer};

/// The most useful fields first, for the top of the metadata panel.
pub fn summary(info: &ImageInfo) -> Vec<(&'static str, String)> {
    let l = &info.layout;
    let md = &info.metadata;
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let mut push = |k: &'static str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            out.push((k, v));
        }
    };
    push("Size", Some(format!("{} x {}", l.width, l.height)));
    let pixels = if l.planes == Planes::Interleaved && l.sample == SampleType::UInt {
        // Packing only means something for 10/12-bit samples, byte order only above 8 bits.
        let packing = match (l.bit_depth, l.packing) {
            (10 | 12, Packing::Packed) => ", packed",
            (10 | 12, Packing::FilledA) => ", filled, method A",
            (10 | 12, Packing::FilledB) => ", filled, method B",
            _ => "",
        };
        let order = match (l.bit_depth, l.big_endian) {
            (8, _) => "",
            (_, true) => ", big-endian",
            (_, false) => ", little-endian",
        };
        format!("{}-bit {}{packing}{order}", l.bit_depth, l.channels.name())
    } else {
        l.describe()
    };
    push("Pixels", Some(pixels));
    push("Codec", md.get("Video", "Codec").map(str::to_string));
    let transfer = md.get("Image", "Transfer").map(str::to_string);
    push("Transfer", transfer.or_else(|| (info.transfer != Transfer::Unknown).then(|| info.transfer.name().to_string())));
    push("Colorimetric", md.get("Image", "Colorimetric").map(str::to_string));
    push("Timecode", info.timecode.map(|t| t.to_string()));
    push("Keycode", md.get("Film", "Keycode").map(str::to_string));
    push("Frame rate", info.frame_rate.map(|f| format!("{f:.3} fps")));
    push("Pixel aspect", (info.pixel_aspect != 1.0).then(|| format!("{:.4}", info.pixel_aspect)));
    push("Creator", md.get("File", "Creator").map(str::to_string));
    push("Input device", md.get("Source", "Input device").map(str::to_string));
    out
}

/// Does a metadata row match the panel's filter (case-insensitive, any of group, key, value)?
pub fn matches(filter: &str, fields: &[&str]) -> bool {
    let f = filter.trim().to_lowercase();
    f.is_empty() || fields.iter().any(|s| s.to_lowercase().contains(&f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_core::{ChannelLayout, Metadata, PixelLayout, Timecode};

    fn info(tc: Option<Timecode>, keycode: Option<&str>) -> ImageInfo {
        let mut md = Metadata::default();
        md.push("File", "Creator", "ARRISCAN XT");
        md.push("Image", "Transfer", "3 (printing density)");
        md.push_opt("Film", "Keycode", keycode);
        let layout = PixelLayout::interleaved(3728, 2480, ChannelLayout::Rgba, 12, Packing::Packed, true, 0);
        ImageInfo { layout, timecode: tc, frame_rate: Some(25.0), pixel_aspect: 1.0, transfer: Transfer::Log, metadata: md }
    }

    #[test]
    fn summary_lists_what_is_there() {
        let s = summary(&info(Some(Timecode::new(1, 0, 0, 0)), None));
        let keys: Vec<&str> = s.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, ["Size", "Pixels", "Transfer", "Timecode", "Frame rate", "Creator"]);
        assert_eq!(s[1].1, "12-bit RGBA, packed, big-endian");
        assert_eq!(s[4].1, "25.000 fps");
    }

    #[test]
    fn filter() {
        assert!(matches("", &["TV", "Timecode", "01:00:00:00"]));
        assert!(matches("  time ", &["TV", "Timecode", "01:00:00:00"]));
        assert!(matches("arri", &["File", "Creator", "ARRISCAN XT"]));
        assert!(!matches("keycode", &["TV", "Timecode", "01:00:00:00"]));
    }
}
