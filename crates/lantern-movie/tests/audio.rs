//! Audio decoding: sample counts, resampling, channel mapping, sample-accurate seeks and the BWF
//! time reference.

use std::path::PathBuf;

use lantern_movie::AudioDecoder;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Every sample from the current position to the end.
fn read_all(d: &mut AudioDecoder) -> Vec<f32> {
    let mut out = Vec::new();
    while d.read(&mut out).unwrap() {}
    out
}

/// Channel `c` of interleaved `samples`.
fn channel(samples: &[f32], channels: usize, c: usize) -> Vec<f32> {
    samples.iter().skip(c).step_by(channels).copied().collect()
}

/// Frequency from rising zero crossings.
fn frequency(x: &[f32], rate: f64) -> f64 {
    let ups: Vec<usize> = (1..x.len()).filter(|&i| x[i - 1] < 0.0 && x[i] >= 0.0).collect();
    (ups.len() - 1) as f64 * rate / (ups[ups.len() - 1] - ups[0]) as f64
}

#[test]
fn bwf_stereo_keeps_channels_and_time_reference() {
    let mut d = AudioDecoder::open(fixture("bwf_48k_stereo.wav"), 0, 48_000, 2).unwrap();
    assert_eq!((d.info().sample_rate, d.info().channels), (48_000, 2));
    assert_eq!(d.time_reference(), Some(36_000.0), "10:00:00:00 as seconds since midnight");
    assert_eq!(d.start(), 0.0);
    let all = read_all(&mut d);
    assert_eq!(all.len(), 48_000 * 2);
    let (l, r) = (channel(&all, 2, 0), channel(&all, 2, 1));
    assert!((frequency(&l, 48_000.0) - 440.0).abs() < 1.0);
    assert!((frequency(&r, 48_000.0) - 880.0).abs() < 1.0);
}

#[test]
fn seeks_are_sample_accurate_and_pad_with_silence_before_the_start() {
    let mut d = AudioDecoder::open(fixture("bwf_48k_stereo.wav"), 0, 48_000, 2).unwrap();
    let all = read_all(&mut d);
    for t in [0.5, 0.25, 0.9, 0.0] {
        d.seek(t).unwrap();
        let got = read_all(&mut d);
        let at = (t * 48_000.0) as usize * 2;
        assert_eq!(got, all[at..], "seek to {t} s");
    }
    // Before the stream: 0.1 s of silence, then the stream from its start.
    d.seek(-0.1).unwrap();
    let got = read_all(&mut d);
    assert_eq!(got.len(), all.len() + 4800 * 2);
    assert!(got[..4800 * 2].iter().all(|&s| s == 0.0));
    assert_eq!(got[4800 * 2..], all[..]);
}

#[test]
fn mono_44k1_is_resampled_to_the_device_format() {
    let mut d = AudioDecoder::open(fixture("mono_44k1.wav"), 0, 48_000, 2).unwrap();
    assert_eq!(d.time_reference(), None);
    let all = read_all(&mut d);
    let frames = all.len() / 2;
    assert!(frames.abs_diff(24_000) < 64, "0.5 s at 48 kHz: {frames} frames");
    let (l, r) = (channel(&all, 2, 0), channel(&all, 2, 1));
    assert_eq!(l, r, "mono goes to both channels");
    assert!((frequency(&l[2000..], 48_000.0) - 1000.0).abs() < 2.0);
}

#[test]
fn movie_audio_stream() {
    // prores_hq.mov: 0.2 s of a 1 kHz sine, 24-bit PCM, next to the video.
    let mut d = AudioDecoder::open(fixture("prores_hq.mov"), 0, 48_000, 2).unwrap();
    assert_eq!(d.info().codec, "pcm_s24le");
    let all = read_all(&mut d);
    assert!((all.len() / 2).abs_diff(9600) < 64, "{}", all.len() / 2);
    assert!((frequency(&channel(&all, 2, 0), 48_000.0) - 1000.0).abs() < 5.0);
    // A movie without audio says so.
    assert!(AudioDecoder::open(fixture("h264_gop12_bf2.mp4"), 0, 48_000, 2).is_err());
}
