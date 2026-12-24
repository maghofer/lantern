//! A disc title (DVD program chain, Blu-ray playlist) as a frame source: its segments are movies
//! of their own (each with its own timestamps), their frames numbered on from one to the next.
//!
//! Each segment decodes through its own [`MovieSource`] (decoder pool, GPU decoding). Only the
//! segment being read and the next one keep idle decoders, so a title of many segments holds no
//! more decoders than a movie does.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use lantern_cache::{FrameSource, LoadError, Loader};
use lantern_core::RawImage;
use lantern_disc::Title;
use lantern_movie::{Clip, Input};
use parking_lot::Mutex;

use crate::movie::MovieSource;
use crate::{ScanInfo, Session, SsdFrames};

struct Seg {
    first: i64,
    frames: i64,
    input: Input,
    movie: MovieSource,
}

pub(crate) struct TitleSource {
    segs: Vec<Seg>,
    /// The segment read last.
    current: AtomicUsize,
}

impl TitleSource {
    fn new(title: &Title) -> TitleSource {
        let mut at = 0i64;
        let segs = title
            .segments
            .iter()
            .map(|s| {
                let input = match &s.file {
                    Some(f) => Input::file(f),
                    None => Input::bytes(s.source.clone()),
                };
                let input = input.with_clip(Clip { start_pts: s.start_pts, frames: Some(s.frames) });
                let seg = Seg { first: at, frames: s.frames as i64, movie: MovieSource::new(input.clone()), input };
                at += s.frames as i64;
                seg
            })
            .collect();
        TitleSource { segs, current: AtomicUsize::new(0) }
    }

    /// The segment holding `frame`.
    fn find(&self, frame: i64) -> Option<usize> {
        if frame < 0 {
            return None;
        }
        let i = self.segs.partition_point(|s| s.first <= frame).checked_sub(1)?;
        (frame < self.segs[i].first + self.segs[i].frames).then_some(i)
    }

    /// Segment `i` is being read: idle decoders elsewhere (but the next segment's) are closed.
    fn touch(&self, i: usize) {
        if self.current.swap(i, Ordering::Relaxed) == i {
            return;
        }
        for (j, s) in self.segs.iter().enumerate() {
            if j != i && j != i + 1 {
                s.movie.close_idle();
            }
        }
    }

    pub(crate) fn decoder_status(&self) -> String {
        let i = self.current.load(Ordering::Relaxed).min(self.segs.len().saturating_sub(1));
        let n = self.segs.len();
        let what = if n > 1 { format!("segment {} of {n}: ", i + 1) } else { String::new() };
        format!("{what}{}", self.segs[i].movie.decoder_status())
    }
}

impl FrameSource for TitleSource {
    fn load(&self, frame: i64, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
        let i = self.find(frame).ok_or(LoadError::Missing)?;
        self.touch(i);
        let s = &self.segs[i];
        s.movie.load(frame - s.first, cancelled)
    }

    fn run_of(&self, frame: i64) -> Option<(i64, i64)> {
        let i = self.find(frame)?;
        let s = &self.segs[i];
        let (a, b) = s.movie.run_of(frame - s.first)?;
        Some((a + s.first, b.min(s.frames - 1) + s.first))
    }

    fn load_run(&self, frame: i64, run: (i64, i64), cancelled: &dyn Fn() -> bool, deliver: &mut dyn FnMut(i64, Arc<RawImage>)) -> Result<(), LoadError> {
        let i = self.find(frame).ok_or(LoadError::Missing)?;
        self.touch(i);
        let s = &self.segs[i];
        let local = (run.0 - s.first, run.1.min(s.first + s.frames - 1) - s.first);
        // A decoder may hand over frames past the segment's end (they belong to no frame here).
        s.movie.load_run(frame - s.first, local, cancelled, &mut |f, img| {
            if f < s.frames {
                deliver(f + s.first, img);
            }
        })
    }
}

impl Session {
    /// A disc title: frames count from 0 over all its segments; the extent is known at once
    /// (from the disc's tables). Returns immediately; a background thread opens the first
    /// segment to learn its sound streams. `origin` is the disc's folder or image.
    pub fn open_title(title: &Title, disc_name: &str, origin: &Path, loader: &Arc<Loader>) -> Session {
        let opened_at = Instant::now();
        crate::movie::warm_up();
        let source = Arc::new(TitleSource::new(title));
        let frames = title.frames().max(1) as i64;
        loader.set_source(source.clone(), 0);
        loader.set_extent(0, frames - 1);
        let scan = Arc::new(Mutex::new(ScanInfo { count: frames as usize, first: 0, last: frames - 1, ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (s, c, src) = (scan.clone(), cancel.clone(), source.clone());
        let (fps, labels) = (title.fps, title.audio.clone());
        // Sound kept in files of its own (DCP reels): (file, first frame, file time there).
        let mut first = 0;
        let mut sound = Vec::new();
        for s in &title.segments {
            if let Some(snd) = &s.sound {
                sound.push((Input::file(&snd.file), first, snd.t0));
            }
            first += s.frames;
        }
        std::thread::Builder::new()
            .name("lantern-title-open".into())
            .spawn(move || {
                let first = &src.segs[0];
                let opened = first.movie.open_decoder(false);
                if c.load(Ordering::Relaxed) {
                    return;
                }
                let mut info = s.lock();
                match opened {
                    Ok(d) => {
                        let meta = d.meta().clone();
                        first.movie.give_back(d);
                        let segs: Vec<(Input, usize, f64)> = src
                            .segs
                            .iter()
                            .map(|g| {
                                // The file time of the segment's first frame: from the disc's tables, else
                                // from the stream (first segment).
                                let t0 = match g.input.clip.and_then(|c| c.start_pts) {
                                    Some(p) => p as f64 / 90_000.0,
                                    None => meta.start_time,
                                };
                                (g.input.clone(), g.first as usize, t0)
                            })
                            .collect();
                        let fps = meta.fps.unwrap_or(fps);
                        let mut tracks = crate::audio::title_tracks(&meta, &segs, fps, &labels);
                        if !sound.is_empty() {
                            // Reading the sound file's header: not while holding the lock.
                            drop(info);
                            let t = crate::audio::separate_track(&sound, fps);
                            info = s.lock();
                            match t {
                                Ok(t) => tracks.insert(0, t),
                                Err(e) => info.error = Some(e),
                            }
                        }
                        info.audio = Arc::new(tracks);
                    }
                    Err(e) => info.error = Some(e.to_string()),
                }
                info.done = true;
                info.elapsed = opened_at.elapsed();
            })
            .expect("spawn title open thread");
        Session {
            path: origin.join(&title.name),
            pattern: None,
            start_frame: 0,
            opened_at,
            scan,
            cancel,
            disk: None,
            on_ssd: Arc::new(SsdFrames::default()),
            local_copy: Mutex::new(None),
            movie: None,
            title: Some(source),
            // A DCP's folder and playlist are usually named alike.
            name: Some(if title.name == disc_name { title.name.clone() } else { format!("{disc_name} — {}", title.name) }),
            watch: Default::default(),
            start_watch: None,
            sound: None,
        }
    }
}
