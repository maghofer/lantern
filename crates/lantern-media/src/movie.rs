//! Movie files as a frame source: frame *n* decoded by FFmpeg (`lantern-movie`).
//!
//! Every loader thread borrows a decoder from a small pool (FFmpeg contexts are not shared) and
//! returns it after the frame. A decoder positioned right before the wanted frame is preferred, so
//! playing forward reads on without seeking. The first decoder is opened by the session's "scan"
//! thread, which also learns the frame count and sets the extent.
//!
//! **Hardware decoding** (long-GOP codecs, [`set_hw_decode`]): one decoder per movie runs on the
//! GPU, the others on the CPU. The GPU decoder is taken first, so it usually gets the frame being
//! waited for: it shows a first frame or a jump 2-3x sooner than the CPU. More GPU decoders did
//! not add speed. If the GPU fails on a frame, it is decoded again on the CPU, and if that works
//! the file stays on the CPU.

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lantern_cache::{FrameSource, LoadError};
use lantern_core::RawImage;
use lantern_movie::{ByteSource, FileBytes, GrowingMxf, Hw, Input, MovieDecoder, MovieError, MovieMeta, MxfLayout};
use parking_lot::{Condvar, Mutex};

/// Threads per decoder: slice threads for intra codecs, frame and slice threads for long-GOP
/// ones (on the GPU too: frame threads keep it busy while a frame is copied back). Several loader
/// threads decode frames or runs in parallel on top. 8 rather than 4: a jump into a 4K H.264 GOP
/// took 350 ms with 4, 245 ms with 8 (movie_decode_bench); on the GPU, 4K H.264 ran at 119 fps with 4,
/// 183 fps with 8.
const DECODER_THREADS: usize = 8;

/// GPU decoders per movie. One GPU decoder reached 183 fps on 4K H.264 (the GPU's own ceiling
/// is ~200), but two or four in one process fell to ~100 fps together (movie_decode_bench, RTX 4090).
const GPU_DECODERS: usize = 1;

/// Idle decoders kept per movie (one per loader thread is all that is needed; `read_threads` is
/// at most 64, usually 4). A safety net: a decoder holds its threads and FFmpeg's frame buffers,
/// tens of MB for UHD, so one too many per frame filled the RAM (an intra-codec movie opened a
/// new decoder for nearly every frame, see `gpu_slot_free`).
const MAX_IDLE_DECODERS: usize = 16;

/// How long a read from inside a GOP waits for the GPU decoder when another thread has it: a jump
/// (it cancels that thread's read, which hands the decoder back after a frame or two), or the rest
/// of the GOP after one. The GPU decodes a 4K H.265 GOP in less than half the time.
const WAIT_FOR_GPU: Duration = Duration::from_millis(100);

static HW_DECODE: AtomicBool = AtomicBool::new(true);

/// Decode long-GOP movies on the GPU where possible (default on). Applies to decoders opened
/// from now on.
pub fn set_hw_decode(on: bool) {
    HW_DECODE.store(on, Ordering::Relaxed);
}

/// Get hardware decoding ready (in the background) if it is on.
pub(crate) fn warm_up() {
    if HW_DECODE.load(Ordering::Relaxed) {
        lantern_movie::hw_warm_up();
    }
}

/// What decoders open: the file, or (an MXF being written) a view of its whole frames. A grown
/// file gets a new generation; decoders of older ones are closed when they come back.
struct Gen {
    id: u64,
    input: Input,
    meta: OnceLock<Arc<MovieMeta>>,
}

/// A decoder and the generation it was opened on.
pub(crate) struct Dec {
    generation: u64,
    d: MovieDecoder,
}

impl Deref for Dec {
    type Target = MovieDecoder;
    fn deref(&self) -> &MovieDecoder {
        &self.d
    }
}

impl DerefMut for Dec {
    fn deref_mut(&mut self) -> &mut MovieDecoder {
        &mut self.d
    }
}

/// An MXF that is being written (see `lantern_movie::GrowingMxf`).
pub(crate) struct Growth {
    path: PathBuf,
    layout: MxfLayout,
    /// Whole frames in the current view.
    frames: usize,
}

