//! Keyboard shortcuts: one table of actions and their keys, overridable in the settings.
//!
//! Each [`Action`] has a stable name (used in `[keys]` in `settings.toml`) and one or more
//! [`Chord`]s. Modifiers must match exactly (Space plays, Shift+Space plays backwards), with one
//! exception for symbol keys such as `+`: on many European layouts they need AltGr (reported as
//! Ctrl+Alt) or Shift, so a symbol bound without modifiers ignores those.

use std::collections::BTreeMap;
use std::fmt;

use egui::{Key, Modifiers};

use crate::settings::KeymapChoice;

macro_rules! actions {
    ($($variant:ident => $name:literal, $group:literal, $label:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Action { $($variant),* }

        impl Action {
            pub const ALL: &[Action] = &[$(Action::$variant),*];

            /// Name in the settings file.
            pub fn name(self) -> &'static str {
                match self { $(Action::$variant => $name),* }
            }

            /// Group in the key overview.
            pub fn group(self) -> &'static str {
                match self { $(Action::$variant => $group),* }
            }

            pub fn label(self) -> &'static str {
                match self { $(Action::$variant => $label),* }
            }

            pub fn from_name(name: &str) -> Option<Action> {
                match name { $($name => Some(Action::$variant),)* _ => None }
            }
        }
    };
}

