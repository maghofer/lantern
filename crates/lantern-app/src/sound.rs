//! Sound for the open session: which track plays (a movie's own stream or a WAV attached to a
//! sequence), its offset, volume and mute, and the audio clock that playback follows.
//!
//! Playing forward with a track, the frame on screen comes from the clock: the frame whose sound
//! is being heard. When a frame is late, sound pauses with the picture (every-frame modes); in
//! drop-frame mode sound plays on and pictures skip. Stepping plays the new frame's sound once
//! (finding a sync pop frame by frame); reverse play is silent.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};

use lantern_audio::Player;
use lantern_core::Timecode;
use lantern_media::Session;
use lantern_media::audio::{AudioSync, AudioTrack};

/// Volume steps for the keys.
const VOLUME_STEP: f32 = 0.05;

/// B's sound (compare mode): B's movie tracks, in B's frame numbers, and how to reach them from
/// A's: B frame = A frame + `shift`. While one of them plays, the clock runs at B's `fps`.
#[derive(Clone, Debug, PartialEq)]
pub struct BAudio {
    pub tracks: Vec<AudioTrack>,
    pub shift: i64,
    pub fps: f64,
}

pub struct Sound {
    player: Player,
    /// A's tracks (the movie's streams, or an attached file).
    tracks: Vec<AudioTrack>,
    /// B's tracks, listed after A's (selection indices run over both).
    b: Option<BAudio>,
    selected: Option<usize>,
    /// The movie's tracks were taken from the session (they come once the movie is open).
    from_session: bool,
    /// A sound file being attached (read on a background thread).
    attaching: Option<Receiver<Result<AudioTrack, String>>>,
    /// Sound moved this many frames later (negative: earlier). Not remembered between sessions.
    pub offset: f64,
    /// Playback started the sound (it may still be filling its buffer).
    started: bool,
    /// To repaint when an attached file has been read.
    ctx: Option<egui::Context>,
}

impl Sound {
    pub fn new(volume: f32) -> Sound {
        let player = Player::new();
        player.set_volume(volume);
        Sound { player, tracks: Vec::new(), b: None, selected: None, from_session: false, attaching: None, offset: 0.0, started: false, ctx: None }
    }

    /// A new session: no sound until its tracks are known (or a file is attached).
    pub fn reset(&mut self) {
        self.player.set_source(None);
        self.tracks.clear();
        self.selected = None;
        self.from_session = false;
        self.attaching = None;
        self.offset = 0.0;
        self.started = false;
    }

    /// Pick up a movie's tracks once known, and an attached file once read. Returns a message
    /// for the top bar if attaching failed.
    pub fn poll(&mut self, session: Option<&Session>, ctx: &egui::Context) -> Option<String> {
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        if !self.from_session
            && let Some(s) = session
        {
            let scan = s.scan_info();
            if scan.done {
                self.from_session = true;
                if !scan.audio.is_empty() {
                    self.tracks = scan.audio.as_ref().clone();
                    self.select(0);
                }
            }
        }
        let r = self.attaching.as_ref()?.try_recv().ok()?;
        self.attaching = None;
        match r {
            Ok(track) => {
                self.tracks = vec![track];
                self.select(0);
                None
            }
            Err(e) => Some(format!("Audio: {e}")),
        }
    }

