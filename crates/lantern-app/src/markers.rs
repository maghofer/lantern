//! Markers in the app: the file for the open media (loaded and saved in the background), adding and
//! editing them, the panel, Resolve's marker EDL and CSV in and out.
//!
//! The UI never waits on a file: the markers file is read on a thread when a different sequence
//! or movie opens, written on a thread a moment after the last change, and the file dialogs run
//! on threads of their own. `app.rs` only calls [`Markers::watch`] and [`Markers::tick`] every
//! frame, [`Markers::panel`] when the panel is open, and the key actions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use egui::{Color32, RichText, Sense, Stroke, Ui, vec2};
use lantern_core::Timecode;
use lantern_markers::{Colour, Marker, MarkerFile, MediaId, csv, edl, store};
use lantern_media::Session;

use crate::settings::MarkerSettings;

/// A change is written once it has stood this long (typing a comment writes once).
const SAVE_AFTER: Duration = Duration::from_millis(600);
/// A save that failed is tried again this often.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How long a status message stays.
const STATUS_FOR: Duration = Duration::from_secs(8);

/// What the panel needs to know about the open media.
#[derive(Clone, Copy, Debug)]
pub struct Env {
    pub current: i64,
    pub fps: f64,
    /// Timecode of the frame on screen, if the media has one.
    pub tc: Option<Timecode>,
    pub first: i64,
    pub last: i64,
    /// The in/out range, if one is set.
    pub range: Option<(i64, i64)>,
}

/// One mark on the timeline bar.
pub struct Mark {
    pub start: i64,
    pub end: i64,
    pub rgb: [u8; 3],
    pub label: String,
}

enum Io {
    Loaded { serial: u64, media: MediaId, path: PathBuf, file: Box<Result<MarkerFile, String>>, others: Vec<(PathBuf, MediaId)> },
    /// A marker EDL chosen for import (its text).
    Import(String),
    Message(String),
    Error(String),
    /// A background save of `text` to `path` ended.
    Saved { path: PathBuf, save: Unsaved, ok: bool },
}

/// A save that failed.
#[derive(Clone, Default)]
struct Unsaved {
    /// Its place in line (see [`crate::state::write_file`]): tried again with the same one, so it
    /// never lands on top of a newer save.
    turn: u64,
    text: String,
    why: String,
}

impl Unsaved {
    fn new(text: String) -> Unsaved {
        Unsaved { turn: crate::state::next_turn(), text, why: String::new() }
    }

    /// Write it to `path`: true if it is on disk (this or something newer).
    fn write(&mut self, path: &std::path::Path) -> bool {
        match crate::state::write_file(self.turn, path, &self.text) {
            Ok(()) => true,
            Err(e) => {
                self.why = e.to_string();
                false
            }
        }
    }
}

/// The markers before a change, for [`Markers::undo`].
struct Undo {
    before: MarkerFile,
    what: &'static str,
    /// The marker typed or dragged in: more of the same soon after belongs to this step.
    editing: Option<u64>,
    at: Instant,
}

/// Steps kept, and the pause after which more typing in a marker is a step of its own.
const UNDO_STEPS: usize = 100;
const UNDO_PAUSE: Duration = Duration::from_secs(2);

enum Load {
    None,
    Loading,
    Ready,
    /// The file could not be read; it is left alone (never overwritten).
    Failed(String),
}

pub struct Markers {
    pub show: bool,
    cfg: MarkerSettings,
    media: Option<MediaId>,
    watched: Option<(PathBuf, bool)>,
    serial: u64,
    load: Load,
    file: Option<MarkerFile>,
    path: Option<PathBuf>,
    others: Vec<(PathBuf, MediaId)>,
    dirty: Option<Instant>,
    undo: Vec<Undo>,
    /// The key that adds a marker, for the hint in an empty list.
    pub add_key: String,
    /// Files whose last save failed. Kept (and tried again) also after another
    /// file was opened, so markers are never dropped silently.
    unsaved: BTreeMap<PathBuf, Unsaved>,
    /// When the next try is due, and whether a save is running.
    retry_at: Option<Instant>,
    saving: bool,
    selected: Option<u64>,
    focus_comment: bool,
    colour: Colour,
    filter: String,
    colour_filter: Option<Colour>,
    status: Option<(String, bool, Instant)>,
    start_tc_edit: String,
    tx: Sender<Io>,
    rx: Receiver<Io>,
    /// The file dialog (set once the app has one).
    picker: Option<crate::open_browser::Picker>,
}

/// `HH:MM:SS:FF` (or `;`).
pub fn parse_tc(s: &str) -> Option<Timecode> {
    let parts: Vec<&str> = s.trim().split([':', ';']).collect();
    if parts.len() != 4 {
        return None;
    }
    let n: Vec<u8> = parts.iter().map(|p| p.trim().parse::<u8>().ok()).collect::<Option<_>>()?;
    (n[0] < 24 && n[1] < 60 && n[2] < 60).then(|| Timecode::new(n[0], n[1], n[2], n[3]))
}

