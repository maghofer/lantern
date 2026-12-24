//! What Lantern remembers between runs, in `%APPDATA%\Lantern\state.toml`.
//!
//! Unlike `settings.toml` (written by the user, with comments, never rewritten by Lantern) this
//! file is Lantern's own: written whenever something in it changes, on a background thread.
//! A missing or broken file just means "nothing remembered". `[startup] restore = "default"` in
//! the settings makes Lantern ignore all of it except the volume at start (it is still written).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct State {
    /// LUTs chosen lately (full paths), newest first. Offered in the LUT menu, never loaded at
    /// start: a LUT the viewer applies by itself, unasked, could be mistaken for the scan.
    pub recent_luts: Vec<PathBuf>,
    /// View transform choice (`ViewTransform::name`): "auto", "srgb", "rec709", "raw".
    pub view: Option<String>,
    /// Audio volume in percent (0..=100).
    pub volume: Option<u8>,
    /// Panels, scopes and compare settings as last left.
    pub layout: Option<Layout>,
    /// The file dialog's pinned folders and where each dialog was left.
    pub browser: BrowserState,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct BrowserState {
    pub pinned: Vec<PathBuf>,
    /// Dialog key ("open", "lut", ...) -> folder.
    pub folders: BTreeMap<String, PathBuf>,
}

/// The window's layout and the scope and compare settings (not B itself, its offset or
/// placement, nor the wipe line's position, which belong to the images). Plain values; `layout.rs`
/// turns them into the app's own types. Missing keys take [`Layout::default`].
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub info: bool,
    pub skip_gaps: bool,
    /// The timeline's ruler shows timecode (off: frame numbers).
    pub timeline_tc: bool,
    /// "All frames" (off: realtime, dropping frames).
    pub all_frames: bool,
    pub markers: bool,
    pub check: bool,
    pub playlist: bool,
    /// The playlist as one flat list (off: grouped by folder).
    pub playlist_flat: bool,
    /// The panel over the picture stays while playing.
    pub panel_pinned: bool,
    /// The scopes have their own window, and its place: x, y, width, height (all 0: none yet).
    pub scopes_undocked: bool,
    pub scopes_window: [f32; 4],
    pub hud: bool,
    pub probe: bool,
    pub scopes: bool,
    pub scope_displayed: bool,
    pub scope_marquee: bool,
    pub histogram: bool,
    pub histogram_luma: bool,
    pub histogram_log: bool,
    pub waveform: bool,
    /// "luma", "rgb" or "parade".
    pub waveform_mode: String,
    pub waveform_brightness: f32,
    pub cineon_lines: bool,
    pub video_lines: bool,
    pub waveform_lowpass: bool,
    pub vectorscope: bool,
    /// "auto", "601", "709" or "2020".
    pub vectorscope_matrix: String,
    pub vectorscope_zoom: f32,
    pub vectorscope_brightness: f32,
    /// "a", "b", "wipe", "blend" or "difference" (used once B is open).
    pub compare_mode: String,
    pub side_by_side: bool,
    pub stacked: bool,
    pub wipe_angle: f32,
    pub wipe_line: bool,
    pub blend: f32,
    pub b_lut: bool,
    /// B's view transform (`ViewTransform::name`).
    pub b_view: String,
    pub difference_gain: f32,
    pub difference_colour: bool,
    pub difference_raw: bool,
    pub threshold_on: bool,
    pub threshold: f32,
}

