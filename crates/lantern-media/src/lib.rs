//! A media session: one opened sequence (or single image) wired to the shared loader.
//!
//! Opening never blocks. The clicked frame is handed to the loader at once, and the directory
//! scan runs on its own thread, widening the readable range as it finds frames.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use lantern_cache::{FrameSource, LoadError};
use lantern_core::{Gaps, RawImage};
use lantern_io::IoError;
use lantern_diskcache::{Key, Progress};
use lantern_seq::SeqPattern;

pub mod audio;
pub mod compare;
mod live;
mod movie;
pub mod playback;
pub mod sound_file;
mod title;
pub mod waveform;

pub use lantern_movie::{EXTENSIONS as MOVIE_EXTENSIONS, is_movie_path};
pub use lantern_movie::hw_unavailable;
pub use live::{AUTO_IDLE, AUTO_LISTEN, Live, WatchMode, set_watch_mode, watch_mode};
pub use movie::set_hw_decode;
pub use lantern_disc as disc;

/// What to open for `path`: the path itself if it is a file, or the first frame of the main
/// image sequence if it is a folder. Does I/O (a metadata request, and a folder listing for
/// folders), so call it off the UI thread.
pub fn resolve_open_path(path: &Path) -> Result<PathBuf, String> {
    resolve_open_path_watched(path, &Resolving::default(), |_| {})
}

/// A [`resolve_open_path_watched`] in progress, shared with the UI: how far the folder listing
/// is, and a flag to give up.
#[derive(Default)]
pub struct Resolving {
    /// Files listed so far (all of them, not only images).
    pub listed: std::sync::atomic::AtomicUsize,
    /// Images among them.
    pub images: std::sync::atomic::AtomicUsize,
    /// The path was found to be a folder (the metadata request alone can take long on a share).
    pub is_folder: AtomicBool,
    /// Set to stop listing: the result is then an error nobody needs to show.
    pub cancel: AtomicBool,
}

/// [`resolve_open_path`] with progress in `r`, and `first_image` called with the first image
/// file the listing finds (usually a frame of the main sequence: the caller can show it while a
/// big folder on a slow share is still being listed).
pub fn resolve_open_path_watched(path: &Path, r: &Resolving, mut first_image: impl FnMut(PathBuf)) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Ok(path.to_path_buf());
    }
    r.is_folder.store(true, Ordering::Relaxed);
    let mut first = true;
    let listed = lantern_seq::main_sequence_watched(path, lantern_io::is_supported_name, |name, image| {
        r.listed.fetch_add(1, Ordering::Relaxed);
        if image {
            r.images.fetch_add(1, Ordering::Relaxed);
            if std::mem::take(&mut first) {
                first_image(path.join(name));
            }
        }
        !r.cancel.load(Ordering::Relaxed)
    });
    match listed {
        Ok(Some(first)) => Ok(first),
        Ok(None) => Err(format!("no supported images in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Err(format!("opening {} was cancelled", path.display())),
        Err(e) => Err(format!("cannot list {}: {e}", path.display())),
    }
}

/// Do two paths name frames of the same sequence (or the same single file)? No I/O.
pub fn same_sequence(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| match SeqPattern::from_path(p) {
        Some((s, _)) => (s.dir, s.prefix.to_lowercase(), s.suffix.to_lowercase()),
        None => (p.to_path_buf(), String::new(), String::new()),
    };
    key(a) == key(b)
}

/// The frame number in a file name (the last digit run of its stem), if it has one. No I/O.
pub fn frame_of(path: &Path) -> Option<i64> {
    SeqPattern::from_path(path).map(|(_, f)| f)
}

/// Can `path` be opened right away without asking the file system? True for images, movies and
/// sound files with a supported extension (except macOS `._` sidecars); folders and anything else
/// go through [`resolve_open_path`].
pub fn is_image_path(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(lantern_io::is_supported_name) || is_av_path(path)
}

/// Is this a movie or a sound file (opened through FFmpeg, one file per session), by extension?
pub fn is_av_path(path: &Path) -> bool {
    lantern_movie::is_movie_path(path) || audio::is_audio_path(path)
}

/// How long a movie or sound file runs: frames at a rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaLength {
    pub frames: i64,
    pub fps: f64,
    /// Counted from the duration and rate, not read from the container.
    pub estimated: bool,
}