/// What [`MovieSource::check_growth`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grown {
    Same,
    /// Now this many frames.
    Frames(usize),
    /// The writer has finished it (frame count final).
    Finished(usize),
}

pub(crate) struct MovieSource {
    generation: Mutex<Arc<Gen>>,
    /// The file, if this is one (a growing MXF needs it).
    path: Option<PathBuf>,
    /// Checked once, by the first decoder to open: is this an MXF still being written?
    prepared: OnceLock<()>,
    growth: Mutex<Option<Growth>>,
    /// Why a file being written cannot be followed, if so.
    growth_note: Mutex<Option<String>>,
    pool: Mutex<Vec<Dec>>,
    /// A decoder came back to the pool, or was closed.
    returned: Condvar,
    /// GPU decoders open (pooled or in use).
    gpu_decoders: AtomicUsize,
    /// All decoders open (pooled or in use).
    decoders: AtomicUsize,
    /// Why the GPU failed on this file; it decodes on the CPU from then on.
    gpu_error: Mutex<Option<String>>,
    gpu_frames: AtomicU64,
    cpu_frames: AtomicU64,
    /// A GPU decoder fell back to software (the GPU cannot decode this stream).
    gpu_refused: AtomicBool,
}

pub(crate) fn load_error(e: MovieError) -> LoadError {
    match e {
        MovieError::NotFound => LoadError::Missing,
        MovieError::NoFrame(_) => LoadError::Missing,
        MovieError::Cancelled => LoadError::Cancelled,
        e => LoadError::Failed(e.to_string()),
    }
}

impl MovieSource {
    pub(crate) fn new(input: Input) -> MovieSource {
        MovieSource {
            path: input.path().map(Path::to_path_buf),
            generation: Mutex::new(Arc::new(Gen { id: 0, input, meta: OnceLock::new() })),
            prepared: OnceLock::new(),
            growth: Mutex::new(None),
            growth_note: Mutex::new(None),
            pool: Mutex::new(Vec::new()),
            returned: Condvar::new(),
            gpu_decoders: AtomicUsize::new(0),
            decoders: AtomicUsize::new(0),
            gpu_error: Mutex::new(None),
            gpu_frames: AtomicU64::new(0),
            cpu_frames: AtomicU64::new(0),
            gpu_refused: AtomicBool::new(false),
        }
    }

    fn current(&self) -> Arc<Gen> {
        self.generation.lock().clone()
    }

    /// What every frame shares, once a decoder has opened.
    pub(crate) fn meta(&self) -> Option<Arc<MovieMeta>> {
        self.current().meta.get().cloned()
    }

    /// Is this an MXF still being written? Then decoders open a view of its whole frames
    /// instead of the file. Runs once, on the first decoder's thread (it reads the header).
    fn prepare(&self) {
        self.prepared.get_or_init(|| {
            let Some(path) = self.path.as_ref().filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mxf"))) else { return };
            let Ok(file) = FileBytes::open(path) else { return };
            let Ok(Some(mut layout)) = MxfLayout::read(&file) else { return };
            let len = file.len();
            if layout.finished(len) {
                return;
            }
            let _ = layout.measure_edit_unit(&file);
            match layout.frames_in(&file, len) {
                Ok(Some(frames)) => {
                    if frames > 0 {
                        self.switch_to_view(path, &layout, frames, None);
                    }
                    *self.growth.lock() = Some(Growth { path: path.clone(), layout, frames });
                }
                _ => {
                    *self.growth_note.lock() = Some("this MXF is not finished and its frames vary in size: reopen it once it is written".into());
                }
            }
        });
    }

    /// Decoders open the view of `frames` frames from now on (idle ones of the old view close).
    fn switch_to_view(&self, path: &Path, layout: &MxfLayout, frames: usize, meta: Option<Arc<MovieMeta>>) -> bool {
        let Ok(view) = GrowingMxf::new(path, layout, frames) else { return false };
        let input = Input::bytes(Arc::new(view));
        let meta_lock = OnceLock::new();
        if let Some(m) = meta {
            // Reopens skip FFmpeg's stream analysis: only the count changed.
            let mut m = (*m).clone();
            m.frame_count = frames;
            // Without an index FFmpeg's timestamps are estimated from the stream's frame count.
            if let Some(v) = m.info.video.as_mut() {
                v.frame_count = Some(frames as i64);
            }
            let _ = meta_lock.set(Arc::new(m));
        }
        let mut g = self.generation.lock();
        *g = Arc::new(Gen { id: g.id + 1, input, meta: meta_lock });
        drop(g);
        self.close_idle();
        true
    }