impl Default for Layout {
    /// What Lantern shows without settings or memory.
    fn default() -> Self {
        Layout {
            info: false,
            skip_gaps: false,
            timeline_tc: false,
            all_frames: false,
            markers: false,
            check: false,
            playlist: false,
            playlist_flat: false,
            panel_pinned: false,
            scopes_undocked: false,
            scopes_window: [0.0; 4],
            hud: false,
            probe: true,
            scopes: false,
            scope_displayed: false,
            scope_marquee: true,
            histogram: true,
            histogram_luma: false,
            histogram_log: false,
            waveform: true,
            waveform_mode: "parade".into(),
            waveform_brightness: 1.0,
            cineon_lines: false,
            video_lines: false,
            waveform_lowpass: false,
            vectorscope: false,
            vectorscope_matrix: "auto".into(),
            vectorscope_zoom: 1.0,
            vectorscope_brightness: 1.0,
            compare_mode: "a".into(),
            side_by_side: false,
            stacked: false,
            wipe_angle: 0.0,
            wipe_line: true,
            blend: 0.5,
            b_lut: false,
            b_view: "auto".into(),
            difference_gain: 4.0,
            difference_colour: false,
            difference_raw: false,
            threshold_on: false,
            threshold: 0.02,
        }
    }
}

impl Layout {
    /// The `[layout]` table.
    fn to_toml(&self) -> String {
        let b = |k: &str, v: bool| format!("{k} = {v}\n");
        let f = |k: &str, v: f32| format!("{k} = {}\n", if v.is_finite() { format!("{v:?}") } else { "0.0".into() });
        let s = |k: &str, v: &str| format!("{k} = {}\n", quote(v));
        let mut out = String::from("\n[layout]\n");
        out += &b("info", self.info);
        out += &b("skip_gaps", self.skip_gaps);
        out += &b("timeline_tc", self.timeline_tc);
        out += &b("all_frames", self.all_frames);
        out += &b("markers", self.markers);
        out += &b("check", self.check);
        out += &b("playlist", self.playlist);
        out += &b("playlist_flat", self.playlist_flat);
        out += &b("panel_pinned", self.panel_pinned);
        out += &b("scopes_undocked", self.scopes_undocked);
        let place: Vec<String> = self.scopes_window.iter().map(|v| format!("{:?}", if v.is_finite() { *v } else { 0.0 })).collect();
        out += &format!("scopes_window = [{}]\n", place.join(", "));
        out += &b("hud", self.hud);
        out += &b("probe", self.probe);
        out += &b("scopes", self.scopes);
        out += &b("scope_displayed", self.scope_displayed);
        out += &b("scope_marquee", self.scope_marquee);
        out += &b("histogram", self.histogram);
        out += &b("histogram_luma", self.histogram_luma);
        out += &b("histogram_log", self.histogram_log);
        out += &b("waveform", self.waveform);
        out += &s("waveform_mode", &self.waveform_mode);
        out += &f("waveform_brightness", self.waveform_brightness);
        out += &b("cineon_lines", self.cineon_lines);
        out += &b("video_lines", self.video_lines);
        out += &b("waveform_lowpass", self.waveform_lowpass);
        out += &b("vectorscope", self.vectorscope);
        out += &s("vectorscope_matrix", &self.vectorscope_matrix);
        out += &f("vectorscope_zoom", self.vectorscope_zoom);
        out += &f("vectorscope_brightness", self.vectorscope_brightness);
        out += &s("compare_mode", &self.compare_mode);
        out += &b("side_by_side", self.side_by_side);
        out += &b("stacked", self.stacked);
        out += &f("wipe_angle", self.wipe_angle);
        out += &b("wipe_line", self.wipe_line);
        out += &f("blend", self.blend);
        out += &b("b_lut", self.b_lut);
        out += &s("b_view", &self.b_view);
        out += &f("difference_gain", self.difference_gain);
        out += &b("difference_colour", self.difference_colour);
        out += &b("difference_raw", self.difference_raw);
        out += &b("threshold_on", self.threshold_on);
        out += &f("threshold", self.threshold);
        out
    }
}

pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Lantern").join("state.toml"))
}

