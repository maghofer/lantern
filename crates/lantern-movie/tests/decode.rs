//! Decode the fixture clips: random access equals sequential reads, and the planes match what the
//! FFmpeg command line writes for the same frame.

use std::path::PathBuf;
use std::process::Command;

use lantern_core::{ChannelLayout, PlanarColor, Planes, Range, Transfer, YuvMatrix};
use lantern_movie::{Hw, MovieDecoder, MovieError};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn ffmpeg_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../third_party/ffmpeg-8.1.4-1/bin/ffmpeg.exe")
}

/// Frame `n` as the FFmpeg CLI decodes it, raw planes of `pix_fmt`.
fn reference(file: &str, n: usize, pix_fmt: &str) -> Vec<u8> {
    let out = Command::new(ffmpeg_exe())
        .args(["-v", "error", "-i"])
        .arg(fixture(file))
        .args(["-vf", &format!("select=eq(n\\,{n})"), "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", pix_fmt, "-"])
        .output()
        .expect("run ffmpeg.exe");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

/// Our frame's planes without line padding, in FFmpeg's plane order.
fn tight_planes(img: &lantern_core::RawImage) -> Vec<u8> {
    let l = img.info.layout;
    let Planes::Planar(p) = l.planes else { panic!("not planar") };
    let bps = if l.bit_depth > 8 { 2 } else { 1 };
    let ch = l.height.div_ceil(1 << p.chroma_shift.1);
    let cw = l.width.div_ceil(1 << p.chroma_shift.0);
    let mut out = Vec::new();
    for i in 0..4 {
        if p.strides[i] == 0 {
            continue;
        }
        // NV12 / P010 keep Cb and Cr together in plane 1: twice the samples per line.
        let cw = if p.chroma_interleaved { cw * 2 } else { cw };
        let (w, h) = if i == 1 || i == 2 { (cw, ch) } else { (l.width, l.height) };
        for y in 0..h {
            let at = (p.offsets[i] + y * p.strides[i]) as usize;
            out.extend_from_slice(&img.data()[at..at + (w * bps) as usize]);
        }
    }
    out
}

#[test]
fn prores_hq_frames_match_ffmpeg_and_random_access_matches_sequential() {
    let mut d = MovieDecoder::open(fixture("prores_hq.mov"), None, 2).unwrap();
    assert_eq!(d.frame_count(), 5);
    let seq: Vec<Vec<u8>> = (0..5).map(|n| tight_planes(&d.decode(n, &|| false).unwrap())).collect();
    for n in [3, 0, 4, 1, 2, 2] {
        assert_eq!(tight_planes(&d.decode(n, &|| false).unwrap()), seq[n], "frame {n} by random access");
    }
    for n in [0, 3] {
        assert_eq!(seq[n], reference("prores_hq.mov", n, "yuv422p10le"), "frame {n} vs ffmpeg");
    }
    let img = d.decode(1, &|| false).unwrap();
    let l = img.info.layout;
    assert_eq!((l.width, l.height, l.channels, l.bit_depth), (64, 36, ChannelLayout::Rgb, 10));
    let Planes::Planar(p) = l.planes else { unreachable!() };
    assert_eq!((p.color, p.range, p.chroma_shift), (PlanarColor::Yuv(YuvMatrix::Bt709), Range::Limited, (1, 0)));
    assert_eq!(img.info.transfer, Transfer::Video);
    assert_eq!(img.info.timecode.map(|t| t.to_string()), Some("01:00:00:01".into()));
    assert_eq!(img.info.frame_rate, Some(25.0));
}

#[test]
fn prores_4444_keeps_alpha_and_12_bits() {
    let mut d = MovieDecoder::open(fixture("prores_4444.mov"), None, 1).unwrap();
    let img = d.decode(2, &|| false).unwrap();
    assert_eq!((img.info.layout.channels, img.info.layout.bit_depth), (ChannelLayout::Rgba, 12));
    assert_eq!(tight_planes(&img), reference("prores_4444.mov", 2, "yuva444p12le"));
}

#[test]
fn dnxhr_in_mxf_by_index() {
    let mut d = MovieDecoder::open(fixture("dnxhr_hq.mxf"), None, 1).unwrap();
    assert_eq!(d.frame_count(), 5);
    for n in [4, 1] {
        assert_eq!(tight_planes(&d.decode(n, &|| false).unwrap()), reference("dnxhr_hq.mxf", n, "yuv422p"), "frame {n}");
    }
    assert!(matches!(d.decode(5, &|| false), Err(MovieError::NoFrame(5))));
}

#[test]
fn cancel_stops_decoding() {
    let mut d = MovieDecoder::open(fixture("prores_hq.mov"), None, 1).unwrap();
    assert!(matches!(d.decode(3, &|| true), Err(MovieError::Cancelled)));
    assert!(d.decode(3, &|| false).is_ok(), "usable after a cancel");
}

/// All frames as the FFmpeg CLI decodes them, split into frames of `frame_bytes`.
fn all_frames(file: &str, pix_fmt: &str, frame_bytes: usize) -> Vec<Vec<u8>> {
    let out = Command::new(ffmpeg_exe())
        .args(["-v", "error", "-i"])
        .arg(fixture(file))
        .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-"])
        .output()
        .expect("run ffmpeg.exe");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout.chunks_exact(frame_bytes).map(<[u8]>::to_vec).collect()
}

/// Long-GOP: frames by random access, and every frame a run delivers, equal FFmpeg's.
fn check_long_gop(file: &str, pix_fmt: &str, bytes_per_sample: usize) {
    check_long_gop_on(file, pix_fmt, bytes_per_sample, false, 0);
}

/// [`check_long_gop`], decoding on the GPU (`hw`) or in software; samples may differ from the
/// reference by `tolerance`.
fn check_long_gop_on(file: &str, pix_fmt: &str, bytes_per_sample: usize, hw: bool, tolerance: u16) {
    let (w, h) = (256usize, 144usize);
    let frame_bytes = (w * h + 2 * (w / 2) * (h / 2)) * bytes_per_sample;
    let reference = all_frames(file, pix_fmt, frame_bytes);
    assert_eq!(reference.len(), 60, "{file}");
    let mut d = MovieDecoder::open_with(fixture(file), None, 4, on(hw)).unwrap();
    let meta = d.meta().clone();
    assert!(meta.long_gop, "{file}");
    assert_eq!(d.frame_count(), 60, "{file}");
    // Random access, including mid-GOP frames, the last frame, and going backwards.
    for n in [37, 5, 0, 59, 13, 12, 14, 30, 29] {
        let img = d.decode(n, &|| false).unwrap_or_else(|e| panic!("{file} frame {n}: {e}"));
        same(&tight_planes(&img), &reference[n], bytes_per_sample, tolerance, &format!("{file} frame {n}"));
    }
    // A quick reopen (no stream analysis, shared meta) decodes the same frames.
    let mut quick = MovieDecoder::open_with(fixture(file), Some(meta.clone()), 2, on(hw)).unwrap();
    for n in [37, 3] {
        same(&tight_planes(&quick.decode(n, &|| false).unwrap()), &reference[n], bytes_per_sample, tolerance, &format!("{file} frame {n} after a quick reopen"));
    }
    // A run delivers its frames in order, each one right.
    for n in [20, 45] {
        let run = meta.run_of(n);
        assert!(run.0 <= n && n <= run.1, "{file}: run {run:?} for {n}");
        let mut got = Vec::new();
        d.decode_run(run, &|| false, &mut |i, img| {
            same(&tight_planes(&img), &reference[i], bytes_per_sample, tolerance, &format!("{file} frame {i} in run {run:?}"));
            got.push(i);
        })
        .unwrap();
        assert!(got.windows(2).all(|w| w[1] > w[0]), "{file}: {got:?}");
        assert!((run.0..=run.1).all(|i| got.contains(&i)), "{file}: run {run:?} delivered {got:?}");
    }
}

#[test]
fn h264_with_b_frames_in_mp4() {
    check_long_gop("h264_gop12_bf2.mp4", "yuv420p", 1);
    let m = MovieDecoder::open(fixture("h264_gop12_bf2.mp4"), None, 1).unwrap().meta().clone();
    assert_eq!(m.keyframes, (0..60).step_by(12).collect::<Vec<_>>(), "keyframes from the MP4 index");
    assert_eq!(m.run_of(13), (12, 23));
}

#[test]
fn hevc_10_bit_in_mkv() {
    check_long_gop("hevc10_gop16.mkv", "yuv420p10le", 2);
    // The cues at the end of the file are read at the open, not only with the first seek.
    let m = MovieDecoder::open(fixture("hevc10_gop16.mkv"), None, 1).unwrap().meta().clone();
    assert_eq!(m.keyframes, [0, 16, 32, 48], "keyframes from the cues");
    assert_eq!(m.run_of(40), (32, 47));
}

#[test]
fn intra_codec_in_mkv_has_all_its_frames() {
    let mkv = std::env::temp_dir().join(format!("lantern-prores-{}.mkv", std::process::id()));
    let made = Command::new(ffmpeg_exe()).args(["-v", "error", "-y", "-i"]).arg(fixture("prores_hq.mov")).args(["-map", "0:v", "-c", "copy"]).arg(&mkv).status().expect("run ffmpeg.exe");
    assert!(made.success());
    let mut d = MovieDecoder::open(&mkv, None, 1).unwrap();
    let mut quick = MovieDecoder::open(&mkv, Some(d.meta().clone()), 1).unwrap();
    assert_eq!(d.frame_count(), 5);
    for n in [3, 0, 4, 1, 2] {
        let expected = reference("prores_hq.mov", n, "yuv422p10le");
        assert_eq!(tight_planes(&d.decode(n, &|| false).unwrap()), expected, "frame {n}");
        assert_eq!(tight_planes(&quick.decode(n, &|| false).unwrap()), expected, "frame {n} after a quick reopen");
    }
    drop((d, quick));
    let _ = std::fs::remove_file(&mkv);
}

#[test]
fn mpeg2_in_transport_stream_without_index() {
    check_long_gop("mpeg2_gop15.ts", "yuv420p", 1);
}

#[test]
fn intra_quick_reopen() {
    let meta = MovieDecoder::open(fixture("dnxhr_hq.mxf"), None, 1).unwrap().meta().clone();
    let mut d = MovieDecoder::open(fixture("dnxhr_hq.mxf"), Some(meta), 1).unwrap();
    assert_eq!(tight_planes(&d.decode(3, &|| false).unwrap()), reference("dnxhr_hq.mxf", 3, "yuv422p"));
}

/// Hardware decoding needs a D3D11 video device; without one these tests only say so.
fn gpu() -> bool {
    match lantern_movie::hw_unavailable() {
        None => true,
        Some(why) => {
            eprintln!("skipped: {why}");
            false
        }
    }
}

/// GPU decoding is exact (the codecs define every output bit), so frames copied back from the
/// GPU (NV12 / P010) equal the CLI's software frames in that format.
#[test]
fn gpu_frames_match_software() {
    if !gpu() {
        return;
    }
    check_long_gop_on("h264_gop12_bf2.mp4", "nv12", 1, true, 0);
    check_long_gop_on("hevc10_gop16.mkv", "p010le", 2, true, 0);
    // MPEG-2 leaves the inverse DCT's rounding to the decoder: the GPU differs by a level or two.
    check_long_gop_on("mpeg2_gop15.ts", "nv12", 1, true, 3);
}

#[test]
fn gpu_decodes_long_gop_and_leaves_intra_on_the_cpu() {
    if !gpu() {
        return;
    }
    let mut d = MovieDecoder::open_with(fixture("h264_gop12_bf2.mp4"), None, 4, Hw::On).unwrap();
    assert_eq!(d.on_gpu(), None, "nothing decoded yet");
    let img = d.decode(5, &|| false).unwrap();
    assert_eq!(d.on_gpu(), Some(true));
    let Planes::Planar(p) = img.info.layout.planes else { panic!("not planar") };
    assert!(p.chroma_interleaved, "NV12");
    assert_eq!((p.color, p.range), (PlanarColor::Yuv(YuvMatrix::Bt601), Range::Limited), "colour tags survive the copy back");

    let mut d = MovieDecoder::open_with(fixture("prores_hq.mov"), None, 2, Hw::On).unwrap();
    d.decode(1, &|| false).unwrap();
    assert_eq!(d.on_gpu(), Some(false), "ProRes has no GPU decoder");

    let mut d = MovieDecoder::open(fixture("h264_gop12_bf2.mp4"), None, 4).unwrap();
    d.decode(5, &|| false).unwrap();
    assert_eq!(d.on_gpu(), Some(false), "hardware off");
}

/// Planes `a` equal `b`, sample by sample within `tolerance`; reports the largest difference
/// instead of dumping the planes.
fn same(a: &[u8], b: &[u8], bytes_per_sample: usize, tolerance: u16, what: &str) {
    assert_eq!(a.len(), b.len(), "{what}: size");
    let sample = |s: &[u8]| if bytes_per_sample == 2 { u16::from_le_bytes([s[0], s[1]]) } else { s[0] as u16 };
    let (mut worst, mut differ) = (0u16, 0usize);
    for (x, y) in a.chunks_exact(bytes_per_sample).zip(b.chunks_exact(bytes_per_sample)) {
        let d = sample(x).abs_diff(sample(y));
        worst = worst.max(d);
        differ += (d > 0) as usize;
    }

    assert!(worst <= tolerance, "{what}: {differ} of {} samples differ, by up to {worst} (allowed {tolerance})", a.len() / bytes_per_sample);
}

fn on(gpu: bool) -> Hw {
    if gpu { Hw::On } else { Hw::Off }
}

/// A movie read through a byte source (FFmpeg's custom I/O, as for files inside ISO images)
/// decodes to the same frames as the file, and a clip pins frame numbering and count.
#[test]
fn byte_source_decodes_like_the_file() {
    use std::sync::Arc;
    use lantern_movie::{Clip, Input};
    let path = fixture("mpeg2_gop15.ts");
    let bytes = lantern_core::MemBytes { data: Arc::new(std::fs::read(&path).unwrap()), name: "mem".into() };
    let mut file = MovieDecoder::open(&path, None, 1).unwrap();
    let mut mem = MovieDecoder::open(Input::bytes(Arc::new(bytes)), None, 1).unwrap();
    assert_eq!(file.frame_count(), mem.frame_count());
    for n in [0, 7, 20, 3] {
        let a = file.decode(n, &|| false).unwrap();
        let b = mem.decode(n, &|| false).unwrap();
        assert_eq!(a.data(), b.data(), "frame {n}");
    }
    // Frame 0 of a clip starting at frame 5 is the file's frame 5.
    let m = file.meta().clone();
    let tpf = 90_000.0 / m.fps.unwrap();
    let clip = Clip { start_pts: Some(m.start_pts + (5.0 * tpf) as i64), frames: Some(10) };
    let mut c = MovieDecoder::open(Input::file(&path).with_clip(clip), None, 1).unwrap();
    assert_eq!(c.frame_count(), 10);
    assert_eq!(c.decode(0, &|| false).unwrap().data(), file.decode(5, &|| false).unwrap().data());
}

#[test]
fn uncompressed_uyvy_is_read_as_planar_422() {
    let mut d = MovieDecoder::open(fixture("uyvy422.mov"), None, 1).unwrap();
    let img = d.decode(2, &|| false).unwrap();
    let l = img.info.layout;
    let Planes::Planar(p) = l.planes else { panic!("not planar") };
    assert_eq!((l.channels, l.bit_depth, p.chroma_shift, p.range), (ChannelLayout::Rgb, 8, (1, 0), Range::Limited));
    assert!(matches!(p.color, PlanarColor::Yuv(_)));
    assert_eq!(tight_planes(&img), reference("uyvy422.mov", 2, "yuv422p"));
}

#[test]
fn packed_rgb_is_converted_to_16_bit_planar() {
    // QuickTime Animation decodes to packed rgb24: converted by swscale.
    let mut d = MovieDecoder::open(fixture("qtrle_rgb24.mov"), None, 1).unwrap();
    let img = d.decode(1, &|| false).unwrap();
    let l = img.info.layout;
    let Planes::Planar(p) = l.planes else { panic!("not planar") };
    assert_eq!((l.channels, l.bit_depth, p.color, p.range), (ChannelLayout::Rgb, 16, PlanarColor::Gbr, Range::Full));
    assert_eq!(tight_planes(&img), reference("qtrle_rgb24.mov", 1, "gbrp16le"));
}

#[test]
fn grey_is_read_directly() {
    let mut d = MovieDecoder::open(fixture("ffv1_gray10.mkv"), None, 1).unwrap();
    let img = d.decode(3, &|| false).unwrap();
    let l = img.info.layout;
    let Planes::Planar(p) = l.planes else { panic!("not planar") };
    assert_eq!((l.channels, l.bit_depth, p.range), (ChannelLayout::Luma, 10, Range::Full));
    assert_eq!(tight_planes(&img), reference("ffv1_gray10.mkv", 3, "gray10le"));
}
