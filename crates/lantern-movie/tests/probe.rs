//! Probe the tiny fixture clips (made with the LGPL FFmpeg: prores_ks, dnxhd, h264_mf, hevc_nvenc).

use std::path::PathBuf;

use lantern_core::Timecode;
use lantern_movie::{MovieError, probe};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

#[test]
fn prores_hq_with_timecode_audio_and_colour() {
    let m = probe(fixture("prores_hq.mov")).unwrap();
    let v = m.video.as_ref().unwrap();
    assert_eq!((v.codec.as_str(), v.width, v.height, v.pixel_format.as_str(), v.bit_depth), ("prores", 64, 36, "yuv422p10le", 10));
    assert_eq!(v.profile.as_deref(), Some("HQ"));
    assert_eq!((v.fps(), v.frame_count, v.frame_count_estimated), (Some(25.0), Some(5), false));
    // prores_ks writes the matrix and range but not primaries/transfer (ffprobe agrees).
    assert_eq!((v.color_matrix.as_str(), v.color_range.as_str(), v.color_primaries.as_str()), ("bt709", "tv", "unknown"));
    assert_eq!(m.timecode, Some(Timecode::new(1, 0, 0, 0)));
    assert_eq!(m.audio.len(), 1);
    assert_eq!((m.audio[0].codec.as_str(), m.audio[0].sample_rate, m.audio[0].channels), ("pcm_s24le", 48000, 1));
    assert!(m.metadata.entries.iter().any(|e| e.key == "reel_name" && e.value == "A001"), "{:?}", m.metadata);
}

#[test]
fn prores_4444_has_alpha_and_12_bits() {
    let v = probe(fixture("prores_4444.mov")).unwrap().video.unwrap();
    assert_eq!((v.pixel_format.as_str(), v.bit_depth), ("yuva444p12le", 12));
    assert_eq!(v.profile.as_deref(), Some("4444"));
}

#[test]
fn dnxhr_in_mxf() {
    let m = probe(fixture("dnxhr_hq.mxf")).unwrap();
    let v = m.video.as_ref().unwrap();
    assert_eq!((v.codec.as_str(), v.frame_rate), ("dnxhd", Some((24000, 1001))));
    assert!(m.container.contains("MXF"));
    assert_eq!(m.timecode, Some(Timecode::new(10, 0, 0, 0)));
    // MXF has no frame count in the stream header: estimated from the duration.
    assert_eq!((v.frame_count, v.frame_count_estimated), (Some(5), true));
}

#[test]
fn long_gop_codecs() {
    let h264 = probe(fixture("h264.mp4")).unwrap().video.unwrap();
    assert_eq!((h264.codec.as_str(), h264.pixel_format.as_str(), h264.frame_count), ("h264", "yuv420p", Some(10)));
    let hevc = probe(fixture("hevc.mp4")).unwrap().video.unwrap();
    assert_eq!((hevc.codec.as_str(), hevc.pixel_format.as_str(), hevc.bit_depth), ("hevc", "yuv420p10le", 10));
}

#[test]
fn errors() {
    assert!(matches!(probe(fixture("nope.mov")), Err(MovieError::NotFound)));
    // FFmpeg opens a text file as a "tty" stream: no video.
    let r = probe(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
    assert!(matches!(r, Err(MovieError::NoVideo | MovieError::Open(_))), "{r:?}");
}
