//! Image sequence detection.
//!
//! The opening path is parsed into a [`SeqPattern`] right away, with no I/O, so the clicked
//! frame can be read before the folder is even listed. [`scan`] then lists the folder in the
//! background and reports frame numbers in batches.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

mod enumerate;
mod listing;
mod watch;

pub use enumerate::RawEntry;
pub use listing::{Entry, Group, Grouper, Listing, drives, list_folder};
pub use watch::{Changes, DirChange, DirWatch, stat_fresh};

/// `dir/prefix####suffix`, for example `D:/scans/reel1.0010234.dpx` gives prefix `reel1.`,
/// padding 7 and suffix `.dpx`.
///
/// How many digits the numbers are padded to is certain only when the opened name has a leading
/// zero. `frame_500` may belong to `frame_001`... or to `frame_1`..., so there the padding is
/// learnt from the names seen by [`SeqPattern::match_name`] (the folder listing); clones share it.
#[derive(Clone, Debug)]
pub struct SeqPattern {
    pub dir: PathBuf,
    pub prefix: String,
    pub suffix: String,
    /// Digits in the opened name.
    digits: usize,
    /// The padding as far as known, with [`CERTAIN`] added once a leading zero has shown it.
    width: Arc<AtomicUsize>,
}

const CERTAIN: usize = 1 << 16;

/// Does a leading zero show how wide this number is padded?
fn zero_padded(digits: &str) -> bool {
    digits.len() > 1 && digits.starts_with('0')
}

fn digits_of(frame: i64) -> usize {
    frame.unsigned_abs().checked_ilog10().unwrap_or(0) as usize + 1
}

impl SeqPattern {
    /// Split a file path into pattern and frame number, using the last run of digits in the
    /// file stem. Returns `None` if the name contains no frame number.
    pub fn from_path(path: &Path) -> Option<(SeqPattern, i64)> {
        let name = path.file_name()?.to_str()?;
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        // The extension never holds the frame number (".dpx", ".exr", ".tif"...).
        let stem_len = match name.rfind('.') {
            Some(i) if i > 0 => i,
            _ => name.len(),
        };
        let stem = &name[..stem_len];
        let end = stem.rfind(|c: char| c.is_ascii_digit())? + 1;
        let start = stem[..end]
            .rfind(|c: char| !c.is_ascii_digit())
            .map_or(0, |i| i + 1);
        let digits = &stem[start..end];
        if digits.len() > 15 {
            return None;
        }
        let frame: i64 = digits.parse().ok()?;
        Some((
            SeqPattern {
                dir,
                prefix: name[..start].to_string(),
                suffix: name[end..].to_string(),
                digits: digits.len(),
                width: Arc::new(AtomicUsize::new(digits.len() + if zero_padded(digits) { CERTAIN } else { 0 })),
            },
            frame,
        ))
    }

    /// Digits the frame numbers are padded to, as far as known (1: not padded).
    pub fn padding(&self) -> usize {
        self.width.load(Ordering::Relaxed) & !CERTAIN
    }

    /// Is the padding certain without having seen the folder?
    pub fn padding_certain(&self) -> bool {
        self.width.load(Ordering::Relaxed) & CERTAIN != 0
    }

    pub fn file_name(&self, frame: i64) -> String {
        format!("{}{:0width$}{}", self.prefix, frame, self.suffix, width = self.padding())
    }

    /// The other name `frame` may have while the padding is not certain: the plain number. For
    /// reading frames around the opened one before the folder is listed.
    pub fn unpadded_path(&self, frame: i64) -> Option<PathBuf> {
        (!self.padding_certain() && digits_of(frame) < self.padding()).then(|| self.dir.join(format!("{}{frame}{}", self.prefix, self.suffix)))
    }

    pub fn path_for(&self, frame: i64) -> PathBuf {
        self.dir.join(self.file_name(frame))
    }