/// The EDL's time base: the frame on screen has `tc`, or (no timecode in the files) the media's
/// first frame has `start_text`.
pub fn edl_settings(title: &str, env: &Env, start_text: &str) -> EdlTime {
    let (frame, tc) = match env.tc {
        Some(tc) => (env.current, tc),
        None => (env.first, parse_tc(start_text).unwrap_or_else(|| Timecode::new(0, 0, 0, 0))),
    };
    let drop_frame = tc.drop_frame;
    let start = Timecode { drop_frame, ..tc }.offset(-frame, env.fps);
    EdlTime { settings: edl::EdlSettings { title: title.to_string(), fps: env.fps, drop_frame, start }, from_media: env.tc.is_some() }
}

pub struct EdlTime {
    pub settings: edl::EdlSettings,
    /// The timecode comes from the files (else from the setting).
    pub from_media: bool,
}

/// Merge the markers of a Resolve EDL into `file`. Markers outside `first..=last` are skipped.
/// Returns (added, already there, outside).
pub fn import_edl(file: &mut MarkerFile, text: &str, base: &edl::EdlSettings, first: i64, last: i64) -> (usize, usize, usize) {
    let parsed = edl::parse(text);
    // The EDL says whether its timecodes are drop frame.
    let s = edl::EdlSettings { drop_frame: parsed.drop_frame, ..base.clone() };
    let mut inside = Vec::new();
    let mut outside = 0;
    for m in &parsed.markers {
        let mk = m.to_marker(&s);
        if mk.frame < first || mk.frame > last { outside += 1 } else { inside.push(mk) }
    }
    let (added, there) = file.merge(inside);
    (added, there, outside)
}

fn data_dir(cfg: &MarkerSettings) -> Option<PathBuf> {
    if !cfg.folder.trim().is_empty() {
        return Some(PathBuf::from(cfg.folder.trim()));
    }
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Lantern").join("markers"))
}

/// Mapped network drives, letter to `\\server\share` (so `U:\` and the UNC path are one media).
fn drive_map() -> Vec<(char, String)> {
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let mut v = Vec::new();
    for l in b'A'..=b'Z' {
        let root = [l as u16, ':' as u16, '\\' as u16, 0];
        // SAFETY: `root` is a NUL-terminated wide string.
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_REMOTE {
            continue;
        }
        let local = [l as u16, ':' as u16, 0];
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `local` is NUL-terminated; `buf` has `len` elements.
        if unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len) } == 0 {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            v.push((l as char, String::from_utf16_lossy(&buf[..n])));
        }
    }
    v
}

fn media_id(s: &Session) -> MediaId {
    let folder = s.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let info = s.scan_info();
    match s.pattern.as_ref().filter(|_| s.is_sequence()) {
        Some(p) => MediaId {
            name: match p.prefix.trim_end_matches(['.', '_', '-', ' ']) {
                "" => "sequence".to_string(),
                n => n.to_string(),
            },
            pattern: s.display_name(),
            first: info.first,
            last: info.last,
            folder,
        },
        None => MediaId { name: s.display_name(), pattern: String::new(), first: 0, last: 0, folder },
    }
}

impl Markers {
    pub fn new(cfg: MarkerSettings) -> Markers {
        let (tx, rx) = channel();
        Markers {
            show: false,
            cfg,
            media: None,
            watched: None,
            serial: 0,
            load: Load::None,
            file: None,
            path: None,
            others: Vec::new(),
            dirty: None,
            undo: Vec::new(),
            add_key: String::new(),
            unsaved: BTreeMap::new(),
            retry_at: None,
            saving: false,
            selected: None,
            focus_comment: false,
            colour: Colour::Red,
            filter: String::new(),
            colour_filter: None,
            status: None,
            start_tc_edit: String::new(),
            tx,
            rx,
            picker: None,
        }
    }

    pub fn set_picker(&mut self, picker: crate::open_browser::Picker) {
        self.picker = Some(picker);
    }