impl State {
    pub fn load(path: &Path) -> State {
        std::fs::read_to_string(path).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn to_toml(&self) -> String {
        let mut s = String::from("# Written by Lantern; settings go in settings.toml.\n");
        if !self.recent_luts.is_empty() {
            let luts: Vec<String> = self.recent_luts.iter().map(|p| format!("  {},\n", quote(&p.to_string_lossy()))).collect();
            s += &format!("recent_luts = [\n{}]\n", luts.concat());
        }
        if let Some(v) = &self.view {
            s += &format!("view = {}\n", quote(v));
        }
        if let Some(v) = self.volume {
            s += &format!("volume = {v}\n");
        }
        // A table: after every top-level key.
        if let Some(l) = &self.layout {
            s += &l.to_toml();
        }
        let b = &self.browser;
        if !b.pinned.is_empty() || !b.folders.is_empty() {
            let pins: Vec<String> = b.pinned.iter().map(|p| format!("  {},\n", quote(&p.to_string_lossy()))).collect();
            s += &format!("\n[browser]\npinned = [\n{}]\n", pins.concat());
            if !b.folders.is_empty() {
                s += "\n[browser.folders]\n";
                for (k, p) in &b.folders {
                    s += &format!("{} = {}\n", quote(k), quote(&p.to_string_lossy()));
                }
            }
        }
        s
    }

    /// Write on a background thread (replacing the file via a temporary, so a crash never leaves
    /// half a file).
    pub fn save_in_background(&self, path: PathBuf) {
        let (turn, text) = (next_turn(), self.to_toml());
        std::thread::spawn(move || write(turn, &path, &text));
    }

    /// Write now (at exit: a small local file, about a millisecond).
    pub fn save(&self, path: &Path) {
        write(next_turn(), path, &self.to_toml());
    }
}

/// The place of a save in line, taken when it is asked for (its thread may start later).
pub(crate) fn next_turn() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Writes one at a time (they share the temporary file). A save that comes after a newer one of
/// the same file is dropped, so the newest state always stays.
pub(crate) fn write_file(turn: u64, path: &Path, text: &str) -> std::io::Result<()> {
    /// The newest turn written to each file; held for the whole write.
    static WRITTEN: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());
    let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let newest = written.entry(path.to_path_buf()).or_default();
    if turn < *newest {
        return Ok(());
    }
    // Another Lantern may be saving too: its temporary file has another name.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    *newest = turn;
    Ok(())
}

/// Files that could not be written: once each, until a write works again.
#[derive(Default)]
struct Failures {
    failing: BTreeSet<PathBuf>,
    new: Vec<String>,
}

static FAILURES: Mutex<Failures> = Mutex::new(Failures { failing: BTreeSet::new(), new: Vec::new() });

/// [`write_file`] for what Lantern remembers by itself; a failure goes to [`take_failures`].
pub(crate) fn write(turn: u64, path: &Path, text: &str) {
    let r = write_file(turn, path, text);
    let mut f = FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    match r {
        Ok(()) => {
            f.failing.remove(path);
        }
        Err(e) => {
            if f.failing.insert(path.to_path_buf()) {
                f.new.push(format!("Could not write {}: {e}. Changes are not remembered until this works again.", path.display()));
            }
        }
    }
}

/// Failed writes not reported yet (for the warnings in the top bar).
pub fn take_failures() -> Vec<String> {
    std::mem::take(&mut FAILURES.lock().unwrap_or_else(|e| e.into_inner()).new)
}