    /// Frame number if `name` belongs to this sequence.
    pub fn match_name(&self, name: &str) -> Option<i64> {
        let n = name.len();
        if n < self.prefix.len() + self.suffix.len() + 1 {
            return None;
        }
        // `get` instead of slicing: non-ASCII names must not panic on char boundaries.
        let head = name.get(..self.prefix.len())?;
        let rest = name.get(self.prefix.len()..)?;
        let digits = rest.get(..rest.len() - self.suffix.len())?;
        let tail = rest.get(rest.len() - self.suffix.len()..)?;
        // Windows file names are case-insensitive.
        if !head.eq_ignore_ascii_case(&self.prefix) || !tail.eq_ignore_ascii_case(&self.suffix) {
            return None;
        }
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if digits.len() > 15 {
            return None; // as in `from_path`
        }
        let ok = if self.padding_certain() {
            // The exact padding, or longer numbers that outgrew it (frame 10000 at padding 4).
            digits.len() == self.padding() || (digits.len() > self.padding() && !zero_padded(digits))
        } else {
            self.learn(digits)
        };
        if !ok {
            return None;
        }
        digits.parse().ok()
    }

    /// Learn the padding from another number of the sequence; `false` if it cannot be one.
    fn learn(&self, digits: &str) -> bool {
        if zero_padded(digits) {
            // Wider than the opened number, which has no leading zero: another sequence.
            let fits = digits.len() <= self.digits;
            if fits {
                self.width.store(digits.len() | CERTAIN, Ordering::Relaxed);
            }
            return fits;
        }
        // At most as wide as the shortest number. (A certain width is larger: it stays.)
        let shorter = |w: usize| (w & CERTAIN == 0 && digits.len() < w).then_some(digits.len());
        let _ = self.width.try_update(Ordering::Relaxed, Ordering::Relaxed, shorter);
        true
    }

    /// Glob for the directory listing; lets SMB servers filter on their side.
    pub fn glob(&self) -> String {
        format!("{}*{}", self.prefix, self.suffix)
    }
}

/// The main image sequence in `dir`, for opening a folder: the files whose names pass `wanted`
/// (e.g. a supported extension) are grouped by name pattern, and the first frame of the group
/// with the most files is returned (ties: the alphabetically first group). A file without a
/// frame number counts as a group of one. `None` if nothing matches. Lists the folder once.
pub fn main_sequence_in(dir: &Path, wanted: impl Fn(&str) -> bool) -> io::Result<Option<PathBuf>> {
    main_sequence_watched(dir, wanted, |_, _| true)
}

