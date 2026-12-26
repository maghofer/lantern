//! The check for a newer Lantern.
//!
//! It looks in one of two places ([`Source`]): at the releases on GitHub, or, when a release folder
//! is set (`update.folder`, or built in with `scripts\build-installer.ps1 -UpdateDir`), only there.
//!
//! GitHub is asked once, [`FIRST_CHECK`] after the window is up. "Update now" downloads the installer
//! of that release, checks it against the size and SHA-256 GitHub lists for it and against its
//! signature (`lantern-signature`), and installs it (see `install.rs`). Nothing is downloaded before
//! that click. If the release has no signature, or this Lantern was not installed (built from source,
//! copied), there is a button for the download page instead.
//!
//! A release folder is for updates inside one's own network. It holds the MSIs and `latest.toml`:
//!
//! ```toml
//! version = "0.2.0"
//! msi = "Lantern-0.2.0.msi"
//! notes = """What changed."""
//! ```
//!
//! It is read again every [`RECHECK`]. Its installers are not checked for a signature: whoever can
//! write there is trusted.
//!
//! Every check runs on a thread of its own and nothing waits for it. The one at the start is silent
//! when it fails (`update.check = false` turns it off); "Check now" in the settings works either way
//! and says what came of it. A newer version shows in a small popup under the Open button (dismissed,
//! it comes back with the next check that finds it) and as a quiet note in the bottom bar.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use egui::{Color32, RichText, Sense, Ui};
use serde::Deserialize;

use crate::install::{Download, Progress};

/// After the window is up, so that the check does not compete with the start and the first reads.
const FIRST_CHECK: Duration = Duration::from_secs(5);
/// The release folder again, for windows left open all day.
const RECHECK: Duration = Duration::from_secs(4 * 3600);

/// Where the public releases are.
pub const REPOSITORY: &str = "maghofer/lantern";

const GREEN: Color32 = Color32::from_rgb(110, 200, 120);

/// The running version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The release folder this build checks unless the settings say otherwise (set by
/// `scripts\build-installer.ps1`; empty in development builds, so they never check).
pub const DEFAULT_FOLDER: &str = match option_env!("LANTERN_UPDATE_DIR") {
    Some(d) => d,
    None => "",
};

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    msi: String,
    #[serde(default)]
    notes: String,
}

/// A newer release.
#[derive(Clone, Debug, PartialEq)]
pub struct Available {
    pub version: String,
    pub get: Get,
    pub notes: String,
}

/// How to get it.
#[derive(Clone, Debug, PartialEq)]
pub enum Get {
    /// An installer in the release folder: Lantern runs it.
    Msi(PathBuf),
    /// The installer of a release on GitHub, and the page of that release: Lantern downloads it and runs it.
    Download(Download, String),
    /// Only the page to download it from, for the browser.
    Page(String),
}

impl Get {
    /// The release's page on GitHub.
    fn page(&self) -> Option<&str> {
        match self {
            Get::Msi(_) => None,
            Get::Download(_, page) | Get::Page(page) => Some(page),
        }
    }

    /// Whether Lantern can install it itself.
    fn installs(&self) -> bool {
        !matches!(self, Get::Page(_))
    }
}

/// Where to look.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    GitHub,
    Folder(PathBuf),
}

impl Source {
    /// The folder set, else the one built in, else GitHub.
    pub fn new(folder: &str) -> Source {
        match [folder.trim(), DEFAULT_FOLDER].into_iter().find(|f| !f.is_empty()) {
            Some(f) => Source::Folder(f.into()),
            None => Source::GitHub,
        }
    }

