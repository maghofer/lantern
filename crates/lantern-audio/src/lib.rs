//! Audio output and the playback clock.
//!
//! A [`Player`] owns two threads:
//! - the **render thread** opens the default output device (WASAPI shared mode, the device's own
//!   rate and channel count, 32-bit float), fills its buffer every period and publishes the clock:
//!   the source time of the sample being heard now;
//! - the **feeder thread** pulls samples from an [`AudioSource`] about a second ahead into a
//!   queue, and seeks the source when playback restarts elsewhere.
//!
//! Nothing here blocks the caller: the device and the source open on those threads, and every
//! method only sets a flag or reads a value. Knows nothing about files or FFmpeg; the caller
//! provides the source (a decoder from `lantern-movie`, through `lantern-media`).
//!
//! **Clock:** the render thread counts the samples it handed to the device; minus those still
//! queued there (`GetCurrentPadding`) and the stream latency, that is the sample being heard.
//! While the queue runs dry (decoding fell behind) the count stops, so the clock waits too and
//! picture and sound stay together. After the source ends, silence keeps the clock going.
//!
//! **Spans** ([`Player::play_span`]): a short piece (one frame when stepping) is queued with
//! fades at both ends, played once, and the player stops by itself.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

#[cfg(windows)]
mod wasapi;

/// Samples for the output, from a movie's audio stream or a WAV file.
pub trait AudioSource: Send {
    /// Continue from `seconds` (the source's own timeline).
    fn seek(&mut self, seconds: f64);
    /// Append the next samples (interleaved, in the output's rate and channel count). `false`
    /// when the source has ended (silence follows).
    fn read(&mut self, out: &mut Vec<f32>) -> bool;
}

/// Opens the source on the feeder thread, once the output format (rate, channels) is known.
pub type SourceOpener = Box<dyn FnOnce(u32, u16) -> Result<Box<dyn AudioSource>, String> + Send>;

/// Output format: sample rate and channels.
pub type Format = (u32, u16);

/// Queued ahead by the feeder (seconds of audio).
const AHEAD: f64 = 1.0;
/// Queued before the device starts (seconds): enough to ride out a slow first decode.
const PREFILL: f64 = 0.15;
/// Fade at both ends of a span (seconds), so it starts and stops without a click.
const SPAN_FADE: f64 = 0.003;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Stopped,
    /// Waiting for the queue to fill, then starting the device.
    Starting,
    Running,
    Paused,
}

struct Control {
    mode: Mode,
    /// Bumped by every [`Player::play_from`] and new source; the feeder seeks when it changes.
    generation: u64,
    /// Where playback (re)starts, in source seconds.
    at: f64,
    queue: VecDeque<f32>,
    /// The generation the queue's samples belong to.
    queue_generation: u64,
    /// The source has nothing more for `queue_generation`.
    ended: bool,
    /// A source is attached and open.
    source_ready: bool,
    /// This generation is a span: its length in sample frames (`None`: play on).
    span: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
struct Clock {
    /// Source seconds heard at `at`.
    pos: f64,
    at: Instant,
    /// Samples are flowing (not paused, not starved): the clock runs on between updates.
    running: bool,
}

struct Shared {
    control: Mutex<Control>,
    /// Wakes the feeder (new generation, room in the queue, new source).
    feed: Condvar,
    clock: Mutex<Option<Clock>>,
    format: Mutex<Option<Format>>,
    format_ready: Condvar,
    error: Mutex<Option<String>>,
    /// Volume 0..=1 as `f32` bits.
    volume: AtomicU32,
    muted: AtomicBool,
    quit: AtomicBool,
}

impl Shared {
    fn set_error(&self, e: String) {
        *self.error.lock() = Some(e);
    }

    /// Linear gain for the samples (volume squared: closer to how loudness is heard).
    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            return 0.0;
        }
        let v = f32::from_bits(self.volume.load(Ordering::Relaxed));
        v * v
    }
}

pub struct Player {
    shared: Arc<Shared>,
    render: Option<JoinHandle<()>>,
    /// The feeder of the current source and its stop flag.
    feeder: Option<(JoinHandle<()>, Arc<AtomicBool>)>,
}