actions! {
    StepForward => "step-forward", "Navigate", "Next frame";
    StepBack => "step-back", "Navigate", "Previous frame";
    StepForward10 => "step-forward-10", "Navigate", "10 frames forward";
    StepBack10 => "step-back-10", "Navigate", "10 frames back";
    FirstFrame => "first-frame", "Navigate", "First frame";
    LastFrame => "last-frame", "Navigate", "Last frame";
    GoTo => "go-to", "Navigate", "Go to a frame number or timecode";
    GoIn => "go-in", "Navigate", "Go to the in point";
    GoOut => "go-out", "Navigate", "Go to the out point";
    PreviousProblem => "previous-problem", "Navigate", "Previous problem (missing, unreadable or found by the check)";
    NextProblem => "next-problem", "Navigate", "Next problem (missing, unreadable or found by the check)";
    CopyFrame => "copy-frame", "Navigate", "Copy frame number (Ctrl+V jumps to pasted frame or TC)";
    CopyTimecode => "copy-timecode", "Navigate", "Copy timecode of the frame";
    Play => "play", "Playback", "Play / pause";
    PlayReverse => "play-reverse", "Playback", "Play backwards / pause";
    ShuttleForward => "shuttle-forward", "Playback", "Speed up: play forward, again 2×, 4× … 32× the file's rate (backwards: slower, then forward)";
    ShuttleReverse => "shuttle-reverse", "Playback", "Speed down: play backwards, again 2×, 4× … 32× (forward: slower, then backwards)";
    Stop => "stop", "Playback", "Stop (and back to normal speed)";
    SkipGaps => "skip-gaps", "Playback", "Skip sequence gaps (again: show them)";
    ToggleWatch => "toggle-watch", "Playback", "Watch for changes: follow new and rescanned frames";
    AllFrames => "all-frames", "Playback", "Show all frames / keep realtime";
    SetIn => "set-in", "Playback", "Set in point";
    SetOut => "set-out", "Playback", "Set out point";
    ClearInOut => "clear-in-out", "Playback", "Clear in and out";
    VolumeUp => "volume-up", "Audio", "Volume up";
    VolumeDown => "volume-down", "Audio", "Volume down";
    Mute => "mute", "Audio", "Mute / unmute";
    AudioLater => "audio-later", "Audio", "Sound one frame later";
    AudioEarlier => "audio-earlier", "Audio", "Sound one frame earlier";
    AttachAudio => "attach-audio", "Audio", "Attach a sound file to the open media (WAV, BWF, FLAC, …)";
    ChannelRed => "channel-red", "View", "Red channel (again: RGB)";
    ChannelGreen => "channel-green", "View", "Green channel (again: RGB)";
    ChannelBlue => "channel-blue", "View", "Blue channel (again: RGB)";
    ChannelAlpha => "channel-alpha", "View", "Alpha channel (again: RGB)";
    ChannelLuma => "channel-luma", "View", "Luma (again: RGB)";
    ChannelRgb => "channel-rgb", "View", "RGB";
    ExposureUp => "exposure-up", "View", "Exposure +0.5 EV (or difference gain ×2)";
    ExposureDown => "exposure-down", "View", "Exposure −0.5 EV (or difference gain ÷2)";
    ExposureReset => "exposure-reset", "View", "Exposure reset";
    Invert => "invert", "View", "Negative as a positive (invert)";
    Neutral => "neutral", "View", "Neutral picture: no exposure, channel, LUT or invert";
    ViewNext => "view-next", "View", "View transform: Auto, sRGB, Rec.709 2.4, Raw";
    Still => "still", "View", "Save still to Pictures\\Lantern and copy to clipboard";
    Fit => "fit", "View", "Fit to window";
    Zoom100 => "zoom-100", "View", "Zoom 100%";
    Zoom200 => "zoom-200", "View", "Zoom 200%";
    ProbeSize => "probe-size", "View", "Pixel probe size: 1, 3, 5, 9, 15 px";
    Fullscreen => "fullscreen", "View", "Fullscreen";
    AlwaysOnTop => "always-on-top", "View", "Keep the window above other windows (pin)";
    LutToggle => "lut-toggle", "LUT", "LUT on / off";
    LutNext => "lut-next", "LUT", "Next LUT in the folder";
    LutPrevious => "lut-previous", "LUT", "Previous LUT in the folder";
    LutOpen => "lut-open", "LUT", "Open a LUT file";
    ClearMarquee => "clear-marquee", "Marquee", "Clear marquee and crop (dragging draws one)";
    ToggleMarqueeOverlay => "marquee-overlay", "Marquee", "Show / hide marquee overlay (keeps the marquee)";
    CopyMarquee => "copy-marquee", "Marquee", "Copy marquee size, offset and aspect";
    ToggleCrop => "crop-to-marquee", "Marquee", "Crop to marquee and fit (again: whole frame)";
    ToggleInfo => "toggle-info", "Panels", "Metadata panel";
    ToggleScopes => "toggle-scopes", "Panels", "Scopes (histogram, waveform, vectorscope)";
    ToggleMarkers => "toggle-markers", "Panels", "Markers panel";
    ToggleCheck => "toggle-check", "Panels", "Sequence check panel";
    TogglePlaylist => "toggle-playlist", "Panels", "Playlist panel";
    RunCheck => "run-check", "Panels", "Run sequence integrity check (missing, empty, cut-off, TC/KC jumps)";
    ToggleHud => "toggle-hud", "Panels", "Technical readout (speed, cache, format)";
    ScopesWindow => "scopes-window", "Panels", "Scopes in a window of their own (again: back beside the picture)";
    ToggleDisc => "toggle-disc", "Panels", "Disc panel (titles, chapters, menus)";
    HideUi => "hide-ui", "Panels", "Hide / show all bars and panels";
    ToggleProbe => "toggle-probe", "Panels", "Pixel probe (values under the cursor)";
    Search => "search", "Panels", "Search all functions and run one";
    ShowKeys => "show-keys", "Panels", "Keyboard & mouse shortcuts";
    OpenSettings => "open-settings", "Panels", "Settings window";
    Open => "open", "Files", "Open file, sequence, disc or folder";
    OpenFolder => "open-folder", "Files", "Open a folder";
    PlaylistNext => "playlist-next", "Files", "Open the next playlist item";
    PlaylistPrevious => "playlist-previous", "Files", "Open the previous playlist item";
    ToggleCompare => "toggle-compare", "Compare", "Compare mode on / off (the two playlist items selected)";
    LinkPlayheads => "link-playheads", "Compare", "Link / unlink the A and B playheads";
    ShowB => "show-b", "Compare", "Show A or B";
    SideBySide => "side-by-side", "Compare", "A and B side by side (again: back)";
    SideBySideStack => "side-by-side-stack", "Compare", "Side by side: left and right / one above the other";
    Wipe => "wipe", "Compare", "Wipe between A and B (again: A)";
    WipeFlip => "wipe-flip", "Compare", "Wipe line vertical / horizontal";
    Blend => "blend", "Compare", "Blend B over A (again: A)";
    Difference => "difference", "Compare", "Difference |A − B| (again: A); exposure keys set gain";
    DiffThreshold => "difference-threshold", "Compare", "Difference: mark pixels above the threshold";
    BlendLess => "blend-less", "Compare", "Blend: less B";
    BlendMore => "blend-more", "Compare", "Blend: more B";
    BLater => "b-later", "Compare", "B one frame later";
    BEarlier => "b-earlier", "Compare", "B one frame earlier";
    BLater10 => "b-later-10", "Compare", "B 10 frames later";
    BEarlier10 => "b-earlier-10", "Compare", "B 10 frames earlier";
    AddMarker => "add-marker", "Markers", "Add a marker at the playhead (or over the in/out range)";
    EditMarker => "edit-marker", "Markers", "Edit the marker at the playhead";
    UndoMarkers => "undo-markers", "Markers", "Undo the last marker change";
    NextMarker => "next-marker", "Markers", "Go to the next marker";
    PreviousMarker => "previous-marker", "Markers", "Go to the previous marker";
}

