//! Following media that is still being written: a scanner filling a folder with frames, or
//! recording an MXF, while someone checks the scan.
//!
//! **The storage is never listed again.** A sequence's folder is watched with change
//! notifications (one waiting request; free while nothing changes), and single files are looked
//! up now and then as a fallback (one small request each: the frame after the last one, and the
//! newest frame while it may still be written). A movie is followed by asking its size once a
//! second. Frames are only read when they are looked at, as always.
//!
//! **A frame is used once it is complete**: when a later frame has appeared since it last
//! changed (scanners write in order), or when its size and time have not changed for
//! [`SETTLE`]. Until then it is outside the range the loader reads, so a half-written file is
//! never read (or copied to the SSD tier). A frame written again in place (a rescan) is read
//! again once it is complete; one that is deleted becomes a gap.
//!
//! **When to watch** ([`WatchMode`]): `Auto` listens for a minute after opening and keeps
//! following while frames keep coming (until [`AUTO_IDLE`] without any); `Always` watches until
//! the session closes; `Off` never. A session can be switched on or off by hand
//! ([`crate::Session::set_watching`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use lantern_cache::Loader;
use lantern_core::Gaps;
use lantern_seq::{Changes, DirChange, DirWatch, SeqPattern, stat_fresh};
use parking_lot::Mutex;

use crate::movie::{Grown, MovieSource};
use crate::{ScanInfo, SsdFrames};

/// A frame whose size and time stayed the same this long is complete (when no later frame has
/// appeared to say so sooner).
pub const SETTLE: Duration = Duration::from_millis(1500);
/// `Auto`: how long to listen after opening for signs that the media is being written.
pub const AUTO_LISTEN: Duration = Duration::from_secs(60);
/// `Auto`: stop following after this long without a new or changed frame.
pub const AUTO_IDLE: Duration = Duration::from_secs(10 * 60);
/// Looking for the next frame by name: how often with change notifications working (a safety
/// net for servers that drop them) and without.
const PROBE_WITH_NOTES: Duration = Duration::from_secs(5);
const PROBE_ALONE: Duration = Duration::from_secs(1);
/// How often a movie's size is asked.
const MOVIE_POLL: Duration = Duration::from_secs(1);
/// At most this many new frames are looked up by name in one go.
const PROBE_MAX: usize = 4096;

/// When to follow media that may still be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchMode {
    Off,
    Auto,
    Always,
}

static WATCH_MODE: AtomicU8 = AtomicU8::new(1);

/// The default for sessions (a setting). Applies to running sessions at once.
pub fn set_watch_mode(mode: WatchMode) {
    WATCH_MODE.store(mode as u8, Ordering::Relaxed);
}

pub fn watch_mode() -> WatchMode {
    match WATCH_MODE.load(Ordering::Relaxed) {
        0 => WatchMode::Off,
        2 => WatchMode::Always,
        _ => WatchMode::Auto,
    }
}

/// Following a growing sequence or movie, for the UI (part of [`ScanInfo`]).
#[derive(Clone, Debug, Default)]
pub struct Live {
    /// Watching for new frames now.
    pub watching: bool,
    /// New or changed frames have come in while watching: the media is being written.
    pub growing: bool,
    /// When the latest new or changed frame came in.
    pub last_change: Option<Instant>,
    /// How changes are noticed, for the HUD.
    pub how: &'static str,
    /// Frames written again in place (rescans) since opening.
    pub replaced: usize,
    /// Why the media cannot be followed, if so.
    pub note: Option<String>,
}

/// A session's switch: follow by the mode, or on or off by hand.
#[derive(Default)]
pub(crate) struct WatchCtl {
    /// 0: by [`watch_mode`]; 1: on; 2: off.
    want: AtomicU8,
    running: AtomicBool,
}

impl WatchCtl {
    pub(crate) fn set(&self, on: Option<bool>) {
        self.want.store(
            match on {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            },
            Ordering::Relaxed,
        );
    }

    pub(crate) fn forced(&self) -> Option<bool> {
        match self.want.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Would a watcher run now (before it has seen anything)?
    pub(crate) fn wanted(&self) -> bool {
        self.forced().unwrap_or(watch_mode() != WatchMode::Off)
    }

    /// Keep watching? `started`: when this watcher began; `last_change`: the latest new or
    /// changed frame it saw.
    fn keep_going(&self, started: Instant, last_change: Option<Instant>) -> bool {
        if let Some(on) = self.forced() {
            return on;
        }
        match watch_mode() {
            WatchMode::Off => false,
            WatchMode::Always => true,
            WatchMode::Auto => match last_change {
                None => started.elapsed() < AUTO_LISTEN,
                Some(t) => t.elapsed() < AUTO_IDLE,
            },
        }
    }

    /// Claim the right to run (one watcher per session); released when the guard drops.
    fn claim<'a>(&'a self, scan: &'a Mutex<ScanInfo>) -> Option<Running<'a>> {
        if self.running.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Running { ctl: self, scan })
    }
}

