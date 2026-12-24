//! Sequence integrity check: what is wrong with the files of an image sequence.
//!
//! Two levels:
//!
//! - **Quick** uses only the directory listing, which carries every file's size (no stat per
//!   file): frames missing, zero-byte files, files whose size differs from the others'.
//! - **Full** also reads the first 2 KB of every DPX file: files cut off before the end of their
//!   pixels, changes of size, bit depth or packing, jumps in the timecode and in the keycode.
//!
//! Nothing here knows about the UI; the app (or a later `lantern-probe` CLI) passes a [`Control`]
//! to pause, cancel and show progress. The analysis itself ([`quick`], [`analyse_headers`]) is
//! pure and unit-tested.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lantern_core::{Gaps, Timecode};
use lantern_io::dpx::{self, Probe};
use lantern_seq::SeqPattern;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Missing,
    ZeroByte,
    SizeOutlier,
    Unreadable,
    Truncated,
    FormatChange,
    TimecodeJump,
    KeycodeJump,
}

/// One problem, at a frame or a run of frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub first: i64,
    pub last: i64,
    pub severity: Severity,
    pub kind: Kind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// The directory listing only.
    Quick,
    /// Also the headers of the files.
    Full,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub findings: Vec<Finding>,
    pub files: usize,
    /// Files whose header was read (0 for a quick check or a format other than DPX).
    pub headers: usize,
    pub elapsed: Duration,
}

/// What the caller offers a running check.
pub struct Control<'a> {
    /// Stop as soon as possible.
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
    /// Called before each file is read: block here to hold the check (while playing).
    pub pause: &'a (dyn Fn() + Sync),
    /// `(done, total)` while headers are read.
    pub progress: &'a (dyn Fn(usize, usize) + Sync),
    /// Run at the start of every reader thread (the app lowers their priority here).
    pub init: &'a (dyn Fn() + Sync),
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// Consecutive frame numbers as runs `(first, last)`; the input is sorted.
pub fn runs(sorted: &[i64]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &f in sorted {
        match out.last_mut() {
            Some(r) if r.1 + 1 == f => r.1 = f,
            _ => out.push((f, f)),
        }
    }
    out
}

fn push_runs(out: &mut Vec<Finding>, frames: &[i64], severity: Severity, kind: Kind, text: impl Fn(usize) -> String) {
    for (a, b) in runs(frames) {
        out.push(Finding { first: a, last: b, severity, kind, text: text((b - a + 1) as usize) });
    }
}

/// The checks that need only the listing: `entries` are `(frame, size in bytes)`, sorted by frame
/// without duplicates; `ext` is the files' extension (sizes of DPX files must agree, those of other
/// formats may differ, so only a file far smaller than the rest is reported).
pub fn quick(entries: &[(i64, u64)], ext: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    let frames: Vec<i64> = entries.iter().map(|e| e.0).collect();
    for &(first, last) in Gaps::between(&frames).runs() {
        let text = format!("{} missing", plural((last - first + 1) as usize, "frame", "frames"));
        out.push(Finding { first, last, severity: Severity::Warning, kind: Kind::Missing, text });
    }
    let zero: Vec<i64> = entries.iter().filter(|e| e.1 == 0).map(|e| e.0).collect();
    push_runs(&mut out, &zero, Severity::Error, Kind::ZeroByte, |n| format!("{} with no data (0 bytes)", plural(n, "file", "files")));

    let sizes: Vec<(i64, u64)> = entries.iter().filter(|e| e.1 > 0).copied().collect();
    if sizes.len() >= 3 {
        if ext.eq_ignore_ascii_case("dpx") {
            let mut count: BTreeMap<u64, usize> = BTreeMap::new();
            for s in &sizes {
                *count.entry(s.1).or_default() += 1;
            }
            let (&usual, &n) = count.iter().max_by_key(|(size, n)| (**n, **size)).expect("sizes is not empty");
            if n * 2 >= sizes.len() {
                let other: Vec<i64> = sizes.iter().filter(|s| s.1 != usual).map(|s| s.0).collect();
                for (a, b) in runs(&other) {
                    let odd = sizes.iter().find(|s| s.0 == a).map_or(0, |s| s.1);
                    let text = if a == b { format!("{odd} bytes; the others have {usual}") } else { format!("{} with other sizes than the usual {usual} bytes (from {odd})", plural((b - a + 1) as usize, "file", "files")) };
                    out.push(Finding { first: a, last: b, severity: Severity::Warning, kind: Kind::SizeOutlier, text });
                }
            }
        } else {
            let mut v: Vec<u64> = sizes.iter().map(|s| s.1).collect();
            v.sort_unstable();
            let median = v[v.len() / 2];
            let small: Vec<i64> = sizes.iter().filter(|s| s.1 < median / 5).map(|s| s.0).collect();
            push_runs(&mut out, &small, Severity::Warning, Kind::SizeOutlier, |n| format!("{} far smaller than the usual {median} bytes (cut off?)", plural(n, "file", "files")));
        }
    }
    out
}