/// The length of a movie (its video stream) or a sound file (at the rate sound files are shown
/// at), from its header through FFmpeg. Blocks on I/O: call it off the UI thread.
pub fn probe_length(path: &Path) -> Result<MediaLength, String> {
    let info = lantern_movie::probe_media(path).map_err(|e| e.to_string())?;
    if let Some(v) = &info.video {
        let fps = v.fps().filter(|f| f.is_finite() && *f > 0.0).ok_or("the movie has no frame rate")?;
        let from_duration = info.duration.map(|d| (d * fps).round() as i64);
        return match (v.frame_count.filter(|n| *n > 0), from_duration) {
            (Some(frames), _) => Ok(MediaLength { frames, fps, estimated: v.frame_count_estimated }),
            (None, Some(frames)) => Ok(MediaLength { frames, fps, estimated: true }),
            (None, None) => Err("the movie does not say how long it is".into()),
        };
    }
    if info.audio.is_empty() {
        return Err("no picture or sound in this file".into());
    }
    let fps = sound_file::fps();
    let secs = info.duration.ok_or("the file does not say how long it is")?;
    Ok(MediaLength { frames: ((secs * fps).ceil() as i64).max(1), fps, estimated: false })
}

pub use lantern_cache::{CacheStats, FrameState, Loader, LoaderConfig};
pub use lantern_diskcache::{DiskCache, DiskCacheStats, Progress as CopyProgress};

/// While the folder is still being listed, read this far around the clicked frame on the
/// assumption that the sequence continues (it almost always does).
const OPTIMISTIC_AHEAD: i64 = 96;
const OPTIMISTIC_BEHIND: i64 = 24;

struct SequenceSource {
    pattern: Option<SeqPattern>,
    single: PathBuf,
    /// Local SSD cache; only set for files on network drives.
    disk: Option<Arc<DiskCache>>,
    on_ssd: Arc<SsdFrames>,
}

fn load_error(e: IoError) -> LoadError {
    match e {
        IoError::NotFound => LoadError::Missing,
        IoError::Cancelled => LoadError::Cancelled,
        e => LoadError::Failed(e.to_string()),
    }
}

impl FrameSource for SequenceSource {
    fn load(&self, frame: i64, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
        let Some(p) = &self.pattern else {
            return self.load_file(frame, self.single.clone(), cancelled);
        };
        // The folder may not be listed yet, so whether the numbers are padded may not be known.
        let other = p.unpadded_path(frame);
        match (self.load_file(frame, p.path_for(frame), cancelled), other) {
            (Err(LoadError::Missing), Some(other)) => self.load_file(frame, other, cancelled),
            (r, _) => r,
        }
    }
}

impl SequenceSource {
    fn load_file(&self, frame: i64, path: PathBuf, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
        let Some(disk) = &self.disk else {
            return lantern_io::read_image_cancellable(&path, cancelled).map(Arc::new).map_err(load_error);
        };
        // SSD tier: one metadata request identifies the file version, then either a local read
        // or a network read whose bytes are copied to the SSD in the background.
        let key = match Key::of(&path) {
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(LoadError::Missing),
            Err(e) => return Err(LoadError::Failed(e.to_string())),
        };
        if let Some(bytes) = disk.get(&key) {
            self.on_ssd.insert(frame);
            return lantern_io::decode(&path, bytes).map(Arc::new).map_err(load_error);
        }
        let bytes = lantern_io::read_file_cancellable(&path, cancelled).map_err(load_error)?;
        let len = bytes.bytes().len();
        let (img, spare) = lantern_io::decode_keep_file(&path, bytes).map_err(load_error)?;
        let img = Arc::new(img);
        if len as u64 == key.size {
            let on_ssd = self.on_ssd.clone();
            let done = Box::new(move |stored: bool| {
                if stored {
                    on_ssd.insert(frame);
                }
            });
            // Zero-copy frames hold the file bytes; decoded ones hand them back separately.
            let data: lantern_diskcache::Data = match spare {
                Some(f) => Arc::new(f),
                None => img.clone(),
            };
            disk.put(key, data, len, Some(done));
        }
        Ok(img)
    }
}