impl Action {
    /// Does holding the key repeat the action? Only for stepping and exposure; a held toggle
    /// would flicker.
    pub fn repeats(self) -> bool {
        matches!(
            self,
            Action::StepForward
                | Action::StepBack
                | Action::StepForward10
                | Action::StepBack10
                | Action::ExposureUp
                | Action::ExposureDown
                | Action::VolumeUp
                | Action::VolumeDown
                | Action::AudioLater
                | Action::AudioEarlier
                | Action::BLater
                | Action::BEarlier
                | Action::BLater10
                | Action::BEarlier10
                | Action::BlendLess
                | Action::BlendMore
        )
    }
}

/// A key with exact modifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    pub key: Key,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Chord {
    const fn plain(key: Key) -> Chord {
        Chord { key, ctrl: false, shift: false, alt: false }
    }

    const fn shift(key: Key) -> Chord {
        Chord { key, ctrl: false, shift: true, alt: false }
    }

    const fn ctrl(key: Key) -> Chord {
        Chord { key, ctrl: true, shift: false, alt: false }
    }

    const fn alt(key: Key) -> Chord {
        Chord { key, ctrl: false, shift: false, alt: true }
    }

    const fn ctrl_shift(key: Key) -> Chord {
        Chord { key, ctrl: true, shift: true, alt: false }
    }

    /// The chord a key press is written down as. With Shift, a digit key arrives as the symbol
    /// above it (another one on every layout): the digit is what is meant.
    pub fn pressed(key: Key, physical: Option<Key>, m: Modifiers) -> Chord {
        let key = physical.filter(|p| m.shift && is_digit(*p)).unwrap_or(key);
        Chord { key, ctrl: m.ctrl || m.command, shift: m.shift, alt: m.alt }
    }

    /// Parse `"Ctrl+Shift+O"`, `"shift+right"`, `"["`, `"F11"`, `"Space"` (case-insensitive).
    pub fn parse(text: &str) -> Result<Chord, String> {
        let mut c = Chord { key: Key::Space, ctrl: false, shift: false, alt: false };
        let parts: Vec<&str> = text.split('+').map(str::trim).collect();
        // "Ctrl++" or "+" means the plus key.
        let (mods, key) = match parts.as_slice() {
            [rest @ .., "", ""] => (rest, "+"),
            [rest @ .., k] => (rest, *k),
            [] => return Err("empty key".into()),
        };
        for m in mods {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "strg" => c.ctrl = true,
                "shift" => c.shift = true,
                "alt" => c.alt = true,
                other => return Err(format!("unknown modifier \"{other}\" in \"{text}\"")),
            }
        }
        c.key = parse_key(key).ok_or_else(|| format!("unknown key \"{key}\" in \"{text}\""))?;
        Ok(c)
    }

    /// Does a key event with these modifiers trigger this chord?
    pub fn matches(&self, key: Key, m: Modifiers) -> bool {
        if key != self.key {
            return false;
        }
        let (mut ctrl, mut alt, mut shift) = (m.ctrl || m.command, m.alt, m.shift);
        if is_symbol(key) && !self.ctrl && !self.alt && !self.shift {
            // `[` on a German keyboard is AltGr+8 (Ctrl+Alt), `+` on an American one is Shift+=.
            if ctrl && alt {
                (ctrl, alt) = (false, false);
            }
            shift = false;
        }
        ctrl == self.ctrl && alt == self.alt && shift == self.shift
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        if self.shift {
            f.write_str("Shift+")?;
        }
        f.write_str(key_label(self.key))
    }
}