/// What reading one file's header gave.
pub type HeaderResult = Result<Probe, String>;

/// The checks that need the headers: `entries` are `(frame, size, header)`, sorted by frame.
pub fn analyse_headers(entries: &[(i64, u64, HeaderResult)]) -> Vec<Finding> {
    let mut out = Vec::new();
    // Files that cannot be read as DPX, grouped by the reason.
    let mut by_reason: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for (f, size, r) in entries {
        if let Err(e) = r
            && *size > 0
        {
            by_reason.entry(e.as_str()).or_default().push(*f);
        }
    }
    for (reason, frames) in by_reason {
        push_runs(&mut out, &frames, Severity::Error, Kind::Unreadable, |n| format!("{} cannot be read: {reason}", plural(n, "file", "files")));
    }
    let ok: Vec<(i64, u64, &Probe)> = entries.iter().filter_map(|(f, s, r)| r.as_ref().ok().map(|p| (*f, *s, p))).collect();

    // Cut off: the file ends before its pixels do.
    let cut: Vec<(i64, u64)> = ok.iter().filter(|(_, s, p)| (*s as usize) < p.data_offset + p.data_len).map(|(f, s, p)| (*f, (p.data_offset + p.data_len) as u64 - s)).collect();
    for (a, b) in runs(&cut.iter().map(|c| c.0).collect::<Vec<_>>()) {
        let short = cut.iter().find(|c| c.0 == a).map_or(0, |c| c.1);
        let text = if a == b { format!("cut off: {short} bytes short of the end of the image") } else { format!("{} cut off before the end of the image (from {short} bytes short)", plural((b - a + 1) as usize, "file", "files")) };
        out.push(Finding { first: a, last: b, severity: Severity::Error, kind: Kind::Truncated, text });
    }

    // A different image format than most of the files have.
    type Fmt = (u32, u32, u8, u8, u16, bool);
    let fmt = |p: &Probe| -> Fmt { (p.width, p.height, p.bit_depth, p.descriptor, p.packing, p.big_endian) };
    let mut count: BTreeMap<Fmt, usize> = BTreeMap::new();
    for (_, _, p) in &ok {
        *count.entry(fmt(p)).or_default() += 1;
    }
    if let Some((&usual, _)) = count.iter().max_by_key(|(k, n)| (**n, **k)) {
        let describe = |f: Fmt| format!("{} x {}, {}-bit, descriptor {}, packing {}, {}", f.0, f.1, f.2, f.3, f.4, if f.5 { "big endian" } else { "little endian" });
        let mut other: BTreeMap<Fmt, Vec<i64>> = BTreeMap::new();
        for (f, _, p) in &ok {
            if fmt(p) != usual {
                other.entry(fmt(p)).or_default().push(*f);
            }
        }
        for (f, frames) in other {
            push_runs(&mut out, &frames, Severity::Warning, Kind::FormatChange, |n| format!("{}: {} instead of {}", plural(n, "file", "files"), describe(f), describe(usual)));
        }
    }

    out.extend(timecode_jumps(&ok));
    out.extend(keycode_jumps(&ok));
    out
}