    /// Attach `path` to the sequence whose first frame is `first_frame` (timecode `first_tc`).
    pub fn attach(&mut self, path: PathBuf, first_frame: i64, first_tc: Option<Timecode>, fps: f64) {
        let (tx, rx) = channel();
        let ctx = self.ctx.clone();
        self.attaching = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(lantern_media::audio::sidecar(&path, first_frame, first_tc, fps));
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    /// All tracks to choose from: A's, then B's (labelled "B: …", in A's frame numbers).
    pub fn tracks(&self) -> Vec<AudioTrack> {
        (0..self.tracks.len() + self.b.as_ref().map_or(0, |b| b.tracks.len())).filter_map(|i| self.track_at(i)).collect()
    }

    /// Track `i` of [`tracks`](Self::tracks): B's are moved into A's frame numbers (a B frame
    /// `b` is A frame `b - shift`) and labelled.
    fn track_at(&self, i: usize) -> Option<AudioTrack> {
        if let Some(t) = self.tracks.get(i) {
            return Some(t.clone());
        }
        let b = self.b.as_ref()?;
        let t = b.tracks.get(i - self.tracks.len())?;
        Some(AudioTrack { frame0: t.frame0 - b.shift, label: format!("B: {}", t.label), ..t.clone() })
    }

    fn is_b(&self, i: usize) -> bool {
        i >= self.tracks.len()
    }

    /// B's sound now (compare mode): its tracks, shift and frame rate; `None` when B is closed or
    /// has no sound. A B track that is playing restarts in place when the shift changes, and stops
    /// when B goes.
    pub fn set_b(&mut self, b: Option<BAudio>) {
        if self.b == b {
            return;
        }
        let playing_b = self.selected.is_some_and(|i| self.is_b(i));
        let same_tracks = self.b.as_ref().zip(b.as_ref()).is_some_and(|(old, new)| old.tracks == new.tracks);
        self.b = b;
        if playing_b && !same_tracks {
            self.select_track(None);
        } else if playing_b {
            // Moved against A (sync found, offset): the sound starts again from the frame on screen.
            let i = self.selected.expect("playing");
            self.stop();
            self.select(i);
        }
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// The rate the sound clock counts frames at: B's while one of B's tracks plays (so A's
    /// pictures follow B's sound frame for frame), else `fps` (A's).
    pub fn clock_fps(&self, fps: f64) -> f64 {
        match (self.selected, &self.b) {
            (Some(i), Some(b)) if self.is_b(i) => b.fps,
            _ => fps,
        }
    }

    /// Play track `i` (`None`: no sound).
    pub fn select_track(&mut self, i: Option<usize>) {
        match i {
            Some(i) => self.select(i),
            None => {
                self.selected = None;
                self.player.set_source(None);
            }
        }
        self.started = false;
    }

    fn select(&mut self, i: usize) {
        if let Some(t) = self.track_at(i) {
            self.selected = Some(i);
            self.player.set_source(Some(t.opener()));
            self.started = false;
        }
    }

    pub fn track(&self) -> Option<AudioTrack> {
        self.track_at(self.selected?)
    }

    /// Is there sound to follow (a track, its decoder open, an output device)?
    pub fn ready(&self) -> bool {
        self.selected.is_some() && self.player.has_source()
    }

    pub fn started(&self) -> bool {
        self.started
    }

    /// Sound from `frame` on.
    pub fn start(&mut self, frame: i64, fps: f64) {
        if let Some(t) = self.track() {
            self.player.play_from(t.time_of(frame as f64, self.clock_fps(fps), self.offset));
            self.started = true;
        }
    }

    /// The sound of `frame` alone, once (stepping). Silent without a track.
    pub fn step(&mut self, frame: i64, fps: f64) {
        self.stop();
        if let Some(t) = self.track() {
            let rate = self.clock_fps(fps);
            self.player.play_span(t.time_of(frame as f64, rate, self.offset), 1.0 / rate);
        }
    }

    pub fn stop(&mut self) {
        if self.started {
            self.player.stop();
            self.started = false;
        }
    }

    pub fn pause(&self) {
        self.player.pause();
    }

    pub fn resume(&self) {
        self.player.resume();
    }

    pub fn paused(&self) -> bool {
        self.player.is_paused()
    }

    /// The (fractional) frame being heard now; `None` until the sound has started.
    pub fn frame_now(&self, fps: f64) -> Option<f64> {
        let t = self.track()?;
        Some(t.frame_at(self.player.position()?, self.clock_fps(fps), self.offset))
    }

    pub fn volume(&self) -> f32 {
        self.player.volume()
    }

    pub fn set_volume(&self, v: f32) {
        self.player.set_volume(v);
    }

    /// Volume up (`steps` > 0) or down; unmutes.
    pub fn step_volume(&self, steps: f32) {
        self.player.set_muted(false);
        self.player.set_volume(self.volume() + steps * VOLUME_STEP);
    }

    pub fn muted(&self) -> bool {
        self.player.muted()
    }

    pub fn set_muted(&self, m: bool) {
        self.player.set_muted(m);
    }

    /// Why there is no sound, if something failed.
    pub fn error(&self) -> Option<String> {
        self.player.error()
    }

    /// Short state for the top bar, e.g. "♪ 48 kHz stereo +2 fr" (empty: no tracks).
    pub fn summary(&self) -> String {
        let Some(t) = self.track() else {
            return if self.attaching.is_some() { "Audio: reading…".into() } else { "Audio".into() };
        };
        let sync = match t.sync {
            AudioSync::Movie => "",
            AudioSync::Timecode => " · TC",
            AudioSync::FirstFrame => " · 1st frame",
        };
        let offset = if self.offset != 0.0 { format!(" {:+} fr", self.offset) } else { String::new() };
        let mute = if self.muted() { " (muted)" } else { "" };
        format!("Audio{sync}{offset}{mute}")
    }
}
