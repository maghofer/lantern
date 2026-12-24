//! Lantern's own file and folder dialog, used for every file pick in the app.
//!
//! One window, in one of four modes ([`Mode`]): opening images, sequences and movies (folders
//! too), picking a file of given types, picking a folder, or saving a file. Sequences show as
//! one row each (`reel.[0001-2440].dpx`) with their frame count, gaps and size. Folders are listed
//! on a worker thread, so a slow share never blocks the UI: the window shows what has arrived so
//! far, and a folder listed before shows at once from memory and is refreshed in the background.
//! The sidebar holds pinned folders and the drives (with volume labels and share names). Each
//! dialog starts in the folder it was last left in; pins and those folders are kept in
//! `state.toml`.
//!
//! Code that wants a pick sends a [`Request`] through a [`Picker`]; its `on_pick` runs on the UI
//! thread with the chosen path (it should only send a message or start a thread).
//!
//! Keys: type to filter (or type a path); Up/Down/PageUp/PageDown/Ctrl+Home/Ctrl+End select;
//! Enter opens a file or goes into a folder; Ctrl+Enter picks the selected folder (opening a
//! folder opens its main sequence); Backspace or Alt+Up goes up; Alt+Left/Right go back/forward;
//! Esc closes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use egui::{Align2, Color32, FontId, Key, Modifiers, RichText, Sense, Ui};
use lantern_seq::{Entry, Group, Listing};

/// Send a partial listing to the UI at most this often.
const UPDATE_EVERY: Duration = Duration::from_millis(150);
/// Show "listing…" only for listings slower than this (local folders never flicker).
const SHOW_BUSY_AFTER: Duration = Duration::from_millis(120);
const ROW_H: f32 = 24.0;
const SIDEBAR_W: f32 = 200.0;

/// What the dialog picks.
pub enum Mode {
    /// Images, sequences and movies; a folder can be picked too (it opens its main sequence).
    Media,
    /// A file with one of these extensions (lowercase, without the dot).
    Files { label: &'static str, exts: &'static [&'static str] },
    /// A folder.
    Folder,
    /// A file name to write, starting as `name`; `exts[0]` is added when the name has none of them.
    Save { name: String, exts: &'static [&'static str] },
}

/// A dialog to show.
pub struct Request {
    pub title: String,
    pub mode: Mode,
    /// The dialog's folder is remembered under this key, and it starts there next time.
    pub key: &'static str,
    /// Start here, whatever was remembered (e.g. the folder a setting names).
    pub start: Option<PathBuf>,
    /// Start here when nothing is remembered under `key` (e.g. the open sequence's folder).
    pub fallback: Option<PathBuf>,
    /// Called with the chosen path, on the UI thread.
    pub on_pick: Box<dyn FnOnce(PathBuf) + Send>,
}

/// Asks the dialog for a pick; cheap to clone into any part of the app.
#[derive(Clone)]
pub struct Picker(Sender<Request>);

impl Picker {
    pub fn request(&self, r: Request) {
        let _ = self.0.send(r);
    }
}

/// Pinned folders and each dialog's last folder, as kept in `state.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub pinned: Vec<PathBuf>,
    pub folders: BTreeMap<String, PathBuf>,
}

/// A drive in the sidebar and the drive list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Drive {
    root: PathBuf,
    /// Volume label, or the share's name for a network drive.
    label: String,
    /// `\\server` for a network drive, "disconnected", or empty.
    detail: String,
}

impl Drive {
    fn bare(root: PathBuf) -> Drive {
        Drive { root, label: String::new(), detail: String::new() }
    }

    /// `U:`
    fn letter(&self) -> String {
        self.root.display().to_string().trim_end_matches('\\').to_string()
    }
}

enum Msg {
    /// Listing `id` so far, or complete.
    Listing(u64, Arc<Listing>, bool),
    Failed(u64, String),
    /// The path typed in `id` is a file.
    IsFile(u64, PathBuf),
    /// Picked in the Windows dialog.
    SystemPick(PathBuf),
    Drives(Vec<Drive>),
}

struct Loading {
    id: u64,
    started: Instant,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
enum Row {
    Drive(Drive),
    Folder(Entry),
    Group(Group),
    Movie(Entry),
    File(Entry),
}

impl Row {
    fn name(&self) -> String {
        match self {
            Row::Drive(d) => d.letter(),
            Row::Folder(e) | Row::Movie(e) | Row::File(e) => e.name.clone(),
            Row::Group(g) => g.label(),
        }
    }

    fn is_folder(&self) -> bool {
        matches!(self, Row::Drive(_) | Row::Folder(_))
    }
}

/// The request being shown.
struct Active {
    title: String,
    mode: Mode,
    key: &'static str,
    on_pick: Option<Box<dyn FnOnce(PathBuf) + Send>>,
}

pub struct OpenBrowser {
    active: Option<Active>,
    requests: Receiver<Request>,
    picker: Picker,
    /// Folder shown; `None` is the drive list.
    dir: Option<PathBuf>,
    path_text: String,
    filter: String,
    /// Save mode: the file name.
    save_name: String,
    /// Save mode: the list was used last (arrows, clicks), so Enter goes into a folder instead
    /// of saving.
    list_active: bool,
    /// Save mode: this file exists; waiting for "Replace".
    confirm: Option<PathBuf>,
    listing: Option<Arc<Listing>>,
    /// The current folder's listing is complete.
    complete: bool,
    loading: Option<Loading>,
    error: Option<String>,
    cache: HashMap<PathBuf, Arc<Listing>>,
    rows: Vec<Row>,
    rows_dirty: bool,
    selected: usize,
    /// After navigating: select this name once it is listed (going up selects where you came from).
    select_name: Option<String>,
    scroll_to_selected: bool,
    back: Vec<Option<PathBuf>>,
    forward: Vec<Option<PathBuf>>,
    next_id: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// Files in the folder this dialog does not offer.
    hidden_files: usize,
    /// The list's scroll position last frame.
    scroll_off: f32,
    drives: Vec<Drive>,
    memory: Memory,
    memory_changed: bool,
}

impl OpenBrowser {
    pub fn new(memory: Memory) -> Self {
        let (tx, rx) = channel();
        let (req_tx, requests) = channel();
        Self {
            active: None,
            requests,
            picker: Picker(req_tx),
            dir: None,
            path_text: String::new(),
            filter: String::new(),
            save_name: String::new(),
            list_active: false,
            confirm: None,
            listing: None,
            complete: false,
            loading: None,
            error: None,
            cache: HashMap::new(),
            rows: Vec::new(),
            rows_dirty: true,
            selected: 0,
            select_name: None,
            scroll_to_selected: false,
            back: Vec::new(),
            forward: Vec::new(),
            next_id: 1,
            tx,
            rx,
            hidden_files: 0,
            scroll_off: 0.0,
            drives: lantern_seq::drives().into_iter().map(Drive::bare).collect(),
            memory,
            memory_changed: false,
        }
    }