fn timecode_jumps(ok: &[(i64, u64, &Probe)]) -> Vec<Finding> {
    let with_tc: Vec<(i64, Timecode)> = ok.iter().filter_map(|(f, _, p)| p.timecode.map(|t| (*f, t))).collect();
    if with_tc.len() < 2 {
        return Vec::new();
    }
    // The rate: the header's, else 24; but never below what the timecode itself counts to. A film
    // shot at 16 or 18 fps has that in its header and often 24 or 25 fps timecode, and judged by the
    // header alone it would jump every second.
    let counted = with_tc.iter().map(|t| t.1.frames).max().unwrap_or(0) as f64 + 1.0;
    let header = ok.iter().find_map(|(_, _, p)| p.frame_rate).map(f64::from).filter(|f| *f > 0.0);
    let fps = header.filter(|f| f.round() >= counted).unwrap_or(counted.max(24.0));
    let day = Timecode { hours: 23, minutes: 59, seconds: 59, frames: (fps.round() as u8).saturating_sub(1), drop_frame: false }.to_frames(fps) + 1;
    let mut out = Vec::new();
    for w in with_tc.windows(2) {
        let ((f, a), (g, b)) = (w[0], w[1]);
        let delta = (b.to_frames(fps) - a.to_frames(fps)).rem_euclid(day);
        let delta = if delta > day / 2 { delta - day } else { delta };
        if delta != g - f {
            out.push(Finding {
                first: g,
                last: g,
                severity: Severity::Warning,
                kind: Kind::TimecodeJump,
                text: format!("timecode jumps from {a} (frame {f}) to {b}: {delta} frames for {}", g - f),
            });
        }
    }
    out
}

/// A frame, its keycode's prefix (manufacturer, type, prefix), count and perforation.
type KeyAt<'a> = (i64, &'a [String; 3], u32, u32);

/// Perforations (or frames) per keycode count in use: 16 mm has 20 (a count every half foot), 35 mm
/// 64 (every foot) or 16 when frames are counted instead, 65 mm 120.
const KNOWN_PER_COUNT: [i64; 4] = [16, 20, 64, 120];

fn most_common(values: impl Iterator<Item = i64>) -> Option<i64> {
    let mut n: BTreeMap<i64, usize> = BTreeMap::new();
    for v in values {
        *n.entry(v).or_default() += 1;
    }
    n.into_iter().max_by_key(|(v, n)| (*n, *v)).map(|(v, _)| v)
}

/// Perforations per count from what each place where the count moves on by one asks for. One such
/// place may be a splice, so a number that is not a usual one has to come up more than once. Without
/// any, the smallest usual number above the `highest` perforation seen.
fn per_count(rollovers: impl Iterator<Item = i64>, highest: i64) -> i64 {
    let seen: Vec<i64> = rollovers.collect();
    let trusted = |n: &i64| KNOWN_PER_COUNT.contains(n) || seen.iter().filter(|s| *s == n).count() > 1;
    most_common(seen.iter().copied().filter(trusted)).or_else(|| KNOWN_PER_COUNT.into_iter().find(|n| *n > highest)).unwrap_or(highest + 1)
}

