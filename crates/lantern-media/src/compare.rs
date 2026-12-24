//! A second source (B) shown against the open one (A): its own session and loader, which frame of
//! B goes with which frame of A, and how the RAM budget is shared.
//!
//! The mapping is frame for frame from an anchor pair: `b = a − a_anchor + b_anchor + offset`.
//! The anchor comes from timecode when both sides have it (and their timecodes overlap), else from
//! the first frames. Until enough is known (no frame of a side seen yet, a folder still being
//! listed) a provisional anchor pairs A's frame at open time with the frame of B that was picked.
//! The functions that decide this are pure and unit-tested; [`Compare`] wires them to a loader.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lantern_cache::{FrameState, Loader, LoaderConfig};
use lantern_core::{Gaps, ImageInfo, Timecode};
use lantern_diskcache::DiskCache;

use crate::Session;

/// What a side's timecode is known to be.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tc {
    /// No frame of this side has been seen yet.
    #[default]
    Unknown,
    /// A frame was seen and has no timecode.
    None,
    /// Frame `.0` has timecode `.1`, counted at `.2` frames per second.
    At(i64, Timecode, f64),
}

impl Tc {
    /// From a loaded frame's header (`fps` when the frame says nothing).
    pub fn of(frame: i64, info: &ImageInfo, fps: f64) -> Tc {
        match info.timecode {
            Some(tc) => Tc::At(frame, tc, info.frame_rate.filter(|f| *f > 0.0).unwrap_or(fps)),
            None => Tc::None,
        }
    }
}

/// What is known about one side: its timecode and, once listed, its first and last frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct Side {
    pub tc: Tc,
    pub range: Option<(i64, i64)>,
}

/// How the anchor was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncBy {
    /// Not known yet: A's frame at open time against the picked frame of B.
    Provisional,
    Timecode,
    FirstFrame,
    /// B is a single image: it goes with every frame of A.
    Still,
}

impl SyncBy {
    pub fn label(self) -> &'static str {
        match self {
            SyncBy::Provisional => "syncing…",
            SyncBy::Timecode => "by timecode",
            SyncBy::FirstFrame => "first frame to first frame",
            SyncBy::Still => "still image",
        }
    }
}

/// Which frame of B goes with a frame of A.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub a_anchor: i64,
    pub b_anchor: i64,
    /// Added by the user (positive: B later, i.e. a later B frame with the same A frame).
    pub offset: i64,
    pub by: SyncBy,
}

impl Mapping {
    pub fn b_frame(&self, a: i64) -> i64 {
        match self.by {
            SyncBy::Still => self.b_anchor,
            _ => a - self.a_anchor + self.b_anchor + self.offset,
        }
    }

    /// The A frame `b` goes with (the inverse of [`b_frame`](Self::b_frame); `None` for a still).
    pub fn a_frame(&self, b: i64) -> Option<i64> {
        (self.by != SyncBy::Still).then(|| b + self.a_anchor - self.b_anchor - self.offset)
    }
}

/// B frame with the same timecode as A frame `a_frame`, given one frame of B and its timecode.
/// With different frame rates the anchor is the B frame at the same time of day; from there the
/// mapping is frame for frame (a 24 fps scan and its 25 fps copy hold the same frames).
pub fn tc_anchor(a: (i64, Timecode, f64), b: (i64, Timecode, f64)) -> (i64, i64) {
    let (a_frame, a_tc, a_fps) = a;
    let (b_frame, b_tc, b_fps) = b;
    let (na, nb) = (a_fps.round().max(1.0), b_fps.round().max(1.0));
    let a_count = a_tc.to_frames(a_fps);
    let a_in_b = if na == nb { a_count } else { (a_count as f64 * nb / na).round() as i64 };
    (a_frame, b_frame + a_in_b - b_tc.to_frames(b_fps))
}

