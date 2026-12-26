//! Frame cache and pre-read scheduler.
//!
//! A fixed pool of loader threads asks the scheduler for the most important frame that is
//! neither cached nor in flight, loads it through a [`FrameSource`], and inserts it into a
//! byte-budgeted RAM cache. Several reads run at once on purpose: SMB shares only reach good
//! throughput with many outstanding requests.
//!
//! Priority is: the playhead frame first, then frames ahead in the play direction, then a smaller
//! window behind. Whenever the playhead frame is not cached yet (after opening, or after a jump),
//! *only* that frame is read, so the frame the user is waiting for gets the full bandwidth.
//!
//! Reads are cancellable. Loaders check between chunks whether their frame is still wanted, and a
//! jump cancels the outdated reads within one chunk instead of letting them finish.
//!
//! The UI thread only calls cheap, briefly locking methods (`get`, `set_playhead`, `stats`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use lantern_core::{Gaps, RawImage};

pub mod schedule;

#[derive(Debug, Clone)]
pub enum LoadError {
    Missing,
    Failed(String),
    /// `cancelled()` returned true; the frame is no longer wanted.
    Cancelled,
}

/// Something that can produce frame `n`. Implementations do blocking I/O on loader threads.
pub trait FrameSource: Send + Sync {
    /// Load `frame`. Long reads should check `cancelled()` regularly and return
    /// [`LoadError::Cancelled`] when it turns true. The frame is shared (`Arc`) so a source can
    /// keep a reference, e.g. to copy it to a disk cache in the background.
    /// [`LoadError::Cancelled`] when it turns true.
    fn load(&self, frame: i64, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError>;

    /// Frames that are produced together with `frame` (inclusive range), when getting `frame`
    /// means producing others too: a long-GOP movie decodes from the keyframe before it. The loader
    /// then claims the whole run for one thread (other threads go on with later runs) and keeps
    /// every frame of it that the cache wants. `None` (the default): frames are independent.
    fn run_of(&self, _frame: i64) -> Option<(i64, i64)> {
        None
    }

    /// Produce `run` (containing `frame`), handing each frame to `deliver` as soon as it is ready.
    /// Frames outside the run may be delivered too. The default loads `frame` alone.
    fn load_run(&self, frame: i64, _run: (i64, i64), cancelled: &dyn Fn() -> bool, deliver: &mut dyn FnMut(i64, Arc<RawImage>)) -> Result<(), LoadError> {
        deliver(frame, self.load(frame, cancelled)?);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum FrameState {
    Ready(Arc<RawImage>),
    Loading,
    Missing,
    Failed(String),
    NotCached,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub frames: usize,
    pub bytes: usize,
    pub budget: usize,
    pub in_flight: usize,
    /// Read throughput over the last couple of seconds.
    pub mb_per_sec: f64,
    pub frames_per_sec: f64,
    /// Read time of the most recent frame.
    pub last_read: Duration,
    /// Reads abandoned because their frame stopped being wanted (since the source was set).
    pub cancelled: u64,
    /// Frames per second the storage delivers while the loader is busy (idle time does not
    /// count, so a full cache does not look like slow storage). `None` until measured.
    pub read_fps: Option<f64>,
    /// How many frames ahead of the playhead the RAM budget can hold (0 until the frame size
    /// is known).
    pub ahead_capacity: usize,
}

pub struct LoaderConfig {
    pub threads: usize,
    pub budget_bytes: usize,
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// Frames read on past the one a jump waits for, before the rest of its run: enough to start
/// playing on, few enough that the frames before it (a step back) follow soon.
const STRAIGHT_ON: i64 = 24;

struct State {
    epoch: u64,
    source: Option<Arc<dyn FrameSource>>,
    playhead: i64,
    direction: i64,
    /// Playing (a direction was given): the playhead keeps moving, so reading ahead goes on
    /// while its frame is awaited. Stopped: a click or jump, so only that frame is read until it is in.
    playing: bool,
    extent: (i64, i64),
    cached: HashMap<i64, Arc<RawImage>>,
    bytes: usize,
    budget: usize,
    in_flight: HashSet<i64>,
    /// Frames a read found missing, and those the folder's listing says are ([`Loader::set_missing`]).
    missing: HashSet<i64>,
    listed_missing: Arc<Gaps>,
    /// Frame numbers playback skips (empty = it shows every frame). The read
    /// window and the eviction order then count only the frames that are there, so a long gap does
    /// not use up the window.
    gaps: Arc<Gaps>,
    failed: HashMap<i64, String>,
    /// Loaded but not kept (cache full of more important frames); retried after the playhead moves.
    skipped: HashSet<i64>,
    /// Frames whose file changed while a read of them was in flight ([`Loader::refresh`]): that
    /// read's result is dropped, and the frame read again.
    stale: HashSet<i64>,
    avg_frame_bytes: Option<usize>,
    reads: VecDeque<(Instant, usize)>,
    last_read: Duration,
    cancelled: u64,
    shutdown: bool,
    /// Read every `stride`-th frame (drop-frame playback); 1 normally.
    stride: i64,
    /// Read-rate measurement: start of the current interval while busy, whether it is the first
    /// interval of a busy period, and the smoothed seconds per frame.
    rate_mark: Option<Instant>,
    rate_fresh: bool,
    secs_per_frame: Option<f64>,
}

impl State {
    fn dense(&self) -> lantern_core::Dense<'_> {
        lantern_core::Dense { first: self.extent.0, gaps: &self.gaps }
    }

    fn is_missing(&self, frame: i64) -> bool {
        self.missing.contains(&frame) || self.listed_missing.contains(frame)
    }

    /// Nothing more to wait for: cached, missing or failed.
    fn settled(&self, frame: i64) -> bool {
        self.cached.contains_key(&frame) || self.failed.contains_key(&frame) || self.is_missing(frame)
    }

    fn score(&self, frame: i64) -> i64 {
        if self.gaps.is_empty() {
            return schedule::distance_score(frame, self.playhead, self.direction);
        }
        let d = self.dense();
        schedule::distance_score(d.index(frame), d.index(self.playhead), self.direction)
    }

    /// `schedule::in_window`, counting only the frames that are there when gaps are skipped.
    fn in_window(&self, frame: i64, ahead: usize, behind: usize) -> bool {
        if self.gaps.is_empty() {
            return schedule::in_window(frame, self.playhead, self.direction, ahead, behind, self.stride);
        }
        let d = self.dense();
        schedule::in_window(d.index(frame), d.index(self.playhead), self.direction, ahead, behind, self.stride)
    }

    /// Is the playhead frame resolved (cached, or known not to exist)?
    fn playhead_settled(&self) -> bool {
        self.settled(self.playhead)
    }

    /// Frames ahead and behind that fit in the budget (ignoring whether the playhead is settled).
    fn capacity(&self) -> (usize, usize) {
        match self.avg_frame_bytes {
            None => (0, 0),
            Some(avg) => {
                let fit = (self.budget / avg.max(1)).saturating_sub(1).max(1);
                let ahead = fit * 3 / 4;
                (ahead, fit - ahead)
            }
        }
    }

    fn window(&self) -> (usize, usize) {
        // Frame size unknown (capacity 0), or a click or jump is waiting for its frame: read only
        // that. While playing, reading ahead goes on: a late frame in "start now", or a drop-frame
        // read position ahead of the loaded frames, must not stop the reads behind it.
        if !self.playhead_settled() && !self.playing { (0, 0) } else { self.capacity() }
    }

    /// Is `frame` within the window the budget allows, even while the playhead frame is still
    /// awaited? Frames a run produces on its way to the playhead are kept by this rule: dropping
    /// them would mean decoding the run again as soon as the window opens.
    fn fits(&self, frame: i64) -> bool {
        let (ahead, behind) = self.capacity();
        let (lo, hi) = self.extent;
        frame >= lo && frame <= hi && self.in_window(frame, ahead, behind)
    }

    /// Should a read of `frame` keep going?
    fn wanted(&self, frame: i64) -> bool {
        let (ahead, behind) = self.window();
        let (lo, hi) = self.extent;
        frame == self.playhead
            || (frame >= lo && frame <= hi && self.in_window(frame, ahead, behind))
    }

    /// Fold one finished read into the read-rate estimate.
    fn record_read_rate(&mut self, now: Instant) {
        let Some(mark) = self.rate_mark else { return };
        let mut dt = (now - mark).as_secs_f64();
        if self.rate_fresh {
            // The first read of a busy period ran alongside the others that started with it, so
            // the interval covers all of them.
            dt /= (self.in_flight.len() + 1) as f64;
            self.rate_fresh = false;
        }
        self.secs_per_frame = Some(match self.secs_per_frame {
            None => dt,
            Some(s) => s * 0.85 + dt * 0.15,
        });
        self.rate_mark = Some(now);
    }

    fn next_job(&self) -> Option<i64> {
        let (ahead, behind) = self.window();
        let wanted = |f: &i64| {
            !self.settled(*f) && !self.in_flight.contains(f) && !self.skipped.contains(f)
        };
        if self.gaps.is_empty() {
            return schedule::order(self.playhead, self.direction, self.extent, ahead, behind, self.stride).find(wanted);
        }
        // Skipping gaps: walk the frames that are there.
        let d = self.dense();
        let extent = (d.index(self.extent.0), d.index(self.extent.1 + 1) - 1);
        schedule::order(d.index(self.playhead), self.direction, extent, ahead, behind, self.stride).map(|i| d.frame(i)).find(wanted)
    }

    /// Insert, evicting the frames farthest from the playhead. Returns false if the new frame is
    /// itself the least valuable one (the cache is full of more important frames).
    ///
    /// Evicted (or rejected) frames go to `freed` rather than being dropped here: freeing a large
    /// buffer takes ~0.3 ms (~16 ms per GB), which must not happen while holding the lock.
    fn insert(&mut self, frame: i64, img: Arc<RawImage>, freed: &mut Vec<Arc<RawImage>>) -> bool {
        let size = img.byte_size();
        let new_score = self.score(frame);
        while self.bytes + size > self.budget && !self.cached.is_empty() {
            let (&victim, _) = self
                .cached
                .iter()
                .max_by_key(|&(&f, _)| self.score(f))
                .expect("non-empty");
            if victim != self.playhead && self.score(victim) > new_score {
                let old = self.cached.remove(&victim).expect("present");
                self.bytes -= old.byte_size();
                freed.push(old);
            } else if frame != self.playhead {
                freed.push(img);
                return false;
            } else {
                // The playhead frame is always kept, even over budget.
                break;
            }
        }
        self.bytes += size;
        if let Some(old) = self.cached.insert(frame, img) {
            self.bytes -= old.byte_size();
            freed.push(old);
        }
        true
    }
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    notify: Mutex<Option<Notify>>,
}

pub struct Loader {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Loader {
    pub fn new(cfg: LoaderConfig) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                epoch: 0,
                source: None,
                playhead: 0,
                direction: 1,
                playing: false,
                extent: (0, 0),
                cached: HashMap::new(),
                bytes: 0,
                budget: cfg.budget_bytes,
                in_flight: HashSet::new(),
                missing: HashSet::new(),
                stale: HashSet::new(),
                gaps: Arc::new(Gaps::new()),
                listed_missing: Arc::new(Gaps::new()),
                failed: HashMap::new(),
                skipped: HashSet::new(),
                avg_frame_bytes: None,
                reads: VecDeque::new(),
                last_read: Duration::ZERO,
                cancelled: 0,
                shutdown: false,
                stride: 1,
                rate_mark: None,
                rate_fresh: false,
                secs_per_frame: None,
            }),
            work: Condvar::new(),
            notify: Mutex::new(None),
        });
        let threads = (0..cfg.threads.max(1))
            .map(|i| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("lantern-loader-{i}"))
                    .spawn(move || worker(shared))
                    .expect("spawn loader thread")
            })
            .collect();
        Self { shared, threads }
    }

    /// Called (from a loader thread) whenever a frame lands, e.g. to request a UI repaint.
    pub fn set_notify(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.shared.notify.lock() = Some(Arc::new(f));
    }

    /// Replace the source: clears the cache and invalidates reads in flight.
    ///
    /// Returns at once. The old frames are freed on a background thread: that takes ~16 ms per
    /// GB (a full 64 GB cache: about a second), and this is called from the UI thread.
    pub fn set_source(&self, source: Arc<dyn FrameSource>, playhead: i64) {
        let mut s = self.shared.state.lock();
        s.epoch += 1;
        s.source = Some(source);
        s.playhead = playhead;
        s.direction = 1;
        s.extent = (playhead, playhead);
        let old = std::mem::take(&mut s.cached);
        s.bytes = 0;
        s.in_flight.clear();
        s.missing.clear();
        s.listed_missing = Arc::default();
        s.failed.clear();
        s.skipped.clear();
        s.stale.clear();
        s.avg_frame_bytes = None;
        s.cancelled = 0;
        // New source, maybe other storage: measure again.
        s.secs_per_frame = None;
        s.rate_mark = None;
        s.stride = 1;
        drop(s);
        self.shared.work.notify_all();
        if !old.is_empty() {
            // If no thread can be started, the closure (and the frames) are dropped right here.
            let _ = std::thread::Builder::new().name("lantern-free".into()).spawn(move || drop(old));
        }
    }

    /// Move the playhead. `direction` ±1 while playing; 0 when stopped (a click, a step or a
    /// jump: the previous direction is kept for the read order, and an unloaded playhead frame is
    /// read alone first). Called every UI frame, so it returns early when nothing changes.
    pub fn set_playhead(&self, frame: i64, direction: i64) {
        let mut s = self.shared.state.lock();
        let playing = direction != 0;
        let direction = if playing { direction.signum() } else { s.direction };
        if s.playhead == frame && s.direction == direction && s.playing == playing {
            return;
        }
        s.playhead = frame;
        s.skipped.clear();
        s.direction = direction;
        s.playing = playing;
        drop(s);
        self.shared.work.notify_all();
    }

    /// Read only every `stride`-th frame from the playhead (drop-frame playback); 1 = all.
    pub fn set_stride(&self, stride: i64) {
        let stride = stride.max(1);
        let mut s = self.shared.state.lock();
        if s.stride != stride {
            s.stride = stride;
            s.skipped.clear();
            drop(s);
            self.shared.work.notify_all();
        }
    }

    /// How many frames from `from` on (stepping by `direction`, at most `limit`, within `last`
    /// in that direction) can be shown without waiting: cached, or known missing or failed.
    pub fn ready_run(&self, from: i64, direction: i64, last: i64, limit: usize) -> usize {
        let s = self.shared.state.lock();
        let dir = if direction < 0 { -1 } else { 1 };
        let mut n = 0;
        let mut f = from;
        while n < limit && (f - last) * dir <= 0 {
            if !s.settled(f) {
                break;
            }
            n += 1;
            f += dir;
        }
        n
    }

    /// Like [`ready_run`](Self::ready_run) for playback that skips the gaps set with
    /// [`set_skip`](Self::set_skip): frames in them are passed over without counting.
    pub fn ready_run_skipping(&self, from: i64, direction: i64, last: i64, limit: usize) -> usize {
        let s = self.shared.state.lock();
        let dir = if direction < 0 { -1 } else { 1 };
        let (mut n, mut f) = (0, from);
        while n < limit && (f - last) * dir <= 0 {
            if let Some((a, b)) = s.gaps.run_at(f) {
                f = if dir > 0 { b + 1 } else { a - 1 };
                continue;
            }
            if !s.settled(f) {
                break;
            }
            n += 1;
            f += dir;
        }
        n
    }

    /// Frame numbers playback skips (empty: none). The read-ahead window then
    /// counts only the frames that are there. Called every UI frame: a list that is the same `Arc`
    /// as before changes nothing.
    pub fn set_skip(&self, gaps: Arc<Gaps>) {
        let mut s = self.shared.state.lock();
        if Arc::ptr_eq(&s.gaps, &gaps) {
            return;
        }
        s.gaps = gaps;
        s.skipped.clear();
        drop(s);
        self.shared.work.notify_all();
    }

    /// Range of frame numbers the scheduler may read.
    pub fn set_extent(&self, first: i64, last: i64) {
        let mut s = self.shared.state.lock();
        s.extent = (first.min(last), first.max(last));
        drop(s);
        self.shared.work.notify_all();
    }

    /// Frames known not to exist: the gaps in the folder's listing (replaces those given before).
    pub fn set_missing(&self, gaps: Arc<Gaps>) {
        self.shared.state.lock().listed_missing = gaps;
        self.shared.work.notify_all();
    }

    /// Forget what is known about `frames`: their files appeared, changed or went (a scanner
    /// writing or rescanning). Cached images are dropped, "missing" and "failed" cleared, and
    /// reads in flight are not kept; frames in the window are then read again (unless the listing's
    /// gaps, to be updated first with [`set_missing`](Self::set_missing), hold them). The old image
    /// stays on screen until the new one is in (the UI holds its own reference).
    pub fn refresh(&self, frames: &[i64]) {
        let mut s = self.shared.state.lock();
        let mut freed = Vec::new();
        for f in frames {
            if let Some(old) = s.cached.remove(f) {
                s.bytes -= old.byte_size();
                freed.push(old);
            }
            s.missing.remove(f);
            s.failed.remove(f);
            s.skipped.remove(f);
            if s.in_flight.contains(f) {
                s.stale.insert(*f);
            }
        }
        drop(s);
        self.shared.work.notify_all();
        drop(freed);
    }

    /// Change the RAM budget. A smaller one evicts at once (farthest from the playhead first; the
    /// playhead frame stays), freeing on a background thread, since this is called from the UI.
    pub fn set_budget(&self, bytes: usize) {
        let mut s = self.shared.state.lock();
        if s.budget == bytes {
            return;
        }
        s.budget = bytes;
        let mut freed = Vec::new();
        while s.bytes > s.budget {
            let victim = s.cached.keys().copied().filter(|&f| f != s.playhead).max_by_key(|&f| s.score(f));
            let Some(victim) = victim else { break };
            let old = s.cached.remove(&victim).expect("present");
            s.bytes -= old.byte_size();
            freed.push(old);
        }
        s.skipped.clear();
        drop(s);
        self.shared.work.notify_all();
        if !freed.is_empty() {
            let _ = std::thread::Builder::new().name("lantern-free".into()).spawn(move || drop(freed));
        }
    }

    pub fn get(&self, frame: i64) -> FrameState {
        let s = self.shared.state.lock();
        if let Some(img) = s.cached.get(&frame) {
            FrameState::Ready(img.clone())
        } else if s.in_flight.contains(&frame) {
            FrameState::Loading
        } else if s.is_missing(frame) {
            FrameState::Missing
        } else if let Some(e) = s.failed.get(&frame) {
            FrameState::Failed(e.clone())
        } else {
            FrameState::NotCached
        }
    }

    /// Cached and missing frame numbers (for the timeline).
    pub fn cached_frames(&self) -> (Vec<i64>, Gaps) {
        let s = self.shared.state.lock();
        (s.cached.keys().copied().collect(), s.listed_missing.with(s.missing.iter().map(|f| (*f, *f))))
    }

    /// Frames that are there but could not be read.
    pub fn failed_frames(&self) -> Vec<i64> {
        self.shared.state.lock().failed.keys().copied().collect()
    }

    pub fn stats(&self) -> CacheStats {
        let mut s = self.shared.state.lock();
        let now = Instant::now();
        let window = Duration::from_secs(2);
        while s.reads.front().is_some_and(|(t, _)| now - *t > window) {
            s.reads.pop_front();
        }
        let bytes: usize = s.reads.iter().map(|r| r.1).sum();
        let secs = window.as_secs_f64();
        CacheStats {
            frames: s.cached.len(),
            bytes: s.bytes,
            budget: s.budget,
            in_flight: s.in_flight.len(),
            mb_per_sec: bytes as f64 / secs / 1e6,
            frames_per_sec: s.reads.len() as f64 / secs,
            last_read: s.last_read,
            cancelled: s.cancelled,
            read_fps: s.secs_per_frame.filter(|&t| t > 0.0).map(|t| 1.0 / t),
            ahead_capacity: s.capacity().0,
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shared.state.lock().shutdown = true;
        self.shared.work.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn panic_text(p: &(dyn std::any::Any + Send)) -> &str {
    p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("no reason given")
}

fn worker(shared: Arc<Shared>) {
    loop {
        // Wait for work. A source whose frames come in runs (long-GOP movies) gets the whole run
        // claimed, so other threads go on with later runs instead of decoding the same one.
        let (epoch, frame, run, claimed, source) = {
            let mut s = shared.state.lock();
            loop {
                if s.shutdown {
                    return;
                }
                if let (Some(src), Some(f)) = (s.source.clone(), s.next_job()) {
                    if s.in_flight.is_empty() {
                        // A busy period starts: idle time before it must not count as slow reads.
                        s.rate_mark = Some(Instant::now());
                        s.rate_fresh = true;
                    }
                    let (lo, hi) = s.extent;
                    let mut run = src.run_of(f).map_or((f, f), |(a, b)| (a.max(lo).min(f), b.min(hi).max(f)));
                    if f == s.playhead && (!s.playing || s.direction > 0) {
                        // Someone waits for this very frame: straight to it and a little on; the
                        // rest of the run, before and after, is the next read. (Playing backwards
                        // wants the frames before it next.)
                        run = (f, run.1.min(f + STRAIGHT_ON));
                    }
                    let claimed: HashSet<i64> = (run.0..=run.1)
                        .filter(|x| {
                            *x == f
                                || !(s.settled(*x) || s.in_flight.contains(x))
                        })
                        .collect();
                    run.1 = claimed.iter().copied().max().unwrap_or(f); // no further than needed
                    s.in_flight.extend(claimed.iter().copied());
                    break (s.epoch, f, run, claimed, src);
                }
                shared.work.wait(&mut s);
            }
        };

        let t0 = Instant::now();
        // The first frame of the run not delivered yet: the read keeps going while it or a later
        // frame of the run is wanted.
        let progress = std::cell::Cell::new(run.0);
        let cancelled = || {
            let s = shared.state.lock();
            s.shutdown || s.epoch != epoch || !(progress.get().max(run.0)..=run.1).any(|x| s.wanted(x))
        };
        let mut got_frame = false;
        let mut deliver = |n: i64, img: Arc<RawImage>| {
            let mut freed = Vec::new();
            let mut s = shared.state.lock();
            if s.epoch != epoch {
                return; // Source changed while reading; drop the frame.
            }
            if claimed.contains(&n) {
                s.in_flight.remove(&n);
            }
            if s.stale.contains(&n) {
                // Read from the file before it changed: read it again.
                drop(s);
                drop(img);
                shared.work.notify_all();
                return;
            }
            got_frame |= n == frame;
            progress.set(progress.get().max(n + 1));
            let size = img.byte_size();
            s.record_read_rate(Instant::now());
            s.reads.push_back((Instant::now(), size));
            s.last_read = t0.elapsed();
            if s.avg_frame_bytes.is_none() && std::env::var_os("LANTERN_TRACE").is_some() {
                eprintln!("[lantern] first frame {n} read in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
            }
            s.avg_frame_bytes = Some(match s.avg_frame_bytes {
                None => size,
                Some(a) => (a * 7 + size) / 8,
            });
            // Frames of the run the cache does not want (outside the window) are dropped.
            let keep = n == frame || ((s.wanted(n) || s.fits(n)) && !s.cached.contains_key(&n));
            if !keep {
                freed.push(img);
            } else if !s.insert(n, img, &mut freed) {
                s.skipped.insert(n);
            }
            drop(s);
            drop(freed); // outside the lock
            // Window may have grown now that the frame size is known.
            shared.work.notify_all();
            if let Some(cb) = shared.notify.lock().clone() {
                cb();
            }
        };
        // A decoder that panics (on a damaged file, say) fails this frame; the thread goes on.
        let result = catch_unwind(AssertUnwindSafe(|| source.load_run(frame, run, &cancelled, &mut deliver)))
            .unwrap_or_else(|p| Err(LoadError::Failed(format!("the decoder failed on it; the file may be damaged ({})", panic_text(&*p)))));

        let mut s = shared.state.lock();
        if s.epoch != epoch {
            continue; // Source changed while reading; drop the result.
        }
        for x in &claimed {
            s.in_flight.remove(x);
        }
        let stale = s.stale.remove(&frame);
        for x in &claimed {
            s.stale.remove(x);
        }
        if stale {
            // Its file changed while it was read: whatever the read found is out of date.
            drop(s);
            shared.work.notify_all();
            continue;
        }
        match result {
            Ok(()) if got_frame => {}
            // The run ended without the requested frame (e.g. the stream ended early).
            Ok(()) | Err(LoadError::Missing) => {
                if !got_frame {
                    s.missing.insert(frame);
                }
            }
            Err(LoadError::Failed(e)) => {
                s.failed.insert(frame, e);
            }
            Err(LoadError::Cancelled) => {
                s.cancelled += 1;
            }
        }
        drop(s);
        shared.work.notify_all();
        if let Some(n) = shared.notify.lock().clone() {
            n();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, Transfer};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        first: i64,
        last: i64,
        delay: Duration,
        loads: Mutex<Vec<i64>>,
        concurrent: AtomicUsize,
        max_concurrent: AtomicUsize,
    }

    impl FrameSource for Fake {
        fn load(&self, frame: i64, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
            let c = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(c, Ordering::SeqCst);
            self.loads.lock().push(frame);
            // Simulate a chunked read: ten slices, checking for cancellation before each.
            for _ in 0..10 {
                if cancelled() {
                    self.concurrent.fetch_sub(1, Ordering::SeqCst);
                    return Err(LoadError::Cancelled);
                }
                std::thread::sleep(self.delay / 10);
            }
            self.concurrent.fetch_sub(1, Ordering::SeqCst);
            if frame < self.first || frame > self.last {
                return Err(LoadError::Missing);
            }
            let layout = PixelLayout::interleaved(1, 1, ChannelLayout::Rgb, 10, Packing::FilledA, true, 4);
            Ok(Arc::new(RawImage {
                info: ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Unknown, metadata: Metadata::default() },
                bytes: Vec::with_capacity(1000),
                file_start: 0,
                file_len: 0,
                data_offset: 0,
            }))
        }
    }

    /// A long-GOP-like source: frames come in runs of 10; producing a run takes `delay` per frame.
    struct Gop {
        len: i64,
        delay: Duration,
        runs: Mutex<Vec<(i64, i64)>>,
        concurrent: AtomicUsize,
        max_concurrent: AtomicUsize,
    }

    fn tiny() -> Arc<RawImage> {
        let layout = PixelLayout::interleaved(1, 1, ChannelLayout::Rgb, 10, Packing::FilledA, true, 4);
        Arc::new(RawImage {
            info: ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Unknown, metadata: Metadata::default() },
            bytes: Vec::with_capacity(1000),
            file_start: 0,
            file_len: 0,
            data_offset: 0,
        })
    }

    impl FrameSource for Gop {
        fn load(&self, _frame: i64, _cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
            panic!("runs only")
        }
        fn run_of(&self, frame: i64) -> Option<(i64, i64)> {
            let a = frame / self.len * self.len;
            Some((a, a + self.len - 1))
        }
        fn load_run(&self, _frame: i64, run: (i64, i64), cancelled: &dyn Fn() -> bool, deliver: &mut dyn FnMut(i64, Arc<RawImage>)) -> Result<(), LoadError> {
            let c = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent.fetch_max(c, Ordering::SeqCst);
            self.runs.lock().push(run);
            for f in run.0 / self.len * self.len..=run.1 {
                if cancelled() {
                    self.concurrent.fetch_sub(1, Ordering::SeqCst);
                    return Err(LoadError::Cancelled);
                }
                std::thread::sleep(self.delay);
                if f >= run.0 {
                    deliver(f, tiny());
                }
            }
            self.concurrent.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn runs_are_claimed_whole_and_every_wanted_frame_is_kept() {
        let src = Arc::new(Gop { len: 10, delay: Duration::from_millis(2), runs: Mutex::new(Vec::new()), concurrent: AtomicUsize::new(0), max_concurrent: AtomicUsize::new(0) });
        let loader = Loader::new(LoaderConfig { threads: 3, budget_bytes: 1000 * 61 });
        loader.set_source(src.clone(), 23);
        loader.set_extent(0, 199);
        // The clicked frame is mid-run: it comes first, those before it later.
        wait_for(|| matches!(loader.get(23), FrameState::Ready(_)));
        wait_for(|| (23..=60).all(|f| matches!(loader.get(f), FrameState::Ready(_))));
        let runs = src.runs.lock().clone();
        assert_eq!(runs[0], (23, 29), "first run: from the clicked frame");
        // Each run is decoded once; several threads work on different runs.
        let mut starts: Vec<i64> = runs.iter().map(|r| r.0).collect();
        starts.sort_unstable();
        let before = starts.len();
        starts.dedup();
        assert_eq!(starts.len(), before, "no run decoded twice: {runs:?}");
        assert!(src.max_concurrent.load(Ordering::SeqCst) >= 2, "runs in parallel");
        // Frames of a run behind the playhead are kept too (they are in the window).
        wait_for(|| matches!(loader.get(20), FrameState::Ready(_)));
    }

    #[test]
    fn a_jump_reads_its_frame_first_and_the_rest_of_a_long_run_next() {
        let gop = |delay| Arc::new(Gop { len: 200, delay: Duration::from_micros(delay), runs: Mutex::new(Vec::new()), concurrent: AtomicUsize::new(0), max_concurrent: AtomicUsize::new(0) });
        let src = gop(100);
        let loader = Loader::new(LoaderConfig { threads: 1, budget_bytes: 1000 * 1000 });
        loader.set_source(src.clone(), 0);
        loader.set_extent(0, 599);
        loader.set_playhead(350, 0);
        wait_for(|| (200..=399).all(|f| matches!(loader.get(f), FrameState::Ready(_))));
        let runs: Vec<_> = src.runs.lock().iter().copied().filter(|r| r.0 >= 200 && r.1 < 400).collect();
        assert_eq!(runs, [(350, 350 + STRAIGHT_ON), (200, 399)]);
        // Playing backwards wants the frames before the playhead: the run from its start.
        let src = gop(100);
        let loader = Loader::new(LoaderConfig { threads: 1, budget_bytes: 1000 * 1000 });
        loader.set_source(src.clone(), 0);
        loader.set_extent(0, 599);
        loader.set_playhead(350, -1);
        wait_for(|| matches!(loader.get(350), FrameState::Ready(_)));
        assert!(src.runs.lock().contains(&(200, 399)), "{:?}", src.runs.lock());
    }

    fn fake(delay_ms: u64) -> Arc<Fake> {
        Arc::new(Fake {
            first: 0,
            last: 999,
            delay: Duration::from_millis(delay_ms),
            loads: Mutex::new(Vec::new()),
            concurrent: AtomicUsize::new(0),
            max_concurrent: AtomicUsize::new(0),
        })
    }

    /// Frames whose "file" has a version: `refresh` must end up with the newest one, also when
    /// the change comes while the frame is being read.
    struct Versioned {
        version: AtomicUsize,
        delay: Duration,
    }

    impl FrameSource for Versioned {
        fn load(&self, frame: i64, _cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
            let v = self.version.load(Ordering::SeqCst);
            std::thread::sleep(self.delay);
            if frame > 20 {
                return Err(LoadError::Missing);
            }
            let layout = PixelLayout::interleaved(1, 1, ChannelLayout::Rgb, 10, Packing::FilledA, true, 4);
            Ok(Arc::new(RawImage {
                info: ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Unknown, metadata: Metadata::default() },
                bytes: Vec::with_capacity(1000),
                file_start: 0,
                file_len: v,
                data_offset: 0,
            }))
        }
    }

    #[test]
    fn refresh_reads_changed_frames_again() {
        let src = Arc::new(Versioned { version: AtomicUsize::new(1), delay: Duration::from_millis(60) });
        let loader = Loader::new(LoaderConfig { threads: 2, budget_bytes: 1 << 20 });
        loader.set_source(src.clone(), 5);
        loader.set_extent(0, 30);
        let version = |f| match loader.get(f) {
            FrameState::Ready(img) => Some(img.file_len),
            _ => None,
        };
        wait_for(|| version(5) == Some(1));
        // Changed while cached.
        src.version.store(2, Ordering::SeqCst);
        loader.refresh(&[5]);
        wait_for(|| version(5) == Some(2));
        // Changed while being read: the read in flight (version 2) must not be kept.
        loader.set_playhead(25, 0);
        wait_for(|| matches!(loader.get(25), FrameState::Missing));
        loader.set_playhead(7, 0);
        std::thread::sleep(Duration::from_millis(15));
        src.version.store(3, Ordering::SeqCst);
        loader.refresh(&[7]);
        wait_for(|| version(7).is_some());
        assert_eq!(version(7), Some(3));
        // A frame that was missing comes into being.
        loader.refresh(&[25]);
        assert!(matches!(loader.get(25), FrameState::NotCached | FrameState::Loading));
    }

    fn wait_for(cond: impl Fn() -> bool) {
        let t = Instant::now();
        while !cond() {
            assert!(t.elapsed() < Duration::from_secs(10), "timeout");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn clicked_frame_is_read_first_and_alone() {
        let src = fake(30);
        let loader = Loader::new(LoaderConfig { threads: 8, budget_bytes: 20_000 });
        loader.set_source(src.clone(), 500);
        loader.set_extent(0, 999);
        wait_for(|| matches!(loader.get(500), FrameState::Ready(_)));
        // The first read started before anything else was scheduled.
        assert_eq!(src.loads.lock()[0], 500);
        wait_for(|| loader.stats().frames >= 15);
        // After the first frame the window opens up and reads run in parallel.
        assert!(src.max_concurrent.load(Ordering::SeqCst) > 1);
    }

    #[test]
    fn stride_reads_every_kth_frame() {
        let src = fake(1);
        let loader = Loader::new(LoaderConfig { threads: 4, budget_bytes: 20_000 });
        loader.set_source(src.clone(), 100);
        loader.set_stride(3);
        loader.set_extent(0, 999);
        wait_for(|| loader.stats().in_flight == 0 && loader.stats().frames >= 15);
        let loads = src.loads.lock().clone();
        assert!(loads.iter().all(|f| (f - 100) % 3 == 0), "{loads:?}");
        assert!(loads.contains(&142), "{loads:?}"); // 14 steps ahead
    }

    #[test]
    fn read_rate_is_measured_and_ready_run_counts() {
        // 4 threads, 20 ms per frame: about 200 frames/s.
        let src = fake(20);
        let loader = Loader::new(LoaderConfig { threads: 4, budget_bytes: 200_000 });
        loader.set_source(src.clone(), 100);
        assert_eq!(loader.stats().read_fps, None);
        loader.set_extent(0, 999);
        wait_for(|| loader.stats().frames >= 60);
        let fps = loader.stats().read_fps.expect("measured");
        assert!((80.0..500.0).contains(&fps), "{fps}");
        assert_eq!(loader.stats().ahead_capacity, 149);
        assert_eq!(loader.ready_run(100, 1, 999, 20), 20);
        assert_eq!(loader.ready_run(100, 1, 104, 20), 5);
        assert_eq!(loader.ready_run(900, 1, 999, 20), 0);
    }

    #[test]
    fn respects_budget_and_prefers_ahead() {
        let src = fake(1);
        let loader = Loader::new(LoaderConfig { threads: 4, budget_bytes: 20_000 });
        loader.set_source(src.clone(), 100);
        loader.set_extent(0, 999);
        wait_for(|| loader.stats().in_flight == 0 && loader.stats().frames >= 19);
        std::thread::sleep(Duration::from_millis(50));
        let stats = loader.stats();
        assert!(stats.bytes <= 20_000, "{stats:?}");
        let (cached, _) = loader.cached_frames();
        let ahead = cached.iter().filter(|&&f| f > 100).count();
        let behind = cached.iter().filter(|&&f| f < 100).count();
        assert!(ahead > behind, "ahead {ahead} behind {behind}");
        assert!(cached.contains(&100));
    }

    #[test]
    fn smaller_budget_evicts_at_once_keeping_the_nearest() {
        let src = fake(1);
        let loader = Loader::new(LoaderConfig { threads: 4, budget_bytes: 20_000 });
        loader.set_source(src.clone(), 100);
        loader.set_extent(0, 999);
        wait_for(|| loader.stats().in_flight == 0 && loader.stats().frames >= 19);
        let frame = loader.stats().bytes / loader.stats().frames;
        // Idle with a full cache: halving the budget must still free half of it.
        loader.set_budget(10_000);
        let stats = loader.stats();
        assert!(stats.bytes <= 10_000, "{stats:?}");
        let (cached, _) = loader.cached_frames();
        assert!(cached.contains(&100) && cached.contains(&101), "{cached:?}");
        assert!(cached.iter().all(|f| (f - 100).abs() <= (10_000 / frame) as i64), "{cached:?}");
        // A larger budget fills up again.
        loader.set_budget(20_000);
        wait_for(|| loader.stats().in_flight == 0 && loader.stats().frames >= 19);
    }

    #[test]
    fn jump_cancels_stale_reads_and_reads_target_alone() {
        let src = fake(200);
        let loader = Loader::new(LoaderConfig { threads: 8, budget_bytes: 100_000 });
        loader.set_source(src.clone(), 100);
        loader.set_extent(0, 999);
        wait_for(|| matches!(loader.get(100), FrameState::Ready(_)));
        // Pre-reading ahead is now running on all threads.
        wait_for(|| loader.stats().in_flight == 8);

        let t = Instant::now();
        loader.set_playhead(700, 0);
        // Within about one chunk (20 ms) every stale read gives up and only the target is read.
        wait_for(|| loader.stats().in_flight == 1 && src.concurrent.load(Ordering::SeqCst) == 1);
        assert!(t.elapsed() < Duration::from_millis(150), "stale reads took {:?} to stop", t.elapsed());
        assert!(matches!(loader.get(700), FrameState::Loading));
        assert!(loader.stats().cancelled >= 7);

        wait_for(|| matches!(loader.get(700), FrameState::Ready(_)));
        // Once the target has landed, pre-reading around it resumes in parallel.
        wait_for(|| loader.stats().in_flight > 1);
        assert!(loader.cached_frames().0.contains(&700));
    }

    #[test]
    fn playing_onto_an_unloaded_frame_keeps_reading_ahead() {
        let src = fake(200);
        let loader = Loader::new(LoaderConfig { threads: 8, budget_bytes: 100_000 });
        loader.set_source(src.clone(), 100);
        loader.set_extent(0, 999);
        wait_for(|| matches!(loader.get(100), FrameState::Ready(_)));
        wait_for(|| loader.stats().in_flight == 8);

        // Playback reaches a frame that is not loaded (a late frame in "start now"). Reads far
        // from it stop, but the frames after it are read alongside it rather than after it.
        loader.set_playhead(700, 1);
        wait_for(|| loader.stats().cancelled >= 7);
        wait_for(|| loader.stats().in_flight > 1);
        assert!(matches!(loader.get(700), FrameState::Loading), "700 still loading while others are read");
        wait_for(|| matches!(loader.get(701), FrameState::Ready(_)) && matches!(loader.get(700), FrameState::Ready(_)));
    }

    #[test]
    fn a_panic_in_a_decoder_fails_the_frame_not_the_thread() {
        struct Panics(Arc<Fake>);
        impl FrameSource for Panics {
            fn load(&self, frame: i64, cancelled: &dyn Fn() -> bool) -> Result<Arc<RawImage>, LoadError> {
                assert!(!(10..20).contains(&frame), "bad table");
                self.0.load(frame, cancelled)
            }
        }
        // Ten such frames and two threads: all the others are still read.
        let loader = Loader::new(LoaderConfig { threads: 2, budget_bytes: 1_000_000 });
        loader.set_source(Arc::new(Panics(fake(0))), 5);
        loader.set_extent(0, 40);
        wait_for(|| (0..=40).all(|f| matches!(loader.get(f), FrameState::Ready(_)) != (10..20).contains(&f)) && loader.failed_frames().len() == 10);
        assert!(matches!(loader.get(10), FrameState::Failed(e) if e.contains("bad table")));
    }

    #[test]
    fn missing_frames_are_recorded() {
        let src = fake(0);
        let loader = Loader::new(LoaderConfig { threads: 2, budget_bytes: 10_000 });
        loader.set_source(src, 995);
        loader.set_extent(990, 1005);
        wait_for(|| matches!(loader.get(1001), FrameState::Missing));
    }
    #[test]
    fn a_long_gap_does_not_use_up_the_read_window_when_it_is_skipped() {
        // Frames 50..=900 are missing. Playing on from 49 with the gap skipped, the window is the
        // frames that are there: 901 and on are read, nothing inside the gap.
        let src = fake(0);
        let loader = Loader::new(LoaderConfig { threads: 2, budget_bytes: 20_000 });
        let gaps = Arc::new(Gaps::from_runs(vec![(50, 900)]));
        loader.set_skip(gaps.clone());
        loader.set_source(src.clone(), 49);
        loader.set_missing(gaps);
        loader.set_extent(0, 999);
        wait_for(|| matches!(loader.get(49), FrameState::Ready(_)));
        loader.set_playhead(49, 1);
        wait_for(|| (901..=905).all(|f| matches!(loader.get(f), FrameState::Ready(_))));
        assert!(src.loads.lock().iter().all(|f| !(50..=900).contains(f)), "{:?}", src.loads.lock());
        // Counting ready frames passes over the gap: 49 and 901..=905 are six frames.
        assert_eq!(loader.ready_run_skipping(49, 1, 905, 100), 6);
        assert_eq!(loader.ready_run(49, 1, 905, 1000), 857, "counting the numbers in the gap too");
    }
}
