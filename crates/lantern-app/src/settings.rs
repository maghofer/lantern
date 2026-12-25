//! User settings from `%APPDATA%\Lantern\settings.toml`.
//!
//! Read once at start-up (a small local file, well under a millisecond). A missing file is
//! created from [`TEMPLATE`] so users have something to edit. A file that does not parse never
//! stops Lantern: it falls back to the defaults and the problem shows in the top bar.
//! Environment variables (`LANTERN_CACHE_MB`, `LANTERN_IO_THREADS`) override the file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub cache: CacheSettings,
    pub app: AppSettings,
    pub playback: PlaybackSettings,
    pub movie: MovieSettings,
    pub audio: AudioSettings,
    pub live: LiveSettings,
    pub ssd_cache: SsdCacheSettings,
    pub lut: LutSettings,
    pub marquee: MarqueeSettings,
    pub probe: ProbeSettings,
    pub startup: StartupSettings,
    pub scopes: ScopeSettings,
    pub compare: CompareSettings,
    pub markers: MarkerSettings,
    pub check: CheckSettings,
    pub update: UpdateSettings,
    /// Key overrides: action name -> key or list of keys (checked by the key map, which warns
    /// about unknown names and keys).
    pub keys: BTreeMap<String, KeyList>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum KeyList {
    One(String),
    Many(Vec<String>),
}