    pub fn picker(&self) -> Picker {
        self.picker.clone()
    }

    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    /// Pins or remembered folders changed since the last call: what to write to `state.toml`.
    pub fn take_memory(&mut self) -> Option<Memory> {
        std::mem::take(&mut self.memory_changed).then(|| self.memory.clone())
    }

    pub fn close(&mut self) {
        self.active = None;
        self.confirm = None;
        if let Some(l) = self.loading.take() {
            l.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Show `r` (replacing a dialog that is still open).
    fn begin(&mut self, r: Request, ctx: &egui::Context) {
        self.close();
        let remembered = self.memory.folders.get(r.key).cloned();
        let start = r.start.or(remembered).or(r.fallback).or_else(|| self.dir.clone());
        if let Mode::Save { name, .. } = &r.mode {
            self.save_name = name.clone();
        }
        self.list_active = false;
        self.active = Some(Active { title: r.title, mode: r.mode, key: r.key, on_pick: Some(r.on_pick) });
        self.filter.clear();
        // Another dialog may have hidden other files: rebuild with this one's rules.
        self.rows_dirty = true;
        self.refresh_drives(ctx);
        // A new dialog starts a new history.
        self.back.clear();
        self.forward.clear();
        self.go(start, false, ctx);
    }

    /// Label the drives on a worker thread (a network drive's details may take a moment).
    fn refresh_drives(&mut self, ctx: &egui::Context) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let _ = std::thread::Builder::new().name("lantern-drives".into()).spawn(move || {
            let drives = lantern_seq::drives().into_iter().map(drive_info).collect();
            let _ = tx.send(Msg::Drives(drives));
            ctx.request_repaint();
        });
    }

    /// Go to `dir` (`None`: drives). `history`: remember where we were for Alt+Left.
    fn go(&mut self, dir: Option<PathBuf>, history: bool, ctx: &egui::Context) {
        if history && dir != self.dir {
            self.back.push(self.dir.clone());
            self.forward.clear();
        }
        if let Some(l) = self.loading.take() {
            l.cancel.store(true, Ordering::Relaxed);
        }
        if dir != self.dir {
            self.selected = 0;
            self.filter.clear();
            self.list_active = false;
        }
        self.confirm = None;
        self.dir = dir.clone();
        self.path_text = dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default();
        self.error = None;
        self.rows_dirty = true;
        self.scroll_to_selected = true;
        let Some(dir) = dir else {
            self.listing = None;
            self.complete = true;
            return;
        };
        self.listing = self.cache.get(&dir).cloned();
        self.complete = false;
        let id = self.next_id;
        self.next_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.loading = Some(Loading { id, started: Instant::now(), cancel: cancel.clone() });
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("lantern-browse".into()).spawn(move || {
            // A stat first: a typed path may name a file. On a slow share this is the slow part
            // for an uncached folder anyway; it is all off the UI thread.
            match std::fs::metadata(&dir) {
                Ok(m) if !m.is_dir() => {
                    let _ = tx.send(Msg::IsFile(id, dir));
                    ctx.request_repaint();
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Msg::Failed(id, format!("{}: {e}", dir.display())));
                    ctx.request_repaint();
                    return;
                }
                Ok(_) => {}
            }
            let mut last = Instant::now();
            let r = lantern_seq::list_folder(&dir, lantern_io::is_supported_name, 256, |g| {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                if last.elapsed() >= UPDATE_EVERY && g.take_changed() {
                    last = Instant::now();
                    let _ = tx.send(Msg::Listing(id, Arc::new(g.snapshot()), false));
                    ctx.request_repaint();
                }
                true
            });
            let msg = match r {
                Ok(l) => Msg::Listing(id, Arc::new(l), true),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return,
                Err(e) => Msg::Failed(id, format!("cannot list {}: {e}", dir.display())),
            };
            let _ = tx.send(msg);
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            self.loading = None;
            self.error = Some(format!("cannot list: {e}"));
        }
    }

    fn go_up(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.dir.clone() else { return };
        self.select_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).or_else(|| Some(Drive::bare(dir.clone()).letter()));
        self.go(dir.parent().map(Path::to_path_buf), true, ctx);
    }

    fn go_back(&mut self, ctx: &egui::Context) {
        if let Some(d) = self.back.pop() {
            self.forward.push(self.dir.clone());
            self.go(d, false, ctx);
        }
    }

    fn go_forward(&mut self, ctx: &egui::Context) {
        if let Some(d) = self.forward.pop() {
            self.back.push(self.dir.clone());
            self.go(d, false, ctx);
        }
    }

    fn mode(&self) -> Option<&Mode> {
        self.active.as_ref().map(|a| &a.mode)
    }

    /// Does this dialog offer the file `name`?
    fn offers_file(&self, name: &str) -> bool {
        match self.mode() {
            Some(Mode::Media) => lantern_media::is_image_path(Path::new(name)) || lantern_media::disc::looks_like_disc(Path::new(name)),
            Some(Mode::Files { exts, .. } | Mode::Save { exts, .. }) => has_ext(name, exts),
            Some(Mode::Folder) | None => false,
        }
    }