/// A TOML basic string.
pub(crate) fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for p in [r"C:\LUTs\print.cube", r#"\\server\share\it's "odd"\ä.3dl"#] {
            let s = State { recent_luts: vec![PathBuf::from(p), PathBuf::from(r"D:\b.cube")], view: Some("rec709".into()), volume: Some(35), ..State::default() };
            assert_eq!(toml::from_str::<State>(&s.to_toml()).unwrap(), s);
        }
        let s = State::default();
        assert_eq!(toml::from_str::<State>(&s.to_toml()).unwrap(), s);
        // With a layout, every field changed from its default.
        let layout = Layout {
            info: true,
            skip_gaps: true,
            timeline_tc: true,
            all_frames: true,
            markers: true,
            check: true,
            playlist: true,
            playlist_flat: true,
            panel_pinned: true,
            scopes_undocked: true,
            scopes_window: [-1200.0, 40.5, 420.0, 800.0],
            hud: true,
            probe: false,
            scopes: true,
            scope_displayed: true,
            scope_marquee: false,
            histogram: false,
            histogram_luma: true,
            histogram_log: true,
            waveform: false,
            waveform_mode: "luma".into(),
            waveform_brightness: 2.5,
            cineon_lines: true,
            video_lines: true,
            waveform_lowpass: true,
            vectorscope: true,
            vectorscope_matrix: "2020".into(),
            vectorscope_zoom: 4.0,
            vectorscope_brightness: 0.3,
            compare_mode: "difference".into(),
            side_by_side: true,
            stacked: true,
            wipe_angle: 1.5707964,
            wipe_line: false,
            blend: 0.25,
            b_lut: true,
            b_view: "rec709".into(),
            difference_gain: 16.0,
            difference_colour: true,
            difference_raw: true,
            threshold_on: true,
            threshold: 0.005,
        };
        let browser = BrowserState {
            pinned: vec![PathBuf::from(r"U:\reel1"), PathBuf::from(r#"\\srv\share\"odd" ä"#)],
            folders: [("open".to_string(), PathBuf::from(r"Z:\scans")), ("lut".to_string(), PathBuf::from(r"C:\LUTs"))].into(),
        };
        let s = State { volume: Some(80), layout: Some(layout), browser, ..State::default() };
        assert_eq!(toml::from_str::<State>(&s.to_toml()).unwrap(), s);
        // An older file without some keys: they take the defaults (and keys gone since are ignored).
        let old: State = toml::from_str("lut = 'C:/a.cube'\nlut_on = true\nvolume = 50\n[layout]\nscopes = true\n").unwrap();
        assert!(old.recent_luts.is_empty() && old.volume == Some(50));
        assert_eq!(old.layout, Some(Layout { scopes: true, ..Layout::default() }));
    }

    #[test]
    fn missing_or_broken_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("lantern-state-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.toml");
        assert_eq!(State::load(&path), State::default());
        std::fs::write(&path, "lut = [").unwrap();
        assert_eq!(State::load(&path), State::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_write_is_reported_once_and_again_after_it_worked() {
        let dir = std::env::temp_dir().join(format!("lantern-state-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The folder's name is taken by a file: nothing can be written there.
        let folder = dir.join("taken");
        std::fs::write(&folder, "").unwrap();
        let path = folder.join("state.toml");
        let mine = || take_failures().into_iter().filter(|w| w.contains("lantern-state-fail")).count();
        write(next_turn(), &path, "a");
        write(next_turn(), &path, "b");
        assert_eq!(mine(), 1, "said once, not at every save");
        std::fs::remove_file(&folder).unwrap();
        write(next_turn(), &path, "c");
        assert_eq!((mine(), std::fs::read_to_string(&path).unwrap().as_str()), (0, "c"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newest_save_wins() {
        let dir = std::env::temp_dir().join(format!("lantern-state-order-{}", std::process::id()));
        let path = dir.join("state.toml");
        // The older save's thread starts late.
        let (older, newer) = (next_turn(), next_turn());
        write(newer, &path, "volume = 2
");
        write(older, &path, "volume = 1
");
        assert_eq!(State::load(&path).volume, Some(2));
        // Many at once: the last one asked for stays, and no temporary file is left.
        for v in 1..=50 {
            State { volume: Some(v), ..State::default() }.save_in_background(path.clone());
        }
        State { volume: Some(99), ..State::default() }.save(&path);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(State::load(&path).volume, Some(99));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
