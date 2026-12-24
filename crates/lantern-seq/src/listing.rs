//! A folder listing for a file browser: subfolders, image sequences collapsed into one group
//! each, and the other files. Built from one directory listing (no stat per file), and
//! incrementally, so a browser can show a slow share's folder while it is still being listed.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::SeqPattern;
use crate::enumerate::{self, RawEntry};

/// A folder or a file that is not part of a sequence group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Files sharing a name pattern (`prefix####suffix`, case-insensitive), or a single file
/// without a frame number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    /// As spelled by the lowest frame.
    pub prefix: String,
    pub suffix: String,
    pub padding: usize,
    /// File name of the lowest frame: the one to open.
    pub first_name: String,
    pub first: i64,
    pub last: i64,
    /// Files in the group.
    pub count: usize,
    pub bytes: u64,
    /// Latest modification time of its files.
    pub modified: Option<SystemTime>,
    /// The file name has no frame number.
    pub single: bool,
}

impl Group {
    /// Frame numbers between first and last that have no file.
    pub fn missing(&self) -> u64 {
        let span = (self.last - self.first).unsigned_abs() + 1;
        span.saturating_sub(self.count as u64)
    }

    /// `reel.[0001001-0012440].dpx`, or the file name for a group of one.
    pub fn label(&self) -> String {
        if self.single || self.count == 1 {
            return self.first_name.clone();
        }
        let w = self.padding;
        format!("{}[{:0w$}-{:0w$}]{}", self.prefix, self.first, self.last, self.suffix)
    }
}

/// A folder's contents, each list sorted by name (case-insensitive; numbers in names compare
/// by value only within groups, by the lowest frame's name otherwise).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub folders: Vec<Entry>,
    /// Files that pass the sequence filter, grouped.
    pub groups: Vec<Group>,
    /// Files that do not (movies, sidecars, anything else).
    pub others: Vec<Entry>,
    /// Entries listed, hidden ones included.
    pub listed: usize,
}

/// Builds a [`Listing`] one entry at a time.
#[derive(Default)]
pub struct Grouper {
    folders: Vec<Entry>,
    others: Vec<Entry>,
    groups: HashMap<(String, String), Group>,
    /// The single files of each group that may turn out to be separate pictures
    /// ([`crate::separate_pictures`]); dropped when it has too many.
    members: HashMap<(String, String), Vec<Group>>,
    listed: usize,
    changed: bool,
}

impl Grouper {
    /// Add one listed entry. `seq` says whether a file may be part of a sequence (an image
    /// type); hidden entries are counted but left out.
    pub fn add(&mut self, name: &str, e: &RawEntry, seq: bool) {
        self.listed += 1;
        if e.hidden {
            return;
        }
        self.changed = true;
        let entry = || Entry { name: name.to_string(), size: e.size, modified: e.modified };
        if e.is_dir {
            self.folders.push(entry());
            return;
        }
        if !seq {
            self.others.push(entry());
            return;
        }
        let (key, pattern, frame) = match SeqPattern::from_path(Path::new(name)) {
            Some((p, f)) => ((p.prefix.to_lowercase(), p.suffix.to_lowercase()), Some(p), f),
            None => ((name.to_lowercase(), String::new()), None, 0),
        };
        let single = pattern.is_none();
        let (prefix, suffix, padding) = pattern.map_or((name.to_string(), String::new(), 0), |p| {
            let w = p.padding();
            (p.prefix, p.suffix, w)
        });
        let alone = Group {
            prefix,
            suffix,
            padding,
            first_name: name.to_string(),
            first: frame,
            last: frame,
            count: 1,
            bytes: e.size,
            modified: e.modified,
            single,
        };
        let Some(g) = self.groups.get_mut(&key) else {
            if !single {
                self.members.insert(key.clone(), vec![alone.clone()]);
            }
            self.groups.insert(key, alone);
            return;
        };
        if let Some(m) = self.members.get_mut(&key) {
            if m.len() < crate::MAX_SEPARATE {
                m.push(alone);
            } else {
                self.members.remove(&key);
            }
        }
        g.count += 1;
        g.bytes += e.size;
        g.modified = g.modified.max(e.modified);
        if frame < g.first {
            g.first = frame;
            g.first_name = name.to_string();
            g.padding = padding;
        }
        g.last = g.last.max(frame);
    }

    /// Entries listed so far, hidden ones included.
    pub fn listed(&self) -> usize {
        self.listed
    }

    /// Anything added since the last [`Grouper::take_changed`]?
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// The listing so far, sorted.
    pub fn snapshot(&self) -> Listing {
        let key = |s: &str| s.to_lowercase();
        let mut folders = self.folders.clone();
        folders.sort_by_cached_key(|e| key(&e.name));
        let mut others = self.others.clone();
        others.sort_by_cached_key(|e| key(&e.name));
        let mut groups: Vec<Group> = Vec::with_capacity(self.groups.len());
        for (k, g) in &self.groups {
            match self.members.get(k) {
                Some(m) if crate::separate_pictures(g.count, g.first, g.last) => groups.extend(m.iter().cloned()),
                _ => groups.push(g.clone()),
            }
        }
        groups.sort_by_cached_key(|g| key(&g.first_name));
        Listing { folders, groups, others, listed: self.listed }
    }
}