    /// Look now (blocks): what is newer than this version, if anything.
    fn look(&self) -> Result<Option<Available>, String> {
        match self {
            Source::GitHub => {
                let body = crate::http::get("api.github.com", &format!("/repos/{REPOSITORY}/releases?per_page=20"), 4 << 20, &mut |_| true)?;
                let r = newest_release(&body, REPOSITORY)?;
                Ok(newer(VERSION, &r.version).then(|| {
                    let page = format!("https://github.com/{REPOSITORY}/releases/tag/v{}", r.version);
                    let get = match r.installer {
                        Some(d) if lantern_signature::Key::of_releases().is_some() && crate::install::installed_here() => Get::Download(d, page),
                        _ => Get::Page(page),
                    };
                    Available { version: r.version, get, notes: String::new() }
                }))
            }
            Source::Folder(dir) => {
                let file = dir.join("latest.toml");
                let text = std::fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
                Ok(offer(dir, &text, VERSION))
            }
        }
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

/// A file of a release.
#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    /// GitHub computes it when the file is uploaded.
    digest: Option<String>,
}

/// The newest release of Lantern.
#[derive(Debug, PartialEq)]
pub struct Newest {
    pub version: String,
    /// Its installer, if it is there with a checksum and a signature.
    pub installer: Option<Download>,
}

/// More than any installer of Lantern will have; the download is held in memory until it is checked.
const MAX_INSTALLER: u64 = 500 << 20;

/// The newest version among the releases GitHub lists (JSON). Only tags `v1.2.3` are Lantern: the
/// FFmpeg it is built with has releases there too.
pub fn newest_release(json: &[u8], repository: &str) -> Result<Newest, String> {
    let all: Vec<Release> = serde_json::from_slice(json).map_err(|_| format!("could not read the list of releases of {repository}"))?;
    all.iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter_map(|r| Some((parse_version(r.tag_name.strip_prefix('v')?)?, r)))
        .max_by_key(|(v, _)| *v)
        .map(|((a, b, c), r)| {
            let version = format!("{a}.{b}.{c}");
            let file = format!("Lantern-{version}.msi");
            let signed = r.assets.iter().any(|f| f.name == format!("{file}{}", lantern_signature::SUFFIX));
            let installer = r.assets.iter().filter(|_| signed).find(|f| f.name == file && (1..=MAX_INSTALLER).contains(&f.size)).and_then(|f| {
                Some(Download {
                    host: "github.com".into(),
                    // Built here, not taken from the answer.
                    path: format!("/{repository}/releases/download/{}/{file}", r.tag_name),
                    file,
                    size: f.size,
                    sha256: crate::install::parse_digest(f.digest.as_deref()?)?,
                })
            });
            Newest { version, installer }
        })
        .ok_or_else(|| "there is no release on GitHub yet".into())
}

/// `major.minor.patch`; anything else is not a version.
fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// Whether `latest` is a newer version than `current`.
pub fn newer(current: &str, latest: &str) -> bool {
    matches!((parse_version(current), parse_version(latest)), (Some(c), Some(l)) if l > c)
}

/// The update `latest.toml` (its text) offers to a build of `current`, if any.
fn offer(folder: &Path, text: &str, current: &str) -> Option<Available> {
    let m: Manifest = toml::from_str(text).ok()?;
    // Only a plain file name in the release folder.
    if m.msi.is_empty() || m.msi.contains(['\\', '/', ':']) || !newer(current, &m.version) {
        return None;
    }
    Some(Available { version: m.version.trim().to_string(), get: Get::Msi(folder.join(&m.msi)), notes: m.notes.trim().to_string() })
}

enum Install {
    Idle,
    /// The installer is on its way to this PC.
    Getting(Arc<Progress>),
    /// The helper is running; the window closes.
    Started,
}

/// The update found and the number of the check that found it (each check counts, so a
/// dismissed popup comes back with the next one).
/// The last part: asked for in the settings window.
type Found = Option<(Available, u64, bool)>;

/// What the checks have found so far, shared by their threads, the popup and the settings window.
#[derive(Default)]
struct Checks {
    running: bool,
    /// How many have ended.
    count: u64,
    found: Found,
    /// Why the last one failed.
    error: Option<String>,
    /// "Update now" was clicked in the settings window.
    install: bool,
}

/// Starts checks and shows how the last one went.
#[derive(Clone)]
pub struct Checker {
    source: Arc<Source>,
    checks: Arc<Mutex<Checks>>,
    ctx: egui::Context,
}

impl Checker {
    fn lock(&self) -> MutexGuard<'_, Checks> {
        // Held for a moment only, never while looking.
        self.checks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One check, on this thread. Does nothing while another one runs.
    fn run(&self, by_hand: bool) {
        if std::mem::replace(&mut self.lock().running, true) {
            return;
        }
        let r = self.source.look();
        crate::trace_msg(&format!("update check: {r:?}"));
        self.lock().ended(r, by_hand);
        self.ctx.request_repaint();
    }

