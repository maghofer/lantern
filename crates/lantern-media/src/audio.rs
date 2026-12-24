//! Sound for a session: a movie's own audio streams, or a WAV / BWF file attached to an image
//! sequence. A track maps frame numbers to times in its file, so the player can start at any
//! frame and the playback clock can name the frame being heard.

use std::path::Path;
use std::sync::Arc;

use lantern_audio::{AudioSource, SourceOpener};
use lantern_core::Timecode;
use lantern_movie::{AudioDecoder, Input, MovieMeta};

/// How a track lines up with the pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSync {
    /// A movie's own audio, by timestamp.
    Movie,
    /// A BWF file's time reference against the sequence's timecode.
    Timecode,
    /// The file's first sample at the sequence's first frame.
    FirstFrame,
}

/// A stretch of a track from one file: a whole file, or one segment of a disc title.
#[derive(Clone, Debug)]
pub struct AudioPiece {
    pub input: Input,
    /// Which audio stream of the file (0 = the first).
    pub stream: usize,
    /// Track time (seconds) where this piece starts; it lasts until the next piece's start.
    pub from: f64,
    /// The file's time at `from`.
    pub file_t0: f64,
}

impl PartialEq for AudioPiece {
    fn eq(&self, o: &AudioPiece) -> bool {
        self.input.name() == o.input.name() && self.stream == o.stream && self.from == o.from && self.file_t0 == o.file_t0
    }
}

impl AudioPiece {
    /// A whole file: track time is the file's time.
    pub fn file(input: Input, stream: usize) -> AudioPiece {
        AudioPiece { input, stream, from: 0.0, file_t0: 0.0 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioTrack {
    /// Where the sound is, in track time order (one piece for a file).
    pub pieces: Arc<Vec<AudioPiece>>,
    /// For menus, e.g. "1: pcm_s24le, 48 kHz, stereo (eng)".
    pub label: String,
    /// The track's time (seconds) at frame `frame0`, before any offset (a file's own time).
    pub t0: f64,
    pub frame0: i64,
    pub sync: AudioSync,
}

impl AudioTrack {
    /// The file time for (fractional) `frame` at `fps`, with the sound moved `offset` frames
    /// later (negative: earlier).
    pub fn time_of(&self, frame: f64, fps: f64, offset: f64) -> f64 {
        self.t0 + (frame - self.frame0 as f64 - offset) / fps
    }

    /// The (fractional) frame whose sound is at file time `t`; inverse of [`Self::time_of`].
    pub fn frame_at(&self, t: f64, fps: f64, offset: f64) -> f64 {
        self.frame0 as f64 + offset + (t - self.t0) * fps
    }

    /// Opens a decoder for this track on the player's feeder thread.
    pub fn opener(&self) -> SourceOpener {
        let pieces = self.pieces.clone();
        Box::new(move |rate, channels| {
            if let [p] = pieces.as_slice()
                && p.from == 0.0
                && p.file_t0 == 0.0
            {
                let d = AudioDecoder::open(&p.input, p.stream, rate, channels).map_err(|e| format!("{}: {e}", p.input.name()))?;
                return Ok(Box::new(DecoderSource { d, failed: false }) as Box<dyn AudioSource>);
            }
            if pieces.is_empty() {
                return Err("no sound".into());
            }
            Ok(Box::new(PiecesSource { pieces, rate, channels, at: None, piece: 0, left: None }) as Box<dyn AudioSource>)
        })
    }
}

fn label(i: usize, a: &lantern_movie::AudioInfo) -> String {
    let lang = a.language.as_deref().map_or(String::new(), |l| format!(" ({l})"));
    let layout = if a.layout.is_empty() { format!("{} ch", a.channels) } else { a.layout.clone() };
    format!("{}: {}, {} kHz, {layout}{lang}", i + 1, a.codec, a.sample_rate as f64 / 1000.0)
}

/// A movie's audio streams, frame 0 at the video's first frame.
pub fn movie_tracks(path: &Path, meta: &MovieMeta) -> Vec<AudioTrack> {
    meta.info
        .audio
        .iter()
        .enumerate()
        .map(|(i, a)| AudioTrack { pieces: Arc::new(vec![AudioPiece::file(Input::file(path), i)]), label: label(i, a), t0: meta.start_time, frame0: 0, sync: AudioSync::Movie })
        .collect()
}

/// A sound file's streams (opened on its own): frame 0 at `start`, the first stream's first sample.
pub fn file_tracks(path: &Path, info: &lantern_movie::MovieInfo, start: f64) -> Vec<AudioTrack> {
    let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
    info.audio
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let label = if info.audio.len() == 1 { format!("{name} ({})", label(i, a)) } else { label(i, a) };
            AudioTrack { pieces: Arc::new(vec![AudioPiece::file(Input::file(path), i)]), label, t0: start, frame0: 0, sync: AudioSync::Movie }
        })
        .collect()
}

/// A disc title's audio streams across its segments: `segments` are (input, first frame, file
/// time of that frame); `labels` describe the streams as the disc does (else as FFmpeg does).
pub fn title_tracks(meta: &MovieMeta, segments: &[(Input, usize, f64)], fps: f64, labels: &[String]) -> Vec<AudioTrack> {
    meta.info
        .audio
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let pieces = segments.iter().map(|(input, first, t0)| AudioPiece { input: input.clone(), stream: i, from: *first as f64 / fps, file_t0: *t0 }).collect();
            let label = labels.get(i).map_or_else(|| label(i, a), |l| format!("{}: {l}", i + 1));
            AudioTrack { pieces: Arc::new(pieces), label, t0: 0.0, frame0: 0, sync: AudioSync::Movie }
        })
        .collect()
}