fn keycode_jumps(ok: &[(i64, u64, &Probe)]) -> Vec<Finding> {
    let keys: Vec<KeyAt> = ok.iter().filter_map(|(f, _, p)| p.keycode.as_ref().map(|(k, c, pf)| (*f, k, *c, *pf))).collect();
    if keys.len() < 3 {
        return Vec::new();
    }
    // How far the perforation moves from one frame to the next inside one count: the most common
    // step. (Neighbours only; a count that goes up is looked at next.)
    let neighbours = || keys.windows(2).filter(|w| w[1].0 - w[0].0 == 1 && w[0].1 == w[1].1).map(|w| (&w[0], &w[1]));
    let perf_step = |a: &KeyAt, b: &KeyAt| i64::from(b.3) - i64::from(a.3);
    let Some(step) = most_common(neighbours().filter(|(a, b)| a.2 == b.2).map(|(a, b)| perf_step(a, b))) else { return Vec::new() };
    let highest = keys.iter().map(|k| k.3).max().unwrap_or(0);
    // Perforations per count. The highest one seen is no measure: 35 mm 4-perf goes 0, 4 ... 60 and
    // then starts again, so it has 64, not 61. What it takes for the step to stay the same where the
    // count goes up (or down, scanned backwards) by one is.
    let rollovers = neighbours().filter_map(|(a, b)| match i64::from(b.2) - i64::from(a.2) {
        d @ (1 | -1) => Some((step - perf_step(a, b)) * d),
        _ => None,
    });
    let per_count = per_count(rollovers.filter(|n| *n > i64::from(highest)), i64::from(highest));
    let pos = |k: &KeyAt| i64::from(k.2) * per_count + i64::from(k.3);
    // Some scanners write the count only, with the perforation always 0: then only the count itself
    // can be judged, and between neighbours it stays or moves by one.
    let count_only = step == 0 && highest == 0;
    let jumped = |a: &KeyAt, b: &KeyAt| {
        if count_only {
            (i64::from(b.2) - i64::from(a.2)).abs() > (b.0 - a.0)
        } else {
            pos(b) - pos(a) != step * (b.0 - a.0)
        }
    };
    let name = |k: &KeyAt| format!("{} {} {} {}+{:02}", k.1[0], k.1[1], k.1[2], k.2, k.3);
    let mut out = Vec::new();
    for w in keys.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let text = if a.1 != b.1 {
            Some(format!("keycode changes from {} to {}", name(a), name(b)))
        } else if jumped(a, b) && count_only {
            Some(format!("keycode jumps from {} to {}", name(a), name(b)))
        } else if jumped(a, b) {
            Some(format!("keycode jumps from {} to {} ({} perforations for {} frames, usually {step} each)", name(a), name(b), pos(b) - pos(a), b.0 - a.0))
        } else {
            None
        };
        if let Some(text) = text {
            out.push(Finding { first: b.0, last: b.0, severity: Severity::Warning, kind: Kind::KeycodeJump, text });
        }
    }
    out
}

/// List the sequence and check it. `threads` readers for the headers of a full check (1 or 2 is
/// plenty: a header is 2 KB and the share's latency is what costs).
pub fn run(pattern: &SeqPattern, level: Level, threads: usize, ctl: &Control) -> Result<Report, String> {
    let t0 = Instant::now();
    let mut entries: Vec<(i64, u64)> = Vec::new();
    lantern_seq::scan_sizes(pattern, |f, s| {
        entries.push((f, s));
        !(ctl.cancelled)()
    })
    .map_err(|e| format!("could not list {}: {e}", pattern.dir.display()))?;
    if (ctl.cancelled)() {
        return Err("cancelled".into());
    }
    entries.sort_unstable_by_key(|e| e.0);
    entries.dedup_by_key(|e| e.0);
    let ext = pattern.suffix.rsplit('.').next().unwrap_or("").to_string();
    let mut report = Report { findings: quick(&entries, &ext), files: entries.len(), ..Report::default() };

    if level == Level::Full && ext.eq_ignore_ascii_case("dpx") && !entries.is_empty() {
        let next = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let results: Mutex<Vec<(usize, HeaderResult)>> = Mutex::new(Vec::with_capacity(entries.len()));
        std::thread::scope(|s| {
            for _ in 0..threads.clamp(1, 8) {
                s.spawn(|| {
                    (ctl.init)();
                    let mut buf = vec![0u8; dpx::HEADER_SIZE];
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= entries.len() || (ctl.cancelled)() {
                            break;
                        }
                        (ctl.pause)();
                        let (frame, size) = entries[i];
                        let r = if size == 0 { Err("empty".to_string()) } else { read_header(&pattern.path_for(frame), &mut buf) };
                        results.lock().unwrap_or_else(|e| e.into_inner()).push((i, r));
                        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                        if n.is_multiple_of(64) || n == entries.len() {
                            (ctl.progress)(n, entries.len());
                        }
                    }
                });
            }
        });
        if (ctl.cancelled)() {
            return Err("cancelled".into());
        }
        let mut results = results.into_inner().unwrap_or_else(|e| e.into_inner());
        results.sort_unstable_by_key(|r| r.0);
        report.headers = results.len();
        let full: Vec<(i64, u64, HeaderResult)> = results.into_iter().map(|(i, r)| (entries[i].0, entries[i].1, r)).collect();
        report.findings.extend(analyse_headers(&full));
    }
    report.findings.sort_by_key(|f| (f.first, f.last, std::cmp::Reverse(f.severity)));
    report.elapsed = t0.elapsed();
    Ok(report)
}