    fn check_now(&self) {
        let c = self.clone();
        let _ = std::thread::Builder::new().name("update-check-now".into()).spawn(move || c.run(true));
    }

    /// The row in the settings: "Check now", and what came of the last check.
    pub fn settings_row(&self, ui: &mut Ui) {
        let (running, count, found, error) = {
            let c = self.lock();
            (c.running, c.count, c.found.clone(), c.error.clone())
        };
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!running, egui::Button::new("Check now")).clicked() {
                self.check_now();
            }
            if running {
                ui.spinner();
                ui.label("Looking for a newer version…");
            } else if let Some(e) = error {
                ui.colored_label(crate::theme::ERROR_TEXT, format!("Could not check: {e}."));
            } else if let Some((a, ..)) = found {
                ui.colored_label(GREEN, format!("Lantern {} is available (this is {VERSION}).", a.version));
                if a.get.installs() && ui.button("Update now").on_hover_text(UPDATE_HINT).clicked() {
                    self.lock().install = true;
                }
                download_page(ui, &a.get);
            } else if count > 0 {
                ui.label(format!("Lantern {VERSION} is the newest version."));
            }
        });
    }
}

const UPDATE_HINT: &str = "Lantern closes, installs the new version and starts again";

/// A button for the release's page, if it has one. Returns whether it was clicked.
fn download_page(ui: &mut Ui, get: &Get) -> bool {
    let Some(url) = get.page() else { return false };
    let clicked = ui.button("Download page").on_hover_text(url).clicked();
    if clicked {
        open_in_explorer(url.as_ref());
    }
    clicked
}

impl Checks {
    fn ended(&mut self, r: Result<Option<Available>, String>, by_hand: bool) {
        self.running = false;
        self.count += 1;
        match r {
            Ok(found) => {
                self.found = found.map(|a| (a, self.count, by_hand));
                self.error = None;
            }
            // What an earlier check found is still there.
            Err(e) => self.error = Some(e),
        }
    }
}

/// The update state the UI keeps.
pub struct Updates {
    checker: Checker,
    /// The check whose popup was dismissed.
    dismissed: Option<u64>,
    window_open: bool,
    /// Where the popup goes (under the Open button); the details window opens there too.
    anchor: egui::Pos2,
    install: Install,
    install_rx: Option<std::sync::mpsc::Receiver<Result<bool, String>>>,
}

impl Updates {
    /// Will look in `source`; by itself only if `automatic`. Returns at once; no I/O on this thread.
    pub fn start(source: Source, automatic: bool, ctx: &egui::Context) -> Updates {
        let checker = Checker { source: Arc::new(source), checks: Arc::default(), ctx: ctx.clone() };
        if automatic {
            let c = checker.clone();
            let _ = std::thread::Builder::new().name("update-check".into()).spawn(move || {
                lower_priority();
                std::thread::sleep(FIRST_CHECK);
                c.run(false);
                if matches!(*c.source, Source::Folder(_)) {
                    loop {
                        std::thread::sleep(RECHECK);
                        c.run(false);
                    }
                }
            });
        }
        Updates { checker, dismissed: None, window_open: false, anchor: egui::Pos2::ZERO, install: Install::Idle, install_rx: None }
    }

    /// For the settings window.
    pub fn checker(&self) -> Checker {
        self.checker.clone()
    }

    /// The update found, if any, and the check that found it. Never blocks: a check holding the
    /// lock just shows nothing this frame.
    fn found(&self) -> Found {
        self.checker.checks.try_lock().ok()?.found.clone()
    }

