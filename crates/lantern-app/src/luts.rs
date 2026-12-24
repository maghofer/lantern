//! The LUT the viewer applies: chosen by hand from the LUT folder (or any file), toggled with a key.
//!
//! Listing the folder and parsing a LUT both run on background threads (the folder may be on a
//! share, and a 65³ `.cube` takes ~20 ms to parse). Until a new LUT is ready the old one stays on
//! screen. The LUTs chosen lately are remembered in `state.toml` and offered in the menu; none is
//! loaded at start. A recent LUT whose file is gone drops out of the list.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use lantern_lut::Lut;

use crate::state::State;

/// Folder depth searched for LUTs (the folder itself is depth 0).
const MAX_DEPTH: usize = 3;
/// More files than this are not listed (the menu would be useless anyway).
const MAX_FILES: usize = 2000;
/// LUTs kept in the Recent list.
const MAX_RECENT: usize = 8;

pub struct Loaded {
    /// Changes whenever a different LUT is loaded (the viewer re-uploads on change).
    pub id: u64,
    pub path: PathBuf,
    pub lut: Arc<Lut>,
}

pub enum Listing {
    /// No `[lut] folder` in the settings.
    NoFolder,
    Busy,
    Ready(Vec<PathBuf>),
    Failed(String),
}

enum Msg {
    Listed(Result<Vec<PathBuf>, String>),
    Loaded { req: u64, path: PathBuf, result: Result<Lut, String>, ms: f64 },
    Picked(PathBuf),
    /// Recent LUTs whose files are gone.
    RecentGone(Vec<PathBuf>),
}

pub struct Luts {
    folder: Option<PathBuf>,
    pub listing: Listing,
    pub current: Option<Loaded>,
    /// Apply the current LUT. Set when a LUT is chosen; toggled by the user.
    pub enabled: bool,
    /// The LUT being loaded, with its request number (only the newest request is used).
    pending: Option<(u64, PathBuf)>,
    next_req: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    repaint: Arc<OnceLock<egui::Context>>,
    state_path: Option<PathBuf>,
    saved: State,
    /// Start as last left (`[startup] restore = "last"`): the saved view is used.
    restore: bool,
}

impl Luts {
    /// Start listing `folder` and checking the recent LUTs (before the window exists, so it
    /// overlaps with GPU start-up). No LUT is loaded: one is applied only when chosen.
    pub fn start(folder: Option<PathBuf>, state_path: Option<PathBuf>, restore: bool) -> Luts {
        let saved = state_path.as_deref().map(State::load).unwrap_or_default();
        let (tx, rx) = channel();
        let mut luts = Luts {
            folder,
            listing: Listing::NoFolder,
            current: None,
            enabled: false,
            pending: None,
            next_req: 1,
            tx,
            rx,
            repaint: Arc::default(),
            state_path,
            saved: saved.clone(),
            restore,
        };
        luts.refresh_list();
        luts
    }