    /// Results from the worker threads; returns a pick.
    fn poll(&mut self) -> Option<PathBuf> {
        let mut pick = None;
        while let Ok(m) = self.rx.try_recv() {
            let id = match &m {
                Msg::Listing(id, ..) | Msg::Failed(id, _) | Msg::IsFile(id, _) => *id,
                Msg::SystemPick(p) => {
                    pick = Some(p.clone());
                    continue;
                }
                Msg::Drives(d) => {
                    self.drives = d.clone();
                    self.rows_dirty |= self.dir.is_none();
                    continue;
                }
            };
            if self.loading.as_ref().is_none_or(|l| l.id != id) {
                continue;
            }
            match m {
                Msg::Listing(_, l, done) => {
                    if done {
                        self.loading = None;
                        self.complete = true;
                        if let Some(d) = &self.dir {
                            self.cache.insert(d.clone(), l.clone());
                        }
                    }
                    self.listing = Some(l);
                    self.rows_dirty = true;
                }
                Msg::Failed(_, e) => {
                    self.loading = None;
                    self.error = Some(e);
                    self.listing = None;
                    self.rows_dirty = true;
                }
                Msg::IsFile(_, p) => {
                    // A typed file path: show its folder, and pick it if this dialog takes it.
                    self.loading = None;
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let parent = p.parent().map(Path::to_path_buf);
                    let takes = matches!(self.mode(), Some(Mode::Media)) || self.offers_file(&name);
                    if takes && !matches!(self.mode(), Some(Mode::Save { .. })) {
                        self.dir = parent;
                        pick = Some(p);
                    } else if takes {
                        // Saving over a typed existing file: ask first.
                        self.dir = parent;
                        self.save_name = name;
                        self.confirm = Some(p);
                        self.listing = None;
                        self.complete = true;
                    } else {
                        self.error = Some(format!("{} is not a file this dialog opens", p.display()));
                        self.listing = None;
                    }
                    self.rows_dirty = true;
                }
                Msg::SystemPick(_) | Msg::Drives(_) => {}
            }
        }
        pick
    }