fn is_digit(key: Key) -> bool {
    use Key::*;
    matches!(key, Num0 | Num1 | Num2 | Num3 | Num4 | Num5 | Num6 | Num7 | Num8 | Num9)
}

/// Keys typed as a character that may need Shift or AltGr, depending on the layout.
fn is_symbol(key: Key) -> bool {
    use Key::*;
    matches!(
        key,
        Colon
            | Comma
            | Backslash
            | Slash
            | Pipe
            | Questionmark
            | Exclamationmark
            | OpenBracket
            | CloseBracket
            | OpenCurlyBracket
            | CloseCurlyBracket
            | Backtick
            | Minus
            | Period
            | Plus
            | Equals
            | Semicolon
            | Quote
    )
}

fn key_label(key: Key) -> &'static str {
    match key {
        Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp => key.name(),
        // As it is typed (egui's symbol is the longer minus sign).
        Key::Minus => "-",
        _ => key.symbol_or_name(),
    }
}

fn parse_key(text: &str) -> Option<Key> {
    let title = {
        let mut c = text.chars();
        c.next().map(|f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect::<String>()).unwrap_or_default()
    };
    [text.to_string(), text.to_uppercase(), title].iter().find_map(|t| Key::from_name(t))
}

/// Actions and their keys.
#[derive(Clone, Debug)]
pub struct Keymap {
    bindings: BTreeMap<Action, Vec<Chord>>,
}

impl Default for Keymap {
    fn default() -> Self {
        Keymap::of(KeymapChoice::default())
    }
}

/// The keys both key maps share.
fn shared() -> Vec<(Action, Vec<Chord>)> {
    use Action::*;
    use Key as K;
    let table: &[(Action, &[Chord])] = &[
        (StepForward, &[Chord::plain(K::ArrowRight)]),
        (StepBack, &[Chord::plain(K::ArrowLeft)]),
        (StepForward10, &[Chord::shift(K::ArrowRight)]),
        (StepBack10, &[Chord::shift(K::ArrowLeft)]),
        (FirstFrame, &[Chord::plain(K::Home)]),
        (LastFrame, &[Chord::plain(K::End)]),
        (GoTo, &[Chord::ctrl(K::G)]),
        (PreviousProblem, &[Chord::shift(K::ArrowUp)]),
        (NextProblem, &[Chord::shift(K::ArrowDown)]),
        (Play, &[Chord::plain(K::Space)]),
        (PlayReverse, &[Chord::shift(K::Space)]),
        (ShuttleReverse, &[Chord::plain(K::J)]),
        (Stop, &[Chord::plain(K::K)]),
        (ShuttleForward, &[Chord::plain(K::L)]),
        (SkipGaps, &[Chord::shift(K::K)]),
        (ToggleWatch, &[Chord::plain(K::F5)]),
        (SetIn, &[Chord::plain(K::I)]),
        (SetOut, &[Chord::plain(K::O)]),
        (AudioLater, &[Chord::alt(K::ArrowRight)]),
        (AudioEarlier, &[Chord::alt(K::ArrowLeft)]),
        (ChannelRed, &[Chord::plain(K::R)]),
        (ChannelGreen, &[Chord::plain(K::G)]),
        (ChannelBlue, &[Chord::plain(K::B)]),
        (ChannelAlpha, &[Chord::plain(K::A)]),
        (ChannelLuma, &[Chord::plain(K::Y)]),
        (ChannelRgb, &[Chord::plain(K::C)]),
        (ExposureReset, &[Chord::plain(K::Num0)]),
        (Neutral, &[Chord::plain(K::Backspace)]),
        (ViewNext, &[Chord::plain(K::V)]),
        (LutToggle, &[Chord::plain(K::U)]),
        (ClearMarquee, &[Chord::plain(K::Escape)]),
        (CopyFrame, &[Chord::ctrl(K::C)]),
        (CopyTimecode, &[Chord::ctrl_shift(K::C)]),
        (ToggleCrop, &[Chord::shift(K::C)]),
        (Fit, &[Chord::plain(K::F)]),
        (Zoom100, &[Chord::plain(K::Num1)]),
        (Zoom200, &[Chord::plain(K::Num2)]),
        (ProbeSize, &[Chord::shift(K::P)]),
        (Fullscreen, &[Chord::plain(K::F11)]),
        (AlwaysOnTop, &[Chord::ctrl(K::T)]),
        (ScopesWindow, &[Chord::ctrl_shift(K::Num1)]),
        (ToggleDisc, &[Chord::ctrl(K::Num6)]),
        (ToggleProbe, &[Chord::plain(K::P)]),
        (Search, &[Chord::ctrl(K::K)]),
        (ShowKeys, &[Chord::plain(K::F1)]),
        (Open, &[Chord::ctrl(K::O)]),
        (OpenFolder, &[Chord::ctrl_shift(K::O)]),
        (ToggleCompare, &[Chord::ctrl(K::B)]),
        (LinkPlayheads, &[Chord::ctrl_shift(K::B)]),
        (ShowB, &[Chord::plain(K::T)]),
        (SideBySide, &[Chord::plain(K::S)]),
        (SideBySideStack, &[Chord::shift(K::S)]),
        (Wipe, &[Chord::plain(K::W)]),
        (WipeFlip, &[Chord::shift(K::W)]),
        (Blend, &[Chord::shift(K::T)]),
        (Difference, &[Chord::plain(K::D)]),
        (DiffThreshold, &[Chord::shift(K::D)]),
        (BlendLess, &[Chord::plain(K::Comma)]),
        (BlendMore, &[Chord::plain(K::Period)]),
        (BLater, &[Chord::ctrl(K::ArrowRight)]),
        (BEarlier, &[Chord::ctrl(K::ArrowLeft)]),
        (BLater10, &[Chord::ctrl_shift(K::ArrowRight)]),
        (BEarlier10, &[Chord::ctrl_shift(K::ArrowLeft)]),
        (EditMarker, &[Chord::shift(K::M)]),
        (UndoMarkers, &[Chord::ctrl(K::Z)]),
        (PlaylistNext, &[Chord::plain(K::PageDown)]),
        (PlaylistPrevious, &[Chord::plain(K::PageUp)]),
        (OpenSettings, &[Chord::ctrl(K::Comma)]),
    ];
    table.iter().map(|(a, c)| (*a, c.to_vec())).collect()
}