impl Player {
    /// Start opening the default output device in the background. Returns at once.
    pub fn new() -> Player {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                mode: Mode::Stopped,
                generation: 0,
                at: 0.0,
                queue: VecDeque::new(),
                queue_generation: 0,
                ended: false,
                source_ready: false,
                span: None,
            }),
            feed: Condvar::new(),
            clock: Mutex::new(None),
            format: Mutex::new(None),
            format_ready: Condvar::new(),
            error: Mutex::new(None),
            volume: AtomicU32::new(1.0f32.to_bits()),
            muted: AtomicBool::new(false),
            quit: AtomicBool::new(false),
        });
        let s = shared.clone();
        let render = std::thread::Builder::new().name("lantern-audio-out".into()).spawn(move || render_thread(s)).ok();
        Player { shared, render, feeder: None }
    }

    /// The output format, once the device is open.
    pub fn format(&self) -> Option<Format> {
        *self.shared.format.lock()
    }

    /// Why there is no sound, if something failed (no device, the source did not open).
    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().clone()
    }

    /// Play from `open`'s source from now on (stopped until [`Self::play_from`]). The source is
    /// opened on the feeder thread. `None` detaches any source (silence).
    pub fn set_source(&mut self, open: Option<SourceOpener>) {
        if let Some((handle, stop)) = self.feeder.take() {
            stop.store(true, Ordering::Relaxed);
            self.shared.feed.notify_all();
            // The feeder only checks between reads; it ends on its own (a decode is short).
            drop(handle);
        }
        {
            let mut c = self.shared.control.lock();
            c.mode = Mode::Stopped;
            c.generation += 1;
            c.queue.clear();
            c.ended = false;
            c.source_ready = false;
        }
        *self.shared.clock.lock() = None;
        let Some(open) = open else { return };
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (self.shared.clone(), stop.clone());
        if let Ok(h) = std::thread::Builder::new().name("lantern-audio-feed".into()).spawn(move || feeder_thread(s, st, open)) {
            self.feeder = Some((h, stop));
        }
    }

    /// Is a source attached and open (so [`Self::play_from`] will make sound)?
    pub fn has_source(&self) -> bool {
        self.shared.control.lock().source_ready
    }

    /// Start playing at `seconds` (source timeline): the queue refills from there and the device
    /// starts once enough is decoded. [`Self::position`] is `None` until then.
    pub fn play_from(&self, seconds: f64) {
        self.start(seconds, None);
    }

    /// Play `length` seconds from `seconds` once (faded in and out), then stop: the sound of one
    /// frame when stepping. Starts after the decode, like [`Self::play_from`].
    pub fn play_span(&self, seconds: f64, length: f64) {
        let Some((rate, _)) = self.format() else { return };
        self.start(seconds, Some(((length * rate as f64).round() as usize).max(1)));
    }

    fn start(&self, seconds: f64, span: Option<usize>) {
        {
            let mut c = self.shared.control.lock();
            c.generation += 1;
            c.at = seconds;
            c.queue.clear();
            c.ended = false;
            c.span = span;
            c.mode = Mode::Starting;
        }
        *self.shared.clock.lock() = None;
        self.shared.feed.notify_all();
    }

    /// Hold the sound (and the clock) where it is.
    pub fn pause(&self) {
        let mut c = self.shared.control.lock();
        if c.mode == Mode::Running {
            c.mode = Mode::Paused;
        }
    }

    /// Continue after [`Self::pause`].
    pub fn resume(&self) {
        let mut c = self.shared.control.lock();
        if c.mode == Mode::Paused {
            c.mode = Mode::Running;
        }
    }

    pub fn stop(&self) {
        self.shared.control.lock().mode = Mode::Stopped;
        *self.shared.clock.lock() = None;
    }

    /// Is sound playing or about to (not stopped)?
    pub fn is_active(&self) -> bool {
        self.shared.control.lock().mode != Mode::Stopped
    }

    pub fn is_paused(&self) -> bool {
        self.shared.control.lock().mode == Mode::Paused
    }

    /// The source time being heard now, in seconds. `None` while stopped or still starting.
    pub fn position(&self) -> Option<f64> {
        let c = (*self.shared.clock.lock())?;
        if !c.running {
            return Some(c.pos);
        }
        // Between the render thread's updates (one device period, ~10 ms) the clock runs on;
        // never further than a few periods, in case updates stop.
        Some(c.pos + c.at.elapsed().min(Duration::from_millis(40)).as_secs_f64())
    }

    /// Volume 0..=1 (applied at once).
    pub fn set_volume(&self, volume: f32) {
        self.shared.volume.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume.load(Ordering::Relaxed))
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        self.shared.feed.notify_all();
        self.shared.format_ready.notify_all();
        if let Some((_, stop)) = &self.feeder {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(h) = self.render.take() {
            let _ = h.join();
        }
    }
}

