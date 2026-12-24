//! A sound file opened on its own (WAV, BWF, FLAC, MP3, AAC, ...): no pictures, but frames all the
//! same, so the timeline, playback, in and out points, markers and timecode work as for a movie.
//! The frames are tiny blank images carrying the timecode and the file's metadata; the viewer
//! draws the waveform instead (see [`crate::waveform`]).
//!
//! Frames run at the rate set with [`set_fps`] (a WAV has none of its own). A BWF time
//! reference gives the timecode; frame 0 is the file's first sample.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use lantern_cache::{FrameSource, LoadError};
use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, RawImage, Timecode, Transfer};
use lantern_movie::AudioDecoder;

/// Frames per second for sound files opened on their own (bits of an `f64`).
static FPS: AtomicU64 = AtomicU64::new(0x4039_0000_0000_0000); // 25.0

/// The frame rate sound files opened from now on are shown at (default 25).
pub fn set_fps(fps: f64) {
    if fps.is_finite() && fps > 0.0 {
        FPS.store(fps.to_bits(), Ordering::Relaxed);
    }
}

pub fn fps() -> f64 {
    f64::from_bits(FPS.load(Ordering::Relaxed))
}

/// What is known once the file's header is read.
#[derive(Clone, Debug)]
pub struct SoundInfo {
    pub fps: f64,
    /// Frames the sound lasts (at least 1).
    pub frames: i64,
    /// Timecode of frame 0 (from a BWF time reference).
    pub timecode: Option<Timecode>,
    pub metadata: Metadata,
    pub tracks: Vec<crate::audio::AudioTrack>,
}

pub(crate) struct SoundFrames {
    path: std::path::PathBuf,
    fps: f64,
    info: OnceLock<Result<SoundInfo, String>>,
}

impl SoundFrames {
    pub(crate) fn new(path: &Path) -> SoundFrames {
        SoundFrames { path: path.to_path_buf(), fps: fps(), info: OnceLock::new() }
    }

    /// Reads the header the first time (blocks on I/O; other callers wait for it).
    pub(crate) fn info(&self) -> &Result<SoundInfo, String> {
        self.info.get_or_init(|| read_info(&self.path, self.fps))
    }
}

fn read_info(path: &Path, fps: f64) -> Result<SoundInfo, String> {
    let info = lantern_movie::probe_media(path).map_err(|e| e.to_string())?;
    if info.audio.is_empty() {
        return Err("no sound in this file".into());
    }
    // The first stream's start and BWF time reference.
    let d = AudioDecoder::open(path, 0, 48_000, 2).map_err(|e| e.to_string())?;
    let duration = info.duration.or(d.duration()).unwrap_or(0.0);
    let frames = ((duration * fps).ceil() as i64).max(1);
    let timecode = d.time_reference().map(|t| Timecode::from_frames((t * fps).round() as i64, fps, false));
    let mut md = info.metadata.clone();
    let g = "Sound";
    md.push(g, "Shown at", format!("{fps} fps (frames are {:.2} ms)", 1000.0 / fps));
    md.push(g, "Frames", frames.to_string());
    if let Some(t) = d.time_reference() {
        md.push(g, "BWF time reference", format!("{t:.6} s since midnight ({})", Timecode::from_frames((t * fps).round() as i64, fps, false)));
    }
    for a in &info.audio {
        md.push(g, "Channels", format!("{} ({})", a.channel_names.join(" "), if a.layout.is_empty() { format!("{} ch", a.channels) } else { a.layout.clone() }));
        if a.bits > 0 {
            md.push(g, "Bits", a.bits.to_string());
        }
    }
    let tracks = crate::audio::file_tracks(path, &info, d.start());
    Ok(SoundInfo { fps, frames, timecode, metadata: md, tracks })
}

impl FrameSource for SoundFrames {
    fn load(&self, frame: i64, _cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
        let info = self.info().as_ref().map_err(|e| LoadError::Failed(e.clone()))?;
        if frame < 0 || frame >= info.frames {
            return Err(LoadError::Missing);
        }
        let layout = PixelLayout::interleaved(2, 2, ChannelLayout::Rgb, 8, Packing::Packed, false, 6);
        let image = ImageInfo {
            layout,
            timecode: info.timecode.map(|tc| tc.offset(frame, info.fps)),
            frame_rate: Some(info.fps),
            pixel_aspect: 1.0,
            transfer: Transfer::default(),
            metadata: info.metadata.clone(),
        };
        Ok(Arc::new(RawImage::decoded(image, vec![0; 12])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bwf_file_has_frames_and_timecode() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/bwf_48k_stereo.wav");
        let s = SoundFrames { path: path.clone(), fps: 25.0, info: OnceLock::new() };
        let info = s.info().as_ref().unwrap();
        // The fixture starts at 10:00:00:00.
        assert_eq!(info.timecode, Some(Timecode::new(10, 0, 0, 0)));
        assert!(info.frames >= 1);
        assert_eq!(info.tracks.len(), 1);
        let f = s.load(0, &|| false).unwrap();
        assert_eq!((f.info.frame_rate, f.info.timecode), (Some(25.0), Some(Timecode::new(10, 0, 0, 0))));
        assert!(f.info.metadata.get("Sound", "Frames").is_some());
        let last = s.load(info.frames - 1, &|| false).unwrap();
        assert_eq!(last.info.timecode, Some(Timecode::new(10, 0, 0, 0).offset(info.frames - 1, 25.0)));
        assert!(matches!(s.load(info.frames, &|| false), Err(LoadError::Missing)));
    }
}