    fn rebuild_rows(&mut self) {
        if !self.rows_dirty {
            return;
        }
        self.rows_dirty = false;
        let before = self.rows.get(self.selected).map(Row::name);
        let f = self.filter.to_lowercase();
        let keep = |name: &str| f.is_empty() || name.to_lowercase().contains(&f);
        let mut rows = Vec::new();
        let mut hidden = 0;
        match (&self.dir, &self.listing) {
            (None, _) => rows.extend(self.drives.iter().filter(|d| keep(&d.letter()) || keep(&d.label)).cloned().map(Row::Drive)),
            (Some(_), Some(l)) => {
                rows.extend(l.folders.iter().filter(|e| keep(&e.name)).cloned().map(Row::Folder));
                let media = matches!(self.mode(), Some(Mode::Media));
                for g in &l.groups {
                    if media {
                        if keep(&g.label()) {
                            rows.push(Row::Group(g.clone()));
                        }
                    } else {
                        hidden += g.count;
                    }
                }
                for e in &l.others {
                    let sidecar = e.name.starts_with("._");
                    if media && !sidecar && (lantern_media::is_av_path(Path::new(&e.name)) || lantern_media::disc::looks_like_disc(Path::new(&e.name))) {
                        if keep(&e.name) {
                            rows.push(Row::Movie(e.clone()));
                        }
                    } else if !media && !sidecar && self.offers_file(&e.name) {
                        if keep(&e.name) {
                            rows.push(Row::File(e.clone()));
                        }
                    } else {
                        hidden += 1;
                    }
                }
            }
            (Some(_), None) => {}
        }
        self.rows = rows;
        self.hidden_files = hidden;
        // Keep the selection on the same row while the listing grows.
        let want = self.select_name.clone().or(before);
        if let Some(name) = want
            && let Some(i) = self.rows.iter().position(|r| r.name() == name)
        {
            if self.selected != i {
                self.scroll_to_selected = true;
            }
            self.selected = i;
            if self.select_name.as_deref() == Some(name.as_str()) && self.complete {
                self.select_name = None;
            }
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    fn join(&self, name: &str) -> PathBuf {
        self.dir.as_ref().map_or_else(|| PathBuf::from(name), |d| d.join(name))
    }

    /// Enter (or a double-click) on row `i`; `pick_folder`: Ctrl held, a folder is picked
    /// rather than browsed into. Returns a pick.
    fn activate(&mut self, i: usize, pick_folder: bool, ctx: &egui::Context) -> Option<PathBuf> {
        let row = self.rows.get(i)?.clone();
        let folders_pickable = matches!(self.mode(), Some(Mode::Media | Mode::Folder));
        match row {
            Row::Drive(d) if pick_folder && folders_pickable => Some(d.root),
            Row::Folder(e) if pick_folder && folders_pickable => Some(self.join(&e.name)),
            Row::Drive(d) => {
                self.go(Some(d.root), true, ctx);
                None
            }
            Row::Folder(e) => {
                self.go(Some(self.join(&e.name)), true, ctx);
                None
            }
            Row::Group(g) => Some(self.join(&g.first_name)),
            Row::Movie(e) => Some(self.join(&e.name)),
            Row::File(e) if matches!(self.mode(), Some(Mode::Save { .. })) => {
                self.save_name = e.name;
                self.save()
            }
            Row::File(e) => Some(self.join(&e.name)),
        }
    }

    /// Save mode: the path for the typed name, or a question first if it exists.
    fn save(&mut self) -> Option<PathBuf> {
        let Some(Mode::Save { exts, .. }) = self.mode() else { return None };
        let name = self.save_name.trim().trim_matches('"');
        if name.is_empty() {
            return None;
        }
        let name = if has_ext(name, exts) { name.to_string() } else { format!("{name}.{}", exts[0]) };
        // A typed absolute path replaces the folder (`join` does that).
        let path = self.join(&name);
        if self.dir.is_none() && !path.is_absolute() {
            self.error = Some("choose a folder first".into());
            return None;
        }
        let exists = self.listing.as_ref().is_some_and(|l| l.others.iter().chain(&l.folders).any(|e| e.name.eq_ignore_ascii_case(&name)));
        if exists && self.confirm.as_ref() != Some(&path) {
            self.confirm = Some(path);
            return None;
        }
        Some(path)
    }

    fn pin(&mut self, dir: PathBuf) {
        if !self.memory.pinned.contains(&dir) {
            self.memory.pinned.push(dir);
            self.memory_changed = true;
        }
    }

    /// Hand `path` to the requester and close.
    fn finish(&mut self, path: PathBuf) {
        let Some(mut a) = self.active.take() else { return };
        // Remember the folder the dialog was left in.
        let left_in = self.dir.clone().or_else(|| path.parent().map(Path::to_path_buf));
        if let Some(d) = left_in
            && self.memory.folders.get(a.key) != Some(&d)
        {
            self.memory.folders.insert(a.key.to_string(), d);
            self.memory_changed = true;
        }
        if let Some(f) = a.on_pick.take() {
            f(path);
        }
        self.close();
    }

    /// Take new requests, and draw the dialog if one is open. Call once per frame, after
    /// everything that may make requests.
    pub fn show(&mut self, ctx: &egui::Context) {
        while let Ok(r) = self.requests.try_recv() {
            self.begin(r, ctx);
        }
        if self.active.is_none() {
            return;
        }
        let mut picked = self.poll();
        self.rebuild_rows();

        let path_id = egui::Id::unique("lantern-browser-path");
        let filter_id = egui::Id::unique("lantern-browser-filter");
        let path_focused = ctx.memory(|m| m.has_focus(path_id));
        let saving = matches!(self.mode(), Some(Mode::Save { .. }));

        // List keys (not while editing the path).
        if !path_focused && picked.is_none() {
            let n = self.rows.len();
            let page = 15;
            let mut act: Option<bool> = None;
            let (mut up, mut back, mut fwd, mut esc) = (false, false, false, false);
            let sel = self.selected;
            let last = n.saturating_sub(1);
            let mut to: Option<usize> = None;
            let filter_empty = self.filter.is_empty();
            ctx.input_mut(|i| {
                for (m, k, t) in [
                    (Modifiers::NONE, Key::ArrowDown, (sel + 1).min(last)),
                    (Modifiers::NONE, Key::ArrowUp, sel.saturating_sub(1)),
                    (Modifiers::NONE, Key::PageDown, (sel + page).min(last)),
                    (Modifiers::NONE, Key::PageUp, sel.saturating_sub(page)),
                    (Modifiers::CTRL, Key::Home, 0),
                    (Modifiers::CTRL, Key::End, last),
                ] {
                    if i.consume_key(m, k) {
                        to = Some(t);
                    }
                }
                if i.consume_key(Modifiers::CTRL, Key::Enter) {
                    act = Some(true);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    act = Some(false);
                }
                // In the save dialog Backspace edits the name.
                if !saving && filter_empty && i.consume_key(Modifiers::NONE, Key::Backspace) {
                    up = true;
                }
                back = i.consume_key(Modifiers::ALT, Key::ArrowLeft) || i.pointer.button_pressed(egui::PointerButton::Extra1);
                fwd = i.consume_key(Modifiers::ALT, Key::ArrowRight) || i.pointer.button_pressed(egui::PointerButton::Extra2);
                if i.consume_key(Modifiers::ALT, Key::ArrowUp) {
                    up = true;
                }
                esc = i.consume_key(Modifiers::NONE, Key::Escape);
            });
            if let Some(t) = to {
                self.selected = t;
                self.scroll_to_selected = true;
                self.list_active = true;
            }
            if let Some(ctrl) = act {
                picked = self.enter(ctrl, ctx);
            }
            if up {
                self.go_up(ctx);
            }
            if back {
                self.go_back(ctx);
            }
            if fwd {
                self.go_forward(ctx);
            }
            if esc {
                if self.confirm.is_some() {
                    self.confirm = None;
                } else {
                    self.close();
                    return;
                }
            }
            self.rebuild_rows();
        }

        let mut open = true;
        let screen = ctx.content_rect();
        let title = self.active.as_ref().map(|a| a.title.clone()).unwrap_or_default();
        egui::Window::new(title)
            .id(egui::Id::unique("lantern-browser"))
            // Above every other window (Settings opens it too).
            .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false)
            .default_size([(screen.width() * 0.65).clamp(640.0, 1200.0), (screen.height() * 0.7).clamp(380.0, 900.0)])
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .vscroll(false)
            .show(ctx, |ui| {
                egui::Panel::left("lantern-browser-side").resizable(false).exact_size(SIDEBAR_W).show(ui, |ui| self.sidebar(ui));
                egui::CentralPanel::default().show(ui, |ui| {
                    self.top(ui, path_id, filter_id, &mut picked);
                    ui.separator();
                    let bottom_h = if self.confirm.is_some() { 64.0 } else { 34.0 };
                    let list_h = (ui.available_height() - bottom_h).max(80.0);
                    self.rebuild_rows();
                    ui.allocate_ui(egui::vec2(ui.available_width(), list_h), |ui| {
                        // Keep the window's size while a folder is empty or still listing.
                        ui.set_min_size(egui::vec2(ui.available_width(), list_h));
                        self.list(ui, list_h, &mut picked);
                    });
                    ui.separator();
                    self.bottom(ui, &mut picked);
                });
            });
        if !open {
            self.close();
        }
        if let Some(p) = picked {
            self.finish(p);
        }
    }

    /// Enter in the list (or the filter, or the save name).
    fn enter(&mut self, ctrl: bool, ctx: &egui::Context) -> Option<PathBuf> {
        // A path typed (or pasted) into the filter: go there.
        if let Some(typed) = typed_path(&self.filter) {
            self.filter.clear();
            return self.go_typed(typed, ctx);
        }
        if matches!(self.mode(), Some(Mode::Save { .. })) {
            let on_folder = self.rows.get(self.selected).is_some_and(Row::is_folder);
            if self.confirm.is_some() || !(self.list_active && on_folder) {
                return self.save();
            }
        }
        self.activate(self.selected, ctrl, ctx)
    }

    /// A typed path: a file this dialog takes is picked at once when that needs no I/O,
    /// anything else is looked up (and listed if it is a folder).
    fn go_typed(&mut self, p: PathBuf, ctx: &egui::Context) -> Option<PathBuf> {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !matches!(self.mode(), Some(Mode::Save { .. } | Mode::Folder)) && self.offers_file(&name) {
            return Some(p);
        }
        self.go(Some(p), true, ctx);
        None
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let mut go: Option<Option<PathBuf>> = None;
        let mut unpin = None;
        let mut move_up = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.label(RichText::new("Pinned").small().strong());
            if self.memory.pinned.is_empty() {
                ui.label(RichText::new("Pin folders you use often: right-click a folder, or use \"Pin this folder\" below.").small().weak());
            }
            for (i, p) in self.memory.pinned.iter().enumerate() {
                let name = p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned());
                let here = self.dir.as_ref() == Some(p);
                let r = ui.add(egui::Button::selectable(here, name).truncate()).on_hover_text(p.display().to_string());
                if r.clicked() {
                    go = Some(Some(p.clone()));
                }
                r.context_menu(|ui| {
                    if i > 0 && ui.button("Move up").clicked() {
                        move_up = Some(i);
                        ui.close();
                    }
                    if ui.button("Unpin").clicked() {
                        unpin = Some(i);
                        ui.close();
                    }
                });
            }
            if let Some(d) = self.dir.clone()
                && !self.memory.pinned.contains(&d)
                && ui.small_button("Pin this folder").clicked()
            {
                self.pin(d);
            }
            ui.add_space(8.0);
            ui.label(RichText::new("Drives").small().strong());
            for d in &self.drives {
                let here = self.dir.as_ref().is_some_and(|x| x == &d.root);
                let text = if d.label.is_empty() { d.letter() } else { format!("{}  {}", d.letter(), d.label) };
                let mut r = ui.add(egui::Button::selectable(here, text).truncate());
                if !d.detail.is_empty() {
                    r = r.on_hover_text(&d.detail);
                }
                if r.clicked() {
                    go = Some(Some(d.root.clone()));
                }
            }
            if ui.add(egui::Button::selectable(self.dir.is_none(), RichText::new("All drives").weak())).clicked() {
                go = Some(None);
            }
        });
        if let Some(i) = unpin {
            self.memory.pinned.remove(i);
            self.memory_changed = true;
        }
        if let Some(i) = move_up {
            self.memory.pinned.swap(i, i - 1);
            self.memory_changed = true;
        }
        if let Some(d) = go {
            self.go(d, true, ui.ctx());
        }
    }

    fn top(&mut self, ui: &mut Ui, path_id: egui::Id, filter_id: egui::Id, picked: &mut Option<PathBuf>) {
        let saving = matches!(self.mode(), Some(Mode::Save { .. }));
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.back.is_empty(), egui::Button::new("<")).on_hover_text("Back (Alt+Left)").clicked() {
                self.go_back(ui.ctx());
            }
            if ui.add_enabled(!self.forward.is_empty(), egui::Button::new(">")).on_hover_text("Forward (Alt+Right)").clicked() {
                self.go_forward(ui.ctx());
            }
            if ui.add_enabled(self.dir.is_some(), egui::Button::new("Up")).on_hover_text("Up (Backspace, Alt+Up)").clicked() {
                self.go_up(ui.ctx());
            }
            let r = ui.add(egui::TextEdit::singleline(&mut self.path_text).id(path_id).hint_text("Type or paste a folder or file path").desired_width(f32::INFINITY));
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let typed = self.path_text.trim().trim_matches('"').to_string();
                if typed.is_empty() {
                    self.go(None, true, ui.ctx());
                } else {
                    *picked = self.go_typed(PathBuf::from(typed), ui.ctx());
                }
            }
        });
        ui.horizontal(|ui| {
            // The save dialog's name field takes the typing instead of a filter.
            let r = if saving {
                ui.label("Name");
                let r = ui.add(egui::TextEdit::singleline(&mut self.save_name).id(filter_id).desired_width(320.0));
                if r.changed() {
                    self.list_active = false;
                    self.confirm = None;
                }
                r
            } else {
                ui.label("Filter");
                let r = ui.add(egui::TextEdit::singleline(&mut self.filter).id(filter_id).desired_width(260.0).hint_text("Type to filter, or a path"));
                if r.changed() {
                    self.rows_dirty = true;
                    self.selected = 0;
                }
                if !self.filter.is_empty() && ui.small_button("×").on_hover_text("Clear filter").clicked() {
                    self.filter.clear();
                    self.rows_dirty = true;
                    self.selected = 0;
                }
                r
            };
            // Typing goes here unless the path is being edited (checked now: a click on the
            // path bar this frame has just focused it).
            if !r.has_focus() && !ui.ctx().memory(|m| m.has_focus(path_id)) {
                r.request_focus();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(l) = &self.loading
                    && l.started.elapsed() >= SHOW_BUSY_AFTER
                {
                    let n = self.listing.as_ref().map_or(0, |l| l.listed);
                    if ui.small_button("Stop").clicked() {
                        l.cancel.store(true, Ordering::Relaxed);
                        self.loading = None;
                    } else {
                        ui.label(RichText::new(format!("Listing… {n} entries, {:.1} s", l.started.elapsed().as_secs_f32())).weak());
                        ui.spinner();
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                    }
                } else if self.hidden_files > 0 {
                    let what = match self.mode() {
                        Some(Mode::Files { label, .. }) => format!("not {label}"),
                        _ => "not shown".into(),
                    };
                    let plural = if self.hidden_files == 1 { "" } else { "s" };
                    ui.label(RichText::new(format!("{} other file{plural} {what}", self.hidden_files)).weak());
                }
            });
        });
    }

    fn list(&mut self, ui: &mut Ui, list_h: f32, picked: &mut Option<PathBuf>) {
        if let Some(e) = &self.error {
            ui.colored_label(crate::theme::ERROR_TEXT, e);
        }
        if self.rows.is_empty() && self.error.is_none() {
            let busy = self.loading.as_ref().is_some_and(|l| l.started.elapsed() >= SHOW_BUSY_AFTER);
            let note = if self.loading.is_some() {
                "Listing folder…"
            } else if !self.filter.is_empty() {
                "Nothing matches the filter."
            } else {
                match self.mode() {
                    Some(Mode::Folder) => "No folders here.",
                    Some(Mode::Media) => "No images, sequences, movies, sound files or folders here.",
                    _ => "No matching files or folders here.",
                }
            };
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                if busy {
                    ui.spinner();
                    ui.add_space(4.0);
                }
                ui.label(RichText::new(note).weak());
            });
            return;
        }
        let width = ui.available_width();
        paint_header(ui, width);
        let rows_h = (list_h - 22.0).max(60.0);
        let scroll_to = std::mem::take(&mut self.scroll_to_selected).then_some(self.selected);
        let mut sa = egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(rows_h);
        if let Some(i) = scroll_to {
            // Keep the selected row in view (show_rows only lays out visible rows).
            let y = i as f32 * (ROW_H + ui.spacing().item_spacing.y);
            let off = self.scroll_off;
            let top = if y < off { y } else if y + ROW_H > off + rows_h { y + ROW_H - rows_h + 4.0 } else { off };
            sa = sa.vertical_scroll_offset(top.max(0.0));
        }
        let folders_pickable = matches!(self.mode(), Some(Mode::Media | Mode::Folder));
        let out = sa.id_salt("lantern-browser-rows").show_rows(ui, ROW_H, self.rows.len(), |ui, range| {
            for i in range {
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, ROW_H), Sense::click());
                let sel = i == self.selected;
                if sel {
                    ui.painter().rect_filled(rect, 2.0, ui.visuals().selection.bg_fill);
                    let bar = egui::Rect::from_min_max(rect.left_top(), egui::pos2(rect.left() + 2.5, rect.bottom()));
                    ui.painter().rect_filled(bar, 1.0, ui.visuals().selection.stroke.color);
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
                }
                paint_row(ui, rect, &self.rows[i], width, sel, self.complete);
                if resp.clicked() {
                    self.selected = i;
                    self.list_active = true;
                    if let Row::File(e) = &self.rows[i]
                        && matches!(self.mode(), Some(Mode::Save { .. }))
                    {
                        self.save_name = e.name.clone();
                        self.confirm = None;
                    }
                }
                if resp.double_clicked() {
                    let ctrl = ui.input(|i| i.modifiers.ctrl);
                    *picked = self.activate(i, ctrl, ui.ctx());
                }
                let row = self.rows[i].clone();
                resp.context_menu(|ui| {
                    self.selected = i;
                    if row.is_folder() {
                        if folders_pickable && ui.button(if matches!(self.mode(), Some(Mode::Folder)) { "Select" } else { "Open" }).clicked() {
                            *picked = self.activate(i, true, ui.ctx());
                            ui.close();
                        }
                        if ui.button("Browse into").clicked() {
                            *picked = self.activate(i, false, ui.ctx());
                            ui.close();
                        }
                        if let Row::Folder(e) = &row
                            && ui.button("Pin").clicked()
                        {
                            let p = self.join(&e.name);
                            self.pin(p);
                            ui.close();
                        }
                    } else if ui.button("Open").clicked() {
                        *picked = self.activate(i, false, ui.ctx());
                        ui.close();
                    }
                });
            }
        });
        self.scroll_off = out.state.clamped_offset().y;
    }

    fn bottom(&mut self, ui: &mut Ui, picked: &mut Option<PathBuf>) {
        if let Some(p) = self.confirm.clone() {
            ui.horizontal(|ui| {
                ui.colored_label(crate::theme::WARN_TEXT, format!("{} already exists.", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
                if ui.button("Replace").clicked() {
                    *picked = Some(p.clone());
                }
                if ui.button("Cancel").clicked() {
                    self.confirm = None;
                }
            });
        }
        let mut cancel = false;
        ui.horizontal(|ui| {
            let sel = self.rows.get(self.selected).cloned();
            match self.mode() {
                Some(Mode::Media) => {
                    let label = if sel.as_ref().is_some_and(Row::is_folder) { "Open folder" } else { "Open" };
                    if ui.add_enabled(sel.is_some(), egui::Button::new(label)).on_hover_text("Enter opens files and browses into folders; Ctrl+Enter opens a folder").clicked() {
                        *picked = self.activate(self.selected, true, ui.ctx());
                    }
                    if let Some(dir) = self.dir.clone()
                        && self.listing.as_ref().is_some_and(|l| !l.groups.is_empty())
                        && ui.button("Open this folder").on_hover_text("Open the longest sequence in this folder").clicked()
                    {
                        *picked = Some(dir);
                    }
                }
                Some(Mode::Files { .. }) => {
                    let file = sel.as_ref().is_some_and(|r| !r.is_folder());
                    if ui.add_enabled(file, egui::Button::new("Open")).on_hover_text("Enter").clicked() {
                        *picked = self.activate(self.selected, false, ui.ctx());
                    }
                }
                Some(Mode::Folder) => {
                    if let Some(Row::Folder(e)) = &sel
                        && ui.button(format!("Select \"{}\"", e.name)).on_hover_text("Ctrl+Enter").clicked()
                    {
                        *picked = Some(self.join(&e.name));
                    }
                    if let Some(dir) = self.dir.clone()
                        && ui.button("Select this folder").on_hover_text(dir.display().to_string()).clicked()
                    {
                        *picked = Some(dir);
                    }
                }
                Some(Mode::Save { .. }) if ui.add_enabled(!self.save_name.trim().is_empty() && self.dir.is_some(), egui::Button::new("Save")).on_hover_text("Enter").clicked() => {
                    *picked = self.save();
                }
                _ => {}
            }
            if ui.button("Cancel").on_hover_text("Close dialog (Esc)").clicked() {
                cancel = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Windows dialog…").on_hover_text("Open the standard Windows file dialog").clicked() {
                    self.system_dialog(ui.ctx());
                }
                if let Some(Row::Group(g)) = &sel {
                    ui.label(RichText::new(group_summary(g, self.complete)).weak());
                }
            });
        });
        if cancel {
            self.close();
        }
    }

    /// The same request in the Windows dialog (on its own thread).
    fn system_dialog(&self, ctx: &egui::Context) {
        let Some(a) = &self.active else { return };
        let (tx, ctx, start) = (self.tx.clone(), ctx.clone(), self.dir.clone());
        let title = a.title.clone();
        let kind = match &a.mode {
            Mode::Media => 0,
            Mode::Files { .. } => 1,
            Mode::Folder => 2,
            Mode::Save { .. } => 3,
        };
        let (label, exts): (&'static str, Vec<&'static str>) = match &a.mode {
            Mode::Media => ("Images, movies, sound and discs", lantern_io::EXTENSIONS.iter().chain(lantern_media::MOVIE_EXTENSIONS).chain(lantern_media::audio::AUDIO_EXTENSIONS).chain(&["iso", "ifo", "bdmv"]).copied().collect()),
            Mode::Files { label, exts } => (label, exts.to_vec()),
            Mode::Save { exts, .. } => ("", exts.to_vec()),
            Mode::Folder => ("", Vec::new()),
        };
        let name = self.save_name.clone();
        std::thread::spawn(move || {
            let mut d = rfd::FileDialog::new().set_title(title);
            if let Some(s) = start {
                d = d.set_directory(s);
            }
            if !exts.is_empty() {
                d = d.add_filter(if label.is_empty() { exts[0] } else { label }, &exts);
            }
            let p = match kind {
                2 => d.pick_folder(),
                3 => d.set_file_name(name).save_file(),
                _ => d.pick_file(),
            };
            if let Some(p) = p {
                let _ = tx.send(Msg::SystemPick(p));
                ctx.request_repaint();
            }
        });
    }
}