/// A title's sound kept in files of its own, one per segment (DCP reels): `pieces` are (file,
/// first frame, file time of that frame). Reads the first file's header: call off the UI thread.
pub fn separate_track(pieces: &[(Input, usize, f64)], fps: f64) -> Result<AudioTrack, String> {
    let (first, _, _) = pieces.first().ok_or("no sound")?;
    let d = AudioDecoder::open(first, 0, 48_000, 2).map_err(|e| format!("{}: {e}", first.name()))?;
    let label = label(0, d.info());
    let pieces = pieces.iter().map(|(input, f, t0)| AudioPiece { input: input.clone(), stream: 0, from: *f as f64 / fps, file_t0: *t0 }).collect();
    Ok(AudioTrack { pieces: Arc::new(pieces), label, t0: 0.0, frame0: 0, sync: AudioSync::Movie })
}

/// A WAV (or any audio file) for an image sequence starting at `first_frame`, whose timecode is
/// `first_tc` (if the frames carry one). A BWF time reference lines it up by timecode; otherwise
/// its first sample plays with the first frame. Reads the file's header: call off the UI thread.
pub fn sidecar(path: &Path, first_frame: i64, first_tc: Option<Timecode>, fps: f64) -> Result<AudioTrack, String> {
    // The rate and channels only matter for decoding; any will do to read the header.
    let d = AudioDecoder::open(path, 0, 48_000, 2).map_err(|e| format!("{}: {e}", path.display()))?;
    let (t0, sync) = match (d.time_reference(), first_tc) {
        (Some(reference), Some(tc)) if fps > 0.0 => (tc.to_frames(fps) as f64 / fps - reference + d.start(), AudioSync::Timecode),
        _ => (d.start(), AudioSync::FirstFrame),
    };
    let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
    Ok(AudioTrack { pieces: Arc::new(vec![AudioPiece::file(Input::file(path), 0)]), label: format!("{name} ({})", label(0, d.info())), t0, frame0: first_frame, sync })
}

/// Sound files (lowercase extensions): opened on their own, or attached to a sequence. All are
/// decoded by FFmpeg's own (LGPL) decoders.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "bwf", "w64", "rf64", "aif", "aiff", "aifc", "caf", "au", // PCM (and what else these hold)
    "flac", "wv", "ape", "mp3", "mp2", "m4a", "m4b", "aac", "ogg", "oga", "opus", "wma", "mka", // compressed
    "ac3", "eac3", "ec3", "dts", "thd", "mlp", // cinema and disc sound
];

/// Is this a sound file, by extension (any case)? macOS `._` sidecars are not.
pub fn is_audio_path(path: &Path) -> bool {
    !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("._"))
        && path.extension().and_then(|e| e.to_str()).is_some_and(|e| AUDIO_EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

struct DecoderSource {
    d: AudioDecoder,
    failed: bool,
}

impl AudioSource for DecoderSource {
    fn seek(&mut self, seconds: f64) {
        self.failed = self.d.seek(seconds).is_err();
    }

    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        // A decode error ends the sound (silence follows; the clock goes on).
        !self.failed && self.d.read(out).unwrap_or(false)
    }
}