    /// Repaint the window when background work finishes.
    pub fn set_repaint(&self, ctx: egui::Context) {
        let _ = self.repaint.set(ctx);
    }

    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// List the folder again (unless a listing is already running) and check the recent LUTs
    /// still exist: when the menu opens.
    pub fn refresh_list(&mut self) {
        self.check_recent();
        let Some(folder) = self.folder.clone() else { return };
        if matches!(self.listing, Listing::Busy) {
            return;
        }
        // Keep showing the old list while the new one comes in.
        if !matches!(self.listing, Listing::Ready(_)) {
            self.listing = Listing::Busy;
        }
        let (tx, repaint) = (self.tx.clone(), self.repaint.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Listed(list_folder(&folder)));
            if let Some(c) = repaint.get() {
                c.request_repaint();
            }
        });
    }

    /// Drop recent LUTs whose files are gone, found on a background thread (a share may be slow).
    fn check_recent(&self) {
        let recent = self.saved.recent_luts.clone();
        if recent.is_empty() {
            return;
        }
        let (tx, repaint) = (self.tx.clone(), self.repaint.clone());
        std::thread::spawn(move || {
            let gone: Vec<PathBuf> = recent.into_iter().filter(|p| !p.is_file()).collect();
            if !gone.is_empty() {
                let _ = tx.send(Msg::RecentGone(gone));
                if let Some(c) = repaint.get() {
                    c.request_repaint();
                }
            }
        });
    }

    /// The LUTs chosen lately, newest first.
    pub fn recent(&self) -> &[PathBuf] {
        &self.saved.recent_luts
    }

    /// Choose a LUT: load it in the background and turn the LUT on.
    pub fn choose(&mut self, path: PathBuf) {
        self.enabled = true;
        let mut recent = self.saved.recent_luts.clone();
        recent.retain(|p| *p != path);
        recent.insert(0, path.clone());
        recent.truncate(MAX_RECENT);
        self.set_recent(recent);
        if self.current.as_ref().is_some_and(|c| c.path == path) {
            self.pending = None;
        } else {
            self.load(path);
        }
    }

    /// Drop LUTs from the recent list.
    fn forget(&mut self, gone: &[PathBuf]) {
        let recent = self.saved.recent_luts.iter().filter(|p| !gone.contains(p)).cloned().collect();
        self.set_recent(recent);
    }

    fn set_recent(&mut self, recent_luts: Vec<PathBuf>) {
        if recent_luts == self.saved.recent_luts {
            return;
        }
        self.saved.recent_luts = recent_luts;
        if let Some(path) = &self.state_path {
            self.saved.save_in_background(path.clone());
        }
    }

    fn load(&mut self, path: PathBuf) {
        let req = self.next_req;
        self.next_req += 1;
        self.pending = Some((req, path.clone()));
        let (tx, repaint) = (self.tx.clone(), self.repaint.clone());
        std::thread::spawn(move || {
            let t = Instant::now();
            let result = Lut::load(&path).map_err(|e| e.to_string());
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            let _ = tx.send(Msg::Loaded { req, path, result, ms });
            if let Some(c) = repaint.get() {
                c.request_repaint();
            }
        });
    }

    /// Ask the file dialog for a LUT; the pick arrives through [`Luts::poll`].
    pub fn open_dialog(&self, picker: &crate::open_browser::Picker) {
        let (tx, repaint) = (self.tx.clone(), self.repaint.clone());
        picker.request(crate::open_browser::Request {
            title: "Open a LUT".into(),
            mode: crate::open_browser::Mode::Files { label: "LUTs", exts: &["cube", "3dl"] },
            key: "lut",
            start: None,
            fallback: self.folder.clone(),
            on_pick: Box::new(move |p| {
                let _ = tx.send(Msg::Picked(p));
                if let Some(c) = repaint.get() {
                    c.request_repaint();
                }
            }),
        });
    }

    /// Turn the LUT on or off. Returns a message if there is nothing to turn on.
    pub fn toggle(&mut self) -> Option<String> {
        if self.current.is_none() && self.pending.is_none() {
            return Some("No LUT chosen yet: pick one in the LUT menu".into());
        }
        self.enabled = !self.enabled;
        None
    }

    /// No LUT, also not the one being loaded (its name stays, for the key to bring it back).
    pub fn off(&mut self) {
        self.enabled = false;
    }

    /// Choose the next (`step` 1) or previous (`step` -1) LUT in the folder, wrapping around.
    pub fn cycle(&mut self, step: i64) -> Option<String> {
        let list = match &self.listing {
            Listing::Ready(l) if !l.is_empty() => l,
            Listing::Ready(_) => return Some("The LUT folder has no .cube or .3dl files".into()),
            Listing::Busy => return Some("Still listing the LUT folder".into()),
            Listing::NoFolder => return Some("No LUT folder: set [lut] folder in settings.toml".into()),
            Listing::Failed(e) => return Some(e.clone()),
        };
        let at = self.pending.as_ref().map(|p| &p.1).or(self.current.as_ref().map(|c| &c.path));
        let i = cycle_index(list.len(), at.and_then(|p| list.iter().position(|x| x == p)), step);
        let path = list[i].clone();
        self.choose(path);
        None
    }

    /// Take in finished background work. Returns messages for the top bar.
    pub fn poll(&mut self) -> Vec<String> {
        let mut msgs = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Listed(Ok(l)) => self.listing = Listing::Ready(l),
                Msg::Listed(Err(e)) => self.listing = Listing::Failed(e),
                Msg::Picked(p) => self.choose(p),
                Msg::RecentGone(gone) => self.forget(&gone),
                Msg::Loaded { req, path, result, ms } => {
                    if self.pending.as_ref().is_none_or(|(r, _)| *r != req) {
                        continue; // superseded by a newer choice
                    }
                    self.pending = None;
                    match result {
                        Ok(lut) => {
                            crate::trace_msg(&format!("LUT {} loaded in {ms:.1} ms", path.display()));
                            self.current = Some(Loaded { id: req, path, lut: Arc::new(lut) });
                        }
                        Err(e) => {
                            msgs.push(format!("LUT {}: {e}", file_name(&path)));
                            self.forget(&[path]);
                        }
                    }
                }
            }
        }
        msgs
    }

    /// The LUT for the viewer, if one is loaded and on.
    pub fn active(&self) -> Option<(u64, Arc<Lut>)> {
        self.current.as_ref().filter(|_| self.enabled).map(|c| (c.id, c.lut.clone()))
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Name of the current LUT (file name without extension).
    pub fn name(&self) -> Option<String> {
        self.current.as_ref().map(|c| file_stem(&c.path))
    }

    /// The path a LUT is shown under in the menu: relative to the folder.
    pub fn menu_name(&self, path: &Path) -> String {
        let rel = self.folder.as_deref().and_then(|f| path.strip_prefix(f).ok()).unwrap_or(path);
        rel.with_extension("").to_string_lossy().into_owned()
    }

    pub fn is_current(&self, path: &Path) -> bool {
        self.current.as_ref().is_some_and(|c| c.path == path)
    }

    /// The view transform remembered from the last run (`state.toml` is written here, with the LUT).
    pub fn saved_view(&self) -> Option<lantern_render::ViewTransform> {
        self.saved.view.as_deref().filter(|_| self.restore).and_then(lantern_render::ViewTransform::from_name)
    }

    /// The layout last left (whatever `[startup]` says; `layout::initial` decides).
    pub fn saved_layout(&self) -> Option<&crate::state::Layout> {
        self.saved.layout.as_ref()
    }

    /// Remember the layout for the next run: in the background, or at once (`now`: at exit,
    /// when a background write might not finish).
    pub fn remember_layout(&mut self, layout: crate::state::Layout, now: bool) {
        let Some(path) = &self.state_path else { return };
        let state = State { layout: Some(layout), ..self.saved.clone() };
        if state != self.saved {
            if now {
                state.save(path);
            } else {
                state.save_in_background(path.clone());
            }
            self.saved = state;
        }
    }

    /// Remember the view transform for the next run.
    pub fn remember_view(&mut self, view: lantern_render::ViewTransform) {
        let Some(path) = &self.state_path else { return };
        let state = State { view: Some(view.name().to_string()), ..self.saved.clone() };
        if state != self.saved {
            state.save_in_background(path.clone());
            self.saved = state;
        }
    }

    /// The file dialog's pins and folders from the last run (kept whatever `[startup]` says:
    /// they are the user's own choices, not a look to restore).
    pub fn saved_browser(&self) -> crate::open_browser::Memory {
        let b = &self.saved.browser;
        crate::open_browser::Memory { pinned: b.pinned.clone(), folders: b.folders.clone() }
    }

    /// Remember the file dialog's pins and folders.
    pub fn remember_browser(&mut self, m: crate::open_browser::Memory) {
        let Some(path) = &self.state_path else { return };
        let state = State { browser: crate::state::BrowserState { pinned: m.pinned, folders: m.folders }, ..self.saved.clone() };
        if state != self.saved {
            state.save_in_background(path.clone());
            self.saved = state;
        }
    }

    /// The audio volume remembered from the last run (0..=1).
    pub fn saved_volume(&self) -> Option<f32> {
        self.saved.volume.map(|v| v.min(100) as f32 / 100.0)
    }

    /// Remember the audio volume (0..=1) for the next run.
    pub fn remember_volume(&mut self, volume: f32) {
        let Some(path) = &self.state_path else { return };
        let state = State { volume: Some((volume.clamp(0.0, 1.0) * 100.0).round() as u8), ..self.saved.clone() };
        if state != self.saved {
            state.save_in_background(path.clone());
            self.saved = state;
        }
    }
}