/// The anchor for what is known about both sides, or `None` while it cannot be decided yet.
///
/// Timecode wins when both sides have it, unless both are listed and B's timecode-mapped frames
/// miss B's frames entirely (unrelated timecodes, e.g. a restored copy restriped from 00:00:00:00):
/// then, and when either side has no timecode, the first frames are paired once both are listed.
pub fn sync(a: &Side, b: &Side, b_is_still: bool) -> Option<(i64, i64, SyncBy)> {
    if b_is_still {
        let b_frame = b.range.map(|r| r.0)?;
        return Some((0, b_frame, SyncBy::Still));
    }
    if let (Tc::At(af, at, ar), Tc::At(bf, bt, br)) = (a.tc, b.tc) {
        let (a0, b0) = tc_anchor((af, at, ar), (bf, bt, br));
        let overlaps = match (a.range, b.range) {
            (Some((a_first, a_last)), Some((b_first, b_last))) => {
                let (lo, hi) = (a_first - a0 + b0, a_last - a0 + b0);
                lo <= b_last && hi >= b_first
            }
            // Not listed yet: trust the timecode for now (decided again once listed).
            _ => true,
        };
        if overlaps {
            return Some((a0, b0, SyncBy::Timecode));
        }
    }
    let tc_known = a.tc != Tc::Unknown && b.tc != Tc::Unknown;
    match (a.range, b.range) {
        (Some((a_first, _)), Some((b_first, _))) if tc_known => Some((a_first, b_first, SyncBy::FirstFrame)),
        _ => None,
    }
}

/// Share `total` bytes of RAM between A and B in proportion to their frame sizes, so both hold
/// about as many frames. Half each while a size is unknown.
pub fn split_budget(total: usize, a_frame: Option<usize>, b_frame: Option<usize>) -> (usize, usize) {
    match (a_frame, b_frame) {
        (Some(a), Some(b)) if a + b > 0 => {
            let a_share = (total as u128 * a as u128 / (a + b) as u128) as usize;
            (a_share, total - a_share)
        }
        _ => (total / 2, total - total / 2),
    }
}

/// B: its session, its own loader (own threads and cache), and the mapping to A.
pub struct Compare {
    pub session: Session,
    loader: Arc<Loader>,
    mapping: Mapping,
    /// Provisional anchor pair (without the offset), used until [`sync`] decides.
    provisional: (i64, i64),
    a_tc: Tc,
    b_tc: Tc,
    /// A's first and last frame once A is listed (set by the app each frame).
    a_range: Option<(i64, i64)>,
    b_is_still: bool,
    /// A frames playback skips (A's gaps and B's, in A's numbers), and the mapping their B list was made with.
    skip: Arc<Gaps>,
    skip_mapping: Mapping,
}

