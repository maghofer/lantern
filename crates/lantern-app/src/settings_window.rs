//! The settings window: every setting in `settings.toml` and every key, editable.
//!
//! The file stays the one source of truth (see `settings_edit.rs`): the window reads it when it
//! opens, and a change is written into it, with its comments kept, a moment after the last edit.
//! Reading and writing run on threads, so the UI never waits on the file. What a change affects
//! at once is applied by the app from the settings this window hands back; the rest says "after
//! restart".

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use egui::{RichText, Ui};

use crate::keymap::{Action, Chord, Keymap};
use crate::settings::{self, Settings};
use crate::settings_edit::{self as edit, Apply, Field, Group, KeyEdit, Kind, Val};
use crate::update::open_in_explorer;

/// An edit is written once it has stood this long (dragging a value writes once).
const WRITE_AFTER: Duration = Duration::from_millis(350);

enum Io {
    Loaded(Result<Settings, String>),
    Written(Result<Settings, String>),
    Folder(&'static str, String),
}

enum Load {
    Idle,
    Loading,
    Ready,
    /// The file does not parse: shown, and nothing is written over it.
    Broken(String),
}

pub struct SettingsWindow {
    open: bool,
    load: Load,
    schema: Vec<Group>,
    defaults: Settings,
    values: HashMap<&'static str, Val>,
    /// Text being typed for list settings (valid or not).
    list_text: HashMap<&'static str, String>,
    pending: BTreeMap<String, Val>,
    key_pending: BTreeMap<String, Option<Vec<String>>>,
    dirty: Option<Instant>,
    writing: bool,
    key_chords: BTreeMap<Action, Vec<Chord>>,
    default_keys: Keymap,
    capture: Option<Action>,
    status: Option<(String, bool)>,
    filter: String,
    tx: Sender<Io>,
    rx: Receiver<Io>,
    /// The file dialog, for Browse….
    picker: Option<crate::open_browser::Picker>,
    /// For Check now.
    updates: Option<crate::update::Checker>,
}

fn file_path() -> Option<PathBuf> {
    settings::default_path()
}

fn list_to_text(l: &[f64]) -> String {
    l.iter().map(|x| format!("{x}")).collect::<Vec<_>>().join(", ")
}

fn text_to_list(t: &str) -> Option<Vec<f64>> {
    let v: Vec<f64> = t.split([',', ';', ' ']).filter(|s| !s.is_empty()).map(|s| s.parse::<f64>().ok().filter(|x| x.is_finite() && *x > 0.0)).collect::<Option<_>>()?;
    (!v.is_empty()).then_some(v)
}

impl SettingsWindow {
    pub fn new() -> SettingsWindow {
        let (tx, rx) = channel();
        SettingsWindow {
            open: false,
            load: Load::Idle,
            schema: edit::schema(),
            defaults: Settings::default(),
            values: HashMap::new(),
            list_text: HashMap::new(),
            pending: BTreeMap::new(),
            key_pending: BTreeMap::new(),
            dirty: None,
            writing: false,
            key_chords: BTreeMap::new(),
            default_keys: Keymap::default(),
            capture: None,
            status: None,
            filter: String::new(),
            tx,
            rx,
            picker: None,
            updates: None,
        }
    }

    pub fn set_picker(&mut self, picker: crate::open_browser::Picker) {
        self.picker = Some(picker);
    }

    pub fn set_update_checker(&mut self, checker: crate::update::Checker) {
        self.updates = Some(checker);
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Is the window waiting for a key to bind? The app then leaves keys alone.
    pub fn capturing(&self) -> bool {
        self.open && self.capture.is_some()
    }

    pub fn toggle(&mut self, ctx: &egui::Context) {
        if self.open {
            self.close();
        } else {
            self.open(ctx);
        }
    }

    fn close(&mut self) {
        self.open = false;
        self.capture = None;
    }

    pub fn open(&mut self, ctx: &egui::Context) {
        self.open = true;
        self.load = Load::Loading;
        self.status = None;
        self.filter.clear();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = match file_path() {
                None => Err("APPDATA is not set".to_string()),
                Some(p) => match std::fs::read_to_string(&p) {
                    Ok(t) => settings::parse(&t),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
                    Err(e) => Err(format!("could not read {}: {e}", p.display())),
                },
            };
            let _ = tx.send(Io::Loaded(r));
            ctx.request_repaint();
        });
    }

    fn load_values(&mut self, s: &Settings) {
        self.values.clear();
        for f in self.schema.iter().flat_map(|g| &g.fields) {
            let v = (f.get)(s);
            if let Val::List(l) = &v {
                self.list_text.insert(f.path, list_to_text(l));
            }
            self.values.insert(f.path, v);
        }
        self.load_keys(s);
    }

