//! Editing `settings.toml` in place: the list of settings the settings window shows, and a writer
//! that changes single values without touching the user's comments or anything else.
//!
//! The file stays the one source of truth, with the template's comments as its documentation:
//!
//! - a value is changed where it stands (its comment and position stay);
//! - a value not in the file is added to its table only when it differs from the default (a setting
//!   at its default is never written), and a table that is missing is created;
//! - `[keys]` entries are added, replaced or removed (a key at its default has no line);
//! - nothing is written that does not parse as settings, and a file that does not parse is never
//!   overwritten; the write is atomic (a temporary file next to it, then a rename).

use std::path::Path;

use toml_edit::{DocumentMut, Item, Table, Value};

use crate::settings::{self, Settings};

/// A setting's value as the window edits it.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    List(Vec<f64>),
}

impl Val {
    fn to_toml(&self) -> Value {
        match self {
            Val::Bool(b) => (*b).into(),
            Val::Int(i) => (*i).into(),
            Val::Float(f) => (*f).into(),
            Val::Text(s) => s.as_str().into(),
            Val::List(l) => Value::Array(l.iter().map(|f| Value::from(*f)).collect()),
        }
    }
}

/// How the window edits a setting.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Bool,
    Int { min: i64, max: i64 },
    IntChoice(&'static [i64]),
    Float { min: f64, max: f64 },
    Choice(&'static [&'static str]),
    Folder,
    Text,
    FloatList,
}

/// When a changed setting takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// At once.
    Now,
    /// Read at start-up (or when the next file opens): the window says "after restart".
    Restart,
}

pub struct Field {
    /// `table.key` as in the file.
    pub path: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
    pub apply: Apply,
    pub get: fn(&Settings) -> Val,
}

pub struct Group {
    pub title: &'static str,
    pub fields: Vec<Field>,
}

fn name<T: std::fmt::Debug>(v: T) -> Val {
    // The kebab-case name serde uses for the unit variants (`PlayThrough` -> `play-through`).
    let dbg = format!("{v:?}");
    let mut out = String::new();
    for (i, c) in dbg.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push('-');
        }
        out.extend(c.to_lowercase());
    }
    Val::Text(out)
}