/// Does `name` end in one of `exts` (lowercase, no dot)?
fn has_ext(name: &str, exts: &[&str]) -> bool {
    Path::new(name).extension().and_then(|e| e.to_str()).is_some_and(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// The filter text as a path, if it looks like one (`Z:\...`, `\\server\...`, `/...`).
fn typed_path(text: &str) -> Option<PathBuf> {
    let t = text.trim().trim_matches('"');
    let b = t.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    (drive || t.starts_with("\\\\") || t.starts_with('/')).then(|| PathBuf::from(t))
}

/// Label a drive: the volume label of a local one, the share of a network one (from the
/// mapping, without touching the server, so a dead share cannot stall it).
#[cfg(windows)]
fn drive_info(root: PathBuf) -> Drive {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    const DRIVE_REMOTE: u32 = 4;
    const ERROR_CONNECTION_UNAVAIL: u32 = 1201;
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let root_w = wide(root.as_os_str());
    let mut d = Drive::bare(root.clone());
    // SAFETY: NUL-terminated inputs and output buffers with their sizes.
    unsafe {
        if GetDriveTypeW(root_w.as_ptr()) == DRIVE_REMOTE {
            let local = wide(std::ffi::OsStr::new(&d.letter()));
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let r = WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len);
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let unc = std::ffi::OsString::from_wide(&buf[..n]).to_string_lossy().into_owned();
            let (server, share) = split_unc(&unc);
            d.label = share;
            d.detail = if r == ERROR_CONNECTION_UNAVAIL { format!("{unc} (disconnected)") } else { unc.clone() };
            if d.label.is_empty() {
                d.label = server;
            }
        } else {
            let mut name = [0u16; 261];
            if GetVolumeInformationW(root_w.as_ptr(), name.as_mut_ptr(), name.len() as u32, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0) != 0 {
                let n = name.iter().position(|&c| c == 0).unwrap_or(0);
                d.label = String::from_utf16_lossy(&name[..n]);
            }
        }
    }
    d
}

#[cfg(not(windows))]
fn drive_info(root: PathBuf) -> Drive {
    Drive::bare(root)
}

/// `\\server\share\sub` → (`\\server`, `share\sub`).
fn split_unc(unc: &str) -> (String, String) {
    let rest = unc.trim_start_matches('\\');
    match rest.split_once('\\') {
        Some((server, share)) => (format!("\\\\{server}"), share.to_string()),
        None => (unc.to_string(), String::new()),
    }
}

fn group_summary(g: &Group, complete: bool) -> String {
    let plural = if g.count == 1 { "" } else { "s" };
    let mut s = format!("{} frame{plural}{}, {}", g.count, if complete { "" } else { " so far" }, fmt_bytes(g.bytes));
    if complete && g.missing() > 0 {
        s += &format!(", {} missing", g.missing());
    }
    s
}

/// Column widths shared by the header row and every data row: `(name_w, info_w, size_w)`.
fn col_layout(width: f32) -> (f32, f32, f32) {
    let date_w = 130.0;
    let size_w = 80.0;
    let info_w = 190.0_f32.min(width * 0.25);
    let name_w = (width - 24.0 - info_w - size_w - date_w - 16.0).max(80.0);
    (name_w, info_w, size_w)
}

/// Muted column headers above the file list.
fn paint_header(ui: &mut Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 18.0), Sense::hover());
    let p = ui.painter_at(rect);
    let (name_w, info_w, size_w) = col_layout(width);
    let weak = ui.visuals().weak_text_color();
    let font = FontId::proportional(11.5);
    let y = rect.center().y;
    let name_x = rect.left() + 28.0;
    let info_x = name_x + name_w + 8.0;
    let size_right = info_x + info_w + size_w;
    p.text(egui::pos2(name_x, y), Align2::LEFT_CENTER, "Name", font.clone(), weak);
    p.text(egui::pos2(info_x, y), Align2::LEFT_CENTER, "Details", font.clone(), weak);
    p.text(egui::pos2(size_right, y), Align2::RIGHT_CENTER, "Size", font.clone(), weak);
    p.text(egui::pos2(size_right + 16.0, y), Align2::LEFT_CENTER, "Modified", font, weak);
    p.line_segment([egui::pos2(rect.left(), rect.bottom()), egui::pos2(rect.right(), rect.bottom())], egui::Stroke::new(1.0, crate::theme::BORDER_SUBTLE));
}