/// The keys the two key maps differ in: Lantern's, and those of the versions before it ("Classic";
/// functions that came later and whose key was taken there have none).
fn own(map: KeymapChoice) -> Vec<(Action, Vec<Chord>)> {
    use Action::*;
    use Key as K;
    let lantern: &[(Action, &[Chord])] = &[
        (GoIn, &[Chord::shift(K::I)]),
        (GoOut, &[Chord::shift(K::O)]),
        (AllFrames, &[Chord::shift(K::L)]),
        (ClearInOut, &[Chord::ctrl_shift(K::X)]),
        (VolumeUp, &[Chord::alt(K::ArrowUp)]),
        (VolumeDown, &[Chord::alt(K::ArrowDown)]),
        (Mute, &[Chord::alt(K::M)]),
        (AttachAudio, &[Chord::alt(K::A)]),
        (ExposureUp, &[Chord::plain(K::Plus), Chord::plain(K::Equals)]),
        (ExposureDown, &[Chord::plain(K::Minus)]),
        (Invert, &[Chord::plain(K::N)]),
        (LutNext, &[Chord::shift(K::U)]),
        (LutPrevious, &[Chord::ctrl(K::U)]),
        (LutOpen, &[Chord::ctrl_shift(K::U)]),
        (ToggleMarqueeOverlay, &[Chord::shift(K::H)]),
        (CopyMarquee, &[Chord::ctrl_shift(K::M)]),
        (Still, &[Chord::ctrl(K::S), Chord::plain(K::F12)]),
        (ToggleScopes, &[Chord::ctrl(K::Num1)]),
        (ToggleMarkers, &[Chord::ctrl(K::Num2)]),
        (ToggleCheck, &[Chord::ctrl(K::Num3)]),
        (ToggleInfo, &[Chord::ctrl(K::Num4)]),
        (TogglePlaylist, &[Chord::ctrl(K::Num5)]),
        (RunCheck, &[Chord::plain(K::F7)]),
        (HideUi, &[Chord::plain(K::H)]),
        (ToggleHud, &[Chord::ctrl(K::H)]),
        (AddMarker, &[Chord::plain(K::M), Chord::plain(K::Enter)]),
        (NextMarker, &[Chord::plain(K::ArrowDown)]),
        (PreviousMarker, &[Chord::plain(K::ArrowUp)]),
    ];
    let classic: &[(Action, &[Chord])] = &[
        (AllFrames, &[Chord::shift(K::A)]),
        (ClearInOut, &[Chord::shift(K::X)]),
        (VolumeUp, &[Chord::plain(K::ArrowUp)]),
        (VolumeDown, &[Chord::plain(K::ArrowDown)]),
        (Mute, &[Chord::plain(K::M)]),
        (AttachAudio, &[Chord::ctrl_shift(K::A)]),
        (ExposureUp, &[Chord::plain(K::CloseBracket)]),
        (ExposureDown, &[Chord::plain(K::OpenBracket)]),
        (LutNext, &[Chord::shift(K::L)]),
        (LutPrevious, &[Chord::ctrl(K::L)]),
        (LutOpen, &[Chord::ctrl_shift(K::L)]),
        (ToggleMarqueeOverlay, &[Chord::plain(K::H)]),
        (CopyMarquee, &[Chord { key: K::C, ctrl: true, shift: false, alt: true }]),
        (Still, &[Chord::plain(K::F12)]),
        (ToggleScopes, &[Chord::shift(K::O)]),
        (ToggleMarkers, &[Chord::plain(K::N)]),
        (ToggleCheck, &[Chord::shift(K::N)]),
        (ToggleInfo, &[Chord::shift(K::I)]),
        (TogglePlaylist, &[Chord::ctrl(K::P)]),
        (RunCheck, &[Chord::ctrl_shift(K::K)]),
        (ToggleHud, &[Chord::plain(K::Tab)]),
        (AddMarker, &[Chord::plain(K::Enter)]),
        (NextMarker, &[Chord::alt(K::ArrowDown)]),
        (PreviousMarker, &[Chord::alt(K::ArrowUp)]),
    ];
    let table = match map {
        KeymapChoice::Lantern => lantern,
        KeymapChoice::Classic => classic,
    };
    table.iter().map(|(a, c)| (*a, c.to_vec())).collect()
}

