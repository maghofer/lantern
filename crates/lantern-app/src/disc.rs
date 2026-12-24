//! Discs in the app: DVD and Blu-ray, as folders or ISO images (`lantern-disc`).
//!
//! The disc's navigation (DVD VM, Blu-ray HDMV) runs on a worker thread: it reads the disc (menus,
//! buttons, start times), so the UI only sends it what the user did and how far playback got, and
//! turns its answers into effects for the app: open a title as the session, go to a frame, play,
//! hold. Menu buttons are drawn over the picture, follow the pointer, and take arrow keys and
//! Enter. The Disc panel lists the titles and opens the menus.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Ui};
use lantern_media::disc::{Dir, Disc, Nav, Outcome, Overlay, Playing, Title};

/// Frames playback may move in one UI pass (dropping frames on slow storage) and still be "getting
/// to" a stop frame rather than jumping there.
const END_WINDOW: i64 = 60;

/// What the user did, or how far playback got.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmd {
    Start,
    Menu(bool),
    Title(usize),
    Select(Dir),
    Button(u16),
    Click(u16),
    Activate,
    Reached,
    StillOver,
    Seeked(usize),
}

struct Reply {
    cause: Cmd,
    outcome: Result<Outcome, String>,
    playing: Option<Playing>,
    overlay: Option<Overlay>,
    buttons: Vec<(u16, [f32; 4])>,
    selected: Option<u16>,
    location: String,
}

/// For the app to carry out.
pub enum Effect {
    /// Make this title the session, at frame `from`, playing or not.
    Open { title: Arc<Title>, from: i64, play: bool },
    /// Go to `from` in the open title.
    Seek { from: i64, play: bool },
    /// Stop playback where it is (at `at`, if given).
    Pause { at: Option<i64> },
    Warn(String),
}

/// An opened disc, from the open thread (reading its tables and titles is I/O).
pub struct Opened {
    pub disc: Arc<Disc>,
    pub titles: Vec<Title>,
}

impl Opened {
    /// Open the disc at `path` (a folder or image): call off the UI thread.
    pub fn open(path: &std::path::Path) -> Result<Opened, String> {
        let disc = Disc::open(path).map_err(|e| e.to_string())?;
        let titles = disc.titles();
        Ok(Opened { disc: Arc::new(disc), titles })
    }
}

struct Active {
    disc: Arc<Disc>,
    titles: Vec<Arc<Title>>,
    nav: Option<(Sender<Cmd>, Receiver<Reply>)>,
    /// Requests sent and not answered yet.
    pending: usize,
    /// The title open as the session (its key), if it came from here.
    key: Option<String>,
    playing: Option<Playing>,
    /// Playback stops at this frame and tells the navigation.
    until: Option<i64>,
    /// Holding: until this time (`None` inside: until the user acts).
    still: Option<Option<Instant>>,
    /// The frame last seen, to notice the user moving the playhead.
    last_frame: i64,
    buttons: Vec<(u16, [f32; 4])>,
    selected: Option<u16>,
    overlay: Option<(egui::TextureHandle, [f32; 4])>,
    location: String,
    hovered: Option<u16>,
    /// The title chosen in the panel without navigation (BD-J discs).
    direct: Option<usize>,
    /// Stopped at the end of something: if that frame turns out missing (the disc's tables count
    /// a frame or two more than the stream has), step back to the last one there is.
    settle: bool,
}

#[derive(Default)]
pub struct DiscUi {
    pub show: bool,
    active: Option<Active>,
}