    /// The keys in use, and those of the key map chosen (what "Reset" goes back to).
    fn load_keys(&mut self, s: &Settings) {
        let km = Keymap::with_overrides(s.app.keymap, &s.key_overrides(), &mut Vec::new());
        self.key_chords = Action::ALL.iter().map(|a| (*a, km.chords(*a).to_vec())).collect();
        self.default_keys = Keymap::of(s.app.keymap);
    }

    fn touch(&mut self) {
        self.dirty = Some(Instant::now());
        self.status = None;
    }

    fn write_now(&mut self, ctx: &egui::Context) {
        self.dirty = None;
        self.writing = true;
        let edits: Vec<(String, Val)> = std::mem::take(&mut self.pending).into_iter().collect();
        let keys: Vec<KeyEdit> = std::mem::take(&mut self.key_pending).into_iter().collect();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = match file_path() {
                Some(p) => edit::write_edits(&p, &edits, &keys),
                None => Err("APPDATA is not set".into()),
            };
            let _ = tx.send(Io::Written(r));
            ctx.request_repaint();
        });
    }

    /// Draw the window and run what its threads delivered. Returns the settings now in the file
    /// after a write, for the app to apply what takes effect at once.
    pub fn update(&mut self, ctx: &egui::Context) -> Option<Settings> {
        let mut applied = None;
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Io::Loaded(Ok(s)) => {
                    self.load_values(&s);
                    self.load = Load::Ready;
                }
                Io::Loaded(Err(e)) => self.load = Load::Broken(e),
                Io::Written(r) => {
                    self.writing = false;
                    match r {
                        Ok(mut s) => {
                            // The key map may be another one now (a key changed meanwhile is still
                            // to be written, and comes back with that).
                            if self.key_pending.is_empty() {
                                self.load_keys(&s);
                            }
                            s.apply_env(|k| std::env::var(k).ok(), &mut Vec::new());
                            applied = Some(s);
                            self.status = Some(("Saved".into(), false));
                        }
                        Err(e) => self.status = Some((e, true)),
                    }
                }
                Io::Folder(path, dir) => {
                    self.values.insert(path, Val::Text(dir.clone()));
                    self.pending.insert(path.to_string(), Val::Text(dir));
                    self.touch();
                }
            }
        }
        if let Some(t) = self.dirty
            && !self.writing
            && matches!(self.load, Load::Ready)
        {
            if t.elapsed() >= WRITE_AFTER {
                self.write_now(ctx);
            } else {
                ctx.request_repaint_after(WRITE_AFTER);
            }
        }
        if !self.open {
            return applied;
        }
        // Binding a key: the next key press (Escape cancels).
        if let Some(action) = self.capture {
            let hit = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => Some(Chord::pressed(*key, *physical_key, *modifiers)),
                    _ => None,
                })
            });
            if let Some(chord) = hit {
                self.capture = None;
                if chord.key != egui::Key::Escape {
                    self.bind(action, chord);
                }
            }
        }

        let mut open = self.open;
        egui::Window::new(format!("Settings — Lantern {}", crate::update::VERSION))
            .open(&mut open)
            .default_size([600.0, 660.0])
            .min_size([460.0, 320.0])
            .vscroll(false)
            .show(ctx, |ui| self.contents(ui, ctx));
        if !open {
            self.close();
        }
        applied
    }

    fn contents(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        match &self.load {
            Load::Idle | Load::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading settings.toml…");
                });
                return;
            }
            Load::Broken(e) => {
                ui.colored_label(crate::theme::ERROR_TEXT, format!("settings.toml could not be read: {e}"));
                ui.label("It is left as it is. Fix it in an editor, then open this window again.");
                if ui.button("Open settings.toml").clicked() {
                    open_in_editor();
                }
                return;
            }
            Load::Ready => {}
        }
        ui.horizontal(|ui| {
            if let Some(p) = file_path() {
                ui.label(RichText::new(p.display().to_string()).small().weak());
            }
            if ui.small_button("Open file").on_hover_text("Edit settings.toml in Notepad; comments there explain every setting").clicked() {
                open_in_editor();
            }
        });
        if self.dirty.is_some() || self.writing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Saving…").small().color(crate::theme::ACCENT_TEXT));
            });
        } else {
            match &self.status {
                Some((t, true)) => {
                    ui.colored_label(crate::theme::ERROR_TEXT, t);
                }
                Some((t, false)) => {
                    ui.label(RichText::new(t).small().color(crate::theme::OK_TEXT));
                }
                None => {
                    ui.label(RichText::new("Changes are saved as you make them. Greyed: set by an environment variable.").small().weak());
                }
            }
        }
        ui.horizontal(|ui| {
            let reserve = if self.filter.is_empty() { 0.0 } else { 26.0 };
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Search settings and keys…").desired_width((ui.available_width() - reserve).max(120.0)));
            if !self.filter.is_empty() && ui.small_button("×").on_hover_text("Clear search").clicked() {
                self.filter.clear();
            }
        });
        ui.separator();
        let q = self.filter.trim().to_lowercase();
        let filtering = !q.is_empty();
        let mut any_shown = false;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for gi in 0..self.schema.len() {
                let title = self.schema[gi].title;
                let group_match = !filtering || title.to_lowercase().contains(&q);
                let fields: Vec<usize> = (0..self.schema[gi].fields.len())
                    .filter(|&fi| {
                        group_match
                            || self.schema[gi].fields[fi].label.to_lowercase().contains(&q)
                            || self.schema[gi].fields[fi].help.to_lowercase().contains(&q)
                            || self.schema[gi].fields[fi].path.to_lowercase().contains(&q)
                    })
                    .collect();
                if fields.is_empty() {
                    continue;
                }
                any_shown = true;
                egui::CollapsingHeader::new(RichText::new(title).strong())
                    .default_open(gi < 2)
                    .open(filtering.then_some(true))
                    .show(ui, |ui| {
                        for fi in fields {
                            self.field_row(ui, gi, fi);
                        }
                        if title == "Updates"
                            && let Some(c) = &self.updates
                        {
                            c.settings_row(ui);
                        }
                    });
            }
            let ft_match = !filtering
                || "file types explorer open with default apps context menu".contains(&q)
                || crate::filetypes::GROUPS.iter().any(|g| g.title.to_lowercase().contains(&q));
            if ft_match {
                any_shown = true;
                egui::CollapsingHeader::new(RichText::new("File types").strong())
                    .default_open(false)
                    .open(filtering.then_some(true))
                    .show(ui, |ui| self.file_types_page(ui));
            }
            let keys_match = !filtering
                || "keys shortcuts keybindings hotkeys".contains(&q)
                || Action::ALL.iter().any(|a| {
                    a.label().to_lowercase().contains(&q)
                        || a.group().to_lowercase().contains(&q)
                        || self.key_chords.get(a).is_some_and(|cs| cs.iter().any(|c| c.to_string().to_lowercase().contains(&q)))
                });
            if keys_match {
                any_shown = true;
                egui::CollapsingHeader::new(RichText::new("Keys").strong())
                    .default_open(false)
                    .open(filtering.then_some(true))
                    .show(ui, |ui| self.keys_page(ui, ctx, &q));
            }
            if !filtering || "about version licences licenses ffmpeg website".contains(&q) {
                any_shown = true;
                egui::CollapsingHeader::new(RichText::new("About").strong())
                    .default_open(false)
                    .open(filtering.then_some(true))
                    .show(ui, about_page);
            }
            if filtering && !any_shown {
                ui.label(RichText::new("No settings or keys match the search.").weak());
            }
        });
    }

    fn field_row(&mut self, ui: &mut Ui, gi: usize, fi: usize) {
        let f: &Field = &self.schema[gi].fields[fi];
        let (path, label, help, kind, apply) = (f.path, f.label, f.help, f.kind, f.apply);
        let default = (f.get)(&self.defaults);
        let Some(mut v) = self.values.get(path).cloned() else { return };
        let locked = edit::env_override(path).filter(|n| std::env::var_os(n).is_some());
        let mut changed = false;
        let mut browse = false;
        let label_w = (ui.available_width() * 0.42).clamp(160.0, 230.0);
        ui.horizontal(|ui| {
            ui.add_enabled_ui(locked.is_none(), |ui| {
                ui.allocate_ui_with_layout(egui::vec2(label_w, ui.spacing().interact_size.y), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(label).wrap());
                });
                match (kind, &mut v) {
                    (Kind::Bool, Val::Bool(b)) => changed |= ui.checkbox(b, "").changed(),
                    (Kind::Int { min, max }, Val::Int(i)) => {
                        let speed = (i.unsigned_abs() as f64 * 0.01).max(1.0);
                        changed |= ui.add(egui::DragValue::new(i).range(min..=max).speed(speed)).changed();
                    }
                    (Kind::IntChoice(c), Val::Int(i)) => {
                        egui::ComboBox::from_id_salt(path).selected_text(i.to_string()).width(70.0).show_ui(ui, |ui| {
                            for x in c {
                                changed |= ui.selectable_value(i, *x, x.to_string()).changed();
                            }
                        });
                    }
                    (Kind::Float { min, max }, Val::Float(x)) => {
                        changed |= ui.add(egui::DragValue::new(x).range(min..=max).speed((max - min) * 0.005).max_decimals(4)).changed();
                    }
                    (Kind::Choice(c), Val::Text(s)) => {
                        egui::ComboBox::from_id_salt(path).selected_text(s.as_str()).width(120.0).show_ui(ui, |ui| {
                            for x in c {
                                changed |= ui.selectable_value(s, x.to_string(), *x).changed();
                            }
                        });
                    }
                    (Kind::Folder, Val::Text(s)) => {
                        changed |= ui.add(egui::TextEdit::singleline(s).desired_width(210.0)).changed();
                        browse = ui.small_button("Browse…").clicked();
                    }
                    (Kind::Text, Val::Text(s)) => changed |= ui.add(egui::TextEdit::singleline(s).desired_width(120.0)).changed(),
                    (Kind::FloatList, Val::List(l)) => {
                        let text = self.list_text.entry(path).or_default();
                        let r = ui.add(egui::TextEdit::singleline(text).desired_width(210.0));
                        if r.changed() {
                            match text_to_list(text) {
                                Some(new) => {
                                    *l = new;
                                    changed = true;
                                }
                                None => self.status = Some(("Aspect ratios: numbers above 0, separated by commas".into(), true)),
                            }
                        }
                    }
                    _ => {}
                }
            });
            if let Some(n) = locked {
                ui.label(RichText::new(format!("set by {n}")).small().weak());
            } else if !edit::same(&v, &default) && ui.small_button("Reset").on_hover_text("Back to the default").clicked() {
                v = default.clone();
                if let Val::List(l) = &v {
                    self.list_text.insert(path, list_to_text(l));
                }
                changed = true;
            }
            if apply == Apply::Restart {
                ui.label(RichText::new("after restart").small().weak());
            }
        });
        if !help.is_empty() {
            ui.label(RichText::new(help).small().weak());
        }
        if browse && let Some(picker) = &self.picker {
            let tx = self.tx.clone();
            let ctx = ui.ctx().clone();
            let current = match &v {
                Val::Text(s) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
                _ => None,
            };
            picker.request(crate::open_browser::Request {
                title: format!("{label} folder"),
                mode: crate::open_browser::Mode::Folder,
                key: "settings",
                start: current,
                fallback: None,
                on_pick: Box::new(move |d| {
                    let _ = tx.send(Io::Folder(path, d.to_string_lossy().into_owned()));
                    ctx.request_repaint();
                }),
            });
        }
        if changed {
            self.values.insert(path, v.clone());
            self.pending.insert(path.to_string(), v);
            self.touch();
        }
        ui.add_space(6.0);
    }

    // --- File types ----------------------------------------------------------------------------

    /// Which files Lantern opens when double-clicked, and its Explorer menu entries, for this user
    /// (what the installer's checkboxes do, for a copy that was not installed or a later change).
    fn file_types_page(&mut self, ui: &mut Ui) {
        use crate::filetypes::{CLASSES, GROUPS, context_menu_on, is_default, set_context_menu, set_default};
        let Ok(exe) = std::env::current_exe() else {
            ui.label("The program's own path is not known.");
            return;
        };
        ui.label(RichText::new("Lantern is always offered under \"Open with\". Ticked: it is the program a double-click uses. Windows keeps a choice you made yourself in Windows Settings (Default apps) over this.").small().weak());
        let mut result: Result<(), String> = Ok(());
        for g in GROUPS {
            let mut on = is_default(CLASSES, g);
            if ui.checkbox(&mut on, g.title).changed() {
                result = set_default(CLASSES, g, on, &exe);
            }
        }
        let mut menu = context_menu_on(CLASSES);
        if ui.checkbox(&mut menu, "Explorer menu: \"Open with Lantern\" on files, \"Open sequence in Lantern\" on folders").changed() {
            result = set_context_menu(CLASSES, menu, &exe);
        }
        if let Err(e) = result {
            self.status = Some((e, true));
        }
        ui.label(RichText::new(exe.display().to_string()).small().weak());
    }

    // --- Keys ---------------------------------------------------------------------------------

    fn keys_page(&mut self, ui: &mut Ui, _ctx: &egui::Context, filter: &str) {
        ui.label(RichText::new("Click a key, then press the new one (Esc cancels). An action has one key here; give it several in settings.toml.").small().weak());
        if let Some(a) = self.capture {
            ui.label(RichText::new(format!("Press a new key for \"{}\" (Esc to cancel)…", a.label())).color(crate::theme::ACCENT_TEXT).strong());
        }
        let show_all = filter.is_empty() || "keys shortcuts keybindings hotkeys".contains(filter);
        let mut group = "";
        let mut reset: Option<Action> = None;
        let mut start: Option<Action> = None;
        for a in Action::ALL {
            let chords = self.key_chords.get(a).cloned().unwrap_or_default();
            let chord_text = if chords.is_empty() {
                "–".to_string()
            } else {
                chords.iter().map(Chord::to_string).collect::<Vec<_>>().join(" / ")
            };
            if !show_all
                && !a.label().to_lowercase().contains(filter)
                && !a.group().to_lowercase().contains(filter)
                && !chord_text.to_lowercase().contains(filter)
            {
                continue;
            }
            if a.group() != group {
                group = a.group();
                ui.add_space(6.0);
                ui.label(RichText::new(group).strong());
            }
            let is_default = chords == self.default_keys.chords(*a);
            ui.horizontal(|ui| {
                ui.label(a.label());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !is_default && ui.small_button("Reset").on_hover_text("Back to the default key").clicked() {
                        reset = Some(*a);
                    }
                    let text = if self.capture == Some(*a) { "Press a key…".to_string() } else { chord_text };
                    if ui.selectable_label(self.capture == Some(*a), RichText::new(text).monospace()).clicked() {
                        start = Some(*a);
                    }
                });
            });
        }
        if let Some(a) = reset {
            let d = self.default_keys.chords(a).to_vec();
            // A default key another action took over (an override of its own) stays with that one.
            self.key_chords.insert(a, d);
            self.key_pending.insert(a.name().to_string(), None);
            self.touch();
        }
        if let Some(a) = start {
            self.capture = if self.capture == Some(a) { None } else { Some(a) };
        }
    }

    fn bind(&mut self, action: Action, chord: Chord) {
        // A key another action has is refused: it would silently take it away.
        if let Some((other, _)) = self.key_chords.iter().find(|(a, cs)| **a != action && cs.contains(&chord)) {
            self.status = Some((format!("{chord} is already {}: change that one first", other.label()), true));
            return;
        }
        self.key_chords.insert(action, vec![chord]);
        let is_default = self.default_keys.chords(action) == [chord];
        self.key_pending.insert(action.name().to_string(), if is_default { None } else { Some(vec![chord.to_string()]) });
        self.touch();
    }
}