    fn available(&self) -> Option<Available> {
        self.found().map(|(a, ..)| a)
    }

    /// Gets the installer on a thread of its own; `show` closes the window once it is ready to run.
    fn start_install(&mut self, get: &Get, ctx: &egui::Context) {
        if !matches!(self.install, Install::Idle) || !get.installs() {
            return;
        }
        let progress = Arc::new(Progress::default());
        self.install = Install::Getting(progress.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        self.install_rx = Some(rx);
        let (get, ctx) = (get.clone(), ctx.clone());
        let _ = std::thread::Builder::new().name("update-install".into()).spawn(move || {
            let r = match &get {
                Get::Msi(msi) => crate::install::copy(msi),
                Get::Download(d, _) => crate::install::download(d, &progress, || ctx.request_repaint()),
                Get::Page(_) => Ok(false),
            };
            crate::trace_msg(&format!("update install: {r:?}"));
            let _ = tx.send(r);
            ctx.request_repaint();
        });
    }

    /// How the install is going, in a few words.
    fn install_text(&self, a: &Available) -> String {
        match (&self.install, &a.get) {
            (Install::Getting(p), Get::Download(d, _)) => {
                let percent = p.done.load(Ordering::Relaxed) * 100 / d.size.max(1);
                format!("Downloading Lantern {}: {percent}%", a.version)
            }
            (Install::Getting(_), _) => format!("Copying Lantern {}…", a.version),
            _ => format!("Installing Lantern {}…", a.version),
        }
    }

    /// The same with a spinner, and Cancel while it downloads.
    fn install_row(&self, ui: &mut Ui, a: &Available) {
        ui.spinner();
        ui.label(self.install_text(a));
        if let (Install::Getting(p), Get::Download(..)) = (&self.install, &a.get)
            && ui.button("Cancel").clicked()
        {
            p.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The popup: top left of the viewer, just under the Open button (`at` is its bottom left).
    /// "Update now" installs at once; dismissing hides it until the next check finds the update again.
    pub fn popup(&mut self, ctx: &egui::Context, at: egui::Pos2) {
        let Some((a, check, by_hand)) = self.found() else { return };
        let installing = !matches!(self.install, Install::Idle);
        self.anchor = at + egui::vec2(0.0, 6.0);
        // The details window stands in for it while open.
        // The settings window says and offers the same, right where it was asked for.
        if ((by_hand || self.dismissed == Some(check)) && !installing) || self.window_open {
            return;
        }
        egui::Area::new(egui::Id::unique("lantern-update-popup")).order(egui::Order::Middle).fixed_pos(self.anchor).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).stroke(egui::Stroke::new(1.0, GREEN.gamma_multiply(0.6))).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Lantern {} is available", a.version)).color(GREEN).strong());
                    ui.label(RichText::new(format!("(this is {VERSION})")).weak());
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if installing {
                        self.install_row(ui, &a);
                        return;
                    }
                    if a.get.installs() {
                        if ui.button("Update now").on_hover_text(UPDATE_HINT).clicked() {
                            self.start_install(&a.get, ctx);
                        }
                    } else if download_page(ui, &a.get) {
                        self.dismissed = Some(check);
                    }
                    if !a.notes.is_empty() && ui.button("What's new").clicked() {
                        self.window_open = true;
                    }
                    if ui.button("Dismiss").on_hover_text("Hide this until the next check (the bottom bar still shows the update)").clicked() {
                        self.dismissed = Some(check);
                    }
                });
            });
        });
    }

    /// The notice at the right end of the bottom bar (right-to-left layout), when there is an
    /// update. Returns whether it showed.
    pub fn status_bar(&mut self, ui: &mut Ui) -> bool {
        let Some(a) = self.available() else { return false };
        let text = match self.install {
            Install::Idle => format!("Update: Lantern {}", a.version),
            _ => self.install_text(&a),
        };
        let label = ui.colored_label(GREEN, text);
        if label.interact(Sense::click()).on_hover_text("A new version of Lantern is available: click for details").clicked() {
            self.window_open = true;
        }
        true
    }

    /// The update window and the install. Returns an error for the top bar, or `true` in the
    /// second field when the window should close for the installer.
    pub fn show(&mut self, ctx: &egui::Context) -> (Option<String>, bool) {
        let mut err = None;
        let mut close = false;
        if let Some(rx) = &self.install_rx
            && let Ok(r) = rx.try_recv()
        {
            self.install_rx = None;
            match r {
                Ok(true) => {
                    self.install = Install::Started;
                    close = true;
                }
                // Cancelled.
                Ok(false) => self.install = Install::Idle,
                Err(e) => {
                    self.install = Install::Idle;
                    err = Some(format!("Update: {e}"));
                }
            }
        }
        if std::mem::take(&mut self.checker.lock().install)
            && let Some(a) = self.available()
        {
            self.start_install(&a.get, ctx);
        }
        if !self.window_open {
            return (err, close);
        }
        let Some((a, check, _)) = self.found() else {
            self.window_open = false;
            return (err, close);
        };
        let mut open = true;
        let mut later = false;
        egui::Window::new("Update available").open(&mut open).collapsible(false).resizable(false).default_width(380.0).default_pos(self.anchor).show(ctx, |ui| {
            ui.label(format!("Lantern {} is available (this is {VERSION}).", a.version));
            if !a.notes.is_empty() {
                ui.add_space(6.0);
                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| ui.label(&a.notes));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| match self.install {
                Install::Idle => {
                    if a.get.installs() && ui.button("Update now").on_hover_text(UPDATE_HINT).clicked() {
                        self.start_install(&a.get, ctx);
                    }
                    later = download_page(ui, &a.get) && !a.get.installs();
                    if ui.button("Later").clicked() {
                        later = true;
                    }
                }
                _ => self.install_row(ui, &a),
            });
        });
        if later {
            self.dismissed = Some(check);
            open = false;
        }
        self.window_open = open;
        (err, close)
    }
}