    /// For an MXF being written: has it grown (one size request, and 16 bytes read to check
    /// the last whole frame), or been finished (the header read again)? `None`: not a growing file.
    pub(crate) fn check_growth(&self) -> Option<Grown> {
        self.prepare();
        let mut g = self.growth.lock();
        let growth = g.as_mut()?;
        let (len, _) = lantern_seq::stat_fresh(&growth.path).ok().flatten()?;
        let file = FileBytes::open(&growth.path).ok()?;
        let mut finished = false;
        let unit = growth.layout.edit_unit.unwrap_or(0);
        let expected = growth.layout.essence_start + (growth.frames as u64 + 1) * unit;
        if len < expected {
            // No new whole frame. Has the writer closed the header?
            match MxfLayout::read(&file) {
                Ok(Some(l)) if l.finished(len) => {
                    growth.layout.footer = l.footer;
                    growth.layout.status = l.status;
                    finished = true;
                }
                _ => return Some(Grown::Same),
            }
        }
        let n = growth.layout.frames_in(&file, len).ok().flatten()?;
        if n == growth.frames {
            return Some(if finished { Grown::Finished(n) } else { Grown::Same });
        }
        let (path, layout) = (growth.path.clone(), growth.layout.clone());
        if !self.switch_to_view(&path, &layout, n, self.meta()) {
            return Some(Grown::Same);
        }
        growth.frames = n;
        Some(if finished { Grown::Finished(n) } else { Grown::Frames(n) })
    }

    /// Is this an MXF being written, and how many whole frames does it have so far?
    pub(crate) fn growing_frames(&self) -> Option<usize> {
        self.growth.lock().as_ref().map(|g| g.frames)
    }

    pub(crate) fn growth_note(&self) -> Option<String> {
        self.growth_note.lock().clone()
    }

    /// May another GPU decoder be opened? With `ready`, only if the D3D11 device is there already.
    /// Never for intra codecs (ProRes, DNxHR): they always decode on the CPU, so the slot would
    /// stay free and every request without a decoder positioned for it opened a new one.
    fn gpu_slot_free(&self, ready: bool) -> bool {
        if !HW_DECODE.load(Ordering::Relaxed)
            || self.meta().is_some_and(|m| !m.long_gop)
            || self.gpu_decoders.load(Ordering::Relaxed) >= GPU_DECODERS
            || self.gpu_error.lock().is_some()
        {
            return false;
        }
        lantern_movie::hw_warm_up();
        !ready || lantern_movie::hw_ready()
    }

