//! A sound file's waveform: the lowest and highest sample of every short stretch of time, per
//! channel, read once on a background thread and kept as a pyramid so any zoom draws from a
//! few thousand values.
//!
//! The UI never waits: [`Waveform::peaks`] gives what has been read so far (it grows while the
//! file is being decoded), and the thread stops when the waveform is dropped.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lantern_movie::{AudioDecoder, Input};
use parking_lot::Mutex;

/// Each level holds one entry per this many entries of the level below.
const FACTOR: usize = 4;
/// Samples decoded between hand-overs to the UI.
const CHUNK: usize = 1 << 20;

/// Full scale in the stored values (a sample of ±1.0).
pub const FULL: i16 = i16::MAX;

/// What has been read of a stream so far.
#[derive(Debug, Default)]
pub struct Peaks {
    /// Samples per second (the stream's own rate).
    pub rate: u32,
    /// One short name per channel ("FL", "FR", ... or "1", "2", ...).
    pub names: Vec<String>,
    /// Samples per entry of level 0.
    pub bucket: usize,
    /// File time of the first sample (seconds).
    pub start: f64,
    /// Per channel, per level: (lowest, highest) sample of each entry, scaled to ±[`FULL`];
    /// rounded outwards, so a peak is never hidden. A sample at full scale reads as `±FULL`.
    levels: Vec<Vec<Vec<[i16; 2]>>>,
    /// Highest absolute sample per channel (1.0 = full scale).
    pub peak: Vec<f32>,
    /// Samples at or beyond full scale, per channel.
    pub clipped: Vec<u64>,
    /// Samples read per channel.
    pub samples: u64,
    /// Samples expected (from the file's duration), if known.
    pub expected: Option<u64>,
    pub done: bool,
    pub error: Option<String>,
}

impl Peaks {
    pub fn channels(&self) -> usize {
        self.levels.len()
    }

    /// Seconds read so far.
    pub fn duration(&self) -> f64 {
        if self.rate == 0 { 0.0 } else { self.samples as f64 / self.rate as f64 }
    }

    /// Share of the file read (0..1), if its length is known.
    pub fn progress(&self) -> Option<f64> {
        if self.done {
            return Some(1.0);
        }
        self.expected.filter(|e| *e > 0).map(|e| (self.samples as f64 / e as f64).min(1.0))
    }

    /// Lowest and highest sample of channel `ch` from file time `t0` to `t1` (seconds), as
    /// fractions of full scale; `None` where nothing has been read (yet).
    pub fn range(&self, ch: usize, t0: f64, t1: f64) -> Option<(f32, f32)> {
        let levels = self.levels.get(ch)?;
        if self.rate == 0 || self.bucket == 0 || t1 <= t0 {
            return None;
        }
        let s0 = ((t0 - self.start) * self.rate as f64).max(0.0);
        let s1 = ((t1 - self.start) * self.rate as f64).max(0.0);
        // The coarsest level whose entries are still no wider than the stretch asked for.
        let span = (s1 - s0).max(1.0);
        let mut level = 0;
        let mut size = self.bucket as f64;
        while level + 1 < levels.len() && size * (FACTOR as f64) <= span {
            level += 1;
            size *= FACTOR as f64;
        }
        let entries = &levels[level];
        let a = (s0 / size).floor() as usize;
        let b = ((s1 / size).ceil() as usize).max(a + 1).min(entries.len());
        if a >= b {
            return None;
        }
        let (mut lo, mut hi) = (i16::MAX, i16::MIN);
        for e in &entries[a..b] {
            lo = lo.min(e[0]);
            hi = hi.max(e[1]);
        }
        Some((lo as f32 / FULL as f32, hi as f32 / FULL as f32))
    }

    /// Did channel `ch` reach full scale between `t0` and `t1`?
    pub fn clips(&self, ch: usize, t0: f64, t1: f64) -> bool {
        self.range(ch, t0, t1).is_some_and(|(lo, hi)| lo <= -1.0 || hi >= 1.0)
    }

    /// Add level-0 entries of every channel (`new[ch]`) and the levels above them.
    fn append(&mut self, new: &mut [Vec<[i16; 2]>]) {
        for (levels, add) in self.levels.iter_mut().zip(new.iter_mut()) {
            levels[0].append(add);
            grow(levels, false);
        }
    }
}