/// Contiguous frame runs `(first, last)`, shared with the UI.
pub type Runs = Arc<Vec<(i64, i64)>>;

/// Frames known to be on the local SSD, for the timeline. Kept as sorted runs, rebuilt only
/// when something changed.
#[derive(Default)]
pub struct SsdFrames {
    frames: Mutex<std::collections::BTreeSet<i64>>,
    /// Runs and the version they were built from.
    runs: Mutex<(u64, Runs)>,
    version: std::sync::atomic::AtomicU64,
}

impl SsdFrames {
    fn insert(&self, frame: i64) {
        if self.frames.lock().insert(frame) {
            self.version.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn extend(&self, frames: impl IntoIterator<Item = i64>) {
        self.frames.lock().extend(frames);
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// Frames whose file changed or went: the SSD's copy is of the old file.
    fn remove(&self, frames: impl IntoIterator<Item = i64>) {
        let mut set = self.frames.lock();
        let mut changed = false;
        for f in frames {
            changed |= set.remove(&f);
        }
        if changed {
            self.version.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Contiguous runs `(first, last)`.
    pub fn runs(&self) -> Runs {
        let v = self.version.load(Ordering::Relaxed);
        let mut cached = self.runs.lock();
        if cached.0 != v {
            let mut runs: Vec<(i64, i64)> = Vec::new();
            for &f in self.frames.lock().iter() {
                match runs.last_mut() {
                    Some((_, end)) if *end + 1 == f => *end = f,
                    _ => runs.push((f, f)),
                }
            }
            *cached = (v, Arc::new(runs));
        }
        cached.1.clone()
    }

    pub fn len(&self) -> usize {
        self.frames.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, Default)]
pub struct ScanInfo {
    pub done: bool,
    pub count: usize,
    pub first: i64,
    pub last: i64,
    pub gaps: Arc<Gaps>,
    /// The numbers in the folder do not count frames ([`lantern_seq::separate_pictures`]): only the
    /// opened file is shown, as a single picture.
    pub single: bool,
    pub error: Option<String>,
    pub elapsed: Duration,
    /// Movies: their audio streams (empty for sequences; known once the movie is open).
    pub audio: Arc<Vec<audio::AudioTrack>>,
    /// Following media that is still being written.
    pub live: Live,
}

pub struct Session {
    pub path: PathBuf,
    pub pattern: Option<SeqPattern>,
    pub start_frame: i64,
    pub opened_at: Instant,
    scan: Arc<Mutex<ScanInfo>>,
    cancel: Arc<AtomicBool>,
    /// The SSD cache, if one is configured and the files are on a network drive.
    disk: Option<Arc<DiskCache>>,
    on_ssd: Arc<SsdFrames>,
    local_copy: Mutex<Option<Arc<Progress>>>,
    movie: Option<Arc<movie::MovieSource>>,
    /// A disc title (segments of a DVD or Blu-ray).
    title: Option<Arc<title::TitleSource>>,
    /// The name to show, if not the file's.
    name: Option<String>,
    /// Following media that is still being written: the switch, and how to start a watcher
    /// (`None`: nothing to follow, e.g. a single image or a disc title).
    watch: Arc<live::WatchCtl>,
    start_watch: Option<StartWatch>,
    /// A sound file opened on its own, and the waveforms read of its streams so far.
    sound: Option<SoundOnly>,
}

struct SoundOnly {
    waveforms: Mutex<Vec<(usize, Arc<waveform::Waveform>)>>,
}

impl Session {
    /// Start showing `path` (no SSD cache). Returns immediately.
    pub fn open(path: &Path, loader: &Arc<Loader>) -> Session {
        Self::open_cached(path, loader, None)
    }

    /// Start showing `path`, using `disk` as a local cache if the files are on a network drive.
    /// Returns immediately.
    pub fn open_cached(path: &Path, loader: &Arc<Loader>, disk: Option<&Arc<DiskCache>>) -> Session {
        if lantern_movie::is_movie_path(path) {
            return Self::open_movie(path, loader);
        }
        if audio::is_audio_path(path) {
            return Self::open_sound(path, loader);
        }
        let opened_at = Instant::now();
        let parsed = SeqPattern::from_path(path);
        let start_frame = parsed.as_ref().map_or(0, |(_, f)| *f);
        let pattern = parsed.map(|(p, _)| p);
        let disk = disk.filter(|_| lantern_io::is_network_path(path)).cloned();
        let on_ssd = Arc::new(SsdFrames::default());

        loader.set_source(
            Arc::new(SequenceSource {
                pattern: pattern.clone(),
                single: path.to_path_buf(),
                disk: disk.clone(),
                on_ssd: on_ssd.clone(),
            }),
            start_frame,
        );

        let scan = Arc::new(Mutex::new(ScanInfo { first: start_frame, last: start_frame, ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        let watch = Arc::new(live::WatchCtl::default());
        let mut start_watch: Option<StartWatch> = None;

        match &pattern {
            None => {
                let mut s = scan.lock();
                s.done = true;
                s.count = 1;
            }
            Some(p) => {
                loader.set_extent(start_frame - OPTIMISTIC_BEHIND, start_frame + OPTIMISTIC_AHEAD);
                let ssd = disk.clone().map(|d| (d, on_ssd.clone()));
                let known = Arc::new(Mutex::new(Vec::new()));
                let w = live::SeqWatch {
                    pattern: p.clone(),
                    frames: known.clone(),
                    scan: scan.clone(),
                    loader: loader.clone(),
                    cancel: cancel.clone(),
                    ctl: watch.clone(),
                    on_ssd: on_ssd.clone(),
                };
                let job = w.clone();
                let start: StartWatch = Arc::new(move || {
                    let w = w.clone();
                    let s = w.scan.lock();
                    if w.ctl.running() || !s.done || s.single {
                        return;
                    }
                    drop(s);
                    let _ = std::thread::Builder::new().name("lantern-watch".into()).spawn(move || live::watch_sequence(w));
                });
                start_watch = Some(start.clone());
                std::thread::Builder::new()
                    .name("lantern-scan".into())
                    .spawn(move || scan_thread(job, start_frame, opened_at, ssd, start))
                    .expect("spawn scan thread");
            }
        }

        Session {
            path: path.to_path_buf(),
            pattern,
            start_frame,
            opened_at,
            scan,
            cancel,
            disk,
            on_ssd,
            local_copy: Mutex::new(None),
            movie: None,
            title: None,
            name: None,
            watch,
            start_watch,
            sound: None,
        }
    }

    /// A movie: frames count from 0. Returns immediately; the first loader thread opens a decoder
    /// for frame 0, and a background thread opens one to learn the frame count (the movie's
    /// "scan"), then sets the extent. Movies do not use the SSD tier yet.
    fn open_movie(path: &Path, loader: &Arc<Loader>) -> Session {
        let opened_at = Instant::now();
        movie::warm_up();
        let source = Arc::new(movie::MovieSource::new(lantern_movie::Input::file(path)));
        let movie_source = source.clone();
        loader.set_source(source.clone(), 0);
        loader.set_extent(0, OPTIMISTIC_AHEAD);
        let scan = Arc::new(Mutex::new(ScanInfo::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let watch = Arc::new(live::WatchCtl::default());
        let follow = live::followable_movie(path);
        let start_watch: Option<StartWatch> = follow.then(|| {
            let (src, s, l, c, w) = (source.clone(), scan.clone(), loader.clone(), cancel.clone(), watch.clone());
            Arc::new(move || {
                if w.running() || !s.lock().done {
                    return;
                }
                let (src, s, l, c, w) = (src.clone(), s.clone(), l.clone(), c.clone(), w.clone());
                let _ = std::thread::Builder::new().name("lantern-watch".into()).spawn(move || live::watch_movie(src, s, l, c, w));
            }) as StartWatch
        });
        let (s, l, c, w) = (scan.clone(), loader.clone(), cancel.clone(), watch.clone());
        let movie_path = path.to_path_buf();
        std::thread::Builder::new()
            .name("lantern-movie-open".into())
            .spawn(move || {
                // On the CPU: the GPU decoder is for the frames being waited for.
                let opened = source.open_decoder(false);
                if c.load(Ordering::Relaxed) {
                    return;
                }
                let mut info = s.lock();
                match opened {
                    Ok(d) => {
                        let n = d.frame_count() as i64;
                        info.audio = Arc::new(audio::movie_tracks(&movie_path, d.meta()));
                        source.give_back(d);
                        l.set_extent(0, (n - 1).max(0));
                        (info.count, info.first, info.last) = (n as usize, 0, (n - 1).max(0));
                    }
                    // Being written, not one whole frame yet: the watcher will see them come.
                    Err(_) if source.growing_frames() == Some(0) => {}
                    Err(e) => info.error = Some(e.to_string()),
                }
                info.done = true;
                info.elapsed = opened_at.elapsed();
                drop(info);
                if follow && w.wanted() {
                    live::watch_movie(source, s, l, c, w);
                }
            })
            .expect("spawn movie open thread");
        Session {
            path: path.to_path_buf(),
            pattern: None,
            start_frame: 0,
            opened_at,
            scan,
            cancel,
            disk: None,
            on_ssd: Arc::new(SsdFrames::default()),
            local_copy: Mutex::new(None),
            movie: Some(movie_source),
            title: None,
            name: None,
            watch,
            start_watch,
            sound: None,
        }
    }

    /// A sound file on its own: frames at [`sound_file::fps`] from 0, the waveform in place of
    /// pictures. Returns immediately; the file's header is read on a background thread (or by
    /// the first loader thread, whichever comes first).
    fn open_sound(path: &Path, loader: &Arc<Loader>) -> Session {
        let opened_at = Instant::now();
        let source = Arc::new(sound_file::SoundFrames::new(path));
        loader.set_source(source.clone(), 0);
        loader.set_extent(0, 0);
        let scan = Arc::new(Mutex::new(ScanInfo::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (s, l, c) = (scan.clone(), loader.clone(), cancel.clone());
        std::thread::Builder::new()
            .name("lantern-sound-open".into())
            .spawn(move || {
                let r = source.info().clone();
                if c.load(Ordering::Relaxed) {
                    return;
                }
                let mut info = s.lock();
                match r {
                    Ok(i) => {
                        l.set_extent(0, i.frames - 1);
                        (info.count, info.first, info.last) = (i.frames as usize, 0, i.frames - 1);
                        info.audio = Arc::new(i.tracks);
                    }
                    Err(e) => info.error = Some(e),
                }
                info.done = true;
                info.elapsed = opened_at.elapsed();
            })
            .expect("spawn sound open thread");
        Session {
            path: path.to_path_buf(),
            pattern: None,
            start_frame: 0,
            opened_at,
            scan,
            cancel,
            disk: None,
            on_ssd: Arc::new(SsdFrames::default()),
            local_copy: Mutex::new(None),
            movie: None,
            title: None,
            name: None,
            watch: Arc::new(live::WatchCtl::default()),
            start_watch: None,
            sound: Some(SoundOnly { waveforms: Mutex::new(Vec::new()) }),
        }
    }

    /// Is this a sound file on its own (no pictures)?
    pub fn is_sound(&self) -> bool {
        self.sound.is_some()
    }

    /// A sound file's waveform of audio stream `stream`, read in the background the first time
    /// it is asked for (`repaint` is called as it grows). `None` for sessions with pictures.
    pub fn waveform(&self, stream: usize, repaint: impl Fn() + Send + Sync + 'static) -> Option<Arc<waveform::Waveform>> {
        let sound = self.sound.as_ref()?;
        let mut list = sound.waveforms.lock();
        if let Some((_, w)) = list.iter().find(|(s, _)| *s == stream) {
            return Some(w.clone());
        }
        let w = Arc::new(waveform::Waveform::start(lantern_movie::Input::file(&self.path), stream, Arc::new(repaint)));
        list.push((stream, w.clone()));
        Some(w)
    }

    /// Can this session follow media still being written (a sequence, or an MXF)?
    pub fn can_watch(&self) -> bool {
        self.start_watch.is_some() && !self.scan.lock().single
    }

    /// Is this an image sequence (also one with a single frame so far), not a picture on its own?
    pub fn is_sequence(&self) -> bool {
        self.pattern.is_some() && !self.scan.lock().single
    }

    /// Is it watching for new frames now?
    pub fn watching(&self) -> bool {
        self.watch.running()
    }

    /// Watch for new and changed frames (`Some(true)`), stop (`Some(false)`), or leave it to the
    /// watch mode setting (`None`). Starting takes effect at once (once the folder is listed).
    pub fn set_watching(&self, on: Option<bool>) {
        self.watch.set(on);
        if self.watch.wanted()
            && let Some(start) = &self.start_watch
        {
            start();
        }
    }

    /// Is this a movie (rather than an image sequence or a single image)?
    pub fn is_movie(&self) -> bool {
        self.movie.is_some() || self.title.is_some()
    }

    /// Is this a disc title?
    pub fn is_title(&self) -> bool {
        self.title.is_some()
    }

    /// Movies: where frames are decoded (GPU or CPU, and why) and how many decoders are open, for
    /// the HUD.
    pub fn decoder_status(&self) -> Option<String> {
        match (&self.movie, &self.title) {
            (Some(m), _) => Some(m.decoder_status()),
            (_, Some(t)) => Some(t.decoder_status()),
            _ => None,
        }
    }

    pub fn scan_info(&self) -> ScanInfo {
        self.scan.lock().clone()
    }

    pub fn display_name(&self) -> String {
        if let Some(n) = &self.name {
            return n.clone();
        }
        match self.pattern.as_ref().filter(|_| self.is_sequence()) {
            Some(p) => format!("{}{}{}", p.prefix, "#".repeat(p.padding()), p.suffix),
            None => self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        }
    }

    /// [`Self::display_name`] with where it is: the folder and pattern of a sequence, the path
    /// of a movie, a disc title with the disc's path.
    pub fn full_name(&self) -> String {
        if let Some(n) = &self.name {
            return format!("{n}  ({})", self.path.display());
        }
        match (&self.pattern, self.path.parent()) {
            (Some(_), Some(dir)) => dir.join(self.display_name()).display().to_string(),
            _ => self.path.display().to_string(),
        }
    }

    pub fn path_for(&self, frame: i64) -> PathBuf {
        self.pattern.as_ref().map_or_else(|| self.path.clone(), |p| p.path_for(frame))
    }

    /// Is an SSD cache in use for this sequence?
    pub fn has_ssd_cache(&self) -> bool {
        self.disk.is_some()
    }

    /// Frames known to be on the SSD, as runs `(first, last)`.
    pub fn ssd_runs(&self) -> Runs {
        self.on_ssd.runs()
    }

    /// Copy the frames in `range` (inclusive) to the SSD in the background, at low priority
    /// next to playback (two threads). Replaces an earlier copy of this session.
    pub fn copy_to_ssd(&self, range: (i64, i64)) -> Option<Arc<Progress>> {
        let disk = self.disk.as_ref()?;
        let info = self.scan_info();
        if !info.done {
            return None;
        }
        let (a, b) = (range.0.max(info.first), range.1.min(info.last));
        let frames: Vec<i64> = info.gaps.present((a, b)).collect();
        let paths = frames.iter().map(|&f| self.path_for(f)).collect();
        let on_ssd = self.on_ssd.clone();
        let progress = disk.prefetch(paths, 2, self.cancel.clone(), Arc::new(move |i| on_ssd.insert(frames[i])));
        *self.local_copy.lock() = Some(progress.clone());
        Some(progress)
    }

    /// The running or last copy to the SSD, if any.
    pub fn ssd_copy(&self) -> Option<Arc<Progress>> {
        self.local_copy.lock().clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Starts a session's watcher thread (if it is not running).
type StartWatch = Arc<dyn Fn() + Send + Sync>;

/// List the sequence's folder; then hand over to the watcher if frames may still come. `w`
/// holds the pattern, scan info, loader and cancel flag the scan works with.
fn scan_thread(w: live::SeqWatch, start: i64, opened_at: Instant, ssd: Option<(Arc<DiskCache>, Arc<SsdFrames>)>, start_watch: StartWatch) {
    let live::SeqWatch { pattern, frames: known, scan, loader, cancel, ctl: watch, .. } = w;
    let mut frames: Vec<i64> = Vec::new();
    let result = lantern_seq::scan(&pattern, 1024, |batch| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        frames.extend_from_slice(batch);
        let mut s = scan.lock();
        s.count = frames.len();
        for &f in batch {
            s.first = s.first.min(f);
            s.last = s.last.max(f);
        }
        let (first, last) = (s.first, s.last);
        drop(s);
        loader.set_extent(first.min(start - OPTIMISTIC_BEHIND), last.max(start + OPTIMISTIC_AHEAD));
        true
    });
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    frames.sort_unstable();
    frames.dedup();
    let single = matches!((frames.first(), frames.last()), (Some(&a), Some(&b)) if lantern_seq::separate_pictures(frames.len(), a, b));
    if single {
        frames = vec![start];
    }
    let gaps = Arc::new(Gaps::between(&frames));
    let (first, last) = match (frames.first(), frames.last()) {
        (Some(&a), Some(&b)) => (a, b),
        _ => (start, start),
    };
    loader.set_missing(gaps.clone());
    loader.set_extent(first, last);
    let mut s = scan.lock();
    s.done = true;
    s.count = frames.len();
    s.first = first;
    s.last = last;
    s.gaps = gaps;
    s.single = single;
    s.error = result.err().map(|e| e.to_string());
    s.elapsed = opened_at.elapsed();
    drop(s);
    *known.lock() = frames.clone();
    // Follow the folder if frames may still be coming (the watcher has its own thread).
    if watch.wanted() {
        start_watch();
    }

    // Show which frames the SSD already holds (memory lookups once its own listing is done).
    if let Some((disk, on_ssd)) = ssd {
        while disk.has_path(&pattern.path_for(first)).is_none() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        on_ssd.extend(frames.iter().copied().filter(|&f| disk.has_path(&pattern.path_for(f)) == Some(true)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_sequence_ignores_frame_and_case() {
        let p = |s: &str| PathBuf::from(s);
        assert!(same_sequence(&p("U:/reel/scan.0001.dpx"), &p("U:/reel/SCAN.0420.DPX")));
        assert!(!same_sequence(&p("U:/reel/scan.0001.dpx"), &p("U:/reel/slate.0001.dpx")));
        assert!(!same_sequence(&p("U:/reel/scan.0001.dpx"), &p("U:/other/scan.0001.dpx")));
        assert!(same_sequence(&p("U:/reel/slate.dpx"), &p("U:/reel/slate.dpx")));
        assert_eq!(frame_of(&p("U:/reel/scan.0420.dpx")), Some(420));
        assert_eq!(frame_of(&p("U:/reel/slate.dpx")), None);
    }
}