impl Compare {
    /// Open `path` as B next to A, whose playhead is at `a_frame`. Returns immediately; B's
    /// clicked frame is read first, as for A. `notify` runs whenever a B frame lands.
    pub fn open(
        path: &Path,
        a_frame: i64,
        cfg: LoaderConfig,
        disk: Option<&Arc<DiskCache>>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Compare {
        let loader = Arc::new(Loader::new(cfg));
        loader.set_notify(notify);
        let session = Session::open_cached(path, &loader, disk);
        let b_is_still = session.pattern.is_none() && !crate::is_movie_path(path);
        let provisional = (a_frame, session.start_frame);
        Compare {
            loader,
            mapping: Mapping { a_anchor: provisional.0, b_anchor: provisional.1, offset: 0, by: SyncBy::Provisional },
            provisional,
            a_tc: Tc::Unknown,
            b_tc: Tc::Unknown,
            a_range: None,
            b_is_still,
            skip: Arc::new(Gaps::new()),
            skip_mapping: Mapping { a_anchor: provisional.0, b_anchor: provisional.1, offset: 0, by: SyncBy::Provisional },
            session,
        }
    }

    pub fn path(&self) -> &PathBuf {
        &self.session.path
    }

    pub fn loader(&self) -> &Arc<Loader> {
        &self.loader
    }

    pub fn mapping(&self) -> Mapping {
        self.mapping
    }

    pub fn b_frame(&self, a: i64) -> i64 {
        self.mapping.b_frame(a)
    }

    /// Move B by `frames` against A (positive: a later B frame).
    pub fn nudge(&mut self, frames: i64) {
        self.mapping.offset += frames;
    }

    pub fn set_offset(&mut self, offset: i64) {
        self.mapping.offset = offset;
    }

    /// A was replaced (or reopened): sync again from scratch, keeping the offset.
    pub fn resync(&mut self, a_frame: i64) {
        self.a_tc = Tc::Unknown;
        self.a_range = None;
        // Until synced again, B stays on the frame it showed (the offset is added on top).
        let offset = self.mapping.offset;
        let b = if self.mapping.by == SyncBy::Still { self.mapping.b_anchor } else { self.mapping.b_frame(a_frame) - offset };
        self.provisional = (a_frame, b);
        self.mapping = Mapping { a_anchor: a_frame, b_anchor: b, offset, by: SyncBy::Provisional };
    }

    /// A frame of A arrived. The first one after opening (or a resync) gives A's timecode.
    pub fn observe_a(&mut self, frame: i64, info: &ImageInfo, fps: f64) {
        if self.a_tc == Tc::Unknown {
            self.a_tc = Tc::of(frame, info, fps);
        }
    }

    /// A frame of B arrived. The first one gives B's timecode.
    pub fn observe_b(&mut self, frame: i64, info: &ImageInfo, fps: f64) {
        if self.b_tc == Tc::Unknown {
            self.b_tc = Tc::of(frame, info, fps);
        }
    }

    /// Decide the anchor with what is known now. Call once per UI frame with A's listed range.
    pub fn update(&mut self, a_range: Option<(i64, i64)>) {
        self.a_range = a_range;
        let info = self.session.scan_info();
        self.b_is_still |= info.single;
        let b_range = info.done.then_some((info.first, info.last));
        let a = Side { tc: self.a_tc, range: self.a_range };
        let b = Side { tc: self.b_tc, range: b_range };
        let (a0, b0, by) = sync(&a, &b, self.b_is_still).unwrap_or((self.provisional.0, self.provisional.1, SyncBy::Provisional));
        self.mapping = Mapping { a_anchor: a0, b_anchor: b0, offset: self.mapping.offset, by };
    }

    /// B's loader follows A's playhead (`a_frame`, direction and stride as given to A's loader).
    pub fn follow(&self, a_frame: i64, direction: i64, stride: i64) {
        self.loader.set_stride(stride);
        self.loader.set_playhead(self.mapping.b_frame(a_frame), direction);
    }

    /// B's frame for A frame `a`, and its state. Frames outside B's listed range are `Missing`.
    pub fn get(&self, a: i64) -> (i64, FrameState) {
        let b = self.mapping.b_frame(a);
        let info = self.session.scan_info();
        if info.done && info.error.is_none() && (b < info.first || b > info.last) {
            return (b, FrameState::Missing);
        }
        (b, self.loader.get(b))
    }

    /// Is `b` outside B's frames (before its first or after its last, once listed)?
    pub fn outside(&self, b: i64) -> bool {
        let info = self.session.scan_info();
        info.done && (b < info.first || b > info.last)
    }

    /// B for the timeline, in A's frame numbers as synced, without the offset (so B's row stays
    /// put while its own playhead, [`Self::b_playhead`], moves along it): the B frames in RAM,
    /// those missing (gaps, unreadable), and what B covers once listed. A still covers every A
    /// frame and lists none.
    pub fn timeline(&self) -> (Vec<i64>, Gaps, Option<(i64, i64)>) {
        if self.mapping.by == SyncBy::Still {
            return (Vec::new(), Gaps::new(), Some((i64::MIN, i64::MAX)));
        }
        let synced = Mapping { offset: 0, ..self.mapping };
        let to_a = |b: i64| synced.a_frame(b).expect("not a still");
        let (cached, missing) = self.loader.cached_frames();
        let missing = missing.with(self.loader.failed_frames().into_iter().map(|f| (f, f)));
        let info = self.session.scan_info();
        // Frames tried past B's ends before the listing finished are not gaps: outside B.
        let within = if info.done { (info.first, info.last) } else { (i64::MIN, i64::MAX) };
        let missing = missing.moved_within(within, to_a(0));
        let extent = (info.done && info.error.is_none()).then(|| (to_a(info.first), to_a(info.last)));
        (cached.into_iter().map(to_a).collect(), missing, extent)
    }

    /// Where B's playhead sits on its timeline row when A is on frame `a`: `a` plus the offset
    /// (`None` for a still, which has no playhead of its own).
    pub fn b_playhead(&self, a: i64) -> Option<i64> {
        (self.mapping.by != SyncBy::Still).then(|| a + self.mapping.offset)
    }

    /// Can A frame `a` be shown as far as B is concerned: B's frame is in (or known missing or
    /// failed), or A's frame has no B frame at all.
    pub fn ready(&self, a: i64) -> bool {
        !matches!(self.get(a).1, FrameState::Loading | FrameState::NotCached)
    }

    /// The A frames playback skips (empty: none). B's loader then reads ahead over the B
    /// frames that go with the frames that are there, not over those under a gap of A. Called
    /// every UI frame; the same list and mapping as before change nothing.
    pub fn set_skip(&mut self, gaps: Arc<Gaps>) {
        if Arc::ptr_eq(&self.skip, &gaps) && self.skip_mapping == self.mapping {
            return;
        }
        self.skip = gaps;
        self.skip_mapping = self.mapping;
        let b = if self.mapping.by == SyncBy::Still { Gaps::new() } else { self.skip.moved_within((i64::MIN, i64::MAX), self.mapping.b_frame(0)) };
        self.loader.set_skip(Arc::new(b));
    }

    /// How many A frames from `a_from` on (stepping by `direction`, at most `limit`, not past
    /// `a_last`) B can show without waiting (see [`ready`](Self::ready)). The counterpart of
    /// [`Loader::ready_run`] for B, in A's frame numbers.
    pub fn ready_run(&self, a_from: i64, direction: i64, a_last: i64, limit: usize) -> usize {
        let dir = if direction < 0 { -1 } else { 1 };
        if !self.skip.is_empty() && self.mapping.by != SyncBy::Still {
            // Skipping gaps: the A frames that are there, one by one (those in a gap do not count).
            let (mut n, mut a) = (0usize, a_from);
            while n < limit && (a - a_last) * dir <= 0 {
                if let Some((first, last)) = self.skip.run_at(a) {
                    a = if dir > 0 { last + 1 } else { first - 1 };
                    continue;
                }
                if !self.ready(a) {
                    break;
                }
                n += 1;
                a += dir;
            }
            return n;
        }
        let info = self.session.scan_info();
        let (lo, hi) = if info.done { (info.first, info.last) } else { (i64::MIN, i64::MAX) };
        let still = self.mapping.by == SyncBy::Still;
        let (mut n, mut a) = (0usize, a_from);
        while n < limit && (a - a_last) * dir <= 0 {
            let b = self.mapping.b_frame(a);
            if still {
                // One frame for all of A.
                return if self.ready(a) { limit } else { n };
            }
            if b < lo || b > hi {
                n += 1;
                a += dir;
                continue;
            }
            // Inside B: ask B's loader for the run, up to where B or the range ends.
            let a_inside_end = if dir > 0 { a_last.min(a + (hi - b)) } else { a_last.max(a - (b - lo)) };
            let span = ((a_inside_end - a) * dir + 1) as usize;
            let k = self.loader.ready_run(b, dir, self.mapping.b_frame(a_inside_end), (limit - n).min(span));
            n += k;
            a += k as i64 * dir;
            if k < span.min(limit - n + k) {
                break; // a frame inside B is not there yet
            }
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(h: u8, m: u8, s: u8, f: u8) -> Timecode {
        Timecode::new(h, m, s, f)
    }

    #[test]
    fn same_rate_timecode_lines_up_frames_with_the_same_tc() {
        // A frame 1000 is 01:00:00:00; B frame 5 is 01:00:00:10 (25 fps): A 1000 ↔ B -5.
        let (a0, b0) = tc_anchor((1000, tc(1, 0, 0, 0), 25.0), (5, tc(1, 0, 0, 10), 25.0));
        let m = Mapping { a_anchor: a0, b_anchor: b0, offset: 0, by: SyncBy::Timecode };
        assert_eq!(m.b_frame(1000), -5);
        assert_eq!(m.b_frame(1010), 5);
        assert_eq!(m.a_frame(5), Some(1010));
    }

    #[test]
    fn different_rates_anchor_at_the_same_time_then_go_frame_for_frame() {
        // A 24 fps at 01:00:01:00 (frame 0); B 25 fps, frame 0 at 01:00:00:00: A's time is 1 s
        // later, i.e. B frame 25.
        let (a0, b0) = tc_anchor((0, tc(1, 0, 1, 0), 24.0), (0, tc(1, 0, 0, 0), 25.0));
        let m = Mapping { a_anchor: a0, b_anchor: b0, offset: 0, by: SyncBy::Timecode };
        assert_eq!(m.b_frame(0), 25);
        assert_eq!(m.b_frame(24), 49, "frame for frame, not by time");
    }

    #[test]
    fn drop_frame_timecode_counts_correctly() {
        // 29.97 DF: 00:01:00;02 is frame 1800 (two frame numbers dropped at the minute).
        let mut b = tc(0, 1, 0, 2);
        b.drop_frame = true;
        let (_, b0) = tc_anchor((0, tc(0, 0, 0, 0), 29.97), (1800, b, 29.97));
        assert_eq!(b0, 0);
    }

    #[test]
    fn timecode_wins_when_both_have_it() {
        let a = Side { tc: Tc::At(100, tc(10, 0, 0, 0), 24.0), range: Some((0, 999)) };
        let b = Side { tc: Tc::At(86_400, tc(10, 0, 0, 0), 24.0), range: Some((86_000, 87_000)) };
        assert_eq!(sync(&a, &b, false), Some((100, 86_400, SyncBy::Timecode)));
        // Before the folders are listed too.
        let a = Side { range: None, ..a };
        assert_eq!(sync(&a, &b, false), Some((100, 86_400, SyncBy::Timecode)));
    }

    #[test]
    fn unrelated_timecodes_fall_back_to_first_frames() {
        // A at 10:00:00:00, B restriped from 00:00:00:00: no overlap once both are listed.
        let a = Side { tc: Tc::At(0, tc(10, 0, 0, 0), 24.0), range: Some((0, 499)) };
        let b = Side { tc: Tc::At(0, tc(0, 0, 0, 0), 24.0), range: Some((0, 499)) };
        assert_eq!(sync(&a, &b, false), Some((0, 0, SyncBy::FirstFrame)));
    }

    #[test]
    fn no_timecode_pairs_first_frames_once_listed() {
        let a = Side { tc: Tc::None, range: Some((86_400, 87_000)) };
        let b = Side { tc: Tc::At(0, tc(1, 0, 0, 0), 25.0), range: None };
        assert_eq!(sync(&a, &b, false), None, "B still being listed");
        let b = Side { range: Some((0, 600)), ..b };
        assert_eq!(sync(&a, &b, false), Some((86_400, 0, SyncBy::FirstFrame)));
        // A frame of each must have been seen (it could have timecode).
        let a = Side { tc: Tc::Unknown, ..a };
        assert_eq!(sync(&a, &b, false), None);
    }

    #[test]
    fn a_still_goes_with_every_frame() {
        let a = Side { tc: Tc::Unknown, range: None };
        let b = Side { tc: Tc::Unknown, range: Some((7, 7)) };
        let (a0, b0, by) = sync(&a, &b, true).unwrap();
        let m = Mapping { a_anchor: a0, b_anchor: b0, offset: 3, by };
        assert_eq!((m.b_frame(0), m.b_frame(12_345)), (7, 7));
        assert_eq!(m.a_frame(7), None);
    }

    #[test]
    fn offset_shifts_b() {
        let m = Mapping { a_anchor: 10, b_anchor: 0, offset: 2, by: SyncBy::FirstFrame };
        assert_eq!(m.b_frame(10), 2);
        assert_eq!(m.a_frame(2), Some(10));
    }

    #[test]
    fn budget_follows_frame_size() {
        assert_eq!(split_budget(1000, None, Some(10)), (500, 500));
        assert_eq!(split_budget(1001, None, None), (500, 501));
        // A 59 MB DPX frame against a 4 MB ProRes frame: about the same number of frames each.
        let (a, b) = split_budget(63_000, Some(59), Some(4));
        assert_eq!((a, b), (59_000, 4_000));
        assert_eq!(split_budget(100, Some(1), Some(1)), (50, 50));
    }
}
