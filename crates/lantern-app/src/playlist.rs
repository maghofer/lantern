//! The playlist: movies, sequences, sound files and discs to go through one after another, kept
//! in `%APPDATA%\Lantern\playlist.toml` between runs.
//!
//! Nothing here touches the disk on the UI thread. Dropped folders are walked on a thread of
//! their own (every movie and sequence in them and their subfolders), items arrive in batches as
//! each folder is listed, and lengths are measured by a few worker threads (a DPX header for a
//! sequence's rate, FFmpeg's header for a movie). The saved list is read and written in the
//! background too. The panel is in `playlist_panel.rs`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lantern_seq::{Listing, SeqPattern};
use serde::Deserialize;

/// The rate of a sequence whose files do not say (only DPX headers are read for it).
pub const ASSUMED_FPS: f64 = 24.0;
/// Threads measuring lengths. A movie's header through FFmpeg can take a second on a slow
/// share; a few at once keep a long list moving without crowding out playback reads.
const LENGTH_THREADS: usize = 3;
/// A change is written once the list has been quiet this long (adding a big folder changes it
/// many times a second).
const SAVE_AFTER: Duration = Duration::from_secs(2);
/// Folder depth a dropped folder is walked to (a guard against junction loops).
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Sequence,
    /// A single image (a sequence of one).
    Still,
    Movie,
    Sound,
    /// A DVD or Blu-ray (folder or ISO image) or a DCP folder.
    Disc,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Sequence => "sequence",
            Kind::Still => "still",
            Kind::Movie => "movie",
            Kind::Sound => "sound",
            Kind::Disc => "disc",
        }
    }

    fn from_name(s: &str) -> Option<Kind> {
        [Kind::Sequence, Kind::Still, Kind::Movie, Kind::Sound, Kind::Disc].into_iter().find(|k| k.name() == s)
    }

    /// Does it have a playhead worth remembering?
    pub fn has_position(self) -> bool {
        matches!(self, Kind::Sequence | Kind::Movie | Kind::Sound)
    }
}

/// How long an item runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Len {
    /// Not measured yet.
    Pending,
    /// `assumed`: the files carry no rate, so [`ASSUMED_FPS`] is used.
    Known { frames: i64, fps: f64, assumed: bool },
    /// Could not be measured (or a disc, whose titles are only known once it is open).
    Unknown,
}