/// Sound from several pieces (a disc title's segments): decodes the piece at the time asked for
/// and moves on to the next one where it ends.
struct PiecesSource {
    pieces: Arc<Vec<AudioPiece>>,
    rate: u32,
    channels: u16,
    /// The open piece's decoder.
    at: Option<AudioDecoder>,
    piece: usize,
    /// Sample frames left in the open piece (`None`: the last piece, no end).
    left: Option<u64>,
}

impl PiecesSource {
    fn open_piece(&mut self, i: usize, t: f64) {
        self.piece = i;
        let p = &self.pieces[i];
        self.at = AudioDecoder::open(&p.input, p.stream, self.rate, self.channels).ok().and_then(|mut d| d.seek(p.file_t0 + (t - p.from).max(0.0)).ok().map(|_| d));
        self.left = self.pieces.get(i + 1).map(|n| ((n.from - t).max(0.0) * self.rate as f64).round() as u64);
    }
}

impl AudioSource for PiecesSource {
    fn seek(&mut self, seconds: f64) {
        let i = self.pieces.iter().rposition(|p| p.from <= seconds).unwrap_or(0);
        self.open_piece(i, seconds);
    }

    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            if self.left == Some(0) {
                if self.piece + 1 >= self.pieces.len() {
                    return false;
                }
                let t = self.pieces[self.piece + 1].from;
                self.open_piece(self.piece + 1, t);
            }
            let Some(d) = self.at.as_mut() else { return false };
            let before = out.len();
            if !d.read(out).unwrap_or(false) {
                // This piece ended early: go on with the next one.
                match self.left {
                    Some(_) => {
                        self.left = Some(0);
                        continue;
                    }
                    None => return false,
                }
            }
            let ch = self.channels.max(1) as usize;
            let got = ((out.len() - before) / ch) as u64;
            if let Some(left) = self.left.as_mut() {
                if got > *left {
                    out.truncate(before + *left as usize * ch);
                    *left = 0;
                } else {
                    *left -= got;
                }
            }
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures").join(name)
    }

    #[test]
    fn frames_and_times_map_both_ways() {
        let t = AudioTrack { pieces: Arc::new(Vec::new()), label: String::new(), t0: 10.0, frame0: 86_400, sync: AudioSync::FirstFrame };
        assert_eq!(t.time_of(86_400.0, 24.0, 0.0), 10.0);
        assert_eq!(t.time_of(86_424.0, 24.0, 0.0), 11.0);
        // Sound 2 frames later: frame 86 426 hears what frame 86 424 heard before.
        assert_eq!(t.time_of(86_426.0, 24.0, 2.0), 11.0);
        assert_eq!(t.frame_at(11.0, 24.0, 2.0), 86_426.0);
    }

    #[test]
    fn bwf_lines_up_by_timecode_and_plain_wav_at_the_first_frame() {
        // The BWF fixture starts at 10:00:00:00. A sequence starting at 10:00:01:00 (24 fps)
        // hears the file from 1 s in.
        let tc = Timecode::new(10, 0, 1, 0);
        let t = sidecar(&fixture("bwf_48k_stereo.wav"), 1000, Some(tc), 24.0).unwrap();
        assert_eq!(t.sync, AudioSync::Timecode);
        assert!((t.time_of(1000.0, 24.0, 0.0) - 1.0).abs() < 1e-9);
        // Without a timecode on the frames: first sample at the first frame.
        let t = sidecar(&fixture("bwf_48k_stereo.wav"), 1000, None, 24.0).unwrap();
        assert_eq!((t.sync, t.time_of(1000.0, 24.0, 0.0)), (AudioSync::FirstFrame, 0.0));
        let t = sidecar(&fixture("mono_44k1.wav"), 5, Some(tc), 24.0).unwrap();
        assert_eq!(t.sync, AudioSync::FirstFrame, "no time reference");
        assert!(t.label.starts_with("mono_44k1.wav (1: pcm_s16le, 44.1 kHz"), "{}", t.label);
        assert!(is_audio_path(Path::new("a.WAV")) && !is_audio_path(Path::new("a.dpx")));
    }
}