    /// Write `text` to a file chosen in a save dialog (the write on its own thread).
    fn save_dialog(&self, title: &str, name: String, exts: &'static [&'static str], text: String, ctx: &egui::Context) {
        let Some(picker) = &self.picker else { return };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        picker.request(crate::open_browser::Request {
            title: title.into(),
            mode: crate::open_browser::Mode::Save { name, exts },
            key: "markers",
            start: None,
            fallback: self.media.as_ref().map(|m| PathBuf::from(&m.folder)),
            on_pick: Box::new(move |p| {
                std::thread::spawn(move || {
                    let msg = match std::fs::write(&p, text) {
                        Ok(()) => Io::Message(format!("Exported to {}", p.display())),
                        Err(e) => Io::Error(format!("Could not write {}: {e}", p.display())),
                    };
                    let _ = tx.send(msg);
                    ctx.request_repaint();
                });
            }),
        });
    }

    /// New settings (from the settings window): used from now on; the file open keeps its folder.
    pub fn set_cfg(&mut self, cfg: MarkerSettings) {
        self.cfg = cfg;
    }

    pub fn show_on_timeline(&self) -> bool {
        self.cfg.show_on_timeline
    }

    fn say(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), false, Instant::now()));
    }

    fn say_err(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), true, Instant::now()));
    }

    /// Call every frame with the open sequence or movie: a different one loads its markers file
    /// (on a thread; the file of the one before is written first).
    pub fn watch(&mut self, session: Option<&Session>, ctx: &egui::Context) {
        // The file is found by the sequence's pattern (`reel_####.dpx`): wait for the folder's
        // listing if only that shows how the numbers are padded.
        let session = session.filter(|s| s.pattern.as_ref().is_none_or(|p| p.padding_certain()) || s.scan_info().done);
        // (Listed, a file may turn out to be a picture on its own.)
        let path = session.map(|s| (s.path.clone(), s.is_sequence()));
        if path == self.watched {
            return;
        }
        self.watched = path;
        let Some(s) = session else {
            self.flush();
            self.reset(None);
            return;
        };
        let id = media_id(s);
        let same = self.media.as_ref().is_some_and(|m| m.name == id.name && m.pattern == id.pattern && m.folder == id.folder);
        if same {
            return; // another frame of the same sequence
        }
        self.flush();
        self.reset(Some(id.clone()));
        self.serial += 1;
        self.load = Load::Loading;
        let (serial, tx, ctx, dir) = (self.serial, self.tx.clone(), ctx.clone(), data_dir(&self.cfg));
        let unsaved: BTreeMap<PathBuf, String> = self.unsaved.iter().map(|(p, u)| (p.clone(), u.text.clone())).collect();
        std::thread::spawn(move || {
            let msg = match dir {
                None => Io::Error("Markers: no folder to keep them in (APPDATA is not set)".into()),
                Some(dir) => {
                    let drives = drive_map();
                    let path = dir.join(id.file_name(&drives));
                    let existed = path.exists();
                    let file = if let Some(text) = unsaved.get(&path) {
                        // Newer than what is on disk: its save failed.
                        MarkerFile::parse(text).map_err(|e| e.to_string())
                    } else if existed { MarkerFile::load(&path).map_err(|e| e.to_string()) } else { Ok(MarkerFile::new(id.clone())) };
                    let others = if existed { Vec::new() } else { store::find_other_folders(&dir, &id, &drives) };
                    Io::Loaded { serial, media: id, path, file: Box::new(file), others }
                }
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
    }

    fn reset(&mut self, media: Option<MediaId>) {
        self.media = media;
        self.file = None;
        self.path = None;
        self.others.clear();
        self.undo.clear();
        self.dirty = None;
        self.selected = None;
        self.load = Load::None;
    }

    /// Call every frame: results from threads, and writing a change that has stood long enough.
    pub fn tick(&mut self, env: &Env, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Io::Loaded { serial, media, path, file, others } if serial == self.serial => match *file {
                    Ok(f) => {
                        self.start_tc_edit = f.start_tc.clone().unwrap_or_default();
                        self.file = Some(f);
                        self.path = Some(path);
                        self.media = Some(media);
                        self.others = others;
                        self.load = Load::Ready;
                    }
                    Err(e) => {
                        self.say_err(format!("Markers file not read: {e}"));
                        self.load = Load::Failed(e);
                    }
                },
                Io::Loaded { .. } => {}
                Io::Import(text) => self.import(&text, env),
                Io::Message(t) => self.say(t),
                Io::Error(t) => self.say_err(t),
                Io::Saved { path, save, ok } => {
                    self.saving = false;
                    self.saved(path, save, ok);
                }
            }
        }
        if let Some(t) = self.dirty {
            // One save at a time; the end of the running one wakes the UI.
            if t.elapsed() < SAVE_AFTER {
                ctx.request_repaint_after(SAVE_AFTER);
            } else if !self.saving {
                self.save_in_background(env, ctx);
            }
        }
        if let Some(at) = self.retry_at
            && !self.saving
        {
            let wait = at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                ctx.request_repaint_after(wait);
            } else if let Some((path, save)) = self.unsaved.iter().next() {
                self.spawn_save(path.clone(), save.clone(), ctx);
            } else {
                self.retry_at = None;
            }
        }
        if self.status.as_ref().is_some_and(|(_, _, t)| t.elapsed() > STATUS_FOR) {
            self.status = None;
        }
    }

    fn touch(&mut self) {
        self.dirty = Some(Instant::now());
    }

    /// Call before every change: keeps the markers as they are now, for [`Self::undo`].
    fn before(&mut self, what: &'static str, editing: Option<u64>) {
        let Some(file) = &self.file else { return };
        if let Some(last) = self.undo.last_mut()
            && editing.is_some()
            && last.editing == editing
            && last.what == what
            && last.at.elapsed() < UNDO_PAUSE
        {
            last.at = Instant::now();
            return;
        }
        if self.undo.len() == UNDO_STEPS {
            self.undo.remove(0);
        }
        self.undo.push(Undo { before: file.clone(), what, editing, at: Instant::now() });
    }

    /// Take the last change back. Says what it was, or that there is nothing to take back.
    pub fn undo(&mut self) -> String {
        let Some(step) = self.undo.pop() else { return "No marker change to undo".into() };
        self.start_tc_edit = step.before.start_tc.clone().unwrap_or_default();
        if self.selected.is_some_and(|id| step.before.get(id).is_none()) {
            self.selected = None;
        }
        self.file = Some(step.before);
        self.touch();
        let text = format!("Undone: {}", step.what);
        self.say(text.clone());
        text
    }

    /// Select the marker at `frame` and put the cursor in its comment; false if there is none.
    pub fn edit_at(&mut self, frame: i64) -> bool {
        let Some((id, colour)) = self.file.as_ref().and_then(|f| f.at(frame)).map(|m| (m.id, m.colour)) else { return false };
        (self.selected, self.colour, self.focus_comment) = (Some(id), colour, true);
        self.filter.clear();
        self.colour_filter = None;
        true
    }

    fn save_in_background(&mut self, env: &Env, ctx: &egui::Context) {
        self.dirty = None;
        if let (Some(f), Some(p), Load::Ready) = (&mut self.file, &self.path, &self.load) {
            if let Some(m) = &mut f.media {
                // Keep the range current for people reading the file.
                (m.first, m.last) = (env.first, env.last);
            }
            match f.to_text() {
                Ok(text) => self.spawn_save(p.clone(), Unsaved::new(text), ctx),
                Err(e) => self.say_err(format!("Markers not saved: {e}")),
            }
        }
    }

    fn spawn_save(&mut self, path: PathBuf, mut save: Unsaved, ctx: &egui::Context) {
        self.saving = true;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let ok = save.write(&path);
            let _ = tx.send(Io::Saved { path, save, ok });
            ctx.request_repaint();
        });
    }

    /// Note how a save went: a failed one is kept and tried again.
    fn saved(&mut self, path: PathBuf, save: Unsaved, ok: bool) {
        let newer_failed = self.unsaved.get(&path).is_some_and(|u| u.turn > save.turn);
        if !newer_failed {
            if ok {
                self.unsaved.remove(&path);
            } else {
                self.unsaved.insert(path, save);
            }
        }
        self.retry_at = (!self.unsaved.is_empty()).then(|| Instant::now() + RETRY_AFTER);
    }

    /// Why markers are not on disk, if a save failed (shown until one works).
    pub fn save_problem(&self) -> Option<String> {
        let (path, Unsaved { why, .. }) = self.unsaved.iter().next()?;
        let more = if self.unsaved.len() > 1 { format!(" (and {} more files)", self.unsaved.len() - 1) } else { String::new() };
        Some(format!("Markers not saved: {why} ({}){more}. Lantern keeps them and tries again.", path.display()))
    }

    /// Write a pending change now (switching media, exit).
    pub fn flush(&mut self) {
        if self.dirty.take().is_some()
            && let (Some(f), Some(p), Load::Ready) = (&self.file, &self.path, &self.load)
        {
            match f.to_text() {
                Ok(text) => {
                    let (path, mut save) = (p.clone(), Unsaved::new(text));
                    let ok = save.write(&path);
                    self.saved(path, save, ok);
                }
                Err(e) => self.say_err(format!("Markers not saved: {e}")),
            }
        }
    }

    /// At exit: write everything there is, and what failed before once more. `None` when all of it
    /// is on disk, else why not.
    pub fn flush_all(&mut self) -> Option<String> {
        self.flush();
        // A save still running may have failed without the app hearing of it.
        while self.saving {
            match self.rx.recv_timeout(Duration::from_secs(10)) {
                Ok(Io::Saved { path, save, ok }) => {
                    self.saving = false;
                    self.saved(path, save, ok);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        for (path, mut save) in std::mem::take(&mut self.unsaved) {
            let ok = save.write(&path);
            self.saved(path, save, ok);
        }
        self.unsaved.iter().next().map(|(p, u)| format!("{}\n\n{}", p.display(), u.why))
    }

    fn ready(&self) -> bool {
        matches!(self.load, Load::Ready) && self.file.is_some()
    }

    // --- Adding and moving -------------------------------------------------------------------

    /// A marker at the playhead, or over the in/out range when one is set; `edit` puts the cursor
    /// in its comment. False if there is nowhere to put it (the panel says why).
    pub fn add(&mut self, env: &Env, edit: bool) -> bool {
        if !self.ready() {
            match self.load {
                Load::None => self.say_err("Open media before adding a marker"),
                Load::Failed(_) => self.say_err("Markers file could not be read"),
                _ => self.say_err("Markers are still loading"),
            }
            return false;
        }
        self.before("adding a marker", None);
        let (frame, duration) = match env.range {
            Some((a, b)) => (a, b - a + 1),
            None => (env.current, 1),
        };
        let colour = self.colour;
        let file = self.file.as_mut().expect("ready");
        let id = file.add(Marker { duration, ..Marker::new(frame, colour) });
        file.edit(id, |m| m.name = format!("Marker {id}"));
        self.selected = Some(id);
        self.focus_comment = edit;
        self.filter.clear();
        self.colour_filter = None;
        self.touch();
        true
    }

    /// Add markers made elsewhere (check findings); those already there are skipped. Returns
    /// (added, already there).
    pub fn add_many(&mut self, ms: Vec<Marker>) -> (usize, usize) {
        if !self.ready() {
            return (0, 0);
        }
        self.before("adding markers", None);
        let r = self.file.as_mut().map_or((0, 0), |f| f.merge(ms));
        self.merged(r.0);
        r
    }

    /// After a merge that added `n` markers: to be saved, or no step to undo if it added none.
    fn merged(&mut self, n: usize) {
        if n > 0 {
            self.touch();
        } else {
            self.undo.pop();
        }
    }

    pub fn next_frame(&self, from: i64) -> Option<i64> {
        self.file.as_ref()?.next_after(from).map(|m| m.frame)
    }

    pub fn previous_frame(&self, from: i64) -> Option<i64> {
        self.file.as_ref()?.prev_before(from).map(|m| m.frame)
    }

    /// The marker at `frame` for the bottom bar: (colour, title, first line of the comment).
    pub fn at(&self, frame: i64) -> Option<(Colour, String, String)> {
        let m = self.file.as_ref()?.at(frame)?;
        Some((m.colour, m.title().to_string(), m.comment.lines().next().unwrap_or("").to_string()))
    }

    pub fn marks(&self) -> Vec<Mark> {
        self.file
            .as_ref()
            .map(|f| f.sorted().into_iter().map(|m| Mark { start: m.frame, end: m.end_frame(), rgb: m.colour.rgb(), label: format!("{} {}", m.frame, m.title()) }).collect())
            .unwrap_or_default()
    }

    pub fn count(&self) -> usize {
        self.file.as_ref().map_or(0, |f| f.markers.len())
    }

    // --- Resolve and CSV ---------------------------------------------------------------------

    fn title(&self) -> String {
        self.media.as_ref().map_or("Lantern", |m| m.name.as_str()).to_string()
    }

    fn start_text(&self) -> String {
        let file = self.file.as_ref().and_then(|f| f.start_tc.clone()).filter(|t| parse_tc(t).is_some());
        file.unwrap_or_else(|| self.cfg.start_tc.clone())
    }

    /// Export all markers as a Resolve marker EDL.
    pub fn export_edl(&mut self, env: &Env, ctx: &egui::Context) {
        let Some(file) = self.file.as_ref().filter(|_| self.ready()) else { return };
        let time = edl_settings(&self.title(), env, &self.start_text());
        let text = edl::write(&file.markers, &time.settings);
        let name = format!("{}-markers.edl", self.title());
        self.save_dialog("Export markers for DaVinci Resolve", name, &["edl"], text, ctx);
    }

    pub fn export_csv(&mut self, env: &Env, ctx: &egui::Context) {
        let Some(file) = self.file.as_ref().filter(|_| self.ready()) else { return };
        let time = edl_settings(&self.title(), env, &self.start_text());
        let o = csv::CsvOptions { separator: if self.cfg.csv_separator.trim() == "," { ',' } else { ';' }, bom: true };
        let text = csv::write(&file.markers, |f| fmt_tc(time.settings.tc_of(f)), &o);
        let name = format!("{}-markers.csv", self.title());
        self.save_dialog("Export markers as CSV", name, &["csv"], text, ctx);
    }

    /// Pick a marker EDL from Resolve (the read on its own thread).
    pub fn import_dialog(&self, ctx: &egui::Context) {
        let Some(picker) = &self.picker else { return };
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        picker.request(crate::open_browser::Request {
            title: "Import markers from DaVinci Resolve".into(),
            mode: crate::open_browser::Mode::Files { label: "EDLs", exts: &["edl"] },
            key: "markers",
            start: None,
            fallback: self.media.as_ref().map(|m| PathBuf::from(&m.folder)),
            on_pick: Box::new(move |p| {
                std::thread::spawn(move || {
                    let msg = match std::fs::read(&p) {
                        Ok(b) => Io::Import(String::from_utf8_lossy(&b).into_owned()),
                        Err(e) => Io::Error(format!("Could not read {}: {e}", p.display())),
                    };
                    let _ = tx.send(msg);
                    ctx.request_repaint();
                });
            }),
        });
    }

    fn import(&mut self, text: &str, env: &Env) {
        if !self.ready() {
            self.say_err("Markers are still loading; import again in a moment");
            return;
        }
        let time = edl_settings(&self.title(), env, &self.start_text());
        self.before("importing markers", None);
        let file = self.file.as_mut().expect("ready");
        let (added, there, outside) = import_edl(file, text, &time.settings, env.first, env.last);
        let mut msg = format!("Imported {added} marker{}", if added == 1 { "" } else { "s" });
        if there > 0 {
            msg += &format!(", {there} already there");
        }
        if outside > 0 {
            msg += &format!(", {outside} outside the frames ({}–{}); check the timecode of the first frame", env.first, env.last);
        }
        self.merged(added);
        self.say(msg);
    }

    // --- The panel ---------------------------------------------------------------------------

    /// The marker panel. Returns a frame to go to.
    pub fn panel(&mut self, ui: &mut Ui, env: &Env, ctx: &egui::Context) -> Option<i64> {
        let mut goto = None;
        let title = self.title();
        match &self.load {
            Load::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Loading markers…").weak());
                });
                return None;
            }
            Load::None => {
                ui.label(RichText::new("Open media to add or view markers.").weak());
                return None;
            }
            Load::Failed(e) => {
                ui.colored_label(crate::theme::ERROR_TEXT, format!("The markers file could not be read ({e}). It is left as it is; fix or remove it and reopen."));
                return None;
            }
            Load::Ready => {}
        }
        let n = self.count();
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{n} marker{}", if n == 1 { "" } else { "s" })).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("+ Add").on_hover_text("Add a marker at the playhead (or over the in/out range when one is set)").clicked() {
                    self.add(env, true);
                }
            });
        });
        if !self.others.is_empty() {
            let mut use_it = None;
            let mut ignore = false;
            ui.group(|ui| {
                ui.label(RichText::new("Markers for the same name were found for another folder:").small());
                for (i, (_, m)) in self.others.iter().enumerate() {
                    ui.label(RichText::new(&m.folder).small().weak());
                    if ui.small_button("Use these").clicked() {
                        use_it = Some(i);
                    }
                }
                if ui.small_button("Ignore").clicked() {
                    ignore = true;
                }
            });
            if let Some(i) = use_it {
                let path = self.others[i].0.clone();
                match MarkerFile::load(&path) {
                    Ok(other) => {
                        self.before("taking over markers", None);
                        let n = self.file.as_mut().map_or((0, 0), |f| f.merge(other.markers));
                        self.say(format!("Took over {} marker{}", n.0, if n.0 == 1 { "" } else { "s" }));
                        self.merged(n.0);
                    }
                    Err(e) => self.say_err(format!("Could not read it: {e}")),
                }
                self.others.clear();
            } else if ignore {
                self.others.clear();
            }
        }

        let time = edl_settings(&title, env, &self.start_text());
        ui.horizontal_wrapped(|ui| {
            if ui.button("Import…").on_hover_text("Import markers exported from DaVinci Resolve (Timeline Markers to EDL)").clicked() {
                self.import_dialog(ctx);
            }
            if ui.button("Export…").on_hover_text("Export a marker EDL for DaVinci Resolve (Timeline Markers from EDL)").clicked() {
                self.export_edl(env, ctx);
            }
            if ui.button("CSV…").on_hover_text("Export markers as a plain CSV table").clicked() {
                self.export_csv(env, ctx);
            }
        });
        if !time.from_media {
            ui.horizontal(|ui| {
                ui.label(RichText::new("TC of first frame").small()).on_hover_text("The files have no timecode: Resolve's marker times are relative to this");
                let r = ui.add(egui::TextEdit::singleline(&mut self.start_tc_edit).desired_width(90.0).hint_text(self.cfg.start_tc.as_str()).font(egui::TextStyle::Monospace));
                if r.changed() {
                    let ok = self.start_tc_edit.trim().is_empty() || parse_tc(&self.start_tc_edit).is_some();
                    if ok {
                        self.before("the timecode of the first frame", Some(0));
                    }
                    if ok && let Some(f) = &mut self.file {
                        f.start_tc = Some(self.start_tc_edit.trim().to_string()).filter(|t| !t.is_empty());
                        self.dirty = Some(Instant::now());
                    }
                }
                if !self.start_tc_edit.trim().is_empty() && parse_tc(&self.start_tc_edit).is_none() {
                    ui.colored_label(crate::theme::WARN_TEXT, "HH:MM:SS:FF");
                }
            });
        }
        if let Some(problem) = self.save_problem() {
            ui.label(RichText::new(problem).color(crate::theme::ERROR_TEXT));
        }
        if let Some((text, is_err, _)) = &self.status {
            let color = if *is_err { crate::theme::ERROR_TEXT } else { crate::theme::OK_TEXT };
            ui.label(RichText::new(text).small().color(color));
        }

        // Colour chips: the colour of new markers, and of the selected one.
        let has_sel = self.selected.is_some();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
            for c in Colour::ALL {
                let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::click());
                let [r, g, b] = c.rgb();
                ui.painter().rect_filled(rect, 3.0, Color32::from_rgb(r, g, b));
                let selected_colour = self.selected.and_then(|id| self.file.as_ref()?.get(id)).map(|m| m.colour);
                if selected_colour.unwrap_or(self.colour) == c {
                    ui.painter().rect_stroke(rect.expand(1.0), 3.0, Stroke::new(1.5, crate::theme::TEXT_STRONG), egui::StrokeKind::Outside);
                }
                let tip = if has_sel {
                    format!("{} — recolour selected marker", c.name())
                } else {
                    format!("{} — colour for new markers", c.name())
                };
                if resp.on_hover_text(tip).clicked() {
                    self.colour = c;
                    if has_sel {
                        self.before("a marker's colour", None);
                    }
                    if let (Some(id), Some(f)) = (self.selected, &mut self.file) {
                        f.edit(id, |m| m.colour = c);
                        self.dirty = Some(Instant::now());
                    }
                }
            }
        });
        let filtered = !self.filter.is_empty() || self.colour_filter.is_some();
        ui.horizontal(|ui| {
            let reserve = if filtered { 94.0 } else { 70.0 };
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width((ui.available_width() - reserve).max(60.0)));
            egui::ComboBox::from_id_salt("marker-colour-filter")
                .selected_text(self.colour_filter.map_or("All", |c| c.name()))
                .width(60.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.colour_filter, None, "All");
                    for c in Colour::ALL {
                        ui.selectable_value(&mut self.colour_filter, Some(c), c.name());
                    }
                });
            if filtered && ui.small_button("×").on_hover_text("Clear filter").clicked() {
                self.filter.clear();
                self.colour_filter = None;
            }
        });
        ui.separator();

        let filter = self.filter.to_lowercase();
        let rows: Vec<Marker> = self
            .file
            .as_ref()
            .map(|f| {
                f.sorted()
                    .into_iter()
                    .filter(|m| self.colour_filter.is_none_or(|c| c == m.colour))
                    .filter(|m| filter.is_empty() || m.name.to_lowercase().contains(&filter) || m.comment.to_lowercase().contains(&filter) || fmt_tc(time.settings.tc_of(m.frame)).contains(&filter))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if rows.is_empty() {
            if self.count() == 0 {
                let key = if self.add_key.is_empty() { String::new() } else { format!(" or press {}", self.add_key) };
                ui.label(RichText::new(format!("No markers yet. Click + Add{key} to mark the playhead (or in/out range).")).weak());
            } else {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("No markers match the filter.").weak());
                    if ui.small_button("Clear").clicked() {
                        self.filter.clear();
                        self.colour_filter = None;
                    }
                });
            }
        }
        let mut edit: Option<Marker> = None;
        let mut delete: Option<u64> = None;
        let mut select: Option<u64> = None;
        egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
            for m in &rows {
                let sel = self.selected == Some(m.id);
                let here = m.covers(env.current);
                ui.horizontal(|ui| {
                    let [r, g, b] = m.colour.rgb();
                    let (rect, _) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                    ui.painter().rect_filled(rect, 2.0, Color32::from_rgb(r, g, b));
                    let range = if m.duration > 1 { format!("  +{}", m.duration - 1) } else { String::new() };
                    let text = format!("{}{range}  {}", m.frame, m.title());
                    let mut t = RichText::new(text).monospace();
                    if here {
                        t = t.strong();
                    }
                    if sel {
                        // Keep the gold selection colour even when `.strong()` is also set.
                        t = t.color(ui.visuals().selection.stroke.color);
                    }
                    if ui.selectable_label(sel, t).on_hover_text(fmt_tc(time.settings.tc_of(m.frame))).clicked() {
                        select = Some(m.id);
                    }
                });
                if sel {
                    let mut m2 = m.clone();
                    let mut changed = false;
                    ui.indent(("marker-edit", m.id), |ui| {
                        ui.label(RichText::new(format!("TC {}", fmt_tc(time.settings.tc_of(m.frame)))).small().weak());
                        changed |= ui.add(egui::TextEdit::singleline(&mut m2.name).hint_text("Name").desired_width(f32::INFINITY)).changed();
                        let r = ui.add(egui::TextEdit::multiline(&mut m2.comment).hint_text("Comment (Esc to finish)").desired_rows(3).desired_width(f32::INFINITY));
                        if self.focus_comment {
                            r.request_focus();
                            self.focus_comment = false;
                        }
                        changed |= r.changed();
                        ui.horizontal(|ui| {
                            ui.label("Frame");
                            changed |= ui.add(egui::DragValue::new(&mut m2.frame).speed(0.2)).changed();
                            ui.label("Length");
                            changed |= ui.add(egui::DragValue::new(&mut m2.duration).range(1..=10_000_000).speed(0.2)).changed();
                        });
                        ui.horizontal(|ui| {
                            if ui.small_button("Here").on_hover_text("Move to the playhead").clicked() {
                                m2.frame = env.current;
                                changed = true;
                            }
                            if let Some((a, b)) = env.range
                                && ui.small_button("In–out").on_hover_text("Cover the in/out range").clicked()
                            {
                                (m2.frame, m2.duration) = (a, b - a + 1);
                                changed = true;
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button(RichText::new("Delete").color(crate::theme::ERROR_TEXT)).on_hover_text("Delete this marker").clicked() {
                                    delete = Some(m.id);
                                }
                            });
                        });
                    });
                    if changed {
                        edit = Some(m2);
                    }
                    ui.add_space(4.0);
                }
            }
        });
        if let Some(id) = select {
            self.selected = Some(id);
            if let Some(m) = self.file.as_ref().and_then(|f| f.get(id)) {
                self.colour = m.colour;
                goto = Some(m.frame);
            }
        }
        if let Some(m) = &edit {
            self.before("editing a marker", Some(m.id));
        }
        if let Some(m) = edit
            && let Some(f) = &mut self.file
        {
            f.edit(m.id, |e| {
                e.name = m.name;
                e.comment = m.comment;
                e.frame = m.frame;
                e.duration = m.duration.max(1);
            });
            self.dirty = Some(Instant::now());
        }
        if delete.is_some() {
            self.before("deleting a marker", None);
        }
        if let Some(id) = delete
            && let Some(f) = &mut self.file
        {
            f.remove(id);
            self.selected = None;
            self.dirty = Some(Instant::now());
        }
        goto
    }
}