/// One list row. `complete`: the folder is fully listed (until then a sequence's gaps are not known).
fn paint_row(ui: &Ui, rect: egui::Rect, row: &Row, width: f32, selected: bool, complete: bool) {
    let p = ui.painter_at(rect);
    let font = FontId::proportional(13.0);
    let mono = FontId::monospace(12.0);
    let text = if selected { ui.visuals().selection.stroke.color } else { ui.visuals().text_color() };
    let weak = if selected { text.gamma_multiply(0.78) } else { ui.visuals().weak_text_color() };
    let y = rect.center().y;
    let x0 = rect.left() + 6.0;
    // Columns: icon, name, info, size, modified.
    let (name_w, info_w, size_w) = col_layout(width);
    paint_icon(&p, egui::pos2(x0, y), row, weak);
    let name_x = x0 + 22.0;
    let name = match row {
        Row::Drive(d) if !d.label.is_empty() => format!("{}  {}", d.letter(), d.label),
        _ => row.name(),
    };
    // Long names end in "…" rather than running into the next column.
    let mut job = egui::text::LayoutJob::simple_singleline(name, font, text);
    job.wrap = egui::text::TextWrapping::truncate_at_width(name_w);
    let galley = p.layout_job(job);
    p.galley(egui::pos2(name_x, y - galley.size().y / 2.0), galley, text);
    let info_x = name_x + name_w + 8.0;
    let (info, info_color, size, modified) = match row {
        Row::Drive(d) => (d.detail.clone(), weak, None, None),
        Row::Folder(e) => (String::new(), weak, None, e.modified),
        Row::Group(g) if g.count > 1 && !complete => (format!("{} fr so far", g.count), weak, Some(g.bytes), g.modified),
        Row::Group(g) if g.count > 1 => {
            let mut s = format!("{} fr", g.count);
            let color = if g.missing() > 0 {
                s += &format!("  {} missing", g.missing());
                crate::theme::WARN_TEXT
            } else {
                weak
            };
            (s, color, Some(g.bytes), g.modified)
        }
        Row::Group(g) => (String::new(), weak, Some(g.bytes), g.modified),
        Row::Movie(e) => {
            let kind = if lantern_media::audio::is_audio_path(Path::new(&e.name)) {
                "sound"
            } else if lantern_media::disc::looks_like_disc(Path::new(&e.name)) {
                "disc"
            } else {
                "movie"
            };
            (kind.into(), weak, Some(e.size), e.modified)
        }
        Row::File(e) => (String::new(), weak, Some(e.size), e.modified),
    };
    if !info.is_empty() {
        let mut info_job = egui::text::LayoutJob::simple_singleline(info, mono.clone(), info_color);
        info_job.wrap = egui::text::TextWrapping::truncate_at_width(info_w);
        let info_galley = p.layout_job(info_job);
        p.galley(egui::pos2(info_x, y - info_galley.size().y / 2.0), info_galley, info_color);
    }
    let size_right = info_x + info_w + size_w;
    if let Some(b) = size {
        p.text(egui::pos2(size_right, y), Align2::RIGHT_CENTER, fmt_bytes(b), mono.clone(), weak);
    }
    if let Some(t) = modified {
        p.text(egui::pos2(size_right + 16.0, y), Align2::LEFT_CENTER, fmt_time(t), mono, weak);
    }
}