    /// Open a decoder (sharing what is known about the file once one was opened): on the GPU if
    /// `gpu` allows it, a GPU slot is free, and the D3D11 device is ready once the file has been
    /// read; else on the CPU. Never waits for the device: an HD frame decodes on the CPU before
    /// the device appears (~130 ms), while reading a 4K H.264 file (~170 ms) gives it the time.
    pub(crate) fn open_decoder(&self, gpu: bool) -> Result<Dec, MovieError> {
        self.prepare();
        if self.growing_frames() == Some(0) {
            // Being written, not one whole frame yet.
            return Err(MovieError::NoFrame(0));
        }
        let g = self.current();
        let gpu = gpu && self.gpu_slot_free(false) && self.gpu_decoders.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < GPU_DECODERS).then_some(n + 1)).is_ok();
        let hw = if gpu { Hw::IfReady } else { Hw::Off };
        let r = MovieDecoder::open_with(&g.input, g.meta.get().cloned(), DECODER_THREADS, hw);
        if gpu && !r.as_ref().is_ok_and(MovieDecoder::gpu) {
            // Intra codec, no D3D11 device (yet), or the open failed: the slot stays free.
            self.gpu_decoders.fetch_sub(1, Ordering::Relaxed);
        }
        let d = r?;
        self.decoders.fetch_add(1, Ordering::Relaxed);
        let _ = g.meta.set(d.meta().clone());
        Ok(Dec { generation: g.id, d })
    }

    /// Return a decoder to the pool, or close it if the pool holds enough idle ones.
    pub(crate) fn give_back(&self, d: Dec) {
        let mut pool = self.pool.lock();
        if pool.len() < MAX_IDLE_DECODERS && d.generation == self.generation.lock().id {
            pool.push(d);
            drop(pool);
            self.returned.notify_all();
            return;
        }
        drop(pool);
        self.close(d);
    }

    /// Close the idle decoders (a disc title's segment far from the playhead).
    pub(crate) fn close_idle(&self) {
        let idle: Vec<Dec> = std::mem::take(&mut *self.pool.lock());
        for d in idle {
            self.close(d);
        }
    }

    fn close(&self, d: Dec) {
        if d.gpu() {
            self.gpu_decoders.fetch_sub(1, Ordering::Relaxed);
        }
        self.decoders.fetch_sub(1, Ordering::Relaxed);
        drop(d);
        self.returned.notify_all();
    }

    /// Wait a moment for the GPU decoder if another thread has it ([`WAIT_FOR_GPU`]).
    fn wait_for_gpu(&self) {
        let until = Instant::now() + WAIT_FOR_GPU;
        let mut pool = self.pool.lock();
        while self.gpu_decoders.load(Ordering::Relaxed) >= GPU_DECODERS && !pool.iter().any(|d| d.gpu()) {
            if self.returned.wait_until(&mut pool, until).timed_out() {
                return;
            }
        }
    }

    /// Decoders open for this movie (idle or decoding).
    pub(crate) fn decoders_open(&self) -> usize {
        self.decoders.load(Ordering::Relaxed)
    }

    /// A decoder for a request starting at `frame`: one that reads `frame` next without seeking,
    /// else the GPU decoder (or `None` to open it), else any.
    fn take(&self, frame: usize) -> Option<Dec> {
        let mut pool = self.pool.lock();
        let i = match pool.iter().position(|d| d.next_frame() == Some(frame)) {
            Some(i) => i,
            None => match pool.iter().position(|d| d.gpu()) {
                Some(i) => i,
                // Open the GPU decoder rather than take a CPU one (once its device is there).
                None if self.gpu_slot_free(true) => return None,
                None => pool.len().checked_sub(1)?,
            },
        };
        Some(pool.swap_remove(i))
    }

    /// Run `work` on a decoder for a request starting at `start`. A GPU decoder that fails is
    /// dropped and the request repeated on the CPU; if that works, the GPU is not used for this
    /// file again.
    fn with_decoder(&self, start: usize, mut work: impl FnMut(&mut MovieDecoder) -> Result<u64, MovieError>) -> Result<(), LoadError> {
        if self.growing_frames().is_some_and(|n| start >= n) {
            // Not written yet (the view has no such frame).
            return Err(LoadError::Missing);
        }
        let mut d = match self.take(start) {
            Some(d) => d,
            None => self.open_decoder(true).map_err(load_error)?,
        };
        match work(&mut d) {
            Ok(frames) => {
                self.count(&d, frames);
                self.give_back(d);
                Ok(())
            }
            Err(MovieError::Cancelled) => {
                self.give_back(d);
                Err(LoadError::Cancelled)
            }
            Err(e) if d.gpu() => {
                self.close(d);
                // Hold the GPU back while the CPU tries (no new GPU decoder in the meantime).
                *self.gpu_error.lock() = Some(e.to_string());
                let mut cpu = self.open_decoder(false).map_err(load_error)?;
                let r = work(&mut cpu);
                match &r {
                    Ok(frames) => {
                        eprintln!("[lantern] {}: the GPU failed ({e}); decoding on the CPU", self.current().input.name());
                        self.count(&cpu, *frames);
                    }
                    // The CPU fails too: not the GPU's fault.
                    Err(_) => *self.gpu_error.lock() = None,
                }
                self.give_back(cpu);
                r.map(|_| ()).map_err(load_error)
            }
            Err(e) => {
                self.give_back(d);
                Err(load_error(e))
            }
        }
    }

    fn count(&self, d: &MovieDecoder, frames: u64) {
        let on = if d.on_gpu() == Some(true) { &self.gpu_frames } else { &self.cpu_frames };
        on.fetch_add(frames, Ordering::Relaxed);
        if d.gpu() && d.on_gpu() == Some(false) {
            // Set up for the GPU, but FFmpeg decoded in software: the GPU can't do this stream.
            self.gpu_refused.store(true, Ordering::Relaxed);
        }
    }

    /// Where frames are decoded, and how many decoders are open, for the HUD.
    pub(crate) fn decoder_status(&self) -> String {
        let n = self.decoders_open();
        format!("{}; {n} decoder{}", self.placement(), if n == 1 { "" } else { "s" })
    }

    /// Where frames are decoded (GPU or CPU, and why).
    fn placement(&self) -> String {
        let (gpu, cpu) = (self.gpu_frames.load(Ordering::Relaxed), self.cpu_frames.load(Ordering::Relaxed));
        let meta = self.meta();
        let codec = meta.as_ref().and_then(|m| m.info.video.as_ref()).map_or(String::new(), |v| v.codec.clone());
        let long_gop = meta.as_ref().is_some_and(|m| m.long_gop);
        if gpu > 0 {
            return format!("{codec}: GPU (D3D11VA) + CPU, {:.0}% of frames on the GPU", gpu as f64 * 100.0 / (gpu + cpu) as f64);
        }
        let why = if let Some(e) = self.gpu_error.lock().clone() {
            format!("the GPU failed: {e}")
        } else if !long_gop {
            "no GPU decoder for this codec".into()
        } else if !HW_DECODE.load(Ordering::Relaxed) {
            "hardware decoding off".into()
        } else if let Some(why) = lantern_movie::hw_ready().then(lantern_movie::hw_unavailable).flatten() {
            why.into()
        } else if self.gpu_refused.load(Ordering::Relaxed) {
            "the GPU cannot decode this stream".into()
        } else if cpu > 0 {
            // CPU decoders read on from where they stopped; the GPU one starts on a jump.
            "GPU not needed yet".into()
        } else {
            return format!("{codec}: no frames decoded yet");
        };
        format!("{codec}: CPU ({why})")
    }
}