/// `HH:MM:SS:FF` with colons whatever the frame rate (as Resolve's EDL has it).
fn fmt_tc(tc: Timecode) -> String {
    format!("{:02}:{:02}:{:02}:{:02}", tc.hours, tc.minutes, tc.seconds, tc.frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(tc: Option<Timecode>) -> Env {
        Env { current: 100, fps: 25.0, tc, first: 1, last: 500, range: None }
    }

    #[test]
    fn a_failed_save_is_kept_and_written_when_it_works_again() {
        let dir = std::env::temp_dir().join(format!("lantern-markers-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The folder's name is taken by a file: nothing can be written there.
        let folder = dir.join("markers");
        std::fs::write(&folder, "").unwrap();
        let path = folder.join("reel.lantern-markers.json");
        let mut m = Markers::new(MarkerSettings::default());
        (m.file, m.path, m.load) = (Some(MarkerFile::default()), Some(path.clone()), Load::Ready);
        assert!(m.add(&env(None), true));
        m.flush();
        assert!(m.save_problem().is_some(), "shown, not only printed");
        // Other media is opened: the markers are still kept.
        m.reset(None);
        assert!(m.flush_all().is_some());
        std::fs::remove_file(&folder).unwrap();
        assert_eq!(m.flush_all(), None);
        assert_eq!(m.save_problem(), None);
        assert_eq!(MarkerFile::load(&path).unwrap().markers.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn undo_takes_changes_back_one_by_one() {
        let mut m = Markers::new(MarkerSettings::default());
        assert!(!m.add(&env(None), true), "nothing is open");
        (m.file, m.load) = (Some(MarkerFile::default()), Load::Ready);
        assert_eq!(m.undo(), "No marker change to undo");
        m.add(&env(None), true);
        let id = m.selected.unwrap();
        // Typing: one step.
        for text in ["d", "du", "dust"] {
            m.before("editing a marker", Some(id));
            m.file.as_mut().unwrap().edit(id, |e| e.comment = text.into());
        }
        m.before("deleting a marker", None);
        m.file.as_mut().unwrap().remove(id);
        assert_eq!(m.count(), 0);
        assert_eq!(m.undo(), "Undone: deleting a marker");
        assert_eq!(m.at(100).unwrap().2, "dust");
        assert_eq!(m.undo(), "Undone: editing a marker");
        assert_eq!(m.at(100).unwrap().2, "");
        assert!(m.edit_at(100) && !m.edit_at(101));
        // Markers that are all there already: no step.
        let same = m.file.as_ref().unwrap().markers.clone();
        assert_eq!(m.add_many(same), (0, 1));
        assert_eq!(m.undo(), "Undone: adding a marker");
        assert_eq!((m.count(), m.selected), (0, None));
        assert!(m.dirty.is_some(), "saved again");
        // Other media: its markers have a history of their own.
        m.add(&env(None), true);
        m.reset(None);
        assert_eq!(m.undo(), "No marker change to undo");
    }

    #[test]
    fn timecode_text() {
        assert_eq!(parse_tc("01:00:04:09"), Some(Timecode::new(1, 0, 4, 9)));
        assert_eq!(parse_tc(" 00:59:58;12 "), Some(Timecode::new(0, 59, 58, 12)));
        assert_eq!(parse_tc("25:00:00:00"), None);
        assert_eq!(parse_tc("1:2:3"), None);
        assert_eq!(parse_tc("a:b:c:d"), None);
    }

    #[test]
    fn edl_time_from_the_files_or_from_the_setting() {
        // The frame on screen (100) is 01:00:04:00: frame 0 is four seconds earlier.
        let t = edl_settings("x", &env(Some(Timecode::new(1, 0, 4, 0))), "00:00:00:00");
        assert!(t.from_media);
        assert_eq!(t.settings.tc_of(100), Timecode::new(1, 0, 4, 0));
        assert_eq!(t.settings.tc_of(0), Timecode::new(1, 0, 0, 0));
        assert_eq!(t.settings.frame_of(Timecode::new(1, 0, 4, 5)), 105);
        // No timecode: the first frame (1) has the setting's.
        let t = edl_settings("x", &env(None), "01:00:00:00");
        assert!(!t.from_media);
        assert_eq!(t.settings.tc_of(1), Timecode::new(1, 0, 0, 0));
        assert_eq!(t.settings.tc_of(26), Timecode::new(1, 0, 1, 0));
        // A bad setting falls back to zero.
        assert_eq!(edl_settings("x", &env(None), "nonsense").settings.tc_of(1), Timecode::new(0, 0, 0, 0));
    }

    #[test]
    fn import_counts_added_there_and_outside() {
        let e = env(None);
        let time = edl_settings("x", &e, "00:00:00:00");
        let mut file = MarkerFile::default();
        let out = edl::write(
            &[Marker::new(10, Colour::Red), Marker { name: "n".into(), comment: "c".into(), ..Marker::new(20, Colour::Blue) }, Marker::new(900, Colour::Green)],
            &time.settings,
        );
        assert_eq!(import_edl(&mut file, &out, &time.settings, e.first, e.last), (2, 0, 1));
        assert_eq!(file.markers.len(), 2);
        assert_eq!(import_edl(&mut file, &out, &time.settings, e.first, e.last), (0, 2, 1), "a second import adds nothing");
    }
}