/// A small painted icon (the default fonts have no file or folder symbols).
fn paint_icon(p: &egui::Painter, left_center: egui::Pos2, row: &Row, weak: Color32) {
    use egui::{Rect, Stroke, pos2, vec2};
    let c = left_center + vec2(7.0, 0.0);
    match row {
        Row::Drive(_) => {
            let r = Rect::from_center_size(c, vec2(14.0, 8.0));
            p.rect_stroke(r, 1.5, Stroke::new(1.2, weak), egui::StrokeKind::Inside);
            p.circle_filled(pos2(r.right() - 3.0, c.y), 1.2, weak);
        }
        Row::Folder(_) => {
            let col = crate::theme::ICON_FOLDER;
            p.rect_filled(Rect::from_min_size(pos2(c.x - 7.0, c.y - 6.0), vec2(6.0, 3.0)), 1.0, col);
            p.rect_filled(Rect::from_center_size(c + vec2(0.0, 1.0), vec2(14.0, 9.0)), 1.5, col);
        }
        Row::Group(g) if g.count > 1 => {
            // A film strip: frame with perforations.
            let col = crate::theme::ICON_SEQUENCE;
            let r = Rect::from_center_size(c, vec2(14.0, 11.0));
            p.rect_filled(r, 1.0, col);
            for i in 0..3 {
                let x = r.left() + 2.5 + i as f32 * 4.5;
                p.rect_filled(Rect::from_center_size(pos2(x, r.top() + 1.6), vec2(2.0, 1.6)), 0.0, crate::theme::SURFACE_WELL);
                p.rect_filled(Rect::from_center_size(pos2(x, r.bottom() - 1.6), vec2(2.0, 1.6)), 0.0, crate::theme::SURFACE_WELL);
            }
        }
        Row::Group(_) => {
            let r = Rect::from_center_size(c, vec2(12.0, 10.0));
            p.rect_stroke(r, 1.0, Stroke::new(1.2, weak), egui::StrokeKind::Inside);
            p.add(egui::Shape::convex_polygon(vec![pos2(r.left() + 2.0, r.bottom() - 2.0), pos2(c.x, c.y - 1.0), pos2(r.right() - 2.0, r.bottom() - 2.0)], weak, Stroke::NONE));
        }
        Row::Movie(e) if lantern_media::audio::is_audio_path(Path::new(&e.name)) => {
            // Three waveform bars for sound files.
            let col = crate::theme::ICON_SOUND;
            for (dx, h) in [(-4.0, 5.0), (0.0, 11.0), (4.0, 7.0)] {
                p.rect_filled(Rect::from_center_size(pos2(c.x + dx, c.y), vec2(2.2, h)), 1.0, col);
            }
        }
        Row::Movie(e) if lantern_media::disc::looks_like_disc(Path::new(&e.name)) => {
            // Optical disc: outer ring and spindle hole.
            let col = crate::theme::ICON_DISC;
            p.circle_stroke(c, 5.5, Stroke::new(1.4, col));
            p.circle_stroke(c, 1.8, Stroke::new(1.1, col));
        }
        Row::Movie(_) => {
            let col = crate::theme::ICON_MOVIE;
            let r = Rect::from_center_size(c, vec2(14.0, 11.0));
            p.rect_stroke(r, 1.5, Stroke::new(1.2, col), egui::StrokeKind::Inside);
            p.add(egui::Shape::convex_polygon(vec![pos2(c.x - 2.5, c.y - 3.0), pos2(c.x + 3.5, c.y), pos2(c.x - 2.5, c.y + 3.0)], col, Stroke::NONE));
        }
        Row::File(_) => {
            // A page with a folded corner.
            let r = Rect::from_center_size(c, vec2(10.0, 13.0));
            p.add(egui::Shape::closed_line(
                vec![r.left_top(), pos2(r.right() - 3.5, r.top()), pos2(r.right(), r.top() + 3.5), r.right_bottom(), r.left_bottom()],
                Stroke::new(1.2, weak),
            ));
        }
    }
}