impl FrameSource for MovieSource {
    fn load(&self, frame: i64, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
        if frame < 0 {
            return Err(LoadError::Missing);
        }
        let mut out = None;
        self.with_decoder(frame as usize, |d| {
            out = Some(d.decode(frame as usize, cancelled)?);
            Ok(1)
        })?;
        Ok(Arc::new(out.expect("decoded")))
    }

    /// Long-GOP movies decode in runs (keyframe to the frame before the next keyframe), JPEG 2000
    /// in runs from the frame on (frame threads, see `MovieMeta::intra_runs`). Unknown
    /// until the first decoder has opened; until then frames load one by one.
    fn run_of(&self, frame: i64) -> Option<(i64, i64)> {
        let m = self.meta().filter(|m| (m.long_gop || m.intra_runs) && frame >= 0)?;
        let (a, b) = m.run_of(frame as usize);
        Some((a as i64, b as i64))
    }

    fn load_run(&self, frame: i64, run: (i64, i64), cancelled: &dyn Fn() -> bool, deliver: &mut dyn FnMut(i64, Arc<RawImage>)) -> Result<(), LoadError> {
        if frame < 0 {
            return Err(LoadError::Missing);
        }
        if run.0 == run.1 && self.run_of(frame).is_none() {
            deliver(frame, self.load(frame, cancelled)?);
            return Ok(());
        }
        if self.run_of(frame).is_some_and(|r| frame > r.0) {
            self.wait_for_gpu();
        }
        // Prefer the decoder that stopped right before this run: it reads on without seeking.
        self.with_decoder(run.0 as usize, |d| {
            let mut n = 0;
            d.decode_run((run.0 as usize, run.1 as usize), cancelled, &mut |i, img| {
                n += 1;
                deliver(i as i64, Arc::new(img));
            })?;
            Ok(n)
        })
    }
}
