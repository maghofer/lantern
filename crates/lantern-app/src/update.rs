//! In-house updates from a release folder on a share (`update.folder`).
//!
//! The folder holds the MSIs and `latest.toml`:
//!
//! ```toml
//! version = "0.2.0"
//! msi = "Lantern-0.2.0.msi"
//! notes = """What changed."""
//! ```
//!
//! One detached thread reads `latest.toml` [`FIRST_CHECK`] after the window is up and then every
//! [`RECHECK`]. Nothing waits on it: an unreachable share may hang the read for half a minute,
//! which only that thread sees, and every failure is ignored. When a newer version is there, a
//! small popup under the Open button offers it (dismissed, it comes back with the next check that
//! finds it) and the bottom bar keeps a quiet note; installing copies the MSI to `%TEMP%`, starts a
//! hidden helper that waits for this process to end, runs the MSI (per-user, passive) and starts
//! Lantern again.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::{Color32, RichText, Sense, Ui};
use serde::Deserialize;

/// Long enough that the check never competes with start-up and the first reads.
const FIRST_CHECK: Duration = Duration::from_secs(15);
/// For windows left open all day.
const RECHECK: Duration = Duration::from_secs(4 * 3600);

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
    pub msi: PathBuf,
    pub notes: String,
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
    Some(Available { version: m.version.trim().to_string(), msi: folder.join(&m.msi), notes: m.notes.trim().to_string() })
}

enum Install {
    Idle,
    Copying,
    /// The helper is running; the window closes.
    Started,
}

/// The update found and the number of the check that found it (each check counts, so a
/// dismissed popup comes back with the next one).
type Found = Option<(Available, u64)>;

/// The update state the UI keeps.
pub struct Updates {
    found: Arc<Mutex<Found>>,
    /// The check whose popup was dismissed.
    dismissed: Option<u64>,
    window_open: bool,
    /// Where the popup goes (under the Open button); the details window opens there too.
    anchor: egui::Pos2,
    install: Install,
    install_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
}

impl Updates {
    /// Starts checking `folder` (empty: never). Returns at once; no I/O on this thread.
    pub fn start(folder: &str, ctx: &egui::Context) -> Updates {
        let found: Arc<Mutex<Found>> = Arc::default();
        let folder = folder.trim();
        if !folder.is_empty() {
            let folder = PathBuf::from(folder);
            let (found, ctx) = (found.clone(), ctx.clone());
            let _ = std::thread::Builder::new().name("update-check".into()).spawn(move || {
                lower_priority();
                std::thread::sleep(FIRST_CHECK);
                let mut check = 0u64;
                loop {
                    check += 1;
                    let text = std::fs::read_to_string(folder.join("latest.toml"));
                    crate::trace_msg(&format!("update check: {}", if text.is_ok() { "read latest.toml" } else { "no release folder" }));
                    if let Some(a) = text.ok().and_then(|t| offer(&folder, &t, VERSION)) {
                        *found.lock().unwrap_or_else(|e| e.into_inner()) = Some((a, check));
                        ctx.request_repaint();
                    }
                    std::thread::sleep(RECHECK);
                }
            });
        }
        Updates { found, dismissed: None, window_open: false, anchor: egui::Pos2::ZERO, install: Install::Idle, install_rx: None }
    }

    /// The update found, if any, and the check that found it. Never blocks: a check holding the
    /// lock just shows nothing this frame.
    fn found(&self) -> Found {
        self.found.try_lock().ok()?.clone()
    }

    fn available(&self) -> Option<Available> {
        self.found().map(|(a, _)| a)
    }

    fn start_install(&mut self, a: &Available, ctx: &egui::Context) {
        if matches!(self.install, Install::Idle) {
            self.install = Install::Copying;
            self.install_rx = Some(install(a.msi.clone(), ctx.clone()));
        }
    }

