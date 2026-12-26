//! Which frames of an H.264 or H.265 stream no other frame is predicted from, told from the packet
//! alone. On the way from a keyframe to a wanted frame they need not be decoded: with the usual B
//! frames that is more than half of them.

use rsmpeg::avcodec::AVCodecParameters;
use rsmpeg::ffi;

/// How to tell, for one stream. Only for packets of length-prefixed NAL units (MP4, MOV, MKV).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum References {
    /// Another codec or packaging: every frame counts as needed.
    Unknown,
    /// H.264, with this many bytes of length before each NAL unit.
    H264 { length: usize },
    /// H.265: likewise, and the highest temporal layer.
    Hevc { length: usize, top_layer: u8 },
}

/// The packet's bytes.
pub(crate) fn packet_data(p: &ffi::AVPacket) -> &[u8] {
    if p.data.is_null() {
        return &[];
    }
    // SAFETY: a packet's data holds `size` bytes for as long as the packet lives.
    unsafe { std::slice::from_raw_parts(p.data, p.size.max(0) as usize) }
}

impl References {
    pub(crate) fn of(par: &AVCodecParameters) -> References {
        if par.extradata.is_null() {
            return References::Unknown;
        }
        // SAFETY: the parameters' extradata holds `extradata_size` bytes.
        let config = unsafe { std::slice::from_raw_parts(par.extradata, par.extradata_size.max(0) as usize) };
        Self::from_config(par.codec_id, config)
    }

    /// From the decoder configuration in the container (avcC, hvcC).
    fn from_config(codec: ffi::AVCodecID, config: &[u8]) -> References {
        // Both start with version 1; raw parameter sets start with zeros (a start code).
        match codec {
            ffi::AV_CODEC_ID_H264 if config.len() >= 7 && config[0] == 1 => References::H264 { length: (config[4] & 3) as usize + 1 },
            ffi::AV_CODEC_ID_HEVC if config.len() >= 23 && config[0] == 1 => match (config[21] >> 3) & 7 {
                0 => References::Unknown, // number of temporal layers not given
                layers => References::Hevc { length: (config[21] & 3) as usize + 1, top_layer: layers - 1 },
            },
            _ => References::Unknown,
        }
    }

    /// Is the frame in `packet` surely not used to predict any other?
    pub(crate) fn unused(&self, packet: &[u8]) -> bool {
        let length = match *self {
            References::Unknown => return false,
            References::H264 { length } | References::Hevc { length, .. } => length,
        };
        let (mut rest, mut slices) = (packet, 0);
        while !rest.is_empty() {
            let Some((size, after)) = rest.split_at_checked(length) else { return false };
            let size = size.iter().fold(0usize, |n, &b| n << 8 | b as usize);
            let Some((nal, after)) = after.split_at_checked(size) else { return false };
            rest = after;
            let [first, second, ..] = *nal else { return false };
            match *self {
                References::Unknown => return false,
                References::H264 { .. } => match first & 0x1f {
                    // A slice (or its first partition) with nal_ref_idc 0.
                    1 | 2 if first & 0x60 == 0 => slices += 1,
                    1..=5 | 7 | 8 => return false, // needed, or parameters others may use
                    _ => {}
                },
                References::Hevc { top_layer, .. } => match first >> 1 & 0x3f {
                    // Not used by its own temporal layer (TRAIL_N, RASL_N, ...), and none above.
                    0 | 2 | 4 | 6 | 8 if (second & 7).checked_sub(1) == Some(top_layer) => slices += 1,
                    0..=34 => return false,
                    _ => {}
                },
            }
        }
        slices > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| (n.len() as u32).to_be_bytes().into_iter().chain(n.iter().copied())).collect()
    }

    #[test]
    fn h264_by_reference_idc() {
        let r = References::H264 { length: 4 };
        assert!(r.unused(&packet(&[&[0x09, 0xf0], &[0x01, 0x9a, 1]])), "a delimiter, a B slice nobody uses");
        assert!(!r.unused(&packet(&[&[0x41, 0x9a, 1]])), "a P slice");
        assert!(!r.unused(&packet(&[&[0x01, 0x9a, 1], &[0x41, 0x9a, 1]])), "one field is used");
        assert!(!r.unused(&packet(&[&[0x65, 0x88, 1]])), "a keyframe");
        assert!(!r.unused(&packet(&[&[0x09, 0xf0]])), "no picture in it");
        assert!(!r.unused(&[0, 0, 0, 9, 0x01, 0x9a]), "cut off");
    }

    #[test]
    fn hevc_by_type_and_layer() {
        let r = References::Hevc { length: 4, top_layer: 0 };
        assert!(r.unused(&packet(&[&[0x00, 0x01, 1]])), "TRAIL_N");
        assert!(r.unused(&packet(&[&[0x10, 0x01, 1]])), "RASL_N");
        assert!(!r.unused(&packet(&[&[0x02, 0x01, 1]])), "TRAIL_R");
        assert!(!r.unused(&packet(&[&[0x2a, 0x01, 1]])), "CRA");
        let layered = References::Hevc { length: 4, top_layer: 1 };
        assert!(!layered.unused(&packet(&[&[0x00, 0x01, 1]])), "the layer above may use it");
        assert!(layered.unused(&packet(&[&[0x00, 0x02, 1]])));
    }

    #[test]
    fn needs_the_containers_configuration() {
        let mut hvcc = [0u8; 23];
        hvcc[0] = 1;
        hvcc[21] = 0b0000_1111;
        assert_eq!(References::from_config(ffi::AV_CODEC_ID_HEVC, &hvcc), References::Hevc { length: 4, top_layer: 0 });
        assert_eq!(References::from_config(ffi::AV_CODEC_ID_HEVC, &[0, 0, 0, 1, 0x40, 1]), References::Unknown, "a start code");
        assert_eq!(References::from_config(ffi::AV_CODEC_ID_H264, &[1, 0x64, 0, 0x28, 0xff, 0xe1, 0]), References::H264 { length: 4 });
        assert_eq!(References::from_config(ffi::AV_CODEC_ID_PRORES, &hvcc), References::Unknown);
    }
}