fn worker(mut nav: Nav, rx: Receiver<Cmd>, tx: Sender<Reply>, ctx: egui::Context) {
    let trace = std::env::var_os("LANTERN_TRACE").is_some();
    while let Ok(cmd) = rx.recv() {
        let t = Instant::now();
        let r = match cmd {
            Cmd::Start => nav.start(),
            Cmd::Menu(root) => nav.menu(root),
            Cmd::Title(n) => nav.play_title(n),
            Cmd::Select(d) => nav.select(d),
            Cmd::Button(b) => nav.select_button(b),
            Cmd::Click(b) => nav.select_button(b).and_then(|o| if matches!(o, Outcome::Play { .. }) { Ok(o) } else { nav.activate() }),
            Cmd::Activate => nav.activate(),
            Cmd::Reached => nav.reached(),
            Cmd::StillOver => nav.still_over(),
            Cmd::Seeked(f) => nav.seeked(f),
        };
        if trace {
            eprintln!("[lantern] disc {cmd:?} -> {r:?} at {} ({:.0?}); button {:?}", nav.location(), t.elapsed(), nav.selected_button());
        }
        let reply = Reply {
            cause: cmd,
            outcome: r.map_err(|e| e.to_string()),
            playing: nav.playing(),
            overlay: nav.overlay(),
            buttons: nav.buttons(),
            selected: nav.selected_button(),
            location: nav.location(),
        };
        if tx.send(reply).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

impl DiscUi {
    pub fn is_open(&self) -> bool {
        self.active.is_some()
    }

    /// The disc's folder or image, while one is open.
    pub fn origin(&self) -> Option<PathBuf> {
        self.active.as_ref().map(|a| a.disc.fs.origin.clone())
    }

    pub fn close(&mut self) {
        self.active = None;
    }

    /// Start with an opened disc: like a player (first play, usually the menu), or without
    /// runnable menus with its first title.
    pub fn open(&mut self, o: Opened, ctx: &egui::Context) -> Vec<Effect> {
        let nav = Nav::new(&o.disc).map(|nav| {
            let (ctx_tx, ctx_rx) = channel();
            let (rtx, rrx) = channel();
            let c = ctx.clone();
            let _ = std::thread::Builder::new().name("lantern-disc-nav".into()).spawn(move || worker(nav, ctx_rx, rtx, c));
            (ctx_tx, rrx)
        });
        let titles: Vec<Arc<Title>> = o.titles.into_iter().map(Arc::new).collect();
        let mut a = Active {
            disc: o.disc,
            titles,
            nav,
            pending: 0,
            key: None,
            playing: None,
            until: None,
            still: None,
            last_frame: 0,
            buttons: Vec::new(),
            selected: None,
            overlay: None,
            location: String::new(),
            hovered: None,
            direct: None,
            settle: false,
        };
        let mut out = Vec::new();
        if a.nav.is_some() {
            a.send(Cmd::Start);
        } else if let Some(t) = a.titles.iter().max_by_key(|t| t.frames()).cloned() {
            a.direct = Some(t.number);
            a.location = direct_location(&a.disc, &t);
            out.push(Effect::Open { title: t, from: 0, play: false });
        } else {
            out.push(Effect::Warn(format!("{}: no playable titles", a.disc.name())));
        }
        self.active = Some(a);
        self.show = true;
        out
    }

    /// Once per UI pass, after playback moved (`missing`: is the current frame missing; `None`
    /// while it loads): answers from the navigation, stills, the end of
    /// what is playing, and playhead moves by the user.
    /// `speed`: frames per frame of the file's rate (negative backwards; 2, 4 ... while shuttling), which
    /// widens how far one pass may move.
    pub fn tick(&mut self, ctx: &egui::Context, current: i64, before: i64, playing: bool, speed: i64, missing: Option<bool>) -> Vec<Effect> {
        let Some(a) = &mut self.active else { return Vec::new() };
        let mut out = Vec::new();
        // Answers.
        let replies: Vec<Reply> = a.nav.as_ref().map_or(Vec::new(), |(_, rx)| rx.try_iter().collect());
        for r in replies {
            a.pending = a.pending.saturating_sub(1);
            a.apply(r, ctx, &mut out);
        }
        // `current` and `playing` are from before these effects: look again next pass.
        if !out.is_empty() {
            return out;
        }
        // The end of what plays.
        // Only playback getting there counts: from just before the stop frame onto it (or looping
        // round to the start). A timeline click while playing (`keep_playing_on_seek`) is a move.
        let window = END_WINDOW * speed.abs().max(1);
        let near = |u: i64| before <= u && u - before <= window;
        if let Some(until) = a.until
            && playing
            && speed > 0
            && near(until)
            && ((current >= until && current - before <= window) || (current < before && current <= 1))
        {
            a.until = None;
            a.last_frame = until;
            a.settle = true;
            out.push(Effect::Pause { at: Some(until) });
            a.send(Cmd::Reached);
            return out;
        }
        // A timed still is over.
        if let Some(Some(t)) = a.still
            && Instant::now() >= t
        {
            a.still = None;
            a.send(Cmd::StillOver);
        } else if let Some(Some(t)) = a.still {
            ctx.request_repaint_after(t.saturating_duration_since(Instant::now()).max(Duration::from_millis(10)));
        }
        if a.settle && !playing {
            if missing == Some(true) && current > 0 {
                a.last_frame = current - 1;
                out.push(Effect::Pause { at: Some(current - 1) });
                ctx.request_repaint();
                return out;
            }
            a.settle = missing != Some(false);
        }
        // The user moved the playhead (timeline, keys): the navigation follows.
        let moved = current != a.last_frame && (!playing || current < a.last_frame || a.until.is_some_and(|u| current > u));
        if moved && a.pending == 0 && a.key.is_some() && a.playing.as_ref().is_some_and(|p| Some(&p.key) == a.key.as_ref()) {
            a.send(Cmd::Seeked(current.max(0) as usize));
        }
        a.last_frame = current;
        out
    }

    /// Arrow keys and Enter while buttons are shown.
    pub fn keys(&mut self, ctx: &egui::Context) {
        let Some(a) = &mut self.active else { return };
        if a.buttons.is_empty() {
            return;
        }
        let mut cmds = Vec::new();
        ctx.input_mut(|i| {
            for (key, cmd) in [
                (egui::Key::ArrowUp, Cmd::Select(Dir::Up)),
                (egui::Key::ArrowDown, Cmd::Select(Dir::Down)),
                (egui::Key::ArrowLeft, Cmd::Select(Dir::Left)),
                (egui::Key::ArrowRight, Cmd::Select(Dir::Right)),
                (egui::Key::Enter, Cmd::Activate),
            ] {
                if i.consume_key(egui::Modifiers::NONE, key) {
                    cmds.push(cmd);
                }
            }
        });
        for c in cmds {
            a.send(c);
        }
    }

    /// Pointer over the picture: the button under it is selected, a click activates it. `to_image`
    /// maps a screen point to picture pixels. Returns whether a click was used.
    pub fn pointer(&mut self, resp: &egui::Response, to_image: impl Fn(egui::Pos2) -> egui::Vec2) -> bool {
        let Some(a) = &mut self.active else { return false };
        if a.buttons.is_empty() {
            return false;
        }
        let at = resp.hover_pos().map(&to_image);
        let under = at.and_then(|p| a.buttons.iter().find(|(_, r)| p.x >= r[0] && p.x < r[2] && p.y >= r[1] && p.y < r[3]).map(|b| b.0));
        if under.is_some() {
            resp.ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if let Some(b) = under
            && a.hovered != Some(b)
            && a.selected != Some(b)
        {
            a.send(Cmd::Button(b));
        }
        a.hovered = under;
        if resp.clicked()
            && let Some(b) = under
        {
            a.send(Cmd::Click(b));
            return true;
        }
        false
    }

    /// Draw the buttons over the picture; `to_screen` maps picture pixels to the screen.
    pub fn draw(&self, painter: &egui::Painter, to_screen: impl Fn(egui::Pos2) -> egui::Pos2) {
        let Some(a) = &self.active else { return };
        if a.buttons.is_empty() {
            return;
        }
        if let Some((tex, r)) = &a.overlay {
            let rect = egui::Rect::from_min_max(to_screen(egui::pos2(r[0], r[1])), to_screen(egui::pos2(r[2], r[3])));
            painter.image(tex.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
        }
    }

    /// The Disc panel: what is playing, the menus, the titles and the playing title's chapters.
    /// Returns effects (titles opened directly) and a frame to go to (a chapter).
    pub fn panel(&mut self, ui: &mut Ui, current: i64) -> (Vec<Effect>, Option<i64>) {
        let mut out = Vec::new();
        let mut seek = None;
        let Some(a) = &mut self.active else {
            ui.label("No disc open.");
            return (out, seek);
        };
        let dcp = a.disc.dcp.clone();
        let kind = match a.disc.kind {
            lantern_media::disc::DiscKind::Dvd => "DVD-Video",
            lantern_media::disc::DiscKind::Bluray => "Blu-ray",
            lantern_media::disc::DiscKind::Dcp => "Digital Cinema Package",
        };
        ui.heading(a.disc.name());
        let image = if a.disc.fs.is_image() { "ISO image" } else { "folder" };
        ui.label(format!("{kind}, {image}"));
        if let Some(d) = &dcp {
            let smpte = d.cpls.iter().all(|c| c.smpte);
            let mut notes = vec![if smpte { "SMPTE" } else { "Interop" }.to_string()];
            let locked = d.cpls.iter().filter(|c| c.encrypted()).count();
            if locked > 0 {
                notes.push(format!("{locked} encrypted playlist{} left out (needs a KDM)", if locked == 1 { "" } else { "s" }));
            }
            if d.missing > 0 {
                notes.push(format!("{} track file{} not found", d.missing, if d.missing == 1 { "" } else { "s" }));
            }
            if d.cpls.iter().any(|c| c.reels.iter().any(|r| r.subtitles)) {
                notes.push("subtitles not shown".into());
            }
            ui.label(egui::RichText::new(notes.join("; ")).weak());
        }
        ui.label(egui::RichText::new(a.disc.fs.origin.display().to_string()).small().weak());
        ui.separator();
        if !a.location.is_empty() {
            ui.label(format!("Now: {}", a.location));
        }
        if a.nav.is_some() {
            ui.horizontal(|ui| {
                let dvd = a.disc.kind == lantern_media::disc::DiscKind::Dvd;
                if ui.button(if dvd { "Title menu" } else { "Top menu" }).on_hover_text("The disc's main menu").clicked() {
                    a.send(Cmd::Menu(false));
                }
                if dvd && ui.button("Menu").on_hover_text("The menu of the title set playing (root menu)").clicked() {
                    a.send(Cmd::Menu(true));
                }
                if ui.button("Restart").on_hover_text("Start the disc again, as a player does").clicked() {
                    a.send(Cmd::Start);
                }
            });
            if !a.buttons.is_empty() {
                ui.label(egui::RichText::new("Menu: click a button, or arrows and Enter").weak());
            }
        } else if a.disc.kind == lantern_media::disc::DiscKind::Bluray {
            ui.label(egui::RichText::new("This disc's menus are BD-J (Java): open its titles here.").weak());
        }
        ui.separator();
        ui.label(egui::RichText::new(if dcp.is_some() { "Playlists (CPLs)" } else { "Titles" }).strong());
        let playing_key = a.playing.as_ref().map(|p| p.title.number);
        let mut chosen = None;
        egui::ScrollArea::vertical().id_salt("disc titles").max_height(260.0).show(ui, |ui| {
            for t in &a.titles {
                let on = if a.nav.is_some() { playing_key == Some(t.number) && a.playing.as_ref().is_some_and(|p| !p.menu) } else { a.direct == Some(t.number) };
                let part = if dcp.is_some() { "reels" } else { "parts" };
                let text = format!("{}   {}   {}", t.name, t.duration_text(), if t.segments.len() > 1 { format!("{} {part}", t.segments.len()) } else { String::new() });
                let r = ui.selectable_label(on, text).on_hover_text(format!(
                    "{} frames at {:.3} fps; {} chapter{}; audio: {}",
                    t.frames(),
                    t.fps,
                    t.chapters.len(),
                    if t.chapters.len() == 1 { "" } else { "s" },
                    if t.audio.is_empty() { "none".into() } else { t.audio.join(", ") }
                ));
                if r.clicked() {
                    chosen = Some(t.clone());
                }
            }
        });
        if let Some(t) = chosen {
            if a.nav.is_some() {
                a.send(Cmd::Title(t.number));
            } else {
                a.direct = Some(t.number);
                a.location = direct_location(&a.disc, &t);
                out.push(Effect::Open { title: t, from: 0, play: false });
            }
        }
        // Chapters of what is open.
        let open_title = if a.nav.is_some() { a.playing.as_ref().filter(|p| !p.menu).map(|p| p.title.clone()) } else { a.direct.and_then(|n| a.titles.iter().find(|t| t.number == n).cloned()) };
        if let Some(t) = open_title.filter(|t| t.chapters.len() > 1) {
            ui.separator();
            ui.label(egui::RichText::new(if dcp.is_some() { "Reels" } else { "Chapters" }).strong());
            egui::ScrollArea::vertical().id_salt("disc chapters").max_height(200.0).show(ui, |ui| {
                for (i, &c) in t.chapters.iter().enumerate() {
                    let next = t.chapters.get(i + 1).copied().unwrap_or(t.frames()) as i64;
                    let on = current >= c as i64 && current < next;
                    let secs = c as f64 / t.fps.max(1.0);
                    if ui.selectable_label(on, format!("{:>2}   {}:{:02}:{:02}", i + 1, secs as u64 / 3600, secs as u64 / 60 % 60, secs as u64 % 60)).clicked() {
                        seek = Some(c as i64);
                    }
                }
            });
        }
        (out, seek)
    }
}

impl Active {
    fn send(&mut self, c: Cmd) {
        if let Some((tx, _)) = &self.nav
            && tx.send(c).is_ok()
        {
            self.pending += 1;
        }
    }

    fn apply(&mut self, r: Reply, ctx: &egui::Context, out: &mut Vec<Effect>) {
        self.location = r.location;
        self.buttons = r.buttons;
        self.selected = r.selected;
        self.overlay = r.overlay.filter(|o| o.width > 0 && o.height > 0).map(|o| {
            let img = egui::ColorImage::from_rgba_unmultiplied([o.width as usize, o.height as usize], &o.rgba);
            let tex = ctx.load_texture("disc-buttons", img, egui::TextureOptions::LINEAR);
            (tex, [o.x as f32, o.y as f32, (o.x + o.width) as f32, (o.y + o.height) as f32])
        });
        let outcome = match r.outcome {
            Ok(o) => o,
            Err(e) => {
                out.push(Effect::Warn(format!("Disc: {e}")));
                return;
            }
        };
        let changed = r.playing.as_ref().map(|p| &p.key) != self.playing.as_ref().map(|p| &p.key);
        self.playing = r.playing;
        match outcome {
            Outcome::Play { from, until } => {
                self.still = None;
                self.settle = false;
                self.until = Some(until as i64);
                if let Cmd::Seeked(_) = r.cause {
                    // The user moved: only where playback stops changes.
                    return;
                }
                let Some(p) = &self.playing else { return };
                self.last_frame = from as i64;
                if changed || self.key.as_ref() != Some(&p.key) {
                    self.key = Some(p.key.clone());
                    out.push(Effect::Open { title: p.title.clone(), from: from as i64, play: true });
                } else {
                    out.push(Effect::Seek { from: from as i64, play: true });
                }
            }
            Outcome::Still(t) => {
                self.until = None;
                self.settle = true;
                self.still = Some(t.map(|s| Instant::now() + Duration::from_secs(s as u64)));
                out.push(Effect::Pause { at: None });
            }
            Outcome::Stopped => {
                self.until = None;
                self.settle = true;
                self.still = None;
                out.push(Effect::Pause { at: None });
            }
            Outcome::Highlight | Outcome::Nothing => {}
        }
    }
}

/// "Now:" for a title opened without the disc's navigation.
fn direct_location(disc: &Disc, t: &Title) -> String {
    if disc.kind == lantern_media::disc::DiscKind::Dcp { t.name.clone() } else { format!("{} (menus not available)", t.name) }
}

impl DiscUi {
    /// The disc's name, while one is open.
    pub fn name(&self) -> String {
        self.active.as_ref().map_or(String::new(), |a| a.disc.name())
    }
}