fn fmt_bytes(b: u64) -> String {
    let b = b as f64;
    if b >= 1e12 {
        format!("{:.2} TB", b / 1e12)
    } else if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{b} B")
    }
}

/// `2026-11-16 14:05`, in local time.
#[cfg(windows)]
fn fmt_time(t: SystemTime) -> String {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let Ok(d) = t.duration_since(SystemTime::UNIX_EPOCH) else { return String::new() };
    let ticks = d.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    // SAFETY: plain conversions between stack structs.
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut local: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0 {
            return String::new();
        }
        format!("{:04}-{:02}-{:02} {:02}:{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
    }
}

#[cfg(not(windows))]
fn fmt_time(t: SystemTime) -> String {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| format!("{}", d.as_secs())).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_the_filter() {
        assert_eq!(typed_path(r"Z:\scans"), Some(PathBuf::from(r"Z:\scans")));
        assert_eq!(typed_path(r#""\\server\share\a.dpx""#), Some(PathBuf::from(r"\\server\share\a.dpx")));
        assert_eq!(typed_path(r"\single"), None);
        assert_eq!(typed_path("reel1"), None);
        assert_eq!(typed_path("a:b"), Some(PathBuf::from("a:b")));
    }

    #[test]
    fn extensions_and_shares() {
        assert!(has_ext("Print.CUBE", &["cube", "3dl"]));
        assert!(!has_ext("print.cube.bak", &["cube"]));
        assert!(!has_ext("noext", &["edl"]));
        assert_eq!(split_unc(r"\\192.0.2.10\scans"), (r"\\192.0.2.10".into(), "scans".into()));
        assert_eq!(split_unc(r"\\srv\a\b"), (r"\\srv".into(), r"a\b".into()));
    }

    #[test]
    fn sizes() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(37_000_000), "37.0 MB");
        assert_eq!(fmt_bytes(715_300_000_000), "715.3 GB");
    }
}