impl Keymap {
    /// A key map as it comes.
    pub fn of(map: KeymapChoice) -> Keymap {
        Keymap { bindings: shared().into_iter().chain(own(map)).collect() }
    }

    /// The key map `base` with the user's `[keys]` applied. Each entry replaces that action's keys
    /// and takes them away from any other action (with a warning, so nothing is lost silently).
    pub fn with_overrides(base: KeymapChoice, overrides: &BTreeMap<String, Vec<String>>, warnings: &mut Vec<String>) -> Keymap {
        let mut map = Keymap::of(base);
        for (name, keys) in overrides {
            let Some(action) = Action::from_name(name) else {
                warnings.push(format!("[keys] {name}: no such action"));
                continue;
            };
            let mut chords = Vec::new();
            for k in keys.iter().filter(|k| !k.trim().is_empty()) {
                match Chord::parse(k) {
                    Ok(c) => chords.push(c),
                    Err(e) => warnings.push(format!("[keys] {name}: {e}")),
                }
            }
            for c in &chords {
                for (other, cs) in map.bindings.iter_mut() {
                    if *other != action && cs.contains(c) {
                        cs.retain(|x| x != c);
                        if !overrides.contains_key(other.name()) {
                            warnings.push(format!("[keys] {c} now does {name} instead of {}", other.name()));
                        }
                    }
                }
            }
            map.bindings.insert(action, chords);
        }
        map
    }

    /// The action for a key event, if any.
    pub fn action(&self, key: Key, modifiers: Modifiers) -> Option<Action> {
        self.bindings.iter().find(|(_, cs)| cs.iter().any(|c| c.matches(key, modifiers))).map(|(a, _)| *a)
    }

    /// The action for a key event that also says which key it was on the keyboard: Shift+1 arrives
    /// as "!", and is looked up as that first, then as Shift+1.
    pub fn pressed(&self, key: Key, physical: Option<Key>, m: Modifiers) -> Option<Action> {
        self.action(key, m).or_else(|| self.action(Chord::pressed(key, physical, m).key, m))
    }

    pub fn chords(&self, action: Action) -> &[Chord] {
        self.bindings.get(&action).map_or(&[], Vec::as_slice)
    }