/// Index after `at` (or the first / last entry when nothing is current), wrapping.
fn cycle_index(len: usize, at: Option<usize>, step: i64) -> usize {
    match at {
        Some(i) => (i as i64 + step).rem_euclid(len as i64) as usize,
        None if step >= 0 => 0,
        None => len - 1,
    }
}

/// `.cube` and `.3dl` files under `folder` (a few levels deep), sorted by path, case-insensitively.
pub fn list_folder(folder: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut dirs = vec![(folder.to_path_buf(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if depth == 0 => return Err(format!("LUT folder {}: {e}", folder.display())),
            Err(_) => continue,
        };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                if depth < MAX_DEPTH {
                    dirs.push((path, depth + 1));
                }
            } else if is_lut(&path) {
                out.push(path);
                if out.len() >= MAX_FILES {
                    break;
                }
            }
        }
    }
    out.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    Ok(out)
}

fn is_lut(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| Lut::EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn file_stem(path: &Path) -> String {
    path.file_stem().map_or_else(|| path.display().to_string(), |s| s.to_string_lossy().into_owned())
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |s| s.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const IDENTITY: &str = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lantern-luts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Poll until `done` or a timeout (background threads do the work).
    fn wait(luts: &mut Luts, done: impl Fn(&Luts) -> bool) -> Vec<String> {
        let t = Instant::now();
        let mut msgs = Vec::new();
        while !done(luts) {
            assert!(t.elapsed() < Duration::from_secs(5), "timed out");
            std::thread::sleep(Duration::from_millis(2));
            msgs.extend(luts.poll());
        }
        msgs
    }

    #[test]
    fn cycle_wraps() {
        assert_eq!(cycle_index(3, Some(2), 1), 0);
        assert_eq!(cycle_index(3, Some(0), -1), 2);
        assert_eq!(cycle_index(3, Some(1), 1), 2);
        assert_eq!(cycle_index(3, None, 1), 0);
        assert_eq!(cycle_index(3, None, -1), 2);
    }

    #[test]
    fn lists_luts_sorted_and_nested() {
        let d = temp_dir("list");
        std::fs::create_dir_all(d.join("Film")).unwrap();
        for f in ["b.cube", "A.3DL", "notes.txt", "Film/print.cube"] {
            std::fs::write(d.join(f), "").unwrap();
        }
        let l = list_folder(&d).unwrap();
        let names: Vec<String> = l.iter().map(|p| p.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(names, ["A.3DL", "b.cube", "Film/print.cube"]);
        assert!(list_folder(&d.join("nope")).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn choose_cycle_toggle_and_remember() {
        let d = temp_dir("flow");
        for f in ["a.cube", "b.cube"] {
            std::fs::write(d.join(f), IDENTITY).unwrap();
        }
        std::fs::write(d.join("broken.cube"), "LUT_3D_SIZE 2\n0 0\n").unwrap();
        let state = d.join("state").join("state.toml");

        let mut luts = Luts::start(Some(d.clone()), Some(state.clone()), true);
        assert!(luts.toggle().is_some(), "nothing to toggle yet");
        wait(&mut luts, |l| matches!(l.listing, Listing::Ready(_)));

        // Next from nothing: the first file (sorted: a, b, broken).
        assert!(luts.cycle(1).is_none());
        wait(&mut luts, |l| !l.is_loading());
        assert_eq!(luts.name().as_deref(), Some("a"));
        assert!(luts.active().is_some());
        let first_id = luts.active().unwrap().0;

        assert!(luts.cycle(-1).is_none()); // wraps to "broken"
        let msgs = wait(&mut luts, |l| !l.is_loading());
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert!(msgs[0].contains("broken.cube") && msgs[0].contains("line 2"), "{msgs:?}");
        assert_eq!(luts.name().as_deref(), Some("a"), "the old LUT stays after a failure");
        assert_eq!(luts.active().unwrap().0, first_id);

        assert!(luts.toggle().is_none());
        assert!(luts.active().is_none());

        // Remembered as recent ("broken" failed, so it is not), but not loaded at a new start.
        assert_eq!(luts.recent(), [d.join("a.cube")]);
        let t = Instant::now();
        while State::load(&state).recent_luts != [d.join("a.cube")] {
            assert!(t.elapsed() < Duration::from_secs(5), "state not written: {:?}", State::load(&state));
            std::thread::sleep(Duration::from_millis(5));
        }
        // That may have been the first of three saves (a; broken, a; a). Saving now drops any still
        // on their way, so the file stays as it is.
        luts.saved.save(&state);
        let mut again = Luts::start(Some(d.clone()), Some(state.clone()), true);
        assert!(again.name().is_none() && !again.is_loading() && again.active().is_none());
        assert_eq!(again.recent(), [d.join("a.cube")]);
        again.choose(d.join("b.cube"));
        wait(&mut again, |l| !l.is_loading());
        assert_eq!(again.recent(), [d.join("b.cube"), d.join("a.cube")]);

        // Choosing the current LUT again only turns it on (no reload).
        let id = again.current.as_ref().unwrap().id;
        assert!(again.toggle().is_none() && again.active().is_none());
        again.choose(d.join("b.cube"));
        assert!(!again.is_loading());
        assert_eq!(again.active().unwrap().0, id);

        // A recent LUT whose file is gone drops out when the list is checked.
        std::fs::remove_file(d.join("a.cube")).unwrap();
        again.refresh_list();
        wait(&mut again, |l| l.recent() == [d.join("b.cube")]);
        std::thread::sleep(Duration::from_millis(100)); // let the state writer finish
        std::fs::remove_dir_all(&d).unwrap();
    }
}