struct Running<'a> {
    ctl: &'a WatchCtl,
    scan: &'a Mutex<ScanInfo>,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.scan.lock().live.watching = false;
        self.ctl.running.store(false, Ordering::Release);
    }
}

/// Everything a sequence's watcher needs.
#[derive(Clone)]
pub(crate) struct SeqWatch {
    pub pattern: SeqPattern,
    /// The frames there are, sorted (shared with the session's scan).
    pub frames: Arc<Mutex<Vec<i64>>>,
    pub scan: Arc<Mutex<ScanInfo>>,
    pub loader: Arc<Loader>,
    pub cancel: Arc<AtomicBool>,
    pub ctl: Arc<WatchCtl>,
    pub on_ssd: Arc<SsdFrames>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Not one of the sequence's frames before.
    New,
    /// A frame there already, which may have changed.
    Known,
}

/// A frame that appeared or changed and may not be complete yet.
#[derive(Debug)]
struct Pending {
    kind: Kind,
    /// Order of the latest news of it (a later frame with later news means it is done).
    seq: u64,
    /// Size and time at the last look, and since when they are so.
    stat: Option<(u64, u64)>,
    stable_since: Instant,
    /// It changed (an event said so, or its size or time moved).
    changed: bool,
}

/// What became of the pending frames in one round.
#[derive(Default, Debug, PartialEq, Eq)]
struct Settled {
    new: Vec<i64>,
    changed: Vec<i64>,
    removed: Vec<i64>,
}

impl Settled {
    fn is_empty(&self) -> bool {
        self.new.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
}

/// The bookkeeping of a sequence's watcher, apart from the file system (tested on its own).
struct Tracker {
    pending: BTreeMap<i64, Pending>,
    seq: u64,
}

impl Tracker {
    fn new() -> Tracker {
        Tracker { pending: BTreeMap::new(), seq: 0 }
    }

    /// News of frame `f` (it appeared or changed).
    fn touch(&mut self, f: i64, known: bool, now: Instant) {
        self.seq += 1;
        let seq = self.seq;
        let p = self.pending.entry(f).or_insert(Pending {
            kind: if known { Kind::Known } else { Kind::New },
            seq,
            stat: None,
            stable_since: now,
            changed: false,
        });
        p.seq = seq;
        p.changed = true;
        p.stable_since = now;
    }

    /// Keep an eye on frame `f` without news of it (the newest frame when watching starts: it
    /// may still be being written).
    fn check(&mut self, f: i64, now: Instant) {
        self.pending.entry(f).or_insert(Pending { kind: Kind::Known, seq: 0, stat: None, stable_since: now, changed: false });
    }