#[rustfmt::skip]
pub fn schema() -> Vec<Group> {
    use Apply::{Now, Restart};
    let f = |path, label, help, kind, apply, get: fn(&Settings) -> Val| Field { path, label, help, kind, apply, get };
    vec![
        Group { title: "Playback", fields: vec![
            f("playback.all_frames", "Show all frames", "On: show every frame, slowing down when storage is slower than the frame rate. Off: keep realtime, skipping frames that come too late (Shift+L toggles it; the start-up default is here).", Kind::Bool, Restart, |s| Val::Bool(s.playback.all_frames)),
            f("playback.gaps", "Gaps in a sequence", "show: a missing-frame picture. skip: play a gapped sequence as one continuous one (Shift+K toggles it; the start-up default is here).", Kind::Choice(&["show", "skip"]), Restart, |s| name(s.playback.gaps)),
            f("playback.keep_playing_on_seek", "Keep playing when clicking the timeline", "On: clicking or dragging on the timeline while playing goes on playing from there. Off: it stops playback.", Kind::Bool, Now, |s| Val::Bool(s.playback.keep_playing_on_seek)),
            f("playback.play_on_open", "Play on open", "Start playing as soon as a file or folder is opened.", Kind::Bool, Now, |s| Val::Bool(s.playback.play_on_open)),
            f("live.watch", "Follow scans in progress", "auto: listen for a minute after opening and keep following while new frames come. always: until closed. off: only when switched on (F5, or the watch button in the bottom bar). The folder is watched with change notifications, never listed again.", Kind::Choice(&["auto", "always", "off"]), Now, |s| name(s.live.watch)),
            f("live.follow", "Follow the newest frame", "On the newest frame, move on to each new one as it comes in; playing forward waits there for the next.", Kind::Bool, Now, |s| Val::Bool(s.live.follow)),
            f("audio.fps", "Frame rate of sound files", "A sound file opened on its own has no frame rate: its frames, timecode (BWF) and stepping use this one. Takes effect with the next sound file opened.", Kind::Float { min: 1.0, max: 120.0 }, Now, |s| Val::Float(s.audio.fps)),
            f("playback.paste_to_jump", "Ctrl+V goes to a pasted frame or timecode", "On: Ctrl+V anywhere in Lantern goes to the frame number (1234) or timecode (01:00:00:00) on the clipboard. Off: only pasting into the frame or timecode field in the bottom bar does.", Kind::Bool, Now, |s| Val::Bool(s.playback.paste_to_jump)),
            f("probe.size", "Pixel probe size (pixels)", "The probe in the bottom bar shows the mean of a square of this size (Shift+P cycles it; P turns the probe on and off, both in Keys).", Kind::IntChoice(&[1, 3, 5, 9, 15]), Now, |s| Val::Int(s.probe.size as i64)),
            f("probe.values", "Pixel probe values", "original: the file's values, 0-1 (Y'CbCr converted to R'G'B'). shown: after the LUT or view transform and exposure, as on screen.", Kind::Choice(&["original", "shown"]), Now, |s| name(s.probe.values)),
            f("marquee.aspects", "Standard aspect ratios", "The marquee names the nearest one; comma separated.", Kind::FloatList, Restart, |s| Val::List(s.marquee.aspects.clone())),
        ]},
        Group { title: "Cache and reading", fields: vec![
            f("cache.ram_mb", "RAM cache (MB)", "0 = automatic (half of the RAM, at most RAM minus 4 GB).", Kind::Int { min: 0, max: 4_194_304 }, Restart, |s| Val::Int(s.cache.ram_mb as i64)),
            f("cache.movie_ram_mb", "RAM cache while a movie is open (MB)", "Never more than the RAM cache; 0 = the same.", Kind::Int { min: 0, max: 4_194_304 }, Restart, |s| Val::Int(s.cache.movie_ram_mb as i64)),
            f("cache.read_threads", "Parallel file reads", "4 fills a 10 GbE link; more did not help on the share.", Kind::Int { min: 1, max: 64 }, Restart, |s| Val::Int(s.cache.read_threads as i64)),
            f("ssd_cache.path", "SSD cache folder", "Local copies of frames read from network drives; empty turns it off.", Kind::Folder, Restart, |s| Val::Text(s.ssd_cache.path.clone())),
            f("ssd_cache.max_gb", "SSD cache size (GB)", "", Kind::Int { min: 1, max: 100_000 }, Restart, |s| Val::Int(s.ssd_cache.max_gb as i64)),
            f("movie.hw_decode", "Hardware decoding of movies", "auto: H.264, H.265 and MPEG-2 on the GPU where it can. off: the CPU only.", Kind::Choice(&["auto", "off"]), Restart, |s| name(s.movie.hw_decode)),
        ]},
        Group { title: "Start-up", fields: vec![
            f("startup.restore", "Start from", "last: panels, scopes, compare settings and view as last left (a LUT is never applied at start: recent ones are in the LUT menu). default: the defaults below every time.", Kind::Choice(&["last", "default"]), Restart, |s| name(s.startup.restore)),
            f("app.single_instance", "Single window", "A second launch hands its file to the running window.", Kind::Bool, Restart, |s| Val::Bool(s.app.single_instance)),
            f("app.full_path_in_title", "Full path in the title bar", "On: the window title shows the folder and file (or sequence) open. Off: only the name.", Kind::Bool, Now, |s| Val::Bool(s.app.full_path_in_title)),
            f("lut.folder", "LUT folder", "The LUT menu lists the .cube and .3dl files in it.", Kind::Folder, Restart, |s| Val::Text(s.lut.folder.clone())),
        ]},
        Group { title: "Key map", fields: vec![
            f("app.keymap", "Keys", "lantern: Lantern's keys. classic: the keys of earlier versions; functions that came later may have none there (Ctrl+K finds them). Keys you changed yourself stay as you set them.", Kind::Choice(&["lantern", "classic"]), Now, |s| name(s.app.keymap)),
        ]},
        Group { title: "Scope defaults", fields: vec![
            f("scopes.histogram", "Histogram", "", Kind::Bool, Restart, |s| Val::Bool(s.scopes.histogram)),
            f("scopes.waveform", "Waveform", "", Kind::Bool, Restart, |s| Val::Bool(s.scopes.waveform)),
            f("scopes.vectorscope", "Vectorscope", "", Kind::Bool, Restart, |s| Val::Bool(s.scopes.vectorscope)),
            f("scopes.measure", "Measure", "raw: the frame's own values. displayed: after LUT, view and exposure.", Kind::Choice(&["raw", "displayed"]), Restart, |s| name(s.scopes.measure)),
            f("scopes.marquee", "Measure only the marquee", "When one is drawn.", Kind::Bool, Restart, |s| Val::Bool(s.scopes.marquee)),
            f("scopes.waveform_mode", "Waveform mode", "", Kind::Choice(&["luma", "rgb", "parade"]), Restart, |s| name(s.scopes.waveform_mode)),
            f("scopes.vectorscope_zoom", "Vectorscope zoom", "", Kind::IntChoice(&[1, 2, 4, 8]), Restart, |s| Val::Int(s.scopes.vectorscope_zoom as i64)),
        ]},
        Group { title: "Compare defaults", fields: vec![
            f("compare.b_through_lut", "B goes through A's LUT", "Otherwise B gets its own view transform.", Kind::Bool, Restart, |s| Val::Bool(s.compare.b_through_lut)),
            f("compare.difference_gain", "Difference gain", "1, 2, 4 … 64.", Kind::Float { min: 1.0, max: 64.0 }, Restart, |s| Val::Float(s.compare.difference_gain as f64)),
            f("compare.threshold", "Difference threshold", "0 to 1, for marking the pixels above it.", Kind::Float { min: 0.0, max: 1.0 }, Restart, |s| Val::Float(s.compare.threshold as f64)),
        ]},
        Group { title: "Sequence check", fields: vec![
            f("check.when", "Run the check", "on-demand: when asked (F7 or the Check panel). on-open: by itself once a sequence is listed.", Kind::Choice(&["on-demand", "on-open"]), Now, |s| name(s.check.when)),
            f("check.level", "What it looks at", "quick: the folder listing only (missing frames, empty files, other file sizes). full: also the header of every DPX file (cut-off files, other size or bit depth, timecode and keycode jumps).", Kind::Choice(&["quick", "full"]), Now, |s| name(s.check.level)),
        ]},
        Group { title: "Markers", fields: vec![
            f("markers.folder", "Markers folder", "Empty: %APPDATA%\\Lantern\\markers. Takes effect with the next file you open.", Kind::Folder, Now, |s| Val::Text(s.markers.folder.clone())),
            f("markers.start_tc", "Timecode of the first frame", "For Resolve, when the files have none (HH:MM:SS:FF).", Kind::Text, Now, |s| Val::Text(s.markers.start_tc.clone())),
            f("markers.csv_separator", "CSV separator", "\";\" is what Excel expects in German-speaking countries.", Kind::Choice(&[";", ","]), Now, |s| Val::Text(s.markers.csv_separator.clone())),
            f("markers.show_on_timeline", "Show markers on the timeline", "", Kind::Bool, Now, |s| Val::Bool(s.markers.show_on_timeline)),
        ]},
        Group { title: "Updates", fields: vec![
            f("update.check", "Look for updates at the start", "Asks GitHub once, a few seconds after the start, whether there is a newer version. Nothing is installed by itself.", Kind::Bool, Restart, |s| Val::Bool(s.update.check)),
            f("update.folder", "Release folder", "For updates inside your own network: Lantern looks in this folder instead of on GitHub, also every 4 hours. Usually empty.", Kind::Folder, Restart, |s| Val::Text(s.update.folder.clone())),
        ]},
    ]
}