/// What Lantern is made with. The LGPL asks for the note on FFmpeg.
fn about_page(ui: &mut Ui) {
    ui.label(format!("Lantern {}, MIT or Apache 2.0 licence, at your option.", crate::update::VERSION));
    ui.label(
        "Movies and sound are decoded by FFmpeg (ffmpeg.org), used under the GNU Lesser General Public License 2.1 or later. \
         Its DLLs are separate files and may be replaced; their source is offered with each release of Lantern.",
    );
    ui.label("Lantern also uses many Rust packages and the fonts Ubuntu Light and Hack. The installer puts all licence texts in the \"licenses\" folder next to the program.");
    ui.horizontal(|ui| {
        let website = format!("https://github.com/{}", crate::update::REPOSITORY);
        if ui.button("Website").on_hover_text(&website).clicked() {
            open_in_explorer(website.as_ref());
        }
        // Only an installed Lantern has the folder. Asked only while this part is open.
        if let Some(dir) = licenses_dir()
            && ui.button("Licence texts").on_hover_text(dir.display().to_string()).clicked()
        {
            open_in_explorer(dir.as_os_str());
        }
    });
}

/// The licence texts next to the running program, if they are there.
fn licenses_dir() -> Option<PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| Some(std::env::current_exe().ok()?.with_file_name("licenses")).filter(|d| d.is_dir())).clone()
}

fn open_in_editor() {
    if let Some(p) = file_path() {
        let _ = std::process::Command::new("notepad.exe").arg(p).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_key_survives_being_written_and_read_back() {
        let km = Keymap::default();
        for a in Action::ALL {
            for c in km.chords(*a) {
                assert_eq!(Chord::parse(&c.to_string()).as_ref(), Ok(c), "{} {c}", a.name());
            }
        }
    }

    #[test]
    fn aspect_list_text() {
        assert_eq!(text_to_list("1.33, 1.37 2.39"), Some(vec![1.33, 1.37, 2.39]));
        assert_eq!(text_to_list(""), None);
        assert_eq!(text_to_list("1.33, abc"), None);
        assert_eq!(text_to_list("0, 1"), None);
        assert_eq!(list_to_text(&[1.33, 2.0]), "1.33, 2");
    }
}
