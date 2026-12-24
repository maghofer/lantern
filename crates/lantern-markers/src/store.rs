//! The sidecar file: which media it belongs to, how it is named, and atomic reading and writing.
//!
//! One file per media, in a folder of the user's choice (default `%APPDATA%\Lantern\markers`). Single
//! user: no locking and no merging. The file name comes from the media's name and a hash of its
//! folder with the drive letter resolved, so `U:\reel` and `\\server\share\reel` find the same file.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::Marker;

pub const VERSION: u32 = 1;
pub const FILE_SUFFIX: &str = ".lantern-markers.json";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("not a Lantern markers file: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the file is from a newer Lantern (version {0})")]
    Newer(u32),
}

/// What a markers file belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaId {
    /// A name for people and for the file name: the sequence's stem, or the movie's file name.
    pub name: String,
    /// The sequence pattern (`scan.%07d.dpx`), empty for a movie.
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub first: i64,
    #[serde(default)]
    pub last: i64,
    /// The folder as the user opened it (shown when asking "use these markers?").
    pub folder: String,
}

/// FNV-1a, 64 bit: a stable hash (std's is not).
fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// The folder in a comparable form: backslashes, no trailing one, lower case, and a mapped drive
/// letter replaced by its network path (`drives`: letter → `\\server\share`).
pub fn normalise_folder(folder: &str, drives: &[(char, String)]) -> String {
    let mut f = folder.replace('/', "\\");
    if let Some(letter) = f.chars().next().filter(|_| f.as_bytes().get(1) == Some(&b':'))
        && let Some((_, unc)) = drives.iter().find(|(d, _)| d.eq_ignore_ascii_case(&letter)) {
            f = format!("{}{}", unc.trim_end_matches('\\'), &f[2..]);
        }
    f.trim_end_matches('\\').to_lowercase()
}

/// A file-name-safe version of `name`.
fn sanitise(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.') { c } else { '_' }).collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "media".into() } else { s.chars().take(80).collect() }
}

impl MediaId {
    /// `<name>.<8 hex of the folder>.lantern-markers.json`
    pub fn file_name(&self, drives: &[(char, String)]) -> String {
        let h = fnv1a(&normalise_folder(&self.folder, drives)) as u32;
        format!("{}.{h:08x}{FILE_SUFFIX}", sanitise(&self.name))
    }

    /// Same media, as far as the sequence pattern goes (used when the folder differs).
    pub fn same_pattern(&self, other: &MediaId) -> bool {
        self.name == other.name && self.pattern == other.pattern
    }
}