fn read_header(path: &std::path::Path, buf: &mut [u8]) -> HeaderResult {
    let mut f = std::fs::File::open(path).map_err(|e| format!("cannot open ({e})"))?;
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => return Err(format!("read error ({e})")),
        }
    }
    dpx::probe_header(&buf[..n]).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(w: u32) -> Probe {
        Probe { width: w, height: 100, bit_depth: 10, descriptor: 50, packing: 1, big_endian: true, data_offset: 2048, data_len: 1000, timecode: None, frame_rate: Some(24.0), keycode: None }
    }

    fn kinds(f: &[Finding]) -> Vec<(Kind, i64, i64)> {
        f.iter().map(|f| (f.kind, f.first, f.last)).collect()
    }

    #[test]
    fn runs_of_numbers() {
        assert_eq!(runs(&[1, 2, 3, 5, 7, 8]), vec![(1, 3), (5, 5), (7, 8)]);
        assert!(runs(&[]).is_empty());
    }

    #[test]
    fn quick_finds_gaps_empty_files_and_odd_sizes() {
        let mut e: Vec<(i64, u64)> = (1..=20).map(|f| (f, 5000)).collect();
        e.retain(|x| !(8..=10).contains(&x.0)); // frames 8-10 missing
        e[2].1 = 0; // frame 3 empty
        e[13].1 = 4000; // frame 17 smaller (the list has no 8-10)
        let got = quick(&e, "dpx");
        assert_eq!(kinds(&got), vec![(Kind::Missing, 8, 10), (Kind::ZeroByte, 3, 3), (Kind::SizeOutlier, 17, 17)]);
        assert_eq!(got[0].text, "3 frames missing");
        assert_eq!(got[2].text, "4000 bytes; the others have 5000");
        assert_eq!(got[0].severity, Severity::Warning);
        assert_eq!(got[1].severity, Severity::Error);
        // No problems, nothing reported.
        assert!(quick(&(1..=20).map(|f| (f, 5000)).collect::<Vec<_>>(), "dpx").is_empty());
    }

    #[test]
    fn sizes_of_compressed_formats_may_differ() {
        let sizes = [900_000, 1_000_000, 1_100_000, 950_000, 1_050_000, 20_000];
        let e: Vec<(i64, u64)> = sizes.iter().enumerate().map(|(i, s)| (i as i64 + 1, *s)).collect();
        assert_eq!(kinds(&quick(&e, "exr")), vec![(Kind::SizeOutlier, 6, 6)], "only the far smaller one");
        // For DPX with no usual size (half or more the same) nothing is guessed.
        assert!(quick(&e, "dpx").is_empty());
    }

    #[test]
    fn cut_off_files_and_format_changes() {
        let mut v: Vec<(i64, u64, HeaderResult)> = (1..=10).map(|f| (f, 3048, Ok(probe(640)))).collect();
        v[4].1 = 2500; // cut off
        v[7].2 = Ok(probe(320)); // other size
        v[8].2 = Ok(probe(320));
        v[9].2 = Err("not a DPX file".into());
        let got = analyse_headers(&v);
        assert_eq!(kinds(&got), vec![(Kind::Unreadable, 10, 10), (Kind::Truncated, 5, 5), (Kind::FormatChange, 8, 9)]);
        assert!(got[1].text.contains("548 bytes short"), "{}", got[1].text);
        assert!(got[2].text.contains("320 x 100") && got[2].text.contains("640 x 100"), "{}", got[2].text);
    }

    #[test]
    fn timecode_jumps_are_reported_at_the_frame_after() {
        let tc = |f: i64, s: u8, fr: u8| (f, 3048u64, Ok(Probe { timecode: Some(Timecode::new(1, 0, s, fr)), ..probe(640) }));
        // 24 fps: frames 1..=5 count on, then 6 jumps ahead by a second, then 7 counts on from there.
        let v = vec![tc(1, 0, 0), tc(2, 0, 1), tc(3, 0, 2), tc(4, 0, 3), tc(5, 0, 4), tc(6, 1, 5), tc(7, 1, 6)];
        let got = analyse_headers(&v);
        assert_eq!(kinds(&got), vec![(Kind::TimecodeJump, 6, 6)]);
        assert!(got[0].text.contains("01:00:00:04") && got[0].text.contains("01:00:01:05") && got[0].text.contains("25 frames for 1"), "{}", got[0].text);
        // A missing frame is not a jump: TC and frame number advance together.
        let v = vec![tc(1, 0, 0), tc(2, 0, 1), tc(5, 0, 4), tc(6, 0, 5)];
        assert!(analyse_headers(&v).is_empty());
        // Across a second boundary without a header rate: inferred from the highest frame seen.
        let at = |f: i64, s: u8, fr: u8| (f, 3048u64, Ok(Probe { timecode: Some(Timecode::new(1, 0, s, fr)), frame_rate: None, ..probe(640) }));
        let mut v: Vec<_> = (0..50).map(|i| at(i + 1, (i / 25) as u8, (i % 25) as u8)).collect();
        assert!(analyse_headers(&v).is_empty(), "25 fps, inferred");
        let _ = v.remove(10);
        assert!(analyse_headers(&v).is_empty(), "a missing frame in a run");
    }

    #[test]
    fn timecode_faster_than_the_header_rate_is_no_jump() {
        // 18 fps film with 25 fps timecode, over three seconds.
        let at = |i: i64| (i + 1, 3048u64, Ok(Probe { timecode: Some(Timecode::new(1, 0, (i / 25) as u8, (i % 25) as u8)), frame_rate: Some(18.0), ..probe(640) }));
        let mut v: Vec<(i64, u64, HeaderResult)> = (0..75).map(at).collect();
        assert_eq!(analyse_headers(&v), vec![]);
        // A real jump is still one.
        v[40].2.as_mut().unwrap().timecode = Some(Timecode::new(1, 0, 9, 0));
        assert!(!analyse_headers(&v).is_empty());
    }

    /// `n` frames of film: `per_count` perforations to a count, `step` to a frame, from perforation
    /// `from` of count 100.
    fn film(n: i64, per_count: i64, step: i64, from: i64) -> Vec<(i64, u64, HeaderResult)> {
        (0..n)
            .map(|i| {
                let p = 100 * per_count + from + i * step;
                let k = ["02".to_string(), "47".to_string(), "123456".to_string()];
                (i + 1, 3048u64, Ok(Probe { keycode: Some((k, (p / per_count) as u32, (p % per_count) as u32)), ..probe(640) }))
            })
            .collect()
    }

    #[test]
    fn film_gauges_have_no_false_keycode_jumps() {
        // Perforations per count, per frame: 35 mm 4-, 3-, 2- and 8-perf, 16 mm, frames for
        // perforations, 65 mm 5-perf; each starting at 0 and in between, forwards and backwards.
        for (per_count, step) in [(64, 4), (64, 3), (64, 2), (64, 8), (20, 1), (16, 1), (120, 5)] {
            for from in 0..step.min(4) {
                for step in [step, -step] {
                    let v = film(320, per_count, step, from);
                    assert_eq!(analyse_headers(&v), vec![], "{step} of {per_count} from {from}");
                    // With frames missing.
                    let some: Vec<_> = v.into_iter().filter(|e| e.0 % 37 != 0 && !(100..=140).contains(&e.0)).collect();
                    assert_eq!(analyse_headers(&some), vec![], "{step} of {per_count} from {from}, with gaps");
                }
            }
        }
        // The count alone, the perforation always 0.
        let count_only: Vec<_> = film(320, 64, 4, 0).into_iter().map(|mut e| { e.2.as_mut().unwrap().keycode.as_mut().unwrap().2 = 0; e }).collect();
        assert_eq!(analyse_headers(&count_only), vec![]);
    }

    #[test]
    fn splices_in_35_mm_are_found() {
        // Four frames cut out at frame 101 (16 perforations), and at frame 201 a cut right on to
        // the next foot.
        let mut v = film(320, 64, 4, 0);
        for (from, perfs) in [(100, 16), (200, 40)] {
            for e in v.iter_mut().skip(from) {
                let k = e.2.as_mut().unwrap().keycode.as_mut().unwrap();
                let p = k.1 * 64 + k.2 + perfs;
                (k.1, k.2) = (p / 64, p % 64);
            }
        }
        let got = analyse_headers(&v);
        assert_eq!(kinds(&got), vec![(Kind::KeycodeJump, 101, 101), (Kind::KeycodeJump, 201, 201)], "{got:?}");
        assert!(got[0].text.contains("20 perforations for 1 frames, usually 4 each"), "{}", got[0].text);
        // A clip too short to pass more than one foot mark, with a splice at the only one.
        let mut v = film(12, 64, 4, 0);
        for e in v.iter_mut().skip(6) {
            let k = e.2.as_mut().unwrap().keycode.as_mut().unwrap();
            (k.1, k.2) = (k.1 + 1, k.2 - 20);
        }
        assert_eq!(kinds(&analyse_headers(&v)), vec![(Kind::KeycodeJump, 7, 7)]);
    }

    #[test]
    fn keycode_jumps_and_changes() {
        // 16 mm: the count goes up every 20 frames, the perforation 0..=19.
        let kc = |f: i64, count: u32, perf: u32, prefix: &str| {
            let k = ["12".to_string(), "45".to_string(), prefix.to_string()];
            (f, 3048u64, Ok(Probe { keycode: Some((k, count, perf)), ..probe(640) }))
        };
        let mut v: Vec<(i64, u64, HeaderResult)> = Vec::new();
        for i in 0..60u32 {
            v.push(kc(i as i64 + 1, 100 + i / 20, i % 20, "123456"));
        }
        assert!(analyse_headers(&v).is_empty());
        // A splice: from frame 31 the count is 5 higher.
        for e in v.iter_mut().skip(30) {
            if let Ok(p) = &mut e.2 {
                p.keycode.as_mut().unwrap().1 += 5;
            }
        }
        let got = analyse_headers(&v);
        assert_eq!(kinds(&got), vec![(Kind::KeycodeJump, 31, 31)], "{got:?}");
        // Another film stock.
        v[45].2.as_mut().unwrap().keycode.as_mut().unwrap().0[2] = "999999".into();
        let got = analyse_headers(&v);
        assert!(got.iter().any(|f| f.kind == Kind::KeycodeJump && f.first == 46 && f.text.contains("changes")), "{got:?}");
    }
}