/// The environment variable that overrides a setting, if there is one.
pub fn env_override(path: &str) -> Option<&'static str> {
    match path {
        "cache.ram_mb" => Some("LANTERN_CACHE_MB"),
        "cache.read_threads" => Some("LANTERN_IO_THREADS"),
        _ => None,
    }
}

/// Same value (floats compared loosely: they went through text).
pub fn same(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Float(x), Val::Float(y)) => (x - y).abs() < 1e-9,
        (Val::List(x), Val::List(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| (x - y).abs() < 1e-9),
        _ => a == b,
    }
}

/// One change to `[keys]`: the action's keys, or `None` to go back to the default (no line).
pub type KeyEdit = (String, Option<Vec<String>>);

fn table<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut Table, String> {
    if !doc.contains_key(name) {
        doc[name] = Item::Table(Table::new());
    }
    doc[name].as_table_mut().ok_or_else(|| format!("[{name}] is not a table in settings.toml"))
}

/// Replace a value, keeping the comment on its line.
fn replace_value(item: &mut Item, new: Value) {
    match item.as_value_mut() {
        Some(old) => {
            let decor = old.decor().clone();
            *old = new;
            *old.decor_mut() = decor;
        }
        None => *item = Item::Value(new),
    }
}

/// Apply changes to the text of a settings file. `defaults` says what each setting's default is
/// (a value equal to it is not added to a file that does not have it).
pub fn apply_edits(text: &str, edits: &[(String, Val)], keys: &[KeyEdit], defaults: &Settings) -> Result<String, String> {
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("settings.toml does not parse: {e}"))?;
    let schema = schema();
    for (path, val) in edits {
        let field = schema.iter().flat_map(|g| &g.fields).find(|f| f.path == path.as_str()).ok_or_else(|| format!("no setting {path}"))?;
        let (tab, key) = path.split_once('.').ok_or_else(|| format!("bad path {path}"))?;
        let is_default = same(val, &(field.get)(defaults));
        let exists = doc.get(tab).and_then(Item::as_table).is_some_and(|t| t.contains_key(key));
        if !exists && is_default {
            continue;
        }
        let t = table(&mut doc, tab)?;
        match t.get_mut(key) {
            Some(item) => replace_value(item, val.to_toml()),
            None => {
                t.insert(key, Item::Value(val.to_toml()));
            }
        }
    }
    for (action, chords) in keys {
        match chords {
            Some(c) => {
                let t = table(&mut doc, "keys")?;
                let v: Value = if c.len() == 1 { c[0].as_str().into() } else { Value::Array(c.iter().map(|s| Value::from(s.as_str())).collect()) };
                match t.get_mut(action) {
                    Some(item) => replace_value(item, v),
                    None => {
                        t.insert(action, Item::Value(v));
                    }
                }
            }
            None => {
                if let Some(t) = doc.get_mut("keys").and_then(Item::as_table_mut) {
                    t.remove(action);
                }
            }
        }
    }
    let out = doc.to_string();
    settings::parse(&out).map_err(|e| format!("that would not be valid settings: {e}"))?;
    Ok(out)
}