impl Len {
    pub fn seconds(self) -> Option<f64> {
        match self {
            Len::Known { frames, fps, .. } if fps > 0.0 => Some(frames as f64 / fps),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: u64,
    /// The file (movie, sound, still, ISO image), disc folder, or for a sequence one of its frames.
    pub path: PathBuf,
    pub kind: Kind,
    /// A sequence's first and last frame and its file count, once listed.
    pub frames: Option<(i64, i64, usize)>,
    pub len: Len,
    /// The frame the playhead was on when another item was opened.
    pub position: Option<i64>,
    /// Why the length is unknown.
    pub note: Option<String>,
}

impl Item {
    fn new(path: PathBuf, kind: Kind) -> Item {
        let len = if kind == Kind::Disc { Len::Unknown } else { Len::Pending };
        Item { id: 0, path, kind, frames: None, len, position: None, note: None }
    }

    /// The folder it is listed under.
    pub fn folder(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// `reel.[0001-2440].dpx` for a listed sequence, else the file or folder name.
    pub fn name(&self) -> String {
        let file = || self.path.file_name().map_or_else(|| self.path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        match (self.kind, self.frames, SeqPattern::from_path(&self.path)) {
            (Kind::Sequence, Some((first, last, _)), Some((p, _))) if last > first => {
                let w = p.padding();
                format!("{}[{first:0w$}-{last:0w$}]{}", p.prefix, p.suffix)
            }
            _ => file(),
        }
    }

    /// The sequence is listed and `first` is its first file. Take that as the path when its number
    /// has fewer digits: only then does the path show how the numbers are padded.
    fn set_first_file(&mut self, first: &Path) {
        let digits = |p: &Path| SeqPattern::from_path(p).map(|(p, _)| p.padding());
        if self.kind == Kind::Sequence && digits(first) != digits(&self.path) {
            self.path = first.to_path_buf();
        }
    }

    /// What to open: for a sequence, the frame it was left on (or its first), so that frame is
    /// read first.
    pub fn open_path(&self) -> PathBuf {
        self.frame_path(self.position)
    }

    /// The first frame of a sequence (for comparing), else the path.
    pub fn first_path(&self) -> PathBuf {
        self.frame_path(None)
    }

    fn frame_path(&self, at: Option<i64>) -> PathBuf {
        if self.kind != Kind::Sequence {
            return self.path.clone();
        }
        match (self.frames, SeqPattern::from_path(&self.path)) {
            (Some((first, last, _)), Some((p, _))) => p.path_for(at.filter(|f| (first..=last).contains(f)).unwrap_or(first)),
            _ => self.path.clone(),
        }
    }
}

/// What a path is, by its name alone (no I/O): image files are sequences until listed, and
/// anything not a known file type is taken for a disc (a folder or ISO image).
pub fn kind_of(path: &Path) -> Kind {
    if lantern_media::is_movie_path(path) {
        Kind::Movie
    } else if lantern_media::audio::is_audio_path(path) {
        Kind::Sound
    } else if path.file_name().and_then(|n| n.to_str()).is_some_and(lantern_io::is_supported_name) {
        Kind::Sequence
    } else {
        Kind::Disc
    }
}

/// Two paths with the same key are the same item: any frame of a sequence names it.
fn key_of(path: &Path) -> String {
    if kind_of(path) == Kind::Sequence
        && let Some((p, _)) = SeqPattern::from_path(path)
    {
        return format!("{}\0{}\0{}", p.dir.to_string_lossy().to_lowercase(), p.prefix.to_lowercase(), p.suffix.to_lowercase());
    }
    path.to_string_lossy().to_lowercase()
}

/// Grouped by parent folder, or one flat list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Grouped,
    Flat,
}

/// From the threads to the UI.
enum Msg {
    /// The saved list.
    Loaded(Vec<Item>),
    /// Paths picked in the Add dialog.
    Add(PathBuf),
    /// Items found by a folder walk (generation, request).
    Found(u64, u64, Vec<Item>),
    /// A folder walk ended (generation, request).
    Walked(u64, u64),
    /// Item `id` measured (generation, id, result).
    Measured(u64, u64, Measured),
}

struct Measured {
    kind: Kind,
    frames: Option<(i64, i64, usize)>,
    /// A sequence's first file.
    first: Option<PathBuf>,
    len: Len,
    note: Option<String>,
}

/// A length to measure.
struct Job {
    generation: u64,
    id: u64,
    path: PathBuf,
    kind: Kind,
    frames: Option<(i64, i64, usize)>,
}

#[derive(Default)]
struct Jobs {
    queue: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

/// Folder walks in progress, for the panel.
#[derive(Default)]
pub struct ScanProgress {
    pub running: AtomicUsize,
    pub folders: AtomicUsize,
    pub found: AtomicUsize,
    pub unreadable: AtomicUsize,
}

/// One row of the panel's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// A folder heading (index into the groups).
    Group(usize),
    /// An item (index into the items).
    Item(usize),
}

/// A folder of the grouped view.
pub struct Group {
    pub folder: PathBuf,
    pub items: Vec<usize>,
    pub summary: Summary,
}

/// Item count and running time of some items.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    pub items: usize,
    pub seconds: f64,
    /// Not measured yet.
    pub pending: usize,
    /// Of unknown length (failed, discs).
    pub unknown: usize,
    /// Timed at the assumed rate.
    pub assumed: usize,
}

impl Summary {
    fn add(&mut self, it: &Item) {
        self.items += 1;
        match it.len {
            Len::Pending => self.pending += 1,
            Len::Unknown => self.unknown += 1,
            Len::Known { assumed, .. } => {
                self.seconds += it.len.seconds().unwrap_or(0.0);
                self.assumed += usize::from(assumed);
            }
        }
    }
}

pub struct Playlist {
    pub show: bool,
    pub view: View,
    items: Vec<Item>,
    /// Item id -> index, and key -> id.
    index: HashMap<u64, usize>,
    keys: HashMap<String, u64>,
    next_id: u64,
    /// Bumped by Clear: results of older walks and measurements are dropped.
    generation: u64,
    /// The item open as A, and as B.
    pub a: Option<u64>,
    pub b: Option<u64>,
    /// Changed since the rows were built.
    version: u64,
    built: Option<(u64, View, usize)>,
    pub(crate) rows: Vec<Row>,
    pub(crate) groups: Vec<Group>,
    pub(crate) collapsed: std::collections::HashSet<PathBuf>,
    /// Items in the order shown (for next / previous).
    order: Vec<usize>,
    pub(crate) total: Summary,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    jobs: Arc<Jobs>,
    workers: bool,
    cancel: Arc<AtomicBool>,
    pub(crate) progress: Arc<ScanProgress>,
    /// The saved list has been read (nothing is written before, so it is never overwritten).
    loaded: bool,
    file: Option<PathBuf>,
    dirty: Option<Instant>,
    ctx: egui::Context,
    /// Panel state: files are being dragged over it, a Clear waiting for confirmation, the A
    /// row to scroll to.
    pub(crate) drop_hover: bool,
    pub(crate) confirm_clear: bool,
    pub(crate) scroll_to_a: bool,
    /// The list's scroll position last frame.
    pub(crate) list_offset: f32,
    /// Selected items, and the one a Shift+click range starts from.
    pub(crate) selected: HashSet<u64>,
    anchor: Option<u64>,
    /// Last clicked in: Delete, Enter and Ctrl+A act on the selection.
    pub focused: bool,
    next_request: u64,
    /// Files dropped on the viewer being walked.
    pub(crate) dropped: Option<Dropped>,
    /// An item the app should open now (the first find of a drop on the viewer), and a message.
    open_now: Option<Item>,
    warning: Option<String>,
}

/// Files or folders dropped on the viewer: the first find opens (unless something else was
/// opened meanwhile), and the panel shows once they give more than one item.
pub struct Dropped {
    request: u64,
    pub label: String,
    pub found: usize,
    open_first: bool,
}

impl Dropped {
    /// Still looking for something to open.
    pub fn opens(&self) -> bool {
        self.open_first
    }
}

impl Playlist {
    /// Starts reading the saved list from `file` in the background.
    pub fn start(file: Option<PathBuf>, ctx: &egui::Context) -> Playlist {
        let (tx, rx) = channel();
        let mut p = Playlist {
            show: false,
            view: View::Grouped,
            items: Vec::new(),
            index: HashMap::new(),
            keys: HashMap::new(),
            next_id: 1,
            generation: 0,
            a: None,
            b: None,
            version: 0,
            built: None,
            rows: Vec::new(),
            groups: Vec::new(),
            collapsed: Default::default(),
            order: Vec::new(),
            total: Summary::default(),
            tx,
            rx,
            jobs: Arc::default(),
            workers: false,
            cancel: Arc::default(),
            progress: Arc::default(),
            loaded: false,
            file: file.clone(),
            dirty: None,
            ctx: ctx.clone(),
            drop_hover: false,
            confirm_clear: false,
            scroll_to_a: false,
            list_offset: 0.0,
            selected: HashSet::new(),
            anchor: None,
            focused: false,
            next_request: 1,
            dropped: None,
            open_now: None,
            warning: None,
        };
        match file {
            Some(path) => {
                let (tx, ctx) = (p.tx.clone(), ctx.clone());
                let spawned = std::thread::Builder::new().name("lantern-playlist-load".into()).spawn(move || {
                    let _ = tx.send(Msg::Loaded(load(&path)));
                    ctx.request_repaint();
                });
                if spawned.is_err() {
                    p.loaded = true;
                }
            }
            None => p.loaded = true,
        }
        p
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    #[cfg(test)]
    pub fn get(&self, id: u64) -> Option<&Item> {
        self.index.get(&id).map(|&i| &self.items[i])
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Item> {
        self.index.get(&id).map(|&i| &mut self.items[i])
    }

    pub fn is_loading(&self) -> bool {
        !self.loaded
    }

    pub fn scanning(&self) -> bool {
        self.progress.running.load(Ordering::Relaxed) > 0
    }

    /// A sender for paths to add (the Add dialog's pick).
    pub fn adder(&self) -> impl FnOnce(PathBuf) + Send + 'static {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        move |p| {
            let _ = tx.send(Msg::Add(p));
            ctx.request_repaint();
        }
    }

    fn changed(&mut self) {
        self.version += 1;
        self.dirty = Some(Instant::now());
    }

    /// Add `it` unless an item with its key is there; returns the id either way.
    fn insert(&mut self, mut it: Item) -> u64 {
        let key = key_of(&it.path);
        if let Some(&id) = self.keys.get(&key) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        it.id = id;
        let needs_measuring = it.len == Len::Pending;
        let job = Job { generation: self.generation, id, path: it.path.clone(), kind: it.kind, frames: it.frames };
        self.keys.insert(key, id);
        self.index.insert(id, self.items.len());
        self.items.push(it);
        if needs_measuring {
            self.measure(job);
        }
        self.changed();
        id
    }

    fn measure(&mut self, job: Job) {
        if !self.workers {
            self.workers = true;
            for i in 0..LENGTH_THREADS {
                let (jobs, tx, ctx) = (self.jobs.clone(), self.tx.clone(), self.ctx.clone());
                let _ = std::thread::Builder::new().name(format!("lantern-playlist-length-{i}")).spawn(move || measure_loop(&jobs, &tx, &ctx));
            }
        }
        self.jobs.queue.lock().unwrap_or_else(|e| e.into_inner()).push_back(job);
        self.jobs.ready.notify_one();
    }

    /// Add what was opened (single window): no I/O here, its length is measured in the
    /// background. It becomes the A item.
    pub fn add_opened(&mut self, path: &Path) {
        let id = self.insert(Item::new(path.to_path_buf(), kind_of(path)));
        self.set_a(Some(id));
    }

    /// Add dropped or picked files and folders. Folders are walked on a thread of their own
    /// for every movie and sequence in them and their subfolders.
    pub fn add_paths(&mut self, paths: Vec<PathBuf>) {
        self.walk(paths);
    }

    /// [`Self::add_paths`] for files dropped on the viewer: the first item found is opened
    /// (`open_first`; the main sequence if the first folder has several things), and the panel
    /// shows once there is more than one.
    pub fn add_dropped(&mut self, paths: Vec<PathBuf>, open_first: bool) {
        let label = match paths.as_slice() {
            [one] => one.file_name().map_or_else(|| one.display().to_string(), |n| n.to_string_lossy().into_owned()),
            many => format!("{} files and folders", many.len()),
        };
        if let Some(request) = self.walk(paths) {
            self.dropped = Some(Dropped { request, label, found: 0, open_first });
        }
    }

    /// Something else was opened: a drop still being walked no longer opens its first find.
    pub fn cancel_drop_open(&mut self) {
        if let Some(d) = &mut self.dropped {
            d.open_first = false;
        }
    }

    /// The item to open now, if a drop found one.
    pub fn take_open(&mut self) -> Option<Item> {
        self.open_now.take()
    }

    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    fn walk(&mut self, paths: Vec<PathBuf>) -> Option<u64> {
        if paths.is_empty() {
            return None;
        }
        let request = self.next_request;
        self.next_request += 1;
        let (generation, cancel, progress, tx, ctx) = (self.generation, self.cancel.clone(), self.progress.clone(), self.tx.clone(), self.ctx.clone());
        progress.running.fetch_add(1, Ordering::Relaxed);
        let spawned = std::thread::Builder::new().name("lantern-playlist-scan".into()).spawn(move || {
            walk(&paths, &cancel, &progress, &mut |items| {
                let _ = tx.send(Msg::Found(generation, request, items));
                ctx.request_repaint();
            });
            progress.running.fetch_sub(1, Ordering::Relaxed);
            let _ = tx.send(Msg::Walked(generation, request));
            ctx.request_repaint();
        });
        if spawned.is_err() {
            self.progress.running.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        Some(request)
    }

    /// Found items arrived: add them, and for a drop on the viewer open the first find and show
    /// the panel once there are several.
    fn take_found(&mut self, request: u64, found: Vec<Item>) {
        // The first find to open: the sequence with the most frames, else the first item.
        let best = found.iter().enumerate().max_by_key(|(i, it)| (it.kind == Kind::Sequence, it.frames.map_or(0, |f| f.2), std::cmp::Reverse(*i))).map(|(i, _)| i);
        let n = found.len();
        let mut ids = Vec::with_capacity(n);
        for it in found {
            ids.push(self.insert(it));
        }
        let Some(d) = self.dropped.as_mut().filter(|d| d.request == request) else { return };
        d.found += n;
        if d.open_first
            && let Some(i) = best
        {
            d.open_first = false;
            self.open_now = self.index.get(&ids[i]).map(|&k| self.items[k].clone());
        }
        if d.found > 1 {
            self.show = true;
        }
    }

    /// Stop the folder walks in progress (what they found stays).
    pub fn stop_scans(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
    }

    /// Empty the list (and stop walking and measuring for it).
    pub fn clear(&mut self) {
        self.stop_scans();
        self.generation += 1;
        self.jobs.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.items.clear();
        self.index.clear();
        self.keys.clear();
        self.collapsed.clear();
        self.selected.clear();
        (self.a, self.b) = (None, None);
        self.changed();
    }

    /// Take items out of the list.
    pub fn remove(&mut self, ids: &[u64]) {
        let gone: std::collections::HashSet<u64> = ids.iter().copied().collect();
        self.items.retain(|it| !gone.contains(&it.id));
        self.selected.retain(|id| !gone.contains(id));
        self.reindex();
        if self.a.is_some_and(|a| gone.contains(&a)) {
            self.a = None;
        }
        if self.b.is_some_and(|b| gone.contains(&b)) {
            self.b = None;
        }
        self.changed();
    }

    fn reindex(&mut self) {
        self.index = self.items.iter().enumerate().map(|(i, it)| (it.id, i)).collect();
        self.keys = self.items.iter().map(|it| (key_of(&it.path), it.id)).collect();
    }

    pub fn forget_position(&mut self, id: u64) {
        if let Some(it) = self.get_mut(id) {
            it.position = None;
            self.changed();
        }
    }

    fn set_a(&mut self, id: Option<u64>) {
        if self.a != id {
            self.a = id;
            self.scroll_to_a = id.is_some();
            self.version += 1;
        }
    }

    /// The item for a path, if it is in the list (any frame of a sequence names it).
    pub fn find(&self, path: &Path) -> Option<u64> {
        self.keys.get(&key_of(path)).copied()
    }

    /// `path` is now open as A (it may or may not be in the list).
    pub fn mark_a(&mut self, path: &Path) {
        let id = self.find(path);
        self.set_a(id);
    }

    /// `path` is now open as B (`None`: B closed).
    pub fn mark_b(&mut self, path: Option<&Path>) {
        let id = path.and_then(|p| self.find(p));
        if self.b != id {
            self.b = id;
            self.version += 1;
        }
    }

    /// The A item is being left at `frame`: remembered for when it is opened again.
    pub fn leave_a(&mut self, frame: i64) {
        let Some(it) = self.a.and_then(|a| self.get_mut(a)) else { return };
        if it.kind.has_position() && it.position != Some(frame) {
            it.position = Some(frame);
            self.dirty = Some(Instant::now());
        }
    }

    /// What the open A session knows once it is listed or open: its frames, and the rate its
    /// frames carry. Corrects a stale or assumed length. `first_file`: the first frame's file.
    pub fn observe_a(&mut self, first: i64, last: i64, count: usize, first_file: &Path, fps: Option<f64>) {
        let Some(it) = self.a.and_then(|a| self.get_mut(a)) else { return };
        let frames = last - first + 1;
        if frames < 1 {
            return;
        }
        let (kind, listed) = match it.kind {
            Kind::Sequence | Kind::Still => (if count <= 1 { Kind::Still } else { Kind::Sequence }, Some((first, last, count))),
            Kind::Movie | Kind::Sound => (it.kind, None),
            Kind::Disc => return,
        };
        let old = it.len;
        let (fps, assumed) = match (fps.filter(|f| f.is_finite() && *f > 0.0), old) {
            (Some(f), _) => (f, false),
            (None, Len::Known { fps, assumed, .. }) => (fps, assumed),
            (None, _) => (ASSUMED_FPS, true),
        };
        let len = Len::Known { frames, fps, assumed };
        if it.kind != kind || it.len != len || (listed.is_some() && it.frames != listed) {
            it.kind = kind;
            it.len = len;
            if listed.is_some() {
                it.frames = listed;
                it.set_first_file(first_file);
            }
            it.note = None;
            self.changed();
        }
    }

    /// A click on item `id`: Ctrl adds or takes it out, Shift selects the range from the last
    /// clicked item (with Ctrl: adds the range), alone it selects only this one.
    pub fn click(&mut self, id: u64, ctrl: bool, shift: bool) {
        self.build_rows();
        let pos = |p: &Self, id: u64| p.index.get(&id).and_then(|i| p.order.iter().position(|o| o == i));
        match (shift, self.anchor.and_then(|a| pos(self, a)), pos(self, id)) {
            (true, Some(from), Some(to)) => {
                if !ctrl {
                    self.selected.clear();
                }
                let (lo, hi) = (from.min(to), from.max(to));
                let ids: Vec<u64> = self.order[lo..=hi].iter().map(|&i| self.items[i].id).collect();
                self.selected.extend(ids);
                return;
            }
            _ if ctrl => {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
            }
            _ => {
                self.selected.clear();
                self.selected.insert(id);
            }
        }
        self.anchor = Some(id);
    }

    /// The selected items, in the order shown.
    pub fn selection(&mut self) -> Vec<Item> {
        self.build_rows();
        self.order.iter().map(|&i| &self.items[i]).filter(|it| self.selected.contains(&it.id)).cloned().collect()
    }

    pub fn select_all(&mut self) {
        self.selected = self.items.iter().map(|it| it.id).collect();
    }

    /// Take the selected items out of the list.
    pub fn remove_selected(&mut self) {
        let ids: Vec<u64> = self.selected.iter().copied().collect();
        if !ids.is_empty() {
            self.remove(&ids);
        }
    }

    /// Count and running time of the selected items.
    pub fn selection_summary(&self) -> Summary {
        let mut s = Summary::default();
        for it in self.items.iter().filter(|it| self.selected.contains(&it.id)) {
            s.add(it);
        }
        s
    }

    /// The item after (`step` 1) or before (-1) the A item, in the order shown.
    pub fn neighbour(&mut self, step: i64) -> Option<Item> {
        self.build_rows();
        if self.order.is_empty() {
            return None;
        }
        let at = self.a.and_then(|a| self.index.get(&a)).and_then(|i| self.order.iter().position(|o| o == i));
        let next = match at {
            Some(p) => p as i64 + step,
            None if step > 0 => 0,
            None => self.order.len() as i64 - 1,
        };
        let i = *self.order.get(usize::try_from(next).ok()?)?;
        Some(self.items[i].clone())
    }

    /// Once per UI pass: what the threads sent, and a save once the list has been quiet.
    pub fn poll(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Loaded(saved) => self.take_loaded(saved),
                Msg::Add(p) => self.add_paths(vec![p]),
                Msg::Found(generation, request, found) if generation == self.generation => self.take_found(request, found),
                Msg::Found(..) => {}
                Msg::Walked(generation, request) => {
                    if let Some(d) = self.dropped.take_if(|d| d.request == request)
                        && d.found == 0
                        && generation == self.generation
                    {
                        self.warning = Some(format!("No movies, sequences or discs in {}", d.label));
                    }
                }
                Msg::Measured(generation, id, m) if generation == self.generation => {
                    if let Some(it) = self.get_mut(id) {
                        // The open session may have corrected it meanwhile: keep what it knows.
                        if it.len == Len::Pending {
                            (it.kind, it.len, it.note) = (m.kind, m.len, m.note);
                            if m.frames.is_some() {
                                it.frames = m.frames;
                            }
                            if let Some(first) = &m.first {
                                it.set_first_file(first);
                            }
                            self.changed();
                        }
                    }
                }
                Msg::Measured(..) => {}
            }
        }
        if let Some(t) = self.dirty
            && self.loaded
        {
            let wait = SAVE_AFTER.saturating_sub(t.elapsed());
            if wait.is_zero() {
                self.dirty = None;
                self.save(false);
            } else {
                self.ctx.request_repaint_after(wait);
            }
        }
    }

    /// The saved list goes first; anything added before it arrived (the file opened at start)
    /// after it.
    fn take_loaded(&mut self, saved: Vec<Item>) {
        let added = std::mem::take(&mut self.items);
        self.index.clear();
        self.keys.clear();
        let (a, b) = (self.a.take(), self.b.take());
        let mut moved = HashMap::new();
        for it in saved.into_iter().chain(added) {
            let old = it.id;
            let new = self.insert(it);
            if old != 0 {
                moved.insert(old, new);
            }
        }
        // Ids of the items added before are kept, unless the saved list had them already.
        self.a = a.and_then(|a| moved.get(&a).copied());
        self.b = b.and_then(|b| moved.get(&b).copied());
        self.scroll_to_a = self.a.is_some();
        self.loaded = true;
        // Loading alone changes nothing on disk.
        self.dirty = None;
    }

    /// Write the list: in the background, or now (at exit).
    pub fn save(&self, now: bool) {
        let (Some(path), true) = (self.file.clone(), self.loaded) else { return };
        let (turn, items) = (crate::state::next_turn(), self.items.clone());
        if now {
            crate::state::write(turn, &path, &to_toml(&items));
        } else {
            std::thread::spawn(move || crate::state::write(turn, &path, &to_toml(&items)));
        }
    }

    /// At exit: write what changed since the last save.
    pub fn flush(&mut self) {
        if self.dirty.take().is_some() {
            self.save(true);
        }
    }

    /// Rebuild the rows, groups and totals if anything changed.
    pub(crate) fn build_rows(&mut self) {
        let key = (self.version, self.view, self.collapsed.len());
        if self.built == Some(key) {
            return;
        }
        self.built = Some(key);
        let mut total = Summary::default();
        let mut groups: Vec<Group> = Vec::new();
        let mut by_folder: HashMap<&Path, usize> = HashMap::new();
        for (i, it) in self.items.iter().enumerate() {
            total.add(it);
            let g = *by_folder.entry(it.folder()).or_insert_with(|| {
                groups.push(Group { folder: it.folder().to_path_buf(), items: Vec::new(), summary: Summary::default() });
                groups.len() - 1
            });
            groups[g].items.push(i);
            groups[g].summary.add(it);
        }
        self.total = total;
        self.rows.clear();
        self.order.clear();
        match self.view {
            View::Flat => {
                self.rows.extend((0..self.items.len()).map(Row::Item));
                self.order.extend(0..self.items.len());
            }
            View::Grouped => {
                for (gi, g) in groups.iter().enumerate() {
                    self.rows.push(Row::Group(gi));
                    self.order.extend(&g.items);
                    if !self.collapsed.contains(&g.folder) {
                        self.rows.extend(g.items.iter().map(|&i| Row::Item(i)));
                    }
                }
            }
        }
        self.groups = groups;
    }

    /// The row of the A item, if it is shown.
    pub(crate) fn a_row(&self) -> Option<usize> {
        let i = *self.index.get(&self.a?)?;
        self.rows.iter().position(|r| *r == Row::Item(i))
    }

    pub(crate) fn toggle_group(&mut self, folder: &Path) {
        if !self.collapsed.remove(folder) {
            self.collapsed.insert(folder.to_path_buf());
        }
    }
}

// --- Walking folders --------------------------------------------------------------------------

/// Turn dropped or picked paths into items, `found` getting them in batches (one per folder).
fn walk(paths: &[PathBuf], cancel: &AtomicBool, progress: &ScanProgress, found: &mut dyn FnMut(Vec<Item>)) {
    let mut loose = Vec::new();
    for p in paths {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // Files with a known type need no I/O; anything else may be a folder.
        if lantern_media::is_image_path(p) {
            loose.push(Item::new(p.clone(), kind_of(p)));
        } else if p.is_dir() {
            if !loose.is_empty() {
                found(std::mem::take(&mut loose));
            }
            walk_folder(p, cancel, progress, found);
        } else if lantern_media::disc::looks_like_disc(p) {
            loose.push(Item::new(p.clone(), Kind::Disc));
        }
    }
    progress.found.fetch_add(loose.len(), Ordering::Relaxed);
    if !loose.is_empty() {
        found(loose);
    }
}

/// Every movie, sequence and disc in `root` and its subfolders, folder by folder in name order.
fn walk_folder(root: &Path, cancel: &AtomicBool, progress: &ScanProgress, found: &mut dyn FnMut(Vec<Item>)) {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let listing = match lantern_seq::list_folder(&dir, lantern_io::is_supported_name, 4096, |_| !cancel.load(Ordering::Relaxed)) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return,
            Err(_) => {
                progress.unreadable.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        progress.folders.fetch_add(1, Ordering::Relaxed);
        let (items, subfolders) = items_in(&dir, &listing);
        progress.found.fetch_add(items.len(), Ordering::Relaxed);
        if !items.is_empty() {
            found(items);
        }
        if depth < MAX_DEPTH {
            stack.extend(subfolders.into_iter().rev().map(|d| (d, depth + 1)));
        }
    }
}

/// The items one folder listing holds, and the subfolders to walk next. A disc folder (DVD,
/// Blu-ray, DCP) is one item, not walked into. Single images are left out: they are rarely
/// what a folder is added for.
fn items_in(dir: &Path, l: &Listing) -> (Vec<Item>, Vec<PathBuf>) {
    let disc_name = |n: &str| {
        let p = Path::new(n);
        lantern_media::disc::looks_like_disc(p) && !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"))
    };
    if l.folders.iter().any(|f| disc_name(&f.name)) || l.others.iter().any(|f| disc_name(&f.name)) {
        return (vec![Item::new(dir.to_path_buf(), Kind::Disc)], Vec::new());
    }
    let mut named: Vec<(String, Item)> = Vec::new();
    for g in l.groups.iter().filter(|g| !g.single && g.count > 1) {
        let mut it = Item::new(dir.join(&g.first_name), Kind::Sequence);
        it.frames = Some((g.first, g.last, g.count));
        named.push((g.first_name.to_lowercase(), it));
    }
    for e in &l.others {
        let p = dir.join(&e.name);
        let kind = if lantern_media::is_movie_path(&p) {
            Kind::Movie
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("iso")) {
            Kind::Disc
        } else {
            continue;
        };
        named.push((e.name.to_lowercase(), Item::new(p, kind)));
    }
    named.sort_by(|a, b| a.0.cmp(&b.0));
    let folders = l.folders.iter().map(|f| dir.join(&f.name)).collect();
    (named.into_iter().map(|(_, it)| it).collect(), folders)
}

// --- Measuring --------------------------------------------------------------------------------

fn measure_loop(jobs: &Jobs, tx: &Sender<Msg>, ctx: &egui::Context) {
    loop {
        let job = {
            let mut q = jobs.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = q.pop_front() {
                    break j;
                }
                q = jobs.ready.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let m = measure(&job);
        if tx.send(Msg::Measured(job.generation, job.id, m)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn measure(job: &Job) -> Measured {
    let failed = |kind, e: String| Measured { kind, frames: job.frames, first: None, len: Len::Unknown, note: Some(e) };
    match job.kind {
        Kind::Disc => Measured { kind: Kind::Disc, frames: None, first: None, len: Len::Unknown, note: None },
        Kind::Movie | Kind::Sound => match lantern_media::probe_length(&job.path) {
            Ok(l) => Measured { kind: job.kind, frames: None, first: None, len: Len::Known { frames: l.frames, fps: l.fps, assumed: false }, note: None },
            Err(e) => failed(job.kind, e),
        },
        Kind::Sequence | Kind::Still => {
            let (pattern, opened) = SeqPattern::from_path(&job.path).map_or((None, 0), |(p, f)| (Some(p), f));
            let (first, last, count) = match (job.frames, &pattern) {
                (Some(f), _) => f,
                (None, None) => (0, 0, 1), // no frame number: a sequence of one
                (None, Some(p)) => match count_frames(p) {
                    // Numbers that count no frames: this file is a picture on its own.
                    Ok((a, b, n)) if lantern_seq::separate_pictures(n, a, b) => (opened, opened, 1),
                    Ok(f) => f,
                    Err(e) => return failed(job.kind, e),
                },
            };
            let first_path = pattern.map_or_else(|| job.path.clone(), |p| p.path_for(first));
            let fps = sequence_fps(&first_path);
            let kind = if count <= 1 { Kind::Still } else { Kind::Sequence };
            let len = Len::Known { frames: last - first + 1, fps: fps.unwrap_or(ASSUMED_FPS), assumed: fps.is_none() };
            Measured { kind, frames: Some((first, last, count)), first: Some(first_path), len, note: None }
        }
    }
}

/// First and last frame and file count of a sequence (one listing of its folder, filtered by the
/// server).
fn count_frames(pattern: &SeqPattern) -> Result<(i64, i64, usize), String> {
    let (mut lo, mut hi, mut n) = (i64::MAX, i64::MIN, 0usize);
    lantern_seq::scan(pattern, 4096, |batch| {
        for &f in batch {
            (lo, hi, n) = (lo.min(f), hi.max(f), n + 1);
        }
        true
    })
    .map_err(|e| format!("cannot list {}: {e}", pattern.dir.display()))?;
    if n == 0 {
        return Err("no frames found".into());
    }
    Ok((lo, hi, n))
}

/// The rate a DPX file's header gives (only its first 2 KB are read); `None` for other formats.
fn sequence_fps(path: &Path) -> Option<f64> {
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dpx")) {
        return None;
    }
    let mut head = Vec::with_capacity(lantern_io::dpx::HEADER_SIZE);
    std::fs::File::open(path).ok()?.take(lantern_io::dpx::HEADER_SIZE as u64).read_to_end(&mut head).ok()?;
    let fps = lantern_io::dpx::probe_header(&head).ok()?.frame_rate?;
    Some(f64::from(fps)).filter(|f| f.is_finite() && *f > 0.0 && *f < 1000.0)
}

// --- The saved list ---------------------------------------------------------------------------

pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Lantern").join("playlist.toml"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SavedFile {
    item: Vec<SavedItem>,
}

#[derive(Deserialize)]
struct SavedItem {
    path: PathBuf,
    kind: String,
    first: Option<i64>,
    last: Option<i64>,
    count: Option<usize>,
    frames: Option<i64>,
    fps: Option<f64>,
    #[serde(default)]
    fps_assumed: bool,
    position: Option<i64>,
}

/// The saved list (empty if there is none or it cannot be read). Ids are 0: given on insert.
fn load(path: &Path) -> Vec<Item> {
    let Some(file) = std::fs::read_to_string(path).ok().and_then(|t| toml::from_str::<SavedFile>(&t).ok()) else { return Vec::new() };
    file.item
        .into_iter()
        .filter_map(|s| {
            let kind = Kind::from_name(&s.kind)?;
            let len = match (s.frames, s.fps) {
                (Some(frames), Some(fps)) if fps > 0.0 => Len::Known { frames, fps, assumed: s.fps_assumed },
                _ if kind == Kind::Disc => Len::Unknown,
                _ => Len::Pending,
            };
            let frames = match (s.first, s.last, s.count) {
                (Some(f), Some(l), Some(c)) => Some((f, l, c)),
                _ => None,
            };
            Some(Item { id: 0, path: s.path, kind, frames, len, position: s.position, note: None })
        })
        .collect()
}

fn to_toml(items: &[Item]) -> String {
    use crate::state::quote;
    let mut s = String::from("# Written by Lantern: the playlist.\n");
    for it in items {
        s += &format!("\n[[item]]\npath = {}\nkind = \"{}\"\n", quote(&it.path.to_string_lossy()), it.kind.name());
        if let Some((first, last, count)) = it.frames {
            s += &format!("first = {first}\nlast = {last}\ncount = {count}\n");
        }
        if let Len::Known { frames, fps, assumed } = it.len
            && fps.is_finite()
        {
            s += &format!("frames = {frames}\nfps = {fps:?}\n");
            if assumed {
                s += "fps_assumed = true\n";
            }
        }
        if let Some(p) = it.position {
            s += &format!("position = {p}\n");
        }
    }
    s
}

/// `1:02:03`, or `2:03` under an hour.
pub fn fmt_duration(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as i64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// The cursor in the window's points, asked of the system: while files are dragged in from
/// Explorer the window gets no pointer moves, so egui's pointer is stale.
pub fn os_cursor(ctx: &egui::Context) -> Option<egui::Pos2> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: writes the cursor position into a local POINT.
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return None;
        }
        let (inner, native) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().native_pixels_per_point));
        let (inner, native) = (inner?, native?);
        let ppp = ctx.pixels_per_point();
        Some(egui::pos2((p.x as f32 - inner.min.x * native) / ppp, (p.y as f32 - inner.min.y * native) / ppp))
    }
    #[cfg(not(windows))]
    {
        ctx.pointer_latest_pos()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> egui::Context {
        egui::Context::default()
    }

    fn wait_for(p: &mut Playlist, done: impl Fn(&Playlist) -> bool) {
        let start = Instant::now();
        while !done(p) {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(10));
            p.poll();
        }
    }

    #[test]
    fn keys_name_a_sequence_by_any_frame() {
        assert_eq!(key_of(Path::new(r"C:\a\reel.0001.dpx")), key_of(Path::new(r"c:\A\REEL.0420.DPX")));
        assert_ne!(key_of(Path::new(r"C:\a\reel.0001.dpx")), key_of(Path::new(r"C:\a\reel2.0001.dpx")));
        // Movies with numbers in their names are separate files, not frames.
        assert_ne!(key_of(Path::new(r"C:\a\clip_01.mov")), key_of(Path::new(r"C:\a\clip_02.mov")));
        assert_eq!(kind_of(Path::new(r"C:\a\VIDEO_TS")), Kind::Disc);
    }

    #[test]
    fn a_sequence_without_padding_is_named_and_opened_by_its_files() {
        let dir = std::env::temp_dir().join(format!("lantern-playlist-unpadded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in 1..=100 {
            std::fs::write(dir.join(format!("frame_{n}.tif")), b"").unwrap();
        }
        let path = dir.join("frame_50.tif");
        let mut it = Item::new(path.clone(), Kind::Sequence);
        let m = measure(&Job { generation: 0, id: 0, path, kind: Kind::Sequence, frames: None });
        assert_eq!(m.frames, Some((1, 100, 100)));
        it.frames = m.frames;
        it.set_first_file(&m.first.unwrap());
        assert_eq!(it.name(), "frame_[1-100].tif");
        assert_eq!(it.first_path(), dir.join("frame_1.tif"));
        it.position = Some(100);
        assert_eq!(it.open_path(), dir.join("frame_100.tif"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(0.4), "0:00");
        assert_eq!(fmt_duration(125.0), "2:05");
        assert_eq!(fmt_duration(3723.0), "1:02:03");
    }

    #[test]
    fn walks_folders_and_measures_in_the_background() {
        let dir = std::env::temp_dir().join(format!("lantern-playlist-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let reel = dir.join("Reel 1");
        std::fs::create_dir_all(&reel).unwrap();
        std::fs::create_dir_all(dir.join("Disc").join("VIDEO_TS")).unwrap();
        std::fs::create_dir_all(dir.join("Disc").join("Extras")).unwrap();
        std::fs::write(dir.join("Disc").join("Extras").join("menu.mov"), b"").unwrap();
        use lantern_core::pixel::{ChannelLayout, Packing};
        let stride = lantern_core::PixelLayout::natural_stride(4, ChannelLayout::Rgb, 10, Packing::FilledA);
        let layout = lantern_core::PixelLayout::interleaved(4, 2, ChannelLayout::Rgb, 10, Packing::FilledA, true, stride);
        for f in 1..=50 {
            let opts = lantern_io::dpx::WriteOptions { layout, timecode: None, frame_rate: Some(25.0), keycode: None, creator: "" };
            std::fs::write(reel.join(format!("scan.{f:04}.dpx")), lantern_io::dpx::write(&opts, |_, _, _| 0)).unwrap();
        }
        std::fs::write(reel.join("poster.tif"), b"").unwrap();
        std::fs::write(dir.join("notes.txt"), b"").unwrap();

        let mut p = Playlist::start(None, &ctx());
        p.add_paths(vec![dir.clone()]);
        wait_for(&mut p, |p| !p.scanning() && p.items().iter().all(|it| it.len != Len::Pending) && p.items().len() == 2);
        let names: Vec<(Kind, String)> = p.items().iter().map(|it| (it.kind, it.name())).collect();
        assert_eq!(names, [(Kind::Disc, "Disc".to_string()), (Kind::Sequence, "scan.[0001-0050].dpx".to_string())]);
        let seq = p.items()[1].clone();
        assert_eq!(seq.len, Len::Known { frames: 50, fps: 25.0, assumed: false });
        p.build_rows();
        assert_eq!(p.total.items, 2);
        assert!((p.total.seconds - 2.0).abs() < 1e-9);
        assert_eq!(p.total.unknown, 1);
        // The same folder again adds nothing.
        p.add_paths(vec![dir.clone()]);
        wait_for(&mut p, |p| !p.scanning());
        p.poll();
        assert_eq!(p.items().len(), 2);

        // A frame opened from outside is the same item, and the A item.
        p.add_opened(&reel.join("scan.0020.dpx"));
        assert_eq!(p.items().len(), 2);
        assert_eq!(p.a, Some(seq.id));
        p.leave_a(33);
        assert_eq!(p.get(seq.id).unwrap().open_path(), reel.join("scan.0033.dpx"));
        assert_eq!(p.get(seq.id).unwrap().first_path(), reel.join("scan.0001.dpx"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opened_frame_is_counted_and_saved_list_round_trips() {
        let dir = std::env::temp_dir().join(format!("lantern-playlist-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in [10, 11, 12, 14] {
            std::fs::write(dir.join(format!("a_{f:05}.tif")), b"").unwrap();
        }
        let file = dir.join("playlist.toml");
        let mut p = Playlist::start(Some(file.clone()), &ctx());
        wait_for(&mut p, |p| !p.is_loading());
        p.add_opened(&dir.join("a_00012.tif"));
        wait_for(&mut p, |p| p.items()[0].len != Len::Pending);
        let it = p.items()[0].clone();
        assert_eq!(it.frames, Some((10, 14, 4)));
        assert_eq!(it.len, Len::Known { frames: 5, fps: ASSUMED_FPS, assumed: true });
        assert_eq!(it.name(), "a_[00010-00014].tif");
        p.leave_a(12);
        p.add_opened(Path::new(r#"\\server\share\it's "odd" ä\take.mov"#));
        p.save(true);

        let mut q = Playlist::start(Some(file), &ctx());
        wait_for(&mut q, |q| !q.is_loading());
        assert_eq!(q.items().len(), 2);
        let back = &q.items()[0];
        assert_eq!((back.kind, back.frames, back.len, back.position), (it.kind, it.frames, it.len, Some(12)));
        assert_eq!(q.items()[1].path, Path::new(r#"\\server\share\it's "odd" ä\take.mov"#));
        assert_eq!(q.items()[1].kind, Kind::Movie);
        q.remove(&[back.id]);
        assert_eq!(q.items().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grouped_rows_and_neighbours() {
        let mut p = Playlist::start(None, &ctx());
        let mut add = |path: &str| {
            let mut it = Item::new(PathBuf::from(path), Kind::Disc);
            it.len = Len::Known { frames: 240, fps: 24.0, assumed: false };
            p.insert(it)
        };
        let (a1, b1, a2) = (add(r"C:\a\one"), add(r"C:\b\two"), add(r"C:\a\three"));
        p.build_rows();
        assert_eq!(p.rows, [Row::Group(0), Row::Item(0), Row::Item(2), Row::Group(1), Row::Item(1)]);
        assert_eq!(p.groups[0].summary.seconds, 20.0);
        p.a = Some(a1);
        assert_eq!(p.neighbour(1).map(|i| i.id), Some(a2));
        p.a = Some(a2);
        assert_eq!(p.neighbour(1).map(|i| i.id), Some(b1));
        assert_eq!(p.neighbour(-1).map(|i| i.id), Some(a1));
        p.toggle_group(Path::new(r"C:\a"));
        p.build_rows();
        assert_eq!(p.rows, [Row::Group(0), Row::Group(1), Row::Item(1)]);
        p.view = View::Flat;
        p.build_rows();
        assert_eq!(p.rows, [Row::Item(0), Row::Item(1), Row::Item(2)]);
        p.a = Some(b1);
        assert_eq!(p.neighbour(1).map(|i| i.id), Some(a2));
    }

    #[test]
    fn selection_like_a_file_list() {
        let mut p = Playlist::start(None, &ctx());
        let mut add = |path: &str| {
            let mut it = Item::new(PathBuf::from(path), Kind::Disc);
            it.len = Len::Known { frames: 240, fps: 24.0, assumed: false };
            p.insert(it)
        };
        // Shown grouped: a\one, a\three, b\two, b\four.
        let (one, two, three, four) = (add(r"C:\a\one"), add(r"C:\b\two"), add(r"C:\a\three"), add(r"C:\b\four"));
        let ids = |p: &mut Playlist| p.selection().iter().map(|i| i.id).collect::<Vec<_>>();
        p.click(three, false, false);
        assert_eq!(ids(&mut p), [three]);
        p.click(two, false, true);
        assert_eq!(ids(&mut p), [three, two], "Shift: the range in the order shown");
        p.click(one, true, false);
        assert_eq!(ids(&mut p), [one, three, two], "Ctrl adds");
        p.click(three, true, false);
        assert_eq!(ids(&mut p), [one, two], "Ctrl takes out");
        p.click(four, true, true);
        assert_eq!(ids(&mut p), [one, three, two, four], "Ctrl+Shift adds the range from the last click");
        assert_eq!(p.selection_summary().seconds, 40.0);
        p.click(two, false, false);
        p.remove_selected();
        assert_eq!(p.items().len(), 3);
        assert!(p.selected.is_empty());
    }

    #[test]
    fn a_drop_opens_its_longest_sequence_and_shows_the_panel_for_several() {
        let mut p = Playlist::start(None, &ctx());
        let seq = |name: &str, count: usize| {
            let mut it = Item::new(PathBuf::from(format!(r"C:\scans\{name}\{name}.0001.dpx")), Kind::Sequence);
            it.frames = Some((1, count as i64, count));
            it
        };
        p.dropped = Some(Dropped { request: 7, label: "scans".into(), found: 0, open_first: true });
        p.take_found(7, vec![Item::new(PathBuf::from(r"C:\scans\a.mov"), Kind::Movie), seq("short", 10), seq("long", 900)]);
        assert_eq!(p.take_open().and_then(|i| i.frames), Some((1, 900, 900)), "the longest sequence, not the first find");
        assert!(p.show);
        // Further finds of the same drop open nothing.
        p.take_found(7, vec![seq("more", 2000)]);
        assert!(p.take_open().is_none());
        // One find alone opens it but leaves the panel as it was.
        let mut q = Playlist::start(None, &ctx());
        q.dropped = Some(Dropped { request: 1, label: "x".into(), found: 0, open_first: true });
        q.take_found(1, vec![seq("only", 5)]);
        assert!(q.take_open().is_some());
        assert!(!q.show);
        // Something else opened meanwhile: the drop only adds.
        q.dropped = Some(Dropped { request: 2, label: "y".into(), found: 0, open_first: true });
        q.cancel_drop_open();
        q.take_found(2, vec![seq("late", 5)]);
        assert!(q.take_open().is_none());
    }
}