/// List `dir` into a [`Listing`]. `seq(name)` says which files may form sequences; `progress`
/// gets the grouper every `every` entries (and at the end) and returns `false` to stop, which
/// ends the listing with [`io::ErrorKind::Interrupted`].
pub fn list_folder(dir: &Path, seq: impl Fn(&str) -> bool, every: usize, mut progress: impl FnMut(&mut Grouper) -> bool) -> io::Result<Listing> {
    let mut g = Grouper::default();
    let mut stopped = false;
    enumerate::list_entries(dir, "*", &mut |name: &OsStr, e| {
        let Some(name) = name.to_str() else {
            g.listed += 1;
            return true;
        };
        g.add(name, &e, !e.is_dir && seq(name));
        if g.listed % every.max(1) == 0 && !progress(&mut g) {
            stopped = true;
            return false;
        }
        true
    })?;
    if stopped || !progress(&mut g) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(g.snapshot())
}

/// Drive roots, from the drive bitmask (no I/O).
pub fn drives() -> Vec<PathBuf> {
    enumerate::drives()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u64) -> RawEntry {
        RawEntry { size, ..Default::default() }
    }

    #[test]
    fn groups_sequences_and_keeps_the_rest() {
        let mut g = Grouper::default();
        for f in [5, 3, 4, 8] {
            g.add(&format!("reel.{f:04}.dpx"), &file(10), true);
        }
        g.add("REEL.0009.DPX", &file(10), true);
        g.add("title.dpx", &file(1), true);
        g.add("clip_01.mov", &file(100), false);
        g.add("clip_02.mov", &file(100), false);
        g.add("Sub", &RawEntry { is_dir: true, ..Default::default() }, false);
        g.add("Thumbs.db", &RawEntry { hidden: true, ..Default::default() }, false);
        let l = g.snapshot();
        assert_eq!(l.listed, 10);
        assert_eq!(l.folders.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Sub"]);
        assert_eq!(l.others.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["clip_01.mov", "clip_02.mov"]);
        assert_eq!(l.groups.len(), 2);
        let reel = &l.groups[0];
        assert_eq!((reel.first, reel.last, reel.count, reel.bytes, reel.missing()), (3, 9, 5, 50, 2));
        assert_eq!(reel.first_name, "reel.0003.dpx");
        assert_eq!(reel.label(), "reel.[0003-0009].dpx");
        let title = &l.groups[1];
        assert!(title.single);
        assert_eq!(title.label(), "title.dpx");
    }

    #[test]
    fn pictures_named_by_time_are_listed_one_by_one() {
        let mut g = Grouper::default();
        for t in ["093012345", "153012345", "153013001"] {
            g.add(&format!("PXL_20231224_{t}.jpg"), &file(7), true);
        }
        let l = g.snapshot();
        assert_eq!(l.groups.iter().map(Group::label).collect::<Vec<_>>(), ["PXL_20231224_093012345.jpg", "PXL_20231224_153012345.jpg", "PXL_20231224_153013001.jpg"]);
        assert!(l.groups.iter().all(|g| (g.count, g.bytes, g.missing()) == (1, 7, 0)));
        // Too many files to be anything but a sequence: the single ones are let go.
        for f in 0..=crate::MAX_SEPARATE {
            g.add(&format!("a_{f}.dpx"), &file(1), true);
        }
        assert_eq!(g.members.len(), 1);
        assert_eq!(g.snapshot().groups.len(), 4);
    }

    #[test]
    fn lone_numbered_file_shows_its_name() {
        let mut g = Grouper::default();
        g.add("still_0042.tif", &file(1), true);
        assert_eq!(g.snapshot().groups[0].label(), "still_0042.tif");
    }

    #[test]
    fn lists_a_real_folder() {
        let dir = std::env::temp_dir().join(format!("lantern_listing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("child")).unwrap();
        for f in 1..=4 {
            std::fs::write(dir.join(format!("a_{f:03}.dpx")), b"xx").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), b"").unwrap();
        let dpx = |n: &str| n.ends_with(".dpx");
        let mut calls = 0;
        let l = list_folder(&dir, dpx, 2, |_| {
            calls += 1;
            true
        })
        .unwrap();
        assert!(calls >= 3);
        assert_eq!(l.folders.len(), 1);
        assert_eq!(l.others.len(), 1);
        assert_eq!((l.groups[0].count, l.groups[0].bytes), (4, 8));
        assert!(l.groups[0].modified.is_some());
        let stop = list_folder(&dir, dpx, 1, |_| false);
        assert_eq!(stop.unwrap_err().kind(), io::ErrorKind::Interrupted);
        std::fs::remove_dir_all(&dir).ok();
    }
}