/// [`main_sequence_in`], reporting each file as it is listed: `visit(name, wanted)` (a slow
/// share can take seconds per batch). Return `false` from `visit` to stop: the listing then
/// ends with [`io::ErrorKind::Interrupted`].
pub fn main_sequence_watched(dir: &Path, wanted: impl Fn(&str) -> bool, mut visit: impl FnMut(&str, bool) -> bool) -> io::Result<Option<PathBuf>> {
    use std::collections::HashMap;
    // Per group (case-insensitive prefix and suffix): file count, and the lowest frame's name.
    let mut groups: HashMap<(String, String), (usize, i64, String)> = HashMap::new();
    let mut stopped = false;
    enumerate::list_dir(dir, "*", &mut |name: &OsStr| {
        let name = name.to_str();
        let ok = name.is_some_and(&wanted);
        if !visit(name.unwrap_or(""), ok) {
            stopped = true;
            return false;
        }
        let Some(name) = name.filter(|_| ok) else { return true };
        let (key, frame) = match SeqPattern::from_path(Path::new(name)) {
            Some((p, f)) => ((p.prefix.to_lowercase(), p.suffix.to_lowercase()), f),
            None => ((name.to_lowercase(), String::new()), 0),
        };
        let g = groups.entry(key).or_insert((0, frame, name.to_string()));
        g.0 += 1;
        if frame < g.1 {
            (g.1, g.2) = (frame, name.to_string());
        }
        true
    })?;
    if stopped {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    let best = groups.into_iter().max_by(|(ka, a), (kb, b)| a.0.cmp(&b.0).then_with(|| kb.cmp(ka)));
    Ok(best.map(|(_, (_, _, name))| dir.join(name)))
}

/// List all frames of `pattern` in its directory and report them in batches of up to
/// `batch_size`. Return `false` from `on_batch` to stop early (e.g. the session closed).
/// Frames arrive in directory order, not sorted.
pub fn scan(
    pattern: &SeqPattern,
    batch_size: usize,
    mut on_batch: impl FnMut(&[i64]) -> bool,
) -> io::Result<()> {
    let mut batch = Vec::with_capacity(batch_size);
    let mut stopped = false;
    enumerate::list_dir(&pattern.dir, &pattern.glob(), &mut |name: &OsStr| {
        if let Some(frame) = name.to_str().and_then(|n| pattern.match_name(n)) {
            batch.push(frame);
            if batch.len() >= batch_size {
                stopped = !on_batch(&batch);
                batch.clear();
                return !stopped;
            }
        }
        true
    })?;
    if !batch.is_empty() && !stopped {
        on_batch(&batch);
    }
    Ok(())
}

/// Like [`scan`] with each file's size, which the directory listing carries (no stat per file):
/// `on_entry(frame, size)` for every frame of the pattern, in directory order; return `false` to stop.
pub fn scan_sizes(pattern: &SeqPattern, mut on_entry: impl FnMut(i64, u64) -> bool) -> io::Result<()> {
    enumerate::list_dir_sized(&pattern.dir, &pattern.glob(), &mut |name: &OsStr, size| match name.to_str().and_then(|n| pattern.match_name(n)) {
        Some(frame) => on_entry(frame, size),
        None => true,
    })
}

/// Are these files with numbers in their names separate pictures rather than frames of one
/// sequence? True when the numbers are so far apart that they cannot count frames: a date and time
/// (`PXL_20231224_153012345.jpg`), a serial number. A sequence with a few frames left of a long
/// one, or every hundredth, is still a sequence. `count` files numbered from `first` to `last`.
pub fn separate_pictures(count: usize, first: i64, last: i64) -> bool {
    let span = last.saturating_sub(first);
    (2..=MAX_SEPARATE).contains(&count) && span >= 1_000_000 && span / count as i64 >= 1000
}

/// More files than this are always one sequence.
const MAX_SEPARATE: usize = 4096;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_typical_names() {
        let (p, f) = SeqPattern::from_path(Path::new("D:/scans/reel1.0010234.dpx")).unwrap();
        assert_eq!((p.prefix.as_str(), p.suffix.as_str(), p.padding(), f), ("reel1.", ".dpx", 7, 10234));
        assert_eq!(p.file_name(5), "reel1.0000005.dpx");

        let (p, f) = SeqPattern::from_path(Path::new("shot_v2_1001.exr")).unwrap();
        assert_eq!((p.prefix.as_str(), p.suffix.as_str(), f), ("shot_v2_", ".exr", 1001));

        // A number in the extension-free stem only.
        assert!(SeqPattern::from_path(Path::new("title.dpx")).is_none());
        let (p, f) = SeqPattern::from_path(Path::new("0042.tif")).unwrap();
        assert_eq!((p.prefix.as_str(), f), ("", 42));
    }

    #[test]
    fn matching() {
        let (p, _) = SeqPattern::from_path(Path::new("x/reel.0100.dpx")).unwrap();
        assert_eq!(p.match_name("reel.0101.dpx"), Some(101));
        assert_eq!(p.match_name("REEL.0101.DPX"), Some(101));
        assert_eq!(p.match_name("reel.10000.dpx"), Some(10000));
        assert_eq!(p.match_name("reel.010.dpx"), None);
        assert_eq!(p.match_name("reel.01a1.dpx"), None);
        assert_eq!(p.match_name("other.0101.dpx"), None);
        assert_eq!(p.match_name("reel.0101.dpx.bak"), None);
    }

    #[test]
    fn numbers_without_padding() {
        // Opened in the middle of frame_1 ... frame_1000.
        let (p, f) = SeqPattern::from_path(Path::new("x/frame_500.dpx")).unwrap();
        assert_eq!((f, p.padding_certain()), (500, false));
        // Before the folder is listed: both names a shorter number may have.
        assert_eq!(p.file_name(99), "frame_099.dpx");
        assert_eq!(p.unpadded_path(99), Some(Path::new("x").join("frame_99.dpx")));
        assert_eq!(p.unpadded_path(501), None);
        let copy = p.clone();
        for n in [1000, 7, 10, 999, 0] {
            assert_eq!(p.match_name(&format!("frame_{n}.dpx")), Some(n));
        }
        assert_eq!((copy.padding(), copy.file_name(7), copy.file_name(1000)), (1, "frame_7.dpx".into(), "frame_1000.dpx".into()));
        assert_eq!(copy.unpadded_path(7), None);
    }

    #[test]
    fn padding_shown_by_a_leading_zero() {
        // The opened number has outgrown the padding; the shorter ones show it.
        let (p, _) = SeqPattern::from_path(Path::new("x/scan_10000.dpx")).unwrap();
        assert_eq!(p.match_name("scan_9999.dpx"), Some(9999));
        assert_eq!(p.match_name("scan_0001.dpx"), Some(1));
        assert_eq!((p.padding(), p.file_name(1), p.file_name(10001)), (4, "scan_0001.dpx".into(), "scan_10001.dpx".into()));
        // From here on it is certain.
        assert_eq!(p.match_name("scan_12.dpx"), None);
        assert_eq!(p.match_name("scan_00012.dpx"), None);
        assert_eq!(p.padding(), 4);

        let (p, _) = SeqPattern::from_path(Path::new("x/scan_500.dpx")).unwrap();
        assert_eq!(p.match_name("scan_00499.dpx"), None, "another sequence");
        let (p, _) = SeqPattern::from_path(Path::new("x/scan_0500.dpx")).unwrap();
        assert!(p.padding_certain());
        assert_eq!(p.match_name("scan_7.dpx"), None);
    }

    #[test]
    fn numbers_that_do_not_count_frames() {
        // Times of day with milliseconds, on one day.
        assert!(separate_pictures(2, 93_012_345, 153_012_345));
        assert!(separate_pictures(400, 63_012_345, 233_012_345));
        // A long scan, two frames of it, every hundredth frame, and two ends of a 7-digit reel.
        assert!(!separate_pictures(200_000, 86_400, 286_399));
        assert!(!separate_pictures(2, 86_400, 286_399));
        assert!(!separate_pictures(20_000, 0, 2_000_000));
        assert!(!separate_pictures(1, 153_012_345, 153_012_345));
    }

    #[test]
    fn scan_directory() {
        let dir = std::env::temp_dir().join(format!("lantern_seq_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in [1, 2, 3, 7] {
            std::fs::write(dir.join(format!("a.{f:04}.dpx")), b"").unwrap();
        }
        std::fs::write(dir.join("a.0004.txt"), b"").unwrap();
        std::fs::write(dir.join("b.0004.dpx"), b"").unwrap();
        let (p, _) = SeqPattern::from_path(&dir.join("a.0002.dpx")).unwrap();
        let mut all = Vec::new();
        scan(&p, 2, |b| {
            all.extend_from_slice(b);
            true
        })
        .unwrap();
        all.sort();
        assert_eq!(all, vec![1, 2, 3, 7]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn main_sequence_of_a_folder() {
        let dir = std::env::temp_dir().join(format!("lantern_seq_main_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dpx = |n: &str| n.to_ascii_lowercase().ends_with(".dpx");
        assert_eq!(main_sequence_in(&dir, dpx).unwrap(), None);

        std::fs::write(dir.join("slate.dpx"), b"").unwrap();
        assert_eq!(main_sequence_in(&dir, dpx).unwrap(), Some(dir.join("slate.dpx")));

        // The longest sequence wins and opens at its lowest frame, whatever the listing order.
        for f in [3, 1, 2] {
            std::fs::write(dir.join(format!("a_{f:04}.dpx")), b"").unwrap();
        }
        for f in [12, 10, 11, 13, 9] {
            std::fs::write(dir.join(format!("reel_{f:07}.DPX")), b"").unwrap();
        }
        for f in 0..20 {
            std::fs::write(dir.join(format!("notes_{f}.txt")), b"").unwrap();
        }
        assert_eq!(main_sequence_in(&dir, dpx).unwrap(), Some(dir.join("reel_0000009.DPX")));

        // Equal length: the alphabetically first group.
        for f in [4, 5] {
            std::fs::write(dir.join(format!("a_{f:04}.dpx")), b"").unwrap();
        }
        assert_eq!(main_sequence_in(&dir, dpx).unwrap(), Some(dir.join("a_0001.dpx")));

        // Every file is reported, wanted or not; stopping interrupts the listing.
        let (mut seen, mut wanted) = (0, 0);
        main_sequence_watched(&dir, dpx, |_, w| {
            seen += 1;
            wanted += w as usize;
            true
        })
        .unwrap();
        assert_eq!((seen, wanted), (31, 11));
        let stop = main_sequence_watched(&dir, dpx, |_, _| false);
        assert_eq!(stop.unwrap_err().kind(), io::ErrorKind::Interrupted);
        std::fs::remove_dir_all(&dir).ok();
    }
}