/// Read `path` (the template if it does not exist), apply the changes and write the result
/// atomically. Returns the settings now in the file.
pub fn write_edits(path: &Path, edits: &[(String, Val)], keys: &[KeyEdit]) -> Result<Settings, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => settings::TEMPLATE.to_string(),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let out = apply_edits(&text, edits, keys, &Settings::default())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &out).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })?;
    settings::parse(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_fields() -> Vec<Field> {
        schema().into_iter().flat_map(|g| g.fields).collect()
    }

    /// A valid value different from the default.
    fn other(f: &Field, default: &Val) -> Val {
        match (f.kind, default) {
            (Kind::Bool, Val::Bool(b)) => Val::Bool(!b),
            (Kind::Int { min, max }, Val::Int(i)) => Val::Int(if *i < max { i + 1 } else { min.max(i - 1) }),
            (Kind::IntChoice(c), Val::Int(i)) => Val::Int(*c.iter().find(|x| *x != i).unwrap()),
            (Kind::Float { max, .. }, Val::Float(x)) => Val::Float(if *x < max { max } else { 0.5 }),
            (Kind::Choice(c), Val::Text(t)) => Val::Text(c.iter().find(|x| **x != t.as_str()).unwrap().to_string()),
            (Kind::Folder | Kind::Text, Val::Text(t)) => Val::Text(format!("{t}x")),
            (Kind::FloatList, Val::List(l)) => Val::List(l.iter().map(|x| x + 0.01).chain([3.0]).collect()),
            (k, v) => panic!("{k:?} does not fit {v:?}"),
        }
    }

    #[test]
    fn the_schema_and_the_template_list_the_same_settings() {
        // Every setting key in the template (a line `key = value` under a `[table]`) has a field,
        // and every field is in the template.
        let mut table = String::new();
        let mut in_template = Vec::new();
        for line in settings::TEMPLATE.lines() {
            let l = line.trim();
            if let Some(t) = l.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
                table = t.to_string();
            } else if !l.starts_with('#') && table != "keys" && let Some((k, _)) = l.split_once('=') {
                in_template.push(format!("{table}.{}", k.trim()));
            }
        }
        let mut in_schema: Vec<String> = all_fields().iter().map(|f| f.path.to_string()).collect();
        in_template.sort();
        in_schema.sort();
        assert_eq!(in_schema, in_template);
    }

    #[test]
    fn defaults_are_the_defaults() {
        let d = Settings::default();
        let parsed = settings::parse(settings::TEMPLATE).unwrap();
        for f in all_fields() {
            assert!(same(&(f.get)(&d), &(f.get)(&parsed)), "{}", f.path);
        }
    }

    #[test]
    fn every_setting_round_trips_through_the_writer() {
        let d = Settings::default();
        for f in all_fields() {
            let default = (f.get)(&d);
            let v = other(&f, &default);
            // Into the template (the key is in the file) and into an empty file (it is not).
            for text in [settings::TEMPLATE, ""] {
                let out = apply_edits(text, &[(f.path.to_string(), v.clone())], &[], &d).unwrap_or_else(|e| panic!("{}: {e}", f.path));
                assert!(same(&(f.get)(&settings::parse(&out).unwrap()), &v), "{}: {out}", f.path);
                // And back to the default.
                let back = apply_edits(&out, &[(f.path.to_string(), default.clone())], &[], &d).unwrap();
                assert!(same(&(f.get)(&settings::parse(&back).unwrap()), &default), "{}", f.path);
            }
        }
    }

    #[test]
    fn comments_and_the_rest_of_the_file_stay() {
        let text = "# my notes\n[cache]\nram_mb = 0 # keep this\nread_threads = 4\n\n[keys]\n# play = \"Space\"\nfit = \"Ctrl+F\"\n";
        let out = apply_edits(text, &[("cache.ram_mb".into(), Val::Int(8192))], &[], &Settings::default()).unwrap();
        assert_eq!(out, "# my notes\n[cache]\nram_mb = 8192 # keep this\nread_threads = 4\n\n[keys]\n# play = \"Space\"\nfit = \"Ctrl+F\"\n");
        // A setting at its default that is not in the file adds nothing.
        let same_again = apply_edits(text, &[("probe.size".into(), Val::Int(9))], &[], &Settings::default()).unwrap();
        assert_eq!(same_again, text);
        // A new table is created for a non-default value.
        let added = apply_edits(text, &[("probe.size".into(), Val::Int(5))], &[], &Settings::default()).unwrap();
        assert!(added.contains("[probe]") && added.contains("size = 5") && added.starts_with(text.trim_end()), "{added}");
    }

    #[test]
    fn key_entries_are_added_replaced_and_removed() {
        let d = Settings::default();
        let text = "[keys]\n# play = \"Space\"\n";
        let one = apply_edits(text, &[], &[("fit".into(), Some(vec!["Ctrl+F".into()]))], &d).unwrap();
        assert!(one.contains("fit = \"Ctrl+F\"") && one.contains("# play = \"Space\""), "{one}");
        let two = apply_edits(&one, &[], &[("fit".into(), Some(vec!["F".into(), "G".into()]))], &d).unwrap();
        assert!(two.contains("fit = [\"F\", \"G\"]"), "{two}");
        let gone = apply_edits(&two, &[], &[("fit".into(), None)], &d).unwrap();
        assert_eq!(settings::parse(&gone).unwrap().keys.len(), 0, "{gone}");
        // No [keys] table yet.
        let fresh = apply_edits("", &[], &[("fit".into(), Some(vec!["X".into()]))], &d).unwrap();
        assert_eq!(settings::parse(&fresh).unwrap().key_overrides()["fit"], vec!["X".to_string()]);
    }

    #[test]
    fn a_broken_file_is_not_touched_and_bad_values_are_refused() {
        let d = Settings::default();
        assert!(apply_edits("[cache\nram_mb = ", &[("cache.ram_mb".into(), Val::Int(1))], &[], &d).is_err());
        // A value the settings do not accept (an enum name that does not exist).
        assert!(apply_edits("", &[("playback.gaps".into(), Val::Text("nonsense".into()))], &[], &d).is_err());
        assert!(apply_edits("", &[("no.such".into(), Val::Int(1))], &[], &d).is_err());
    }

    #[test]
    fn writing_a_file_is_atomic_and_creates_it_from_the_template() {
        let dir = std::env::temp_dir().join(format!("lantern-settings-edit-{}", std::process::id()));
        let path = dir.join("settings.toml");
        let s = write_edits(&path, &[("probe.size".into(), Val::Int(15))], &[]).unwrap();
        assert_eq!(s.probe.size, 15);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Lantern settings."), "the template is the base");
        assert!(!path.with_extension("toml.tmp").exists());
        // A broken file stays as it is.
        std::fs::write(&path, "[cache\n").unwrap();
        assert!(write_edits(&path, &[("probe.size".into(), Val::Int(3))], &[]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[cache\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