    /// The keys of `action` for display, e.g. "Ctrl+O" ("–" if unbound).
    pub fn keys_text(&self, action: Action) -> String {
        let cs = self.chords(action);
        if cs.is_empty() { "–".into() } else { cs.iter().map(Chord::to_string).collect::<Vec<_>>().join(" / ") }
    }

    /// `label (keys)`, for hover texts.
    pub fn hint(&self, action: Action) -> String {
        format!("{} ({})", action.label(), self.keys_text(action))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers { alt, ctrl, shift, mac_cmd: false, command: ctrl }
    }

    #[test]
    fn parses_key_names() {
        assert_eq!(Chord::parse("Ctrl+Shift+O").unwrap(), Chord { key: Key::O, ctrl: true, shift: true, alt: false });
        assert_eq!(Chord::parse("shift+right").unwrap(), Chord::shift(Key::ArrowRight));
        assert_eq!(Chord::parse("[").unwrap(), Chord::plain(Key::OpenBracket));
        assert_eq!(Chord::parse("space").unwrap(), Chord::plain(Key::Space));
        assert_eq!(Chord::parse("f11").unwrap(), Chord::plain(Key::F11));
        assert_eq!(Chord::parse("k").unwrap(), Chord::plain(Key::K));
        assert_eq!(Chord::parse("Shift+K").unwrap(), Chord::shift(Key::K));
        assert_eq!(Chord::parse("1").unwrap(), Chord::plain(Key::Num1));
        assert_eq!(Chord::parse("Ctrl++").unwrap(), Chord::ctrl(Key::Plus));
        assert!(Chord::parse("Hyper+K").is_err());
        assert!(Chord::parse("Ctrl+Banana").is_err());
        for map in [KeymapChoice::Lantern, KeymapChoice::Classic] {
            for c in Keymap::of(map).bindings.values().flatten() {
                assert_eq!(Chord::parse(&c.to_string()).unwrap(), *c, "{c} survives a round trip");
            }
        }
    }

    #[test]
    fn classic_modifiers_match_exactly_except_for_symbols() {
        let km = Keymap::of(KeymapChoice::Classic);
        assert_eq!(km.action(Key::Space, mods(false, false, false)), Some(Action::Play));
        assert_eq!(km.action(Key::Space, mods(false, true, false)), Some(Action::PlayReverse));
        assert_eq!(km.action(Key::J, mods(false, false, false)), Some(Action::ShuttleReverse));
        assert_eq!(km.action(Key::K, mods(false, false, false)), Some(Action::Stop));
        assert_eq!(km.action(Key::L, mods(false, false, false)), Some(Action::ShuttleForward));
        assert_eq!(km.action(Key::K, mods(false, true, false)), Some(Action::SkipGaps));
        assert_eq!(km.action(Key::L, mods(false, true, false)), Some(Action::LutNext));
        assert_eq!(km.action(Key::I, mods(false, false, false)), Some(Action::SetIn));
        assert_eq!(km.action(Key::I, mods(false, true, false)), Some(Action::ToggleInfo));
        assert_eq!(km.action(Key::O, mods(true, false, false)), Some(Action::Open));
        // egui's Copy event is looked up as C with Modifiers::COMMAND.
        assert_eq!(km.action(Key::C, Modifiers::COMMAND), Some(Action::CopyFrame));
        assert_eq!(km.action(Key::C, mods(true, true, false)), Some(Action::CopyTimecode));
        assert_eq!(km.action(Key::C, mods(true, false, true)), Some(Action::CopyMarquee));
        assert_eq!(km.action(Key::C, mods(false, false, false)), Some(Action::ChannelRgb));
        assert_eq!(km.action(Key::O, mods(true, true, false)), Some(Action::OpenFolder));
        assert_eq!(km.action(Key::O, mods(false, false, false)), Some(Action::SetOut));
        assert_eq!(km.action(Key::O, mods(false, true, false)), Some(Action::ToggleScopes));
        assert_eq!(km.action(Key::R, mods(true, false, false)), None);
        // German layout: [ is AltGr+8, i.e. Ctrl+Alt.
        assert_eq!(km.action(Key::OpenBracket, mods(true, false, true)), Some(Action::ExposureDown));
        assert_eq!(km.action(Key::CloseBracket, mods(false, false, false)), Some(Action::ExposureUp));
    }