    /// The popup: top left of the viewer, just under the Open button (`at` is its bottom left).
    /// Update installs at once; dismissing hides it until the next check finds the update again.
    pub fn popup(&mut self, ctx: &egui::Context, at: egui::Pos2) {
        let Some((a, check)) = self.found() else { return };
        let installing = !matches!(self.install, Install::Idle);
        self.anchor = at + egui::vec2(0.0, 6.0);
        // The details window stands in for it while open.
        if (self.dismissed == Some(check) && !installing) || self.window_open {
            return;
        }
        let green = Color32::from_rgb(110, 200, 120);
        egui::Area::new(egui::Id::unique("lantern-update-popup")).order(egui::Order::Middle).fixed_pos(self.anchor).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).stroke(egui::Stroke::new(1.0, green.gamma_multiply(0.6))).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Lantern {} is available", a.version)).color(green).strong());
                    ui.label(RichText::new(format!("(this is {VERSION})")).weak());
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if installing {
                        ui.spinner();
                        ui.label("Copying the installer…");
                        return;
                    }
                    if ui.button("Update now").on_hover_text("Lantern closes, installs the new version and starts again").clicked() {
                        self.start_install(&a, ctx);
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
            Install::Copying | Install::Started => format!("Update: copying Lantern {}…", a.version),
        };
        let label = ui.colored_label(Color32::from_rgb(110, 200, 120), text);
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
                Ok(()) => {
                    self.install = Install::Started;
                    close = true;
                }
                Err(e) => {
                    self.install = Install::Idle;
                    err = Some(format!("Update: {e}"));
                }
            }
        }
        if !self.window_open {
            return (err, close);
        }
        let Some((a, check)) = self.found() else {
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
                    if ui.button("Install and restart").on_hover_text("Lantern closes, installs the new version and starts again").clicked() {
                        self.start_install(&a, ctx);
                    }
                    if ui.button("Later").clicked() {
                        later = true;
                    }
                }
                Install::Copying | Install::Started => {
                    ui.spinner();
                    ui.label("Copying the installer…");
                }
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

/// Copies the MSI to `%TEMP%` and starts the helper that installs it once Lantern has exited.
fn install(msi: PathBuf, ctx: egui::Context) -> std::sync::mpsc::Receiver<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().name("update-install".into()).spawn(move || {
        let r = copy_and_start(&msi);
        let _ = tx.send(r);
        ctx.request_repaint();
    });
    rx
}

fn copy_and_start(msi: &Path) -> Result<(), String> {
    let dir = std::env::temp_dir().join("Lantern-update");
    // Earlier downloads are not needed any more.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let name = msi.file_name().ok_or("no installer name")?;
    let local = dir.join(name);
    std::fs::copy(msi, &local).map_err(|e| format!("cannot copy {}: {e}", msi.display()))?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find lantern.exe: {e}"))?;
    start_helper(&local, &exe)
}

/// A single-quoted PowerShell string.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(windows)]
fn start_helper(msi: &Path, exe: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // msiexec's own command line wants the path in double quotes.
    let args = ps_quote(&format!("/i \"{}\" /passive /norestart", msi.display()));
    let script = format!(
        "Wait-Process -Id {pid} -Timeout 60 -ErrorAction SilentlyContinue; \
         Start-Process msiexec.exe -ArgumentList {args} -Wait; \
         Start-Process -FilePath {exe}",
        pid = std::process::id(),
        exe = ps_quote(&exe.display().to_string()),
    );
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot start the installer: {e}"))
}

#[cfg(not(windows))]
fn start_helper(_msi: &Path, _exe: &Path) -> Result<(), String> {
    Err("updates install on Windows only".into())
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
        assert_eq!(a.msi, dir.join("Lantern-0.2.0.msi"));
        assert_eq!(a.notes, "Faster.");
        assert!(offer(dir, text, "0.2.0").is_none(), "same version");
        assert!(offer(dir, "version = \"0.2.0\"\nmsi = \"Lantern-0.2.0.msi\"", "0.1.0").is_some(), "notes are optional");
        assert!(offer(dir, "version = \"0.2.0\"\nmsi = '..\\evil.msi'", "0.1.0").is_none(), "only a file in the folder");
        assert!(offer(dir, "version = \"0.2.0\"", "0.1.0").is_none(), "no msi");
        assert!(offer(dir, "not toml", "0.1.0").is_none());
    }

    #[test]
    fn powershell_quoting() {
        assert_eq!(ps_quote(r"C:\Users\O'Neil\x.msi"), r"'C:\Users\O''Neil\x.msi'");
    }
}