    /// Which pending frames are complete now. `stat(f)` looks a frame up (`None`: gone); it is
    /// only asked for frames no later frame has overtaken.
    fn settle(&mut self, now: Instant, mut stat: impl FnMut(i64) -> Option<(u64, u64)>) -> Settled {
        let mut out = Settled::default();
        let mut later = 0u64;
        let mut done = Vec::new();
        for (&f, p) in self.pending.iter_mut().rev() {
            let overtaken = later > p.seq;
            later = later.max(p.seq);
            if !overtaken {
                match stat(f) {
                    None => {
                        if p.kind == Kind::Known {
                            out.removed.push(f);
                        }
                        done.push(f);
                        continue;
                    }
                    Some(s) if p.stat != Some(s) => {
                        if p.stat.is_some() {
                            p.changed = true;
                        }
                        p.stat = Some(s);
                        p.stable_since = now;
                    }
                    Some(_) => {}
                }
                if now.duration_since(p.stable_since) < SETTLE {
                    continue;
                }
            }
            done.push(f);
            match p.kind {
                Kind::New => out.new.push(f),
                Kind::Known if p.changed => out.changed.push(f),
                Kind::Known => {}
            }
        }
        for f in done {
            self.pending.remove(&f);
        }
        out.new.sort_unstable();
        out.changed.sort_unstable();
        out.removed.sort_unstable();
        out
    }
}

/// Insert `add` and take out `remove` (both sorted) from the sorted `frames`.
fn merge(frames: &mut Vec<i64>, add: &[i64], remove: &[i64]) {
    if add.first().is_some_and(|&a| frames.last().is_none_or(|&l| a > l)) && remove.is_empty() {
        frames.extend_from_slice(add); // the usual case: frames added at the end
        return;
    }
    frames.extend_from_slice(add);
    frames.sort_unstable();
    frames.dedup();
    if !remove.is_empty() {
        frames.retain(|f| remove.binary_search(f).is_err());
    }
}

/// Watch a sequence's folder until the session closes or watching stops. Runs on the scan
/// thread after the listing (or on a thread of its own when switched on by hand).
pub(crate) fn watch_sequence(w: SeqWatch) {
    let Some(_running) = w.ctl.claim(&w.scan) else { return };
    let started = Instant::now();
    let mut notes = DirWatch::new(&w.pattern.dir).ok();
    let how = |notes: &Option<DirWatch>| if notes.is_some() { "change notifications" } else { "checking for the next frame every second" };
    {
        let mut s = w.scan.lock();
        s.live.watching = true;
        s.live.how = how(&notes);
    }
    let mut last_change = w.scan.lock().live.last_change;
    let mut t = Tracker::new();
    if let Some(&last) = w.frames.lock().last() {
        t.check(last, started);
    }
    let mut next_probe = Instant::now();
    loop {
        if w.cancel.load(Ordering::Relaxed) || !w.ctl.keep_going(started, last_change) {
            return;
        }
        let tick = if t.pending.is_empty() { Duration::from_millis(1000) } else { Duration::from_millis(400) };
        let mut probe = false;
        let known = |f: i64| w.frames.lock().binary_search(&f).is_ok();
        match notes.as_mut().map(|n| n.wait(tick)) {
            None => std::thread::sleep(tick),
            Some(Ok(Changes::None)) => {}
            Some(Ok(Changes::Overflow)) => probe = true,
            Some(Ok(Changes::Events(events))) => {
                let now = Instant::now();
                for (change, name) in events {
                    let Some(f) = w.pattern.match_name(&name) else { continue };
                    // Appeared, changed or gone: settling finds out which (a gone one's look-up fails).
                    let _: DirChange = change;
                    t.touch(f, known(f), now);
                }
            }
            Some(Err(_)) => {
                // The share went away or stopped notifying: look for frames by name instead.
                notes = None;
                w.scan.lock().live.how = how(&notes);
            }
        }
        if w.cancel.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if probe || now >= next_probe {
            next_probe = now + if notes.is_some() { PROBE_WITH_NOTES } else { PROBE_ALONE };
            let newest = w.frames.lock().last().copied().max(t.pending.keys().next_back().copied());
            if let Some(mut f) = newest {
                for _ in 0..PROBE_MAX {
                    f += 1;
                    if t.pending.contains_key(&f) {
                        continue;
                    }
                    match stat_fresh(&w.pattern.path_for(f)) {
                        Ok(Some(_)) => t.touch(f, false, now),
                        _ => break,
                    }
                }
            }
        }
        let settled = t.settle(Instant::now(), |f| stat_fresh(&w.pattern.path_for(f)).ok().flatten());
        if !settled.is_empty() {
            last_change = Some(Instant::now());
            apply(&w, &settled, last_change);
        }
    }
}

/// Make settled frames visible: the frame list, the scan info, the loader's range and gaps.
fn apply(w: &SeqWatch, s: &Settled, at: Option<Instant>) {
    let mut frames = w.frames.lock();
    merge(&mut frames, &s.new, &s.removed);
    let gaps = Gaps::between(&frames);
    let (first, last) = match (frames.first(), frames.last()) {
        (Some(&a), Some(&b)) => (a, b),
        _ => return,
    };
    let count = frames.len();
    drop(frames);
    let refresh: Vec<i64> = s.new.iter().chain(&s.changed).chain(&s.removed).copied().collect();
    let gaps = Arc::new(gaps);
    w.loader.set_missing(gaps.clone());
    w.loader.refresh(&refresh);
    w.loader.set_extent(first, last);
    w.on_ssd.remove(s.changed.iter().chain(&s.removed).copied());
    let mut info = w.scan.lock();
    info.count = count;
    info.first = first;
    info.last = last;
    if info.gaps != gaps {
        info.gaps = gaps;
    }
    info.live.growing = true;
    info.live.last_change = at;
    info.live.replaced += s.changed.len();
}

/// Follow a movie that is being written (an MXF of constant frame size) until it is finished,
/// the session closes, or watching stops.
pub(crate) fn watch_movie(source: Arc<MovieSource>, scan: Arc<Mutex<ScanInfo>>, loader: Arc<Loader>, cancel: Arc<AtomicBool>, ctl: Arc<WatchCtl>) {
    if source.growing_frames().is_none() {
        if let Some(note) = source.growth_note() {
            scan.lock().live.note = Some(note);
        }
        return;
    }
    let Some(_running) = ctl.claim(&scan) else { return };
    let started = Instant::now();
    {
        let mut s = scan.lock();
        s.live.watching = true;
        s.live.how = "asking the file size every second";
    }
    let mut last_change = scan.lock().live.last_change;
    loop {
        if cancel.load(Ordering::Relaxed) || !ctl.keep_going(started, last_change) {
            return;
        }
        std::thread::sleep(MOVIE_POLL);
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let grown = source.check_growth();
        let (n, finished) = match grown {
            Some(Grown::Frames(n)) => (n, false),
            Some(Grown::Finished(n)) => (n, true),
            Some(Grown::Same) => continue,
            None => return,
        };
        last_change = Some(Instant::now());
        let last = n as i64 - 1;
        // Frames asked for before they were there were marked missing.
        let before = scan.lock().count as i64;
        let added: Vec<i64> = (before.min(last)..=last).collect();
        loader.refresh(&added);
        loader.set_extent(0, last.max(0));
        let mut s = scan.lock();
        (s.count, s.first, s.last) = (n, 0, last.max(0));
        s.error = None;
        s.live.growing = true;
        s.live.last_change = last_change;
        if finished {
            s.live.note = Some("the writer has finished the file".into());
            return;
        }
    }
}

/// Is `path` (a movie) one that could be growing? Only MXF is followed.
pub(crate) fn followable_movie(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("mxf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn a_frame_is_complete_once_the_next_one_appears() {
        let t0 = Instant::now();
        let mut t = Tracker::new();
        t.touch(10, false, t0);
        // Still being written (its size moves), no later frame yet.
        let mut size = 100;
        let s = t.settle(at(t0, 100), |_| Some((size, 1)));
        assert!(s.is_empty());
        size = 200;
        assert!(t.settle(at(t0, 500), |_| Some((size, 2))).is_empty());
        // The scanner moves on to 11: 10 is done, 11 is not.
        t.touch(11, false, at(t0, 600));
        let s = t.settle(at(t0, 650), |f| Some((if f == 11 { 5 } else { 200 }, 3)));
        assert_eq!(s.new, vec![10]);
        assert!(t.pending.contains_key(&11));
        // 11 is the last frame: complete once it stays the same for SETTLE.
        assert!(t.settle(at(t0, 1000), |_| Some((5, 3))).is_empty());
        let s = t.settle(at(t0, 1000 + SETTLE.as_millis() as u64 + 10), |_| Some((5, 3)));
        assert_eq!(s.new, vec![11]);
        assert!(t.pending.is_empty());
    }

    #[test]
    fn rescanned_frames_are_changed_and_unchanged_ones_ignored() {
        let t0 = Instant::now();
        let mut t = Tracker::new();
        // The newest frame when watching starts: looked at, but it never changes.
        t.check(50, t0);
        let s = t.settle(at(t0, 10), |_| Some((9, 9)));
        assert!(s.is_empty());
        let s = t.settle(at(t0, 2000), |_| Some((9, 9)));
        assert_eq!(s, Settled::default());
        assert!(t.pending.is_empty());
        // A rescan rewrites 20 and 21 in order.
        t.touch(20, true, at(t0, 3000));
        t.touch(21, true, at(t0, 3100));
        let s = t.settle(at(t0, 3200), |_| Some((1, 1)));
        assert_eq!(s.changed, vec![20]);
        let s = t.settle(at(t0, 3200 + SETTLE.as_millis() as u64 + 10), |_| Some((1, 1)));
        assert_eq!(s.changed, vec![21]);
    }

    #[test]
    fn deleted_frames_are_removed() {
        let t0 = Instant::now();
        let mut t = Tracker::new();
        t.touch(7, true, t0);
        let s = t.settle(at(t0, 10), |_| None);
        assert_eq!(s.removed, vec![7]);
        // A new frame that vanishes again was never there.
        t.touch(8, false, t0);
        assert!(t.settle(at(t0, 10), |_| None).is_empty());
        assert!(t.pending.is_empty());
    }

    #[test]
    fn merge_keeps_frames_sorted() {
        let mut f = vec![1, 2, 3];
        merge(&mut f, &[4, 5], &[]);
        assert_eq!(f, [1, 2, 3, 4, 5]);
        merge(&mut f, &[0, 7], &[2]);
        assert_eq!(f, [0, 1, 3, 4, 5, 7]);
    }

    #[test]
    fn auto_mode_listens_then_follows_while_frames_come() {
        let ctl = WatchCtl::default();
        set_watch_mode(WatchMode::Auto);
        let long_ago = Instant::now() - AUTO_LISTEN - Duration::from_secs(1);
        assert!(ctl.keep_going(Instant::now(), None));
        assert!(!ctl.keep_going(long_ago, None));
        assert!(ctl.keep_going(long_ago, Some(Instant::now())));
        ctl.set(Some(true));
        assert!(ctl.keep_going(long_ago, None));
        ctl.set(Some(false));
        assert!(!ctl.keep_going(Instant::now(), Some(Instant::now())));
    }
}