/// Decode ahead into the queue; seek on every new generation.
fn feeder_thread(shared: Arc<Shared>, stop: Arc<AtomicBool>, open: SourceOpener) {
    let quit = || stop.load(Ordering::Relaxed) || shared.quit.load(Ordering::Relaxed);
    // The output format first (the device may still be opening).
    let format = {
        let mut f = shared.format.lock();
        loop {
            if let Some(f) = *f {
                break f;
            }
            if quit() || shared.error.lock().is_some() {
                return;
            }
            shared.format_ready.wait_for(&mut f, Duration::from_millis(50));
        }
    };
    let mut source = match open(format.0, format.1) {
        Ok(s) => s,
        Err(e) => {
            shared.set_error(e);
            return;
        }
    };
    let ahead = (AHEAD * format.0 as f64) as usize * format.1 as usize;
    let mut seen = u64::MAX;
    {
        let mut c = shared.control.lock();
        if quit() {
            return;
        }
        c.source_ready = true;
    }
    let mut chunk = Vec::new();
    loop {
        let at = {
            let mut c = shared.control.lock();
            loop {
                if quit() {
                    return;
                }
                let active = c.mode != Mode::Stopped;
                if active && c.generation != seen {
                    break Some((c.generation, c.at));
                }
                if active && !c.ended && c.queue.len() < ahead {
                    break None;
                }
                shared.feed.wait_for(&mut c, Duration::from_millis(50));
            }
        };
        if let Some((generation, t)) = at {
            source.seek(t);
            seen = generation;
            let mut c = shared.control.lock();
            if c.generation == generation {
                c.queue.clear();
                c.queue_generation = generation;
                c.ended = false;
            }
            continue;
        }
        chunk.clear();
        let more = source.read(&mut chunk);
        let mut c = shared.control.lock();
        if c.generation == seen {
            match c.span {
                None => {
                    c.queue.extend(chunk.iter().copied());
                    c.ended |= !more;
                }
                Some(len) => {
                    // A span: up to its length, faded; then it has ended.
                    let ch = format.1 as usize;
                    let have = c.queue.len() / ch;
                    let take = (chunk.len() / ch).min(len.saturating_sub(have));
                    let fade = ((SPAN_FADE * format.0 as f64) as usize).clamp(1, len.div_ceil(2));
                    for i in 0..take {
                        let g = span_gain(have + i, len, fade);
                        c.queue.extend(chunk[i * ch..(i + 1) * ch].iter().map(|s| s * g));
                    }
                    c.ended |= !more || have + take >= len;
                }
            }
        }
    }
}

#[cfg(windows)]
fn render_thread(shared: Arc<Shared>) {
    if let Err(e) = wasapi::run(&shared) {
        shared.set_error(e);
        shared.format_ready.notify_all();
    }
}

#[cfg(not(windows))]
fn render_thread(shared: Arc<Shared>) {
    shared.set_error("no audio output on this platform".into());
    shared.format_ready.notify_all();
}

/// Gain of sample frame `i` of a span of `len` frames: a linear fade over `fade` frames at both
/// ends.
fn span_gain(i: usize, len: usize, fade: usize) -> f32 {
    let from_end = len - 1 - i.min(len - 1);
    (i.min(from_end) as f32 + 0.5).min(fade as f32) / fade as f32
}