impl Settings {
    /// `[keys]` as lists.
    pub fn key_overrides(&self) -> BTreeMap<String, Vec<String>> {
        self.keys
            .iter()
            .map(|(k, v)| {
                let list = match v {
                    KeyList::One(s) => vec![s.clone()],
                    KeyList::Many(l) => l.clone(),
                };
                (k.clone(), list)
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SsdCacheSettings {
    /// Folder for local copies of frames read from network drives; empty turns the cache off.
    pub path: String,
    /// Size cap in GB.
    pub max_gb: u64,
}

impl Default for SsdCacheSettings {
    fn default() -> Self {
        Self { path: String::new(), max_gb: 500 }
    }
}

impl SsdCacheSettings {
    /// The folder, if the SSD cache is on.
    pub fn dir(&self) -> Option<std::path::PathBuf> {
        let p = self.path.trim();
        (!p.is_empty()).then(|| p.into())
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_gb.saturating_mul(1 << 30)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LutSettings {
    /// Folder whose `.cube` / `.3dl` files (and those in subfolders) the LUT menu lists.
    pub folder: String,
}

impl LutSettings {
    pub fn dir(&self) -> Option<PathBuf> {
        let p = self.folder.trim();
        (!p.is_empty()).then(|| p.into())
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProbeSettings {
    /// Pixels averaged by the probe: a square of this size (one of `probe::SIZES`).
    pub size: u32,
    /// The values in the bottom bar: the file's own (0-1) or those on screen.
    pub values: ProbeValues,
}

impl Default for ProbeSettings {
    fn default() -> Self {
        Self { size: 9, values: ProbeValues::Original }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeValues {
    /// The file's values, 0-1 (Y'CbCr: converted to R'G'B'; half/float: as stored).
    #[default]
    Original,
    /// After the LUT or view transform and exposure (before the clamp to 0..1).
    Shown,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MarqueeSettings {
    /// Standard aspect ratios (display width / height): the marquee names the nearest one, and
    /// Shift while drawing locks to the one picked in the marquee window.
    pub aspects: Vec<f64>,
}

impl Default for MarqueeSettings {
    fn default() -> Self {
        Self { aspects: vec![1.33, 1.37, 1.66, 1.78, 1.85, 2.39] }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheSettings {
    /// RAM cache budget in MB; 0 means automatic.
    pub ram_mb: u64,
    /// RAM cache in MB while a movie is open (at most `ram_mb`). Movies decode quickly, so
    /// a few seconds ahead are enough; filling half the RAM with decoded frames bought nothing.
    /// 0: no separate cap.
    pub movie_ram_mb: u64,
    /// Parallel file reads.
    pub read_threads: usize,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlaybackSettings {
    /// Start-up default of "Show all frames": every frame, slowing down with slow storage. Off:
    /// realtime, dropping frames that would come too late.
    pub all_frames: bool,
    /// The play mode of earlier versions ("play-through", "drop-frames", "start-now"). Still
    /// accepted so an older settings file loads; ignored.
    #[allow(dead_code)]
    mode: Option<String>,
    /// Gaps in a sequence: shown as missing frames, or skipped (play it as one continuous sequence).
    pub gaps: GapSetting,
    /// Clicking or dragging on the timeline while playing: playback goes on from there (else it stops).
    pub keep_playing_on_seek: bool,
    /// Start playing as soon as a file or folder is opened.
    pub play_on_open: bool,
    /// Ctrl+V with a frame number or timecode on the clipboard goes to that frame.
    pub paste_to_jump: bool,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self { all_frames: false, mode: None, gaps: GapSetting::Show, keep_playing_on_seek: true, play_on_open: false, paste_to_jump: true }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GapSetting {
    #[default]
    Show,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioSettings {
    /// Frames per second for a sound file opened on its own (frame numbers, timecode, stepping).
    pub fps: f64,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self { fps: 25.0 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MovieSettings {
    /// Decode H.264, H.265, MPEG-2 and similar on the GPU where it can.
    pub hw_decode: HwDecodeSetting,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HwDecodeSetting {
    /// One GPU decoder per movie next to the CPU ones; the CPU where the GPU cannot.
    #[default]
    Auto,
    Off,
}

impl HwDecodeSetting {
    pub fn on(self) -> bool {
        self == Self::Auto
    }
}

/// Scans in progress: following a sequence or an MXF while it is written.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LiveSettings {
    /// When to watch for new and changed frames.
    pub watch: WatchSetting,
    /// On the newest frame, move on to each new one as it comes in.
    pub follow: bool,
}

impl Default for LiveSettings {
    fn default() -> Self {
        Self { watch: WatchSetting::Auto, follow: true }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WatchSetting {
    /// Listen for a minute after opening; follow while new frames keep coming.
    #[default]
    Auto,
    /// Until the media is closed.
    Always,
    Off,
}

impl WatchSetting {
    pub fn mode(self) -> lantern_media::WatchMode {
        match self {
            Self::Auto => lantern_media::WatchMode::Auto,
            Self::Always => lantern_media::WatchMode::Always,
            Self::Off => lantern_media::WatchMode::Off,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StartupSettings {
    /// How Lantern starts: as last left, or from the defaults every time.
    pub restore: RestoreSetting,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestoreSetting {
    /// Panels, scope and compare settings and view transform as last left (never a LUT).
    #[default]
    Last,
    /// The defaults (`[scopes]`, `[compare]`, no LUT, automatic view) every time; the volume is
    /// kept.
    Default,
}

/// Defaults of the scope panel (first start, and every start with `restore = "default"`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScopeSettings {
    pub histogram: bool,
    pub waveform: bool,
    pub vectorscope: bool,
    /// "raw" (the frame's own values) or "displayed" (after LUT, view, exposure).
    pub measure: MeasureSetting,
    /// Measure the marquee when one is drawn.
    pub marquee: bool,
    pub waveform_mode: WaveModeSetting,
    /// 1, 2, 4 or 8.
    pub vectorscope_zoom: u32,
}

impl Default for ScopeSettings {
    fn default() -> Self {
        Self { histogram: true, waveform: true, vectorscope: false, measure: MeasureSetting::Raw, marquee: true, waveform_mode: WaveModeSetting::Parade, vectorscope_zoom: 1 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MeasureSetting {
    #[default]
    Raw,
    Displayed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaveModeSetting {
    Luma,
    Rgb,
    #[default]
    Parade,
}

impl WaveModeSetting {
    /// As `state.toml` names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Luma => "luma",
            Self::Rgb => "rgb",
            Self::Parade => "parade",
        }
    }
}

/// Defaults of the compare settings (as for `[scopes]`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompareSettings {
    /// B goes through A's LUT (else B gets its own view transform).
    pub b_through_lut: bool,
    /// Difference gain: 1, 2, 4 … 64.
    pub difference_gain: f32,
    /// Difference threshold (on 0..1) for Shift+D.
    pub threshold: f32,
}

impl Default for CompareSettings {
    fn default() -> Self {
        Self { b_through_lut: false, difference_gain: 4.0, threshold: 0.02 }
    }
}

/// The sequence integrity check (`[check]`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CheckSettings {
    /// Run it by itself when a sequence has been listed, or only when asked.
    pub when: CheckWhen,
    /// What it looks at.
    pub level: CheckLevel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckWhen {
    #[default]
    OnDemand,
    OnOpen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckLevel {
    /// The directory listing only: missing frames, empty files, files of another size.
    #[default]
    Quick,
    /// Also the header of every DPX file: cut-off files, format changes, timecode and keycode jumps.
    Full,
}

impl CheckLevel {
    pub fn level(self) -> lantern_check::Level {
        match self {
            Self::Quick => lantern_check::Level::Quick,
            Self::Full => lantern_check::Level::Full,
        }
    }
}

/// Markers (`[markers]`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MarkerSettings {
    /// Where the markers files go; empty = `%APPDATA%\Lantern\markers`.
    pub folder: String,
    /// Timecode of a sequence's first frame for Resolve, when its files have none.
    pub start_tc: String,
    /// CSV export: ";" (Excel in German-speaking countries) or ",".
    pub csv_separator: String,
    /// Marks on the timeline bar.
    pub show_on_timeline: bool,
}

impl Default for MarkerSettings {
    fn default() -> Self {
        Self { folder: String::new(), start_tc: "00:00:00:00".into(), csv_separator: ";".into(), show_on_timeline: true }
    }
}

/// The check for a newer version (`[update]`), see `update.rs`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateSettings {
    /// Look for a newer version after the start.
    pub check: bool,
    /// A release folder to look in instead of on GitHub; empty = the one this build was made for, if any.
    pub folder: String,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self { check: true, folder: String::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppSettings {
    /// Hand files from a second launch to the running window.
    pub single_instance: bool,
    /// The window title shows the full path of what is open (else only its name).
    pub full_path_in_title: bool,
    /// The keys `[keys]` starts from.
    pub keymap: KeymapChoice,
}

/// Which set of keys (see `keymap.rs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeymapChoice {
    #[default]
    Lantern,
    /// The keys of the versions before the new key map.
    Classic,
}

impl Default for CacheSettings {
    fn default() -> Self {
        // 4 reads: ~480 MB/s on a 10 GbE share (1 read: ~260 MB/s, 8: no better).
        Self { ram_mb: 0, movie_ram_mb: 8192, read_threads: 4 }
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self { single_instance: true, full_path_in_title: true, keymap: KeymapChoice::Lantern }
    }
}

/// Written when no settings file exists yet. Must parse to [`Settings::default`].
pub const TEMPLATE: &str = r#"# Lantern settings. Delete a line to go back to its default.

[cache]
# RAM cache in MB. 0 = automatic (half of the RAM, at most RAM minus 4 GB).
ram_mb = 0
# RAM cache in MB while a movie is open (never more than ram_mb). Movies decode fast, so a few
# seconds ahead are enough: 8192 holds ~6 s of 4K ProRes 4444, ~8 minutes of SD H.264.
# 0 = the same as ram_mb.
movie_ram_mb = 8192
# Files read in parallel. 4 suits SMB shares; more rarely helps.
read_threads = 4

[app]
# A second double-click hands the file to the running Lantern window instead of starting another.
single_instance = true
# The window title shows the full path of what is open (false: only the file or sequence name).
full_path_in_title = true
# The keys: "lantern", or "classic" (those of earlier versions; functions that came later may have
# none there, and are in the search: Ctrl+K). [keys] below changes single keys of either.
keymap = "lantern"

[playback]
# "Show all frames" when Lantern starts (Shift+L toggles it; with restore = "last" it starts as last left):
#   true:  show every frame; when storage is slower than the frame rate, playback slows down with it
#   false: keep realtime and skip the frames that would come too late. Frames already buffered
#          ahead (green on the timeline) play in full, so waiting a moment before Play is fluid.
all_frames = false
# Frames missing from a sequence: "show" them (a missing-frame picture, playback pauses on it) or
# "skip" them: playback and stepping jump over the gaps, so a gapped sequence plays as one
# continuous sequence (frame numbers and timecode stay the real ones). Shift+K toggles it; with B open a
# frame is skipped when either side is missing it. Sound is off while skipping over gaps.
gaps = "show"
# Clicking or dragging on the timeline while playing: true = playback goes on from the new frame,
# false = playback stops there.
keep_playing_on_seek = true
# Start playing as soon as a file or folder is opened.
play_on_open = false
# Ctrl+V with a frame number (1234) or a timecode (01:00:00:00) on the clipboard goes to that
# frame, without clicking into the frame or timecode field first.
paste_to_jump = true

[audio]
# Frame rate for a sound file (WAV, BWF, FLAC, MP3, ...) opened on its own, which has none of its
# own: its frame numbers, timecode (from a BWF time reference) and stepping. 25, 24, 30, 29.97, ...
fps = 25.0

[movie]
# H.264, H.265, MPEG-2 and similar decoded on the GPU (D3D11VA) where it can, next to the CPU:
# first frames and jumps come sooner. "auto" falls back to the CPU per file; "off" = CPU only.
# ProRes and DNxHR always decode on the CPU.
hw_decode = "auto"

[live]
# Scans in progress: follow a sequence's folder or an MXF while the scanner writes it. The folder
# is watched with change notifications (it is never listed again); an MXF's size is asked once a
# second. A frame is shown once it is complete, and a frame written again (a rescan) is read again.
#   "auto":   listen for a minute after opening, and keep following while new frames come
#             (until 10 minutes without one)
#   "always": watch until the media is closed
#   "off":    never by itself (F5 or the watch button in the bottom bar still switch it on)
watch = "auto"
# On the newest frame, move on to each new frame as it comes in. Playing forward waits at the
# newest frame for the next instead of looping.
follow = true

[ssd_cache]
# Local folder (ideally a fast SSD) for copies of frames read from network drives, so a shot
# watched again plays from local disk. Empty = off. Example: path = 'D:\Cache\Lantern'
path = ""
# Size cap in GB; the least recently used frames are deleted first.
max_gb = 500

[lut]
# Folder with .cube / .3dl LUTs (subfolders too) for the LUT menu and Shift+U / Ctrl+U.
# Empty = no list; "Open LUT…" in the menu still works. Example: folder = 'U:\LUTs'
folder = ""

[marquee]
# Standard aspect ratios (width / height as shown). The marquee names the nearest one, and
# holding Shift while drawing locks to the one picked in the marquee window.
aspects = [1.33, 1.37, 1.66, 1.78, 1.85, 2.39]

[probe]
# Pixel probe (R G B under the cursor, in the bottom bar; P turns it on and off): average over a
# square of this many pixels: 1, 3, 5, 9 or 15. Shift+P cycles through them.
size = 9
# "original": the file's values, 0-1. "shown": after the LUT or view transform and exposure.
values = "original"

[startup]
# How Lantern starts:
#   "last":    as you left it: panels, scope and compare settings and view transform
#              (never a LUT: the LUT menu lists the recent ones)
#   "default": from the defaults below every time (no LUT, automatic view); the volume is kept
restore = "last"

[scopes]
# The scopes (Ctrl+1) at first start, and at every start with restore = "default".
histogram = true
waveform = true
vectorscope = false
# "raw" (the frame's own values) or "displayed" (after LUT, view transform and exposure).
measure = "raw"
# Measure the marquee when one is drawn (else always the whole frame).
marquee = true
# "luma", "rgb" (overlaid) or "parade".
waveform_mode = "parade"
# 1, 2, 4 or 8 (magnifies low saturation).
vectorscope_zoom = 1

[compare]
# Defaults as for [scopes]. B goes through A's LUT (else B gets its own view transform).
b_through_lut = false
# Difference gain (1, 2, 4 ... 64) and the threshold for Shift+D (0..1).
difference_gain = 4
threshold = 0.02

[markers]
# Markers are kept per sequence or movie in this folder; empty = %APPDATA%\Lantern\markers.
folder = ""
# Timecode of the first frame when the files have none; it is what Resolve's marker EDL is
# relative to (a Resolve timeline starting at 00:00:00:00 or 01:00:00:00, for instance).
start_tc = "00:00:00:00"
# Separator of the CSV export: ";" (Excel in German-speaking countries) or ",".
csv_separator = ";"
# Show the markers on the timeline bar.
show_on_timeline = true

[check]
# The sequence check (Check panel, Ctrl+3; run it with F7):
#   when:  "on-demand" (only when asked) or "on-open" (by itself once a sequence is listed)
#   level: "quick" (the folder listing only: missing frames, empty files, files of another size)
#          or "full" (also the header of every DPX file: cut-off files, other size or bit depth,
#          timecode and keycode jumps). It runs on a low-priority thread and waits while playing.
when = "on-demand"
level = "quick"

[update]
# Ask GitHub once, a few seconds after the start, whether there is a newer Lantern. Nothing is sent
# but the request itself. A newer version shows in a small popup and in the bottom bar; it is only
# downloaded and installed when you click "Update now" there. false = never look by itself; "Check now"
# in the settings window still works.
# folder: for updates inside your own network. Lantern then looks in that folder instead (see
# scripts/publish-release.ps1), also every 4 hours. Empty = the folder this build was made for, if any.
check = true
folder = ""

[keys]
# Change a key by removing the # and editing it. A list gives one action several keys, e.g.
#   play = ["Space", "J"]
# Modifiers: Ctrl, Shift, Alt (e.g. "Ctrl+Shift+O"). A key used here is taken away from
# whatever action had it before. Press F1 in Lantern to see the keys in use. Below are the keys of
# keymap = "lantern".
# step-forward = "Right"
# step-back = "Left"
# step-forward-10 = "Shift+Right"
# step-back-10 = "Shift+Left"
# first-frame = "Home"
# last-frame = "End"
# go-to = "Ctrl+G"
# go-in = "Shift+I"
# go-out = "Shift+O"
# previous-problem = "Shift+Up"
# next-problem = "Shift+Down"
# play = "Space"
# play-reverse = "Shift+Space"
# shuttle-reverse = "J"
# stop = "K"
# shuttle-forward = "L"
# all-frames = "Shift+L"
# set-in = "I"
# set-out = "O"
# clear-in-out = "Ctrl+Shift+X"
# volume-up = "Alt+Up"
# volume-down = "Alt+Down"
# mute = "Alt+M"
# audio-later = "Alt+Right"
# audio-earlier = "Alt+Left"
# attach-audio = "Alt+A"
# channel-red = "R"
# channel-green = "G"
# channel-blue = "B"
# channel-alpha = "A"
# channel-luma = "Y"
# channel-rgb = "C"
# exposure-up = ["+", "="]
# exposure-down = "-"
# exposure-reset = "0"
# invert = "N"
# neutral = "Backspace"
# view-next = "V"
# lut-toggle = "U"
# lut-next = "Shift+U"
# lut-previous = "Ctrl+U"
# lut-open = "Ctrl+Shift+U"
# clear-marquee = "Escape"
# marquee-overlay = "Shift+H"
# copy-marquee = "Ctrl+Shift+M"
# copy-frame = "Ctrl+C"
# copy-timecode = "Ctrl+Shift+C"
# crop-to-marquee = "Shift+C"
# still = ["Ctrl+S", "F12"]
# fit = "F"
# zoom-100 = "1"
# zoom-200 = "2"
# probe-size = "Shift+P"
# fullscreen = "F11"
# always-on-top = "Ctrl+T"
# toggle-info = "Ctrl+4"
# toggle-scopes = "Ctrl+1"
# toggle-hud = "Ctrl+H"
# scopes-window = "Ctrl+Shift+1"
# toggle-disc = "Ctrl+6"
# hide-ui = "H"
# toggle-probe = "P"
# search = "Ctrl+K"
# show-keys = "F1"
# open = "Ctrl+O"
# open-folder = "Ctrl+Shift+O"
# toggle-compare = "Ctrl+B"
# link-playheads = "Ctrl+Shift+B"
# show-b = "T"
# side-by-side = "S"
# side-by-side-stack = "Shift+S"
# wipe = "W"
# wipe-flip = "Shift+W"
# blend = "Shift+T"
# difference = "D"
# difference-threshold = "Shift+D"
# blend-less = ","
# blend-more = "."
# b-later = "Ctrl+Right"
# b-earlier = "Ctrl+Left"
# b-later-10 = "Ctrl+Shift+Right"
# b-earlier-10 = "Ctrl+Shift+Left"
# add-marker = ["M", "Enter"]
# edit-marker = "Shift+M"
# undo-markers = "Ctrl+Z"
# next-marker = "Down"
# previous-marker = "Up"
# toggle-markers = "Ctrl+2"
# toggle-check = "Ctrl+3"
# toggle-playlist = "Ctrl+5"
# playlist-next = "PageDown"
# playlist-previous = "PageUp"
# open-settings = "Ctrl+,"
# skip-gaps = "Shift+K"
# toggle-watch = "F5"
# run-check = "F7"
"#;

/// Settings plus anything the user should know about them.
pub struct Loaded {
    pub settings: Settings,
    pub warnings: Vec<String>,
}

pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Lantern").join("settings.toml"))
}

/// Load from the default location and apply environment overrides.
pub fn load() -> Loaded {
    let path = default_path();
    let mut loaded = match &path {
        Some(p) => load_from(p),
        None => Loaded { settings: Settings::default(), warnings: vec!["APPDATA is not set; using default settings".into()] },
    };
    loaded.settings.apply_env(|k| std::env::var(k).ok(), &mut loaded.warnings);
    loaded
}

/// Load `path`, creating it from the template if it does not exist.
pub fn load_from(path: &Path) -> Loaded {
    let mut warnings = Vec::new();
    let settings = match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).unwrap_or_else(|e| {
            warnings.push(format!("{}: {e} (using defaults)", path.display()));
            Settings::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(path, TEMPLATE));
            if let Err(e) = written {
                warnings.push(format!("could not create {}: {e}", path.display()));
            }
            Settings::default()
        }
        Err(e) => {
            warnings.push(format!("could not read {}: {e} (using defaults)", path.display()));
            Settings::default()
        }
    };
    let mut settings = settings;
    settings.validate(&mut warnings);
    Loaded { settings, warnings }
}

pub fn parse(text: &str) -> Result<Settings, String> {
    toml::from_str(text).map_err(|e| e.message().to_string())
}

impl Settings {
    /// Environment variables win over the file (handy for tests and benchmarks).
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>, warnings: &mut Vec<String>) {
        let mut num = |name: &str| -> Option<u64> {
            let v = get(name)?;
            v.trim().parse().map_err(|_| warnings.push(format!("{name}={v} is not a number; ignored"))).ok()
        };
        if let Some(mb) = num("LANTERN_CACHE_MB") {
            self.cache.ram_mb = mb;
        }
        if let Some(n) = num("LANTERN_IO_THREADS") {
            self.cache.read_threads = n as usize;
        }
        self.validate(warnings);
    }

    fn validate(&mut self, warnings: &mut Vec<String>) {
        if !(1..=64).contains(&self.cache.read_threads) {
            let n = self.cache.read_threads.clamp(1, 64);
            warnings.push(format!("read_threads = {} is out of range; using {n}", self.cache.read_threads));
            self.cache.read_threads = n;
        }
        if !crate::probe::SIZES.contains(&self.probe.size) {
            warnings.push(format!("probe.size = {} is not one of {:?}; using 9", self.probe.size, crate::probe::SIZES));
            self.probe.size = 9;
        }
        let bad: Vec<f64> = self.marquee.aspects.iter().copied().filter(|a| !(a.is_finite() && *a > 0.0)).collect();
        if !bad.is_empty() {
            warnings.push(format!("marquee.aspects: {bad:?} ignored (must be above 0)"));
            self.marquee.aspects.retain(|a| a.is_finite() && *a > 0.0);
        }
        if self.ssd_cache.dir().is_some() && self.ssd_cache.max_gb == 0 {
            warnings.push("ssd_cache.max_gb = 0; the SSD cache is off".into());
            self.ssd_cache.path.clear();
        }
        if ![1, 2, 4, 8].contains(&self.scopes.vectorscope_zoom) {
            warnings.push(format!("scopes.vectorscope_zoom = {} is not 1, 2, 4 or 8; using 1", self.scopes.vectorscope_zoom));
            self.scopes.vectorscope_zoom = 1;
        }
        let gain = self.compare.difference_gain;
        if !(1.0..=64.0).contains(&gain) {
            warnings.push(format!("compare.difference_gain = {gain} is outside 1..64; using 4"));
            self.compare.difference_gain = 4.0;
        }
        let th = self.compare.threshold;
        if !(0.0..=1.0).contains(&th) {
            warnings.push(format!("compare.threshold = {th} is outside 0..1; using 0.02"));
            self.compare.threshold = 0.02;
        }
    }

    /// RAM budget in bytes for a machine with `total_ram` bytes.
    pub fn ram_budget(&self, total_ram: usize) -> usize {
        match self.cache.ram_mb {
            0 => (total_ram / 2).min(total_ram.saturating_sub(4 << 30)).max(1 << 30),
            mb => (mb as usize) << 20,
        }
    }

    /// RAM budget in bytes while a movie is open: `movie_ram_mb`, at most [`Self::ram_budget`].
    pub fn movie_budget(&self, total_ram: usize) -> usize {
        let all = self.ram_budget(total_ram);
        match self.cache.movie_ram_mb {
            0 => all,
            mb => ((mb as usize) << 20).min(all),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_is_the_defaults() {
        assert_eq!(parse(TEMPLATE).unwrap(), Settings::default());
    }

    #[test]
    fn template_lists_every_action_with_its_default_key() {
        use crate::keymap::{Action, Keymap};
        let km = Keymap::default();
        for a in Action::ALL {
            let quoted: Vec<String> = km.chords(*a).iter().map(|c| format!("\"{c}\"")).collect();
            let keys = if quoted.len() == 1 { quoted[0].clone() } else { format!("[{}]", quoted.join(", ")) };
            let line = format!("# {} = {keys}\n", a.name());
            assert!(TEMPLATE.contains(&line), "template is missing: {line}");
        }
    }

    #[test]
    fn key_overrides_take_one_key_or_a_list() {
        let s = parse("[keys]\nplay = [\"Space\", \"K\"]\nfit = \"Ctrl+F\"\n").unwrap();
        let o = s.key_overrides();
        assert_eq!(o["play"], vec!["Space".to_string(), "K".to_string()]);
        assert_eq!(o["fit"], vec!["Ctrl+F".to_string()]);
        assert!(parse("[keys]\nplay = 5\n").is_err());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let s = parse("[cache]\nread_threads = 8\n").unwrap();
        assert_eq!(s.cache.read_threads, 8);
        assert_eq!(s.cache.ram_mb, 0);
        assert!(s.app.single_instance && s.app.full_path_in_title);
        assert_eq!(parse("").unwrap(), Settings::default());
        assert!(!parse("[app]\nfull_path_in_title = false\n").unwrap().app.full_path_in_title);
    }

    #[test]
    fn all_frames() {
        assert!(parse("[playback]\nall_frames = true\n").unwrap().playback.all_frames);
        assert!(!Settings::default().playback.all_frames);
        // The play mode of earlier versions still loads (and is ignored).
        let s = parse("[playback]\nmode = \"play-through\"\ngaps = \"skip\"\n").unwrap();
        assert!(!s.playback.all_frames);
        assert_eq!(s.playback.gaps, GapSetting::Skip);
        assert!(s.playback.keep_playing_on_seek && !s.playback.play_on_open && s.playback.paste_to_jump);
        let s = parse("[playback]
keep_playing_on_seek = false
play_on_open = true
paste_to_jump = false
").unwrap();
        assert!(!s.playback.keep_playing_on_seek && s.playback.play_on_open && !s.playback.paste_to_jump);
    }

    #[test]
    fn movie_settings() {
        assert!(Settings::default().movie.hw_decode.on());
        assert!(!parse("[movie]\nhw_decode = \"off\"\n").unwrap().movie.hw_decode.on());
        assert!(parse("[movie]\nhw_decode = \"yes\"\n").is_err());
        assert_eq!(Settings::default().live, LiveSettings { watch: WatchSetting::Auto, follow: true });
        let s = parse("[live]\nwatch = \"always\"\nfollow = false\n").unwrap();
        assert_eq!((s.live.watch, s.live.follow), (WatchSetting::Always, false));
        assert!(parse("[live]\nwatch = \"sometimes\"\n").is_err());
    }

    #[test]
    fn ssd_cache_settings() {
        assert_eq!(Settings::default().ssd_cache.dir(), None);
        let s = parse("[ssd_cache]\npath = 'D:\\Cache\\Lantern'\nmax_gb = 2\n").unwrap();
        assert_eq!(s.ssd_cache.dir(), Some(std::path::PathBuf::from(r"D:\Cache\Lantern")));
        assert_eq!(s.ssd_cache.max_bytes(), 2 << 30);
        let mut w = Vec::new();
        let mut s = parse("[ssd_cache]\npath = 'D:\\Cache'\nmax_gb = 0\n").unwrap();
        s.validate(&mut w);
        assert_eq!((s.ssd_cache.dir(), w.len()), (None, 1));
    }

    #[test]
    fn lut_folder() {
        assert_eq!(Settings::default().lut.dir(), None);
        let s = parse("[lut]\nfolder = 'U:\\LUTs'\n").unwrap();
        assert_eq!(s.lut.dir(), Some(PathBuf::from(r"U:\LUTs")));
    }

    #[test]
    fn typos_and_bad_types_are_errors() {
        assert!(parse("[cache]\nread_thread = 8\n").is_err());
        assert!(parse("[cache]\nram_mb = \"lots\"\n").is_err());
        assert!(parse("[cache\n").is_err());
    }

    #[test]
    fn env_overrides_and_validation() {
        let mut s = Settings::default();
        let mut w = Vec::new();
        s.apply_env(|k| (k == "LANTERN_IO_THREADS").then(|| "8".to_string()), &mut w);
        assert_eq!(s.cache.read_threads, 8);
        assert!(w.is_empty());

        s.apply_env(|k| (k == "LANTERN_CACHE_MB").then(|| "abc".to_string()), &mut w);
        assert_eq!(s.cache.ram_mb, 0);
        assert_eq!(w.len(), 1);

        s.apply_env(|k| (k == "LANTERN_IO_THREADS").then(|| "0".to_string()), &mut w);
        assert_eq!(s.cache.read_threads, 1);
        assert_eq!(w.len(), 2);
    }

    #[test]
    fn ram_budget() {
        let gb = 1usize << 30;
        let mut s = Settings::default();
        assert_eq!(s.ram_budget(128 * gb), 64 * gb);
        assert_eq!(s.ram_budget(6 * gb), 2 * gb);
        assert_eq!(s.ram_budget(2 * gb), gb);
        // Movies: 8 GB by default, never more than the whole budget; 0 = the whole budget.
        assert_eq!(s.movie_budget(128 * gb), 8 * gb);
        assert_eq!(s.movie_budget(8 * gb), 4 * gb);
        s.cache.movie_ram_mb = 0;
        assert_eq!(s.movie_budget(128 * gb), 64 * gb);
        s.cache.ram_mb = 2048;
        assert_eq!(s.ram_budget(128 * gb), 2 * gb);
        assert_eq!(s.movie_budget(128 * gb), 2 * gb);
    }

    #[test]
    fn missing_file_is_created_and_broken_file_warns() {
        let dir = std::env::temp_dir().join(format!("lantern-settings-test-{}", std::process::id()));
        let path = dir.join("sub").join("settings.toml");
        let _ = std::fs::remove_dir_all(&dir);

        let l = load_from(&path);
        assert!(l.warnings.is_empty(), "{:?}", l.warnings);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TEMPLATE);

        std::fs::write(&path, "[cache\n").unwrap();
        let l = load_from(&path);
        assert_eq!(l.settings, Settings::default());
        assert_eq!(l.warnings.len(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