/// Markers files in `dir` written for the same name and pattern as `id` but not for its folder
/// (the "These markers were written for … Use them?" question). Reads each candidate's header.
pub fn find_other_folders(dir: &Path, id: &MediaId, drives: &[(char, String)]) -> Vec<(PathBuf, MediaId)> {
    let own = id.file_name(drives);
    let prefix = format!("{}.", sanitise(&id.name));
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found = Vec::new();
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n == own || !n.starts_with(&prefix) || !n.ends_with(FILE_SUFFIX) {
            continue;
        }
        if let Ok(f) = MarkerFile::load(&e.path())
            && let Some(m) = f.media.filter(|m| m.same_pattern(id)) {
                found.push((e.path(), m));
            }
    }
    found
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarkerFile {
    pub version: u32,
    #[serde(default)]
    pub media: Option<MediaId>,
    #[serde(default)]
    pub markers: Vec<Marker>,
    /// Timecode of the media's first frame, as text, when the user had to give one for Resolve.
    #[serde(default)]
    pub start_tc: Option<String>,
    /// Fields from a newer Lantern, kept on rewrite.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for MarkerFile {
    fn default() -> Self {
        MarkerFile { version: VERSION, media: None, markers: Vec::new(), start_tc: None, extra: BTreeMap::new() }
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl MarkerFile {
    pub fn new(media: MediaId) -> MarkerFile {
        MarkerFile { media: Some(media), ..Default::default() }
    }

    pub fn parse(text: &str) -> Result<MarkerFile, StoreError> {
        let f: MarkerFile = serde_json::from_str(text)?;
        if f.version > VERSION {
            return Err(StoreError::Newer(f.version));
        }
        Ok(f)
    }

    pub fn load(path: &Path) -> Result<MarkerFile, StoreError> {
        Self::parse(&std::fs::read_to_string(path)?)
    }

    /// The file's text.
    pub fn to_text(&self) -> Result<String, StoreError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Written to a temporary file next to `path` and renamed over it: a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, self.to_text()?)?;
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        Ok(())
    }

    fn next_id(&self) -> u64 {
        self.markers.iter().map(|m| m.id).max().map_or(1, |m| m + 1)
    }

    /// Add a marker (it gets an id and times); returns the id.
    pub fn add(&mut self, mut m: Marker) -> u64 {
        m.id = self.next_id();
        m.created = now();
        m.modified = m.created;
        let id = m.id;
        self.markers.push(m);
        id
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let n = self.markers.len();
        self.markers.retain(|m| m.id != id);
        self.markers.len() != n
    }

    pub fn get(&self, id: u64) -> Option<&Marker> {
        self.markers.iter().find(|m| m.id == id)
    }

    /// Edit a marker; the modified time is set.
    pub fn edit(&mut self, id: u64, f: impl FnOnce(&mut Marker)) -> bool {
        match self.markers.iter_mut().find(|m| m.id == id) {
            Some(m) => {
                f(m);
                m.modified = now();
                true
            }
            None => false,
        }
    }

    /// Markers sorted by frame (then id).
    pub fn sorted(&self) -> Vec<&Marker> {
        let mut v: Vec<&Marker> = self.markers.iter().collect();
        v.sort_by_key(|m| (m.frame, m.id));
        v
    }

    /// The marker at or covering `frame` (the earliest one).
    pub fn at(&self, frame: i64) -> Option<&Marker> {
        self.sorted().into_iter().find(|m| m.covers(frame))
    }

    /// The first marker after `frame` (by its start).
    pub fn next_after(&self, frame: i64) -> Option<&Marker> {
        self.sorted().into_iter().find(|m| m.frame > frame)
    }

    /// The last marker before `frame` (by its start).
    pub fn prev_before(&self, frame: i64) -> Option<&Marker> {
        self.sorted().into_iter().rev().find(|m| m.frame < frame)
    }

    /// Add markers read from an EDL: those already there (same frame, colour, name and comment) are
    /// skipped. Returns (added, already there).
    pub fn merge(&mut self, incoming: Vec<Marker>) -> (usize, usize) {
        let (mut added, mut skipped) = (0, 0);
        for m in incoming {
            let dup = self.markers.iter().any(|e| e.frame == m.frame && e.colour == m.colour && e.name == m.name && e.comment == m.comment);
            if dup {
                skipped += 1;
            } else {
                self.add(m);
                added += 1;
            }
        }
        (added, skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Colour;

    fn id(folder: &str) -> MediaId {
        MediaId { name: "Reel".into(), pattern: "%07d.dpx".into(), first: 1, last: 160, folder: folder.into() }
    }

    #[test]
    fn mapped_drive_and_unc_share_a_file() {
        let drives = [('U', r"\\server\Share".to_string())];
        let a = id(r"U:\Scans\REEL_RGB").file_name(&drives);
        let b = id(r"\\server\share\scans\reel_rgb\").file_name(&drives);
        assert_eq!(a, b);
        assert!(a.starts_with("Reel.") && a.ends_with(FILE_SUFFIX), "{a}");
        // A different folder is a different file; no drive map keeps `U:` separate from the UNC form.
        assert_ne!(a, id(r"U:\Scans\REEL_RGBA").file_name(&drives));
        assert_ne!(id(r"U:\x").file_name(&[]), id(r"\\server\Share\x").file_name(&[]));
    }

    #[test]
    fn names_are_made_safe() {
        let mut i = id("x");
        i.name = "a/b:c*?.".into();
        assert!(i.file_name(&[]).starts_with("a_b_c__."), "{}", i.file_name(&[]));
        i.name = "".into();
        assert!(i.file_name(&[]).starts_with("media."));
    }

    #[test]
    fn ids_navigation_and_merge() {
        let mut f = MarkerFile::new(id("x"));
        let a = f.add(Marker::new(10, Colour::Red));
        let b = f.add(Marker { duration: 5, ..Marker::new(20, Colour::Blue) });
        assert_eq!((a, b), (1, 2));
        assert_eq!(f.at(22).map(|m| m.id), Some(b));
        assert_eq!(f.at(25).map(|m| m.id), None);
        assert_eq!(f.next_after(10).map(|m| m.id), Some(b));
        assert_eq!(f.prev_before(20).map(|m| m.id), Some(a));
        assert!(f.prev_before(10).is_none());
        assert!(f.remove(a) && !f.remove(a));
        assert_eq!(f.add(Marker::new(1, Colour::Cyan)), 3, "ids are not reused while a higher one exists");
        let dup = Marker { duration: 5, ..Marker::new(20, Colour::Blue) };
        assert_eq!(f.merge(vec![dup, Marker::new(30, Colour::Green)]), (1, 1));
    }

    #[test]
    fn round_trip_keeps_unknown_fields_and_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("lantern-markers-test-{}", std::process::id()));
        let path = dir.join("a").join("x.lantern-markers.json");
        let text = r#"{"version":1,"media":{"name":"n","folder":"f"},"markers":[{"id":3,"frame":7,"name":"hi"}],"future":{"a":[1,2]}}"#;
        let f = MarkerFile::parse(text).unwrap();
        assert_eq!(f.markers[0].duration, 1, "missing fields default");
        f.save(&path).unwrap();
        let again = MarkerFile::load(&path).unwrap();
        assert_eq!(again, f);
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"future\""));
        assert!(!path.with_extension("json.tmp").exists());
        // Overwrite works.
        f.save(&path).unwrap();
        assert!(MarkerFile::parse(r#"{"version":99}"#).is_err());
        assert!(MarkerFile::parse("nope").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_markers_written_for_another_folder() {
        let dir = std::env::temp_dir().join(format!("lantern-markers-find-{}", std::process::id()));
        let mut f = MarkerFile::new(id(r"\\server\share\reel"));
        f.add(Marker::new(1, Colour::Red));
        f.save(&dir.join(f.media.as_ref().unwrap().file_name(&[]))).unwrap();
        let here = id(r"D:\copy\reel");
        let found = find_other_folders(&dir, &here, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1.folder, r"\\server\share\reel");
        assert!(find_other_folders(&dir, &id(r"\\server\share\reel"), &[]).is_empty(), "its own file is not 'another'");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