/// What the render thread does with the queue this period: how many sample frames to write,
/// and whether the source ran dry (not ended: decoding fell behind). A span ends with nothing
/// (the render thread stops once the device has played it out).
fn take_frames(c: &mut Control, room: usize, channels: usize, out: &mut Vec<f32>) -> (usize, bool) {
    let have = c.queue.len() / channels;
    let n = have.min(room);
    out.clear();
    out.extend(c.queue.drain(..n * channels));
    if n < room && c.ended && c.span.is_some() {
        return (n, false);
    }
    if n < room && c.ended {
        // After the end: silence, and the clock goes on.
        out.resize(room * channels, 0.0);
        return (room, false);
    }
    (n, n < room)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control() -> Control {
        Control { mode: Mode::Running, generation: 1, at: 0.0, queue: VecDeque::new(), queue_generation: 1, ended: false, source_ready: true, span: None }
    }

    #[test]
    fn frames_come_from_the_queue_then_silence_after_the_end() {
        let mut c = control();
        c.queue.extend([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        let mut out = Vec::new();
        assert_eq!(take_frames(&mut c, 2, 2, &mut out), (2, false));
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        // One frame left, room for three, source still decoding: starved.
        assert_eq!(take_frames(&mut c, 3, 2, &mut out), (1, true));
        assert_eq!(out, [5.0, 6.0]);
        c.ended = true;
        assert_eq!(take_frames(&mut c, 3, 2, &mut out), (3, false));
        assert_eq!(out, [0.0; 6]);
    }

    #[test]
    fn a_span_ends_without_silence_and_fades() {
        let mut c = control();
        c.span = Some(3);
        c.queue.extend([1.0, 2.0, 3.0]);
        c.ended = true;
        let mut out = Vec::new();
        assert_eq!(take_frames(&mut c, 5, 1, &mut out), (3, false));
        assert_eq!(take_frames(&mut c, 5, 1, &mut out), (0, false), "no silence after a span");
        // Fades: symmetric, full in the middle, never zero at the ends.
        let g: Vec<f32> = (0..10).map(|i| span_gain(i, 10, 3)).collect();
        assert_eq!(g, [0.5 / 3.0, 1.5 / 3.0, 2.5 / 3.0, 1.0, 1.0, 1.0, 1.0, 2.5 / 3.0, 1.5 / 3.0, 0.5 / 3.0]);
        assert_eq!(span_gain(0, 1, 1), 0.5);
    }

    /// A quiet tone, endless.
    struct Tone(u32, u16, u64);

    impl AudioSource for Tone {
        fn seek(&mut self, seconds: f64) {
            self.2 = (seconds * self.0 as f64) as u64;
        }
        fn read(&mut self, out: &mut Vec<f32>) -> bool {
            for _ in 0..480 {
                let v = (self.2 as f32 * 440.0 * std::f32::consts::TAU / self.0 as f32).sin() * 0.05;
                out.extend(std::iter::repeat_n(v, self.1 as usize));
                self.2 += 1;
            }
            true
        }
    }

    /// On the real output device: a span starts, is heard, and stops by itself.
    #[test]
    #[ignore = "needs an audio output device"]
    fn span_plays_once_and_stops_on_the_device() {
        let mut p = Player::new();
        p.set_source(Some(Box::new(|rate, ch| Ok(Box::new(Tone(rate, ch, 0)) as Box<dyn AudioSource>))));
        let t0 = Instant::now();
        while !p.has_source() {
            assert!(p.error().is_none(), "{:?}", p.error());
            assert!(t0.elapsed() < Duration::from_secs(5), "no device");
            std::thread::sleep(Duration::from_millis(5));
        }
        let t0 = Instant::now();
        p.play_span(10.0, 0.04);
        let mut heard = None;
        while p.is_active() {
            heard = heard.or(p.position());
            assert!(t0.elapsed() < Duration::from_secs(2), "the span did not stop");
            std::thread::sleep(Duration::from_millis(1));
        }
        let took = t0.elapsed();
        let heard = heard.expect("the clock ran while the span played");
        assert!((10.0..10.1).contains(&heard), "heard {heard}");
        eprintln!("span: first heard at {heard:.3} s, stopped after {:.0} ms", took.as_secs_f64() * 1000.0);
    }

    #[test]
    fn gain_follows_volume_and_mute() {
        let p = Player::new();
        p.set_volume(0.5);
        assert_eq!(p.shared.gain(), 0.25);
        p.set_muted(true);
        assert_eq!(p.shared.gain(), 0.0);
        p.set_volume(3.0);
        assert_eq!(p.volume(), 1.0);
    }
}