/// A folder in Explorer, or a web address in the browser.
pub fn open_in_explorer(what: &std::ffi::OsStr) {
    let _ = std::process::Command::new("explorer.exe").arg(what).spawn();
}

fn lower_priority() {
    #[cfg(windows)]
    // SAFETY: the pseudo-handle of the calling thread.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("0.1.0", "0.1.1"));
        assert!(newer("0.1.9", "0.2.0"));
        assert!(newer("0.9.0", "1.0.0"));
        assert!(newer("0.1.0", " 0.10.0 "));
        assert!(!newer("0.2.0", "0.2.0"));
        assert!(!newer("0.2.0", "0.1.9"));
        assert!(!newer("0.1.0", "0.2"));
        assert!(!newer("0.1.0", "0.2.0-beta"));
        assert!(!newer("0.1.0", "x"));
    }

    #[test]
    fn manifest() {
        let dir = Path::new(r"\\server\share\Lantern");
        let text = "version = \"0.2.0\"\nmsi = \"Lantern-0.2.0.msi\"\nnotes = \"\"\"\nFaster.\n\"\"\"\n";
        let a = offer(dir, text, "0.1.0").unwrap();
        assert_eq!(a.version, "0.2.0");
        assert_eq!(a.get, Get::Msi(dir.join("Lantern-0.2.0.msi")));
        assert_eq!(a.notes, "Faster.");
        assert!(offer(dir, text, "0.2.0").is_none(), "same version");
        assert!(offer(dir, "version = \"0.2.0\"\nmsi = \"Lantern-0.2.0.msi\"", "0.1.0").is_some(), "notes are optional");
        assert!(offer(dir, "version = \"0.2.0\"\nmsi = '..\\evil.msi'", "0.1.0").is_none(), "only a file in the folder");
        assert!(offer(dir, "version = \"0.2.0\"", "0.1.0").is_none(), "no msi");
        assert!(offer(dir, "not toml", "0.1.0").is_none());
    }

    #[test]
    fn releases_on_github() {
        let of = |tags: &str| newest_release(tags.as_bytes(), "a/b").map(|r| r.version);
        let list = r#"[{"tag_name":"ffmpeg-9.1.0-1","draft":false,"prerelease":false,"assets":[]},
            {"tag_name":"v0.9.2","draft":false,"prerelease":false},
            {"tag_name":"v0.10.0","draft":false,"prerelease":false},
            {"tag_name":"v0.11.0","draft":false,"prerelease":true},
            {"tag_name":"v0.12.0","draft":true,"prerelease":false},
            {"tag_name":"v0.13.0-beta","draft":false,"prerelease":false}]"#;
        assert_eq!(of(list), Ok("0.10.0".into()));
        assert!(of("[]").is_err());
        assert!(of(r#"[{"tag_name":"ffmpeg-9.1.0-1"}]"#).is_err(), "not a Lantern release");
        assert!(of(r#"{"message":"Not Found"}"#).is_err());
        assert!(of("<html>").is_err(), "a sign-in page of some network");
    }

    #[test]
    fn the_installer_of_a_release() {
        let sum = "ab".repeat(32);
        let of = |assets: &str| {
            let list = format!(r#"[{{"tag_name":"v0.9.0","assets":[{{"name":"Lantern-0.9.0.msi","size":5,"digest":"sha256:{sum}"}}]}},{{"tag_name":"v0.10.0","assets":[{assets}]}}]"#);
            let r = newest_release(list.as_bytes(), "a/b").unwrap();
            assert_eq!(r.version, "0.10.0");
            r.installer
        };
        let signature = r#"{"name":"Lantern-0.10.0.msi.minisig","size":300,"digest":null}"#;
        let unsigned = format!(r#"{{"name":"SHA256SUMS.txt","size":9,"digest":null}},{{"name":"Lantern-0.10.0.msi","size":7,"digest":"sha256:{sum}"}}"#);
        let good = format!("{unsigned},{signature}");
        let d = of(&good).unwrap();
        assert_eq!((d.host.as_str(), d.path.as_str()), ("github.com", "/a/b/releases/download/v0.10.0/Lantern-0.10.0.msi"));
        assert_eq!((d.file.as_str(), d.size, d.sha256), ("Lantern-0.10.0.msi", 7, [0xab; 32]));
        // Without a signature or a checksum, or with another name or an odd size, only the page is offered.
        assert_eq!(of(""), None);
        assert_eq!(of(&unsigned), None);
        assert_eq!(of(&format!(r#"{unsigned},{}"#, signature.replace("0.10.0", "0.9.0"))), None);
        assert_eq!(of(&format!(r#"{{"name":"Lantern-0.10.0.msi","size":7,"digest":null}},{signature}"#)), None);
        assert_eq!(of(&format!(r#"{{"name":"Lantern-0.10.0.msi","size":7}},{signature}"#)), None);
        assert_eq!(of(&good.replace("sha256:ab", "sha256:x")), None);
        assert_eq!(of(&good.replace("Lantern-0.10.0", "Lantern-0.9.0")), None);
        assert_eq!(of(&good.replace(":7,", ":0,")), None);
        assert_eq!(of(&good.replace(":7,", ":9999999999,")), None);
    }

    #[test]
    fn a_folder_goes_before_github() {
        assert_eq!(Source::new(r" \\server\share "), Source::Folder(r"\\server\share".into()));
        if DEFAULT_FOLDER.is_empty() {
            assert_eq!(Source::new(" "), Source::GitHub);
        }
    }

    #[test]
    fn a_failed_check_keeps_what_was_found() {
        let a = Available { version: "9.0.0".into(), get: Get::Page("https://example.org".into()), notes: String::new() };
        let mut c = Checks { running: true, ..Checks::default() };
        c.ended(Ok(Some(a.clone())), false);
        assert!(!c.running);
        c.ended(Err("no connection".into()), true);
        assert_eq!((c.found.clone(), c.error.is_some()), (Some((a, 1, false)), true));
        c.ended(Ok(None), true);
        assert_eq!((c.found, c.error, c.count), (None, None, 3));
    }
}