    #[test]
    fn lantern_keys_on_american_and_german_keyboards() {
        let km = Keymap::default();
        let none = mods(false, false, false);
        let shift = mods(false, true, false);
        assert_eq!(km.action(Key::M, none), Some(Action::AddMarker));
        assert_eq!(km.action(Key::Enter, none), Some(Action::AddMarker));
        assert_eq!(km.action(Key::Z, mods(true, false, false)), Some(Action::UndoMarkers));
        assert_eq!(km.action(Key::ArrowDown, none), Some(Action::NextMarker));
        assert_eq!(km.action(Key::ArrowDown, shift), Some(Action::NextProblem));
        assert_eq!(km.action(Key::H, none), Some(Action::HideUi));
        // + is a key of its own on a German keyboard, Shift+= on an American one, where = does too.
        assert_eq!(km.action(Key::Plus, none), Some(Action::ExposureUp));
        assert_eq!(km.action(Key::Plus, shift), Some(Action::ExposureUp));
        assert_eq!(km.action(Key::Equals, none), Some(Action::ExposureUp));
        assert_eq!(km.action(Key::Minus, none), Some(Action::ExposureDown));
        // Ctrl+Shift+1 arrives as "!".
        let both = mods(true, true, false);
        assert_eq!(km.pressed(Key::Exclamationmark, Some(Key::Num1), both), Some(Action::ScopesWindow));
        assert_eq!(km.pressed(Key::Num1, Some(Key::Num1), mods(true, false, false)), Some(Action::ToggleScopes));
        assert_eq!(Chord::pressed(Key::Exclamationmark, Some(Key::Num1), both), Chord::ctrl_shift(Key::Num1));
        assert_eq!(Chord::pressed(Key::Z, Some(Key::Y), none), Chord::plain(Key::Z), "letters go by what they type");
    }

    #[test]
    fn key_maps_have_no_conflicts_and_cover_every_action() {
        for map in [KeymapChoice::Lantern, KeymapChoice::Classic] {
            let table: Vec<_> = shared().into_iter().chain(own(map)).collect();
            let km = Keymap::of(map);
            assert_eq!(table.len(), km.bindings.len(), "{map:?}: an action is listed twice");
            let mut seen = std::collections::HashMap::new();
            for a in Action::ALL {
                let later = [Action::HideUi, Action::GoIn, Action::GoOut, Action::Invert].contains(a);
                assert_eq!(km.chords(*a).is_empty(), map == KeymapChoice::Classic && later, "{map:?}: {a:?}");
                for c in km.chords(*a) {
                    assert_eq!(seen.insert(*c, *a), None, "{map:?}: {c} is bound twice");
                }
                assert_eq!(Action::from_name(a.name()), Some(*a));
            }
        }
    }

    #[test]
    fn overrides_replace_and_steal_keys() {
        let mut w = Vec::new();
        let o: BTreeMap<String, Vec<String>> = [
            ("play".to_string(), vec!["Q".to_string(), "Space".to_string()]),
            ("channel-red".to_string(), vec!["Shift+R".to_string()]),
            ("bogus".to_string(), vec!["X".to_string()]),
            ("fit".to_string(), vec!["Ctrl+Nope".to_string()]),
        ]
        .into();
        let km = Keymap::with_overrides(KeymapChoice::Lantern, &o, &mut w);
        assert_eq!(km.action(Key::Q, mods(false, false, false)), Some(Action::Play));
        assert_eq!(km.action(Key::Space, mods(false, false, false)), Some(Action::Play));
        assert_eq!(km.action(Key::R, mods(false, false, false)), None);
        assert_eq!(km.action(Key::R, mods(false, true, false)), Some(Action::ChannelRed));
        assert!(km.chords(Action::Fit).is_empty());
        assert_eq!(w.len(), 2, "{w:?}"); // unknown action, unknown key
        // Taking a key from another action says so.
        let mut w = Vec::new();
        let o: BTreeMap<String, Vec<String>> = [("fit".to_string(), vec!["R".to_string()])].into();
        let km = Keymap::with_overrides(KeymapChoice::Lantern, &o, &mut w);
        assert_eq!(km.action(Key::R, mods(false, false, false)), Some(Action::Fit));
        assert!(km.chords(Action::ChannelRed).is_empty());
        assert_eq!(w, vec!["[keys] R now does fit instead of channel-red".to_string()]);
    }
}