/// Build the levels above level 0 as far as whole groups allow (`last`: also the incomplete group
/// at the end, once the stream has ended).
fn grow(levels: &mut Vec<Vec<[i16; 2]>>, last: bool) {
    let mut l = 0;
    loop {
        let below = levels[l].len();
        if below <= 1 {
            break;
        }
        if levels.len() == l + 1 {
            levels.push(Vec::new());
        }
        let (lower, upper) = levels.split_at_mut(l + 1);
        let (lower, upper) = (&lower[l], &mut upper[0]);
        // An incomplete last entry from before is redone.
        if upper.last().is_some() && upper.len() * FACTOR > below {
            upper.pop();
        }
        while upper.len() * FACTOR < below {
            let from = upper.len() * FACTOR;
            let to = (from + FACTOR).min(below);
            if to - from < FACTOR && !last {
                break;
            }
            let group = &lower[from..to];
            upper.push([group.iter().map(|e| e[0]).min().unwrap_or(0), group.iter().map(|e| e[1]).max().unwrap_or(0)]);
        }
        l += 1;
    }
}

/// A waveform being read (or read) on its own thread.
pub struct Waveform {
    peaks: Arc<Mutex<Peaks>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Waveform {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Waveform {
    /// Start reading audio stream `stream` of `input`; `repaint` is called whenever more has been
    /// read. Returns at once.
    pub fn start(input: Input, stream: usize, repaint: Arc<dyn Fn() + Send + Sync>) -> Waveform {
        let peaks = Arc::new(Mutex::new(Peaks::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p, c) = (peaks.clone(), cancel.clone());
        let spawned = std::thread::Builder::new().name("lantern-waveform".into()).spawn(move || {
            let r = read(&input, stream, &p, &c, &*repaint);
            let mut peaks = p.lock();
            peaks.done = true;
            if let Err(e) = r {
                peaks.error = Some(e);
            }
            drop(peaks);
            repaint();
        });
        if let Err(e) = spawned {
            let mut p = peaks.lock();
            (p.done, p.error) = (true, Some(e.to_string()));
        }
        Waveform { peaks, cancel }
    }

    /// What has been read so far (lock briefly: the reading thread adds to it).
    pub fn peaks(&self) -> parking_lot::MutexGuard<'_, Peaks> {
        self.peaks.lock()
    }
}

/// Samples per level-0 entry for `rate`: about a millisecond (64 at 48 kHz, 128 at 96 kHz).
fn bucket_for(rate: u32) -> usize {
    ((rate as usize) / 1000).max(16).next_power_of_two()
}

fn to_code(v: f32, up: bool) -> i16 {
    let x = v.clamp(-1.0, 1.0) * FULL as f32;
    (if up { x.ceil() } else { x.floor() }).clamp(-(FULL as f32), FULL as f32) as i16
}

fn read(input: &Input, stream: usize, peaks: &Mutex<Peaks>, cancel: &AtomicBool, repaint: &dyn Fn()) -> Result<(), String> {
    let mut d = AudioDecoder::open_native(input.clone(), stream).map_err(|e| e.to_string())?;
    let (rate, channels) = d.output();
    let ch = channels as usize;
    let bucket = bucket_for(rate);
    {
        let mut p = peaks.lock();
        p.rate = rate;
        p.names = d.info().channel_names.clone();
        p.names.resize_with(ch, String::new);
        for (i, n) in p.names.iter_mut().enumerate() {
            if n.is_empty() {
                *n = (i + 1).to_string();
            }
        }
        p.bucket = bucket;
        p.start = d.start();
        p.levels = vec![vec![Vec::new()]; ch];
        p.peak = vec![0.0; ch];
        p.clipped = vec![0; ch];
        p.expected = d.duration().map(|s| (s * rate as f64).round() as u64);
    }
    let mut buf: Vec<f32> = Vec::with_capacity(CHUNK * ch);
    // The entry being filled, per channel, and how many samples it has.
    let mut cur = vec![[f32::MAX, f32::MIN]; ch];
    let mut in_cur = 0usize;
    let mut new: Vec<Vec<[i16; 2]>> = vec![Vec::new(); ch];
    let mut peak = vec![0f32; ch];
    let mut clipped = vec![0u64; ch];
    let mut samples = 0u64;
    let mut pending = 0usize;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        buf.clear();
        let more = d.read(&mut buf).map_err(|e| e.to_string())?;
        for frame in buf.chunks_exact(ch) {
            for (c, &v) in frame.iter().enumerate() {
                let e = &mut cur[c];
                e[0] = e[0].min(v);
                e[1] = e[1].max(v);
                let a = v.abs();
                peak[c] = peak[c].max(a);
                if a >= 1.0 {
                    clipped[c] += 1;
                }
            }
            in_cur += 1;
            if in_cur == bucket {
                for (c, e) in cur.iter_mut().enumerate() {
                    new[c].push([to_code(e[0], false), to_code(e[1], true)]);
                    *e = [f32::MAX, f32::MIN];
                }
                in_cur = 0;
            }
        }
        let n = buf.len() / ch;
        samples += n as u64;
        pending += n;
        if !more {
            if in_cur > 0 {
                for (c, e) in cur.iter().enumerate() {
                    new[c].push([to_code(e[0], false), to_code(e[1], true)]);
                }
            }
            let mut p = peaks.lock();
            p.append(&mut new);
            for levels in &mut p.levels {
                grow(levels, true);
            }
            (p.peak, p.clipped, p.samples) = (peak, clipped, samples);
            return Ok(());
        }
        if pending >= CHUNK {
            pending = 0;
            let mut p = peaks.lock();
            p.append(&mut new);
            p.peak.clone_from(&peak);
            p.clipped.clone_from(&clipped);
            p.samples = samples;
            drop(p);
            repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peaks(rate: u32, bucket: usize, base: Vec<[i16; 2]>) -> Peaks {
        let mut levels = vec![base];
        grow(&mut levels, true);
        Peaks { rate, bucket, levels: vec![levels], names: vec!["1".into()], ..Default::default() }
    }

    #[test]
    fn levels_keep_the_extremes() {
        // 10 entries: every level above holds the min and max of its group of 4.
        let base: Vec<[i16; 2]> = (0..10).map(|i| [-(i as i16), i as i16]).collect();
        let p = peaks(1000, 10, base);
        assert_eq!(p.levels[0][1], vec![[-3, 3], [-7, 7], [-9, 9]]);
        assert_eq!(p.levels[0][2], vec![[-9, 9]]);
        // 100 samples = 10 entries of 10: the whole range, and the part from entry 2 to 4.
        let full = FULL as f32;
        assert_eq!(p.range(0, 0.0, 0.1), Some((-9.0 / full, 9.0 / full)));
        assert_eq!(p.range(0, 0.02, 0.05), Some((-4.0 / full, 4.0 / full)));
        assert_eq!(p.range(0, 0.2, 0.3), None, "after the end");
    }

    #[test]
    fn growing_in_steps_matches_growing_at_once() {
        let base: Vec<[i16; 2]> = (0..1000).map(|i| [-((i * 7919 % 1000) as i16), (i * 104_729 % 1000) as i16]).collect();
        let mut once = vec![base.clone()];
        grow(&mut once, true);
        let mut steps: Vec<Vec<[i16; 2]>> = vec![Vec::new()];
        for part in base.chunks(37) {
            steps[0].extend_from_slice(part);
            grow(&mut steps, false);
        }
        grow(&mut steps, true);
        assert_eq!(once, steps);
    }

    #[test]
    fn codes_round_outwards_and_mark_full_scale() {
        assert_eq!((to_code(-1.0, false), to_code(1.0, true)), (-FULL, FULL));
        assert_eq!((to_code(-2.0, false), to_code(2.0, true)), (-FULL, FULL));
        assert_eq!(to_code(0.00001, true), 1);
        assert_eq!(to_code(-0.00001, false), -1);
        assert_eq!(bucket_for(48_000), 64);
        assert_eq!(bucket_for(96_000), 128);
        assert_eq!(bucket_for(8_000), 16);
    }

    #[test]
    fn reads_a_wav() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lantern-movie/tests/fixtures/bwf_48k_stereo.wav");
        let w = Waveform::start(Input::file(&path), 0, Arc::new(|| {}));
        let t = std::time::Instant::now();
        while !w.peaks().done {
            assert!(t.elapsed().as_secs() < 20, "reading took too long");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let p = w.peaks();
        assert_eq!(p.error, None);
        assert_eq!((p.rate, p.channels(), p.bucket), (48_000, 2, 64));
        assert!(p.samples > 0 && p.progress() == Some(1.0));
        // A plain WAV does not say which channel is which.
        assert_eq!(p.names, vec!["1", "2"]);
        let whole = p.range(0, 0.0, p.duration()).unwrap();
        assert!(whole.0 <= whole.1);
        assert!(p.peak.iter().all(|v| (0.0..=1.0).contains(v)));
    }
}
