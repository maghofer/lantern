//! The Lantern window: top bar, viewer, timeline, metadata panel and performance HUD.
//!
//! This thread never touches the disk. It asks the loader for frames and draws whatever is
//! ready, so it stays responsive however slow the storage is.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use egui::{Align2, Color32, FontId, RichText, Sense, Ui, vec2};
use lantern_core::RawImage;
use lantern_media::audio::AudioSync;
use lantern_media::playback;
use lantern_media::compare::{Compare, SyncBy};
use lantern_media::{DiskCache, FrameState, Loader, LoaderConfig, Session};
use lantern_render::compare::Frame;
use lantern_render::{Channel, CompareMode, CompareUniform, Deinterlace, Display, ViewTransform, ViewerCallback};

use crate::dock::Panel;
use crate::keymap::{Action, Keymap};
use crate::luts::{Listing, Luts};
use crate::meta;
use crate::marquee::Marquee;
use crate::probe::{self, StatsRunner};
use crate::theme;
use crate::tool::{ToolInput, ToolView, ViewerTool};
use crate::ruler::Scale;
use crate::timeline::{self, TimelineData};
use crate::sound::Sound;
use crate::viewer::ViewState;

const DEFAULT_FPS: f64 = 24.0;

/// Shuttle speeds (J / L): 2^n times the file's rate, n up to this (32×).
const MAX_SHUTTLE: u8 = 5;

/// Fixed playback rates offered in the bottom bar's rate menu.
const PLAY_RATES: &[f64] = &[12.0, 16.0, 18.0, 20.0, 22.0, 24000.0 / 1001.0, 24.0, 25.0, 30000.0 / 1001.0, 30.0, 48.0, 50.0, 60000.0 / 1001.0, 60.0];

struct Shown {
    id: u64,
    frame: i64,
    image: Arc<RawImage>,
}

#[derive(Default)]
struct Playback {
    playing: bool,
    direction: i64,
    next_due: Option<Instant>,
    /// Showing all frames: holding because the next frame is not there yet.
    buffering: bool,
    /// Realtime: where and when the clock started, the frame the loader should read next, and
    /// the read stride.
    clock: Option<(i64, Instant)>,
    read_head: Option<i64>,
    stride: i64,
    /// The frame playback with sound showed last; another one means the playhead was moved.
    sound_frame: Option<i64>,
    /// Playing forward into a scan in progress: waiting at the newest frame for the next.
    at_live_edge: bool,
    /// Shuttle speed (J / L): 2^shuttle times the file's rate; 0 is normal speed (the fixed rate,
    /// if one is set).
    shuttle: u8,
}

impl Playback {
    /// Playing in `direction` at `shuttle`, from the frame on screen (the clock starts again).
    fn start(direction: i64, shuttle: u8) -> Playback {
        Playback { playing: true, direction, shuttle, ..Default::default() }
    }
}

struct Perf {
    process_start: Instant,
    ui_times: VecDeque<(Instant, Duration)>,
    first_frame: Option<(Duration, Duration)>,
    gpu: String,
}

/// What the command line or a second launch hands to the window.
pub enum Handed {
    Session(Box<Session>),
    /// A folder (or a name that needs the file system to judge): opened like a dropped one.
    Resolve(PathBuf),
}

/// From the threads that pick or resolve what to open.
enum OpenMsg {
    /// Picked in a dialog: opened like a dropped path.
    Picked(PathBuf),
    /// A sound file picked to go with the open session.
    Attach(PathBuf),
    /// Folder `id` is still being listed; this is the first image found in it.
    First(u64, PathBuf),
    /// Path `id` resolved: the file to open, or why there is none.
    Resolved(u64, Result<PathBuf, String>),
    /// Path `id` is a disc (DVD, Blu-ray; folder or ISO image), opened.
    Disc(u64, Result<crate::disc::Opened, String>),
}

/// A folder being listed to find its main sequence (on a slow share, many seconds). Shown in
/// the viewer at once so an open is never silently pending, and given up when anything else is
/// opened meanwhile.
struct Opening {
    id: u64,
    path: PathBuf,
    started: Instant,
    progress: Arc<lantern_media::Resolving>,
    /// The first image the listing found, and whether it has been opened already.
    first: Option<PathBuf>,
    first_opened: bool,
}

/// While a folder is still being listed after this long, its first image is shown (its
/// sequence is almost always the one wanted). Quick listings (local drives) go straight to the
/// main sequence instead, so they never flash another one first.
const SHOW_FIRST_AFTER: Duration = Duration::from_millis(250);

/// Everything `main` prepares before the window exists.
pub struct Startup {
    pub loader: Arc<Loader>,
    /// SSD cache for network files, if configured.
    pub disk: Option<Arc<DiskCache>>,
    pub session: Option<Session>,
    /// Sessions opened outside the UI (folders, second launches); already reading. `Err` is a
    /// message for the top bar.
    pub handed_rx: Receiver<Result<Handed, String>>,
    pub process_start: Instant,
    pub warnings: Vec<String>,
    pub keys: Keymap,
    pub luts: Luts,
    /// Standard aspects for the marquee.
    pub aspects: Vec<f64>,
    /// Pixel probe size (one of `probe::SIZES`).
    pub probe_size: u32,
    /// The probe's values: the file's or those on screen.
    pub probe_values: crate::settings::ProbeValues,
    /// Read threads per loader (B gets its own loader with as many).
    pub read_threads: usize,
    /// RAM budget while a movie is open (`[cache] movie_ram_mb`), at most the whole budget.
    pub movie_budget: usize,
    /// Panels, scope and compare settings to start with.
    pub layout: crate::state::Layout,
    pub markers: crate::settings::MarkerSettings,
    pub check: crate::settings::CheckSettings,
    /// Playing on after a timeline click, and playing on open (`[playback]`).
    pub playback: crate::settings::PlaybackSettings,
    /// The window title shows the full path (`app.full_path_in_title`).
    pub full_path_in_title: bool,
    /// On the newest frame of a scan in progress, move on to new ones (`live.follow`).
    pub follow_live: bool,
    pub updates: crate::update::Updates,
    /// The playlist (its saved list already loading).
    pub playlist: crate::playlist::Playlist,
    /// Single window (`app.single_instance`): whatever is opened from outside goes on the playlist.
    pub single_window: bool,
}

/// The second source (B) and what the UI keeps about it.
struct BSide {
    compare: Compare,
    /// B's frame on screen (kept while the next one loads, like A's).
    shown: Option<Shown>,
    /// State of B's frame for the current A frame, and that frame's number.
    state: FrameState,
    frame: i64,
}

pub struct LanternApp {
    loader: Arc<Loader>,
    disk: Option<Arc<DiskCache>>,
    session: Option<Session>,
    /// B, when one is open.
    b: Option<BSide>,
    /// How A and B are shown together (mode, wipe, blend, B's placement and look).
    ab: crate::compare::CompareView,
    /// The scope panel (histogram) and what it measures.
    scope: crate::scopes::ScopeView,
    /// Key of the scope request made this frame (to know when the read-back clip counts match).
    scope_key: Option<u64>,
    /// Image column (A's pixels) under the pointer in the viewer, for the waveform.
    scope_hover_x: Option<f32>,
    /// For building the compare pipeline when B opens.
    render: lantern_render::egui_wgpu::RenderState,
    /// What the graphics card takes (frames beyond it are covered with the reason).
    gpu_limits: lantern_render::egui_wgpu::wgpu::Limits,
    /// The metadata panel shows B's frame.
    info_b: bool,
    /// The whole RAM budget; shared between A and B while B is open.
    budget_total: usize,
    /// At most this much of it for a movie (A or B).
    movie_budget: usize,
    read_threads: usize,
    /// B files to open, resolved off the UI thread.
    open_b_tx: Sender<Result<PathBuf, String>>,
    open_b_rx: Receiver<Result<PathBuf, String>>,
    current: i64,
    shown: Option<Shown>,
    next_id: u64,
    view: ViewState,
    channel: Channel,
    exposure: f32,
    /// View menu choice; what it means for a frame is `display()`.
    view_transform: ViewTransform,
    /// View > Invert: show `1 - value` on both sides (not remembered: it depends on the material).
    invert: bool,
    /// View > Deinterlace, on both sides. Off at every start (not remembered), so interlaced
    /// material shows its combing unless asked otherwise.
    deinterlace: Deinterlace,
    show_info: bool,
    /// A DVD or Blu-ray, while one is open (its titles are the sessions).
    disc: crate::disc::DiscUi,
    /// Skip the gaps of a sequence (and of B, when open): playback and stepping use only the frames
    /// that are there. `gap_list` is what is missing, in A's frame numbers (empty when not skipping).
    skip_gaps: bool,
    gap_list: Arc<playback::Gaps>,
    /// The last jump over a gap (first, last missing frame, when), for the bottom bar.
    gap_note: Option<(i64, i64, Instant)>,
    prev_current: i64,
    settings_win: crate::settings_window::SettingsWindow,
    /// Lantern's own Open window (files, folders and sequences in one).
    browser: crate::open_browser::OpenBrowser,
    markers: crate::markers::Markers,
    /// The integrity check, and whether its panel is showing.
    check: crate::check::Check,
    show_check: bool,
    /// Which panels show where.
    dock: crate::dock::Dock,
    /// How much of the viewer's right edge the panel over the picture covered last pass.
    covered: f32,
    /// The scopes' window as it was opened (its place is then the user's), and the measurement it
    /// last showed.
    scopes_start: Option<[f32; 4]>,
    scopes_drawn: Option<u64>,
    /// The window icon, for that window too (decoded on first use).
    icon: Option<Option<Arc<egui::IconData>>>,
    check_cfg: crate::settings::CheckSettings,
    show_hud: bool,
    /// Pixel probe values under the cursor, in the bottom bar.
    show_probe: bool,
    /// Metadata panel: filter text, and the last value copied (for a short "copied" note).
    info_filter: String,
    copied: Option<(String, Instant)>,
    play: Playback,
    /// Movie sound or an attached WAV, and the audio clock.
    sound: Sound,
    /// The waveform view of a sound file opened on its own.
    wave: crate::wave::WaveView,
    /// The part of the timeline shown, and its ruler in timecode (off: frame numbers).
    timeline: timeline::TimelineView,
    timeline_tc: bool,
    /// Right drag in the viewer: points moved since the last frame stepped.
    step_drag: f32,
    /// The frame [`Self::sync_frame`] last ran for.
    synced: i64,
    /// The latest frame on screen with timecode of its own, and that timecode.
    tc_anchor: Option<(i64, lantern_core::Timecode)>,
    /// Play every frame, as fast as the frames come (holding on a late one); off: keep realtime
    /// and drop frames when storage is too slow.
    all_frames: bool,
    /// Play at this rate rather than the file's (bottom bar rate menu); timecode and sound keep
    /// the file's rate, and sound is off while it differs.
    fixed_fps: Option<f64>,
    /// The rate menu's "Other" field.
    custom_fps: f64,
    /// A timeline click while playing goes on playing from there (`playback.keep_playing_on_seek`).
    keep_playing_on_seek: bool,
    /// Opening a file or folder starts playback (`playback.play_on_open`).
    play_on_open: bool,
    /// Ctrl+V with a frame number or timecode on the clipboard goes there (`playback.paste_to_jump`).
    paste_to_jump: bool,
    /// The window title shows the full path (`app.full_path_in_title`).
    full_path_in_title: bool,
    /// On the newest frame of a scan in progress, move on to new ones (`live.follow`).
    follow_live: bool,
    /// The last frame of the open media at the previous UI frame (to follow a growing one).
    live_last: Option<i64>,
    /// The frame and timecode fields of the bottom bar while typed in (else the current values).
    frame_text: String,
    tc_text: String,
    /// What the last copy or go-to did ("copied 1234", "not in this sequence"), for a moment.
    pos_note: Option<(String, bool, Instant)>,
    keys: Keymap,
    luts: Luts,
    marquee: Marquee,
    /// Stills of the frame on screen (to Pictures\Lantern and the clipboard).
    stills: crate::still::Stills,
    /// Show only this part of the image (cropped to a marquee), fitted to the viewer.
    crop: Option<crate::marquee::PxRect>,
    /// Pixel probe: square size, which values, what is under the cursor (A's and B's, the side's
    /// name when B is open; drawn by the bottom bar), and statistics over the marquee.
    probe_size: u32,
    probe_values: crate::settings::ProbeValues,
    probe_now: Vec<(Option<&'static str>, Vec<Option<f64>>)>,
    stats: StatsRunner,
    /// Difference statistics (difference mode) and what the last request was for.
    diff: crate::diff::DiffRunner,
    diff_key: Option<crate::diff::DiffKey>,
    /// The LUT menu was open last frame (it lists the folder again when it opens).
    lut_menu_open: bool,
    /// The key overview window (F1) and its search filter.
    show_keys: bool,
    palette: crate::palette::Palette,
    /// A note over the picture, for when the bars are hidden.
    toast: Option<(String, Instant)>,
    /// The frame number (or timecode) field takes the keyboard.
    type_position: bool,
    /// The window stays above other windows, even when another app has the focus. Not
    /// remembered between runs.
    on_top: bool,
    keys_filter: String,
    /// In and out point of the play range (None: start / end of the sequence).
    range_in: Option<i64>,
    range_out: Option<i64>,
    perf: Perf,
    /// Files to open, picked or resolved off the UI thread.
    open_tx: Sender<OpenMsg>,
    open_rx: Receiver<OpenMsg>,
    /// A folder being listed (the latest open, if it needs that).
    opening: Option<Opening>,
    next_open_id: u64,
    /// Sessions opened for a second launch (single instance); already reading.
    handed_rx: Receiver<Result<Handed, String>>,
    last_title: String,
    /// Problems the user should know about (e.g. a broken settings file), shown in the top bar.
    warnings: Vec<String>,
    /// The check for a newer version, and installing it.
    updates: crate::update::Updates,
    /// Bottom left of the Open button: the update popup hangs from it.
    open_button_bottom: egui::Pos2,
    /// How compact the top bar is drawn, to fit the window's width.
    bar_fit: BarFit,
    /// The layout as last written to `state.toml`, and a change waiting to be written (with
    /// when it was made: written once it has stood for a second, so a slider drag writes once).
    layout_saved: crate::state::Layout,
    layout_pending: Option<(crate::state::Layout, Instant)>,
    /// The faint picture in the empty viewer.
    backdrop: crate::art::Backdrop,
    playlist: crate::playlist::Playlist,
    /// Compare: B's pane's own zoom and pan (side by side), whether zoom and pan act on both
    /// panes, whether the playheads move together, and whether B's pane has the focus (the
    /// pointer is over it, or B is what is shown): it takes the keys.
    view_b: ViewState,
    link_view: bool,
    link_playheads: bool,
    focus_b: bool,
    /// A's frame at the last pass: while the playheads are not linked, B's stays where it is
    /// when A's moves.
    b_hold: Option<i64>,
    /// The playlist panel's place last frame (files dropped there are added, not opened).
    playlist_rect: Option<egui::Rect>,
    /// Whatever is opened from outside goes on the playlist too (`app.single_instance`).
    single_window: bool,
}

impl LanternApp {
    pub fn new(start: Startup, rs: &lantern_render::egui_wgpu::RenderState) -> Self {
        let Startup { loader, disk, session, handed_rx, process_start, warnings, keys, luts, aspects, probe_size, probe_values, read_threads, movie_budget, layout, markers, check, playback, full_path_in_title, follow_live, updates, playlist, single_window } = start;
        let opened_at_start = session.as_ref().map(|s| s.path.clone());
        let info = rs.adapter.get_info();
        let (open_tx, open_rx) = channel();
        let (open_b_tx, open_b_rx) = channel();
        let current = session.as_ref().map_or(0, |s| s.start_frame);
        let session_open = session.is_some();
        let budget_total = loader.stats().budget;
        let mut app = Self {
            loader,
            disk,
            session,
            b: None,
            ab: crate::compare::CompareView::default(),
            scope: crate::scopes::ScopeView::default(),
            scope_key: None,
            scope_hover_x: None,
            render: rs.clone(),
            gpu_limits: rs.device.limits(),
            info_b: false,
            budget_total,
            movie_budget,
            read_threads,
            open_b_tx,
            open_b_rx,
            current,
            shown: None,
            next_id: 1,
            view: ViewState::default(),
            channel: Channel::Rgb,
            exposure: 0.0,
            view_transform: luts.saved_view().unwrap_or_default(),
            invert: false,
            deinterlace: Deinterlace::Off,
            show_info: false,
            disc: crate::disc::DiscUi::default(),
            skip_gaps: false,
            timeline: Default::default(),
            timeline_tc: false,
            tc_anchor: None,
            step_drag: 0.0,
            synced: 0,
            gap_list: Arc::default(),
            gap_note: None,
            prev_current: current,
            settings_win: crate::settings_window::SettingsWindow::new(),
            browser: crate::open_browser::OpenBrowser::new(luts.saved_browser()),
            markers: crate::markers::Markers::new(markers),
            check: crate::check::Check::new(check.clone()),
            show_check: false,
            dock: Default::default(),
            covered: 0.0,
            scopes_start: None,
            scopes_drawn: None,
            icon: None,
            check_cfg: check.clone(),
            show_hud: false,
            show_probe: true,
            info_filter: String::new(),
            copied: None,
            play: Playback { playing: playback.play_on_open && session_open, direction: 1, ..Default::default() },
            keep_playing_on_seek: playback.keep_playing_on_seek,
            wave: Default::default(),
            play_on_open: playback.play_on_open,
            paste_to_jump: playback.paste_to_jump,
            full_path_in_title,
            follow_live,
            live_last: None,
            frame_text: String::new(),
            tc_text: String::new(),
            pos_note: None,
            sound: Sound::new(luts.saved_volume().unwrap_or(1.0)),
            all_frames: false,
            fixed_fps: None,
            custom_fps: 18.0,
            keys,
            luts,
            marquee: Marquee::new(aspects),
            stills: Default::default(),
            crop: None,
            probe_size,
            probe_values,
            probe_now: Vec::new(),
            stats: StatsRunner::new(),
            diff: crate::diff::DiffRunner::new(),
            diff_key: None,
            lut_menu_open: false,
            show_keys: false,
            palette: Default::default(),
            toast: None,
            type_position: false,
            on_top: false,
            keys_filter: String::new(),
            range_in: None,
            range_out: None,
            perf: Perf {
                process_start,
                ui_times: VecDeque::new(),
                first_frame: None,
                gpu: format!("{} ({:?})", info.name, info.backend),
            },
            open_tx,
            open_rx,
            opening: None,
            next_open_id: 1,
            handed_rx,
            last_title: String::new(),
            warnings,
            updates,
            open_button_bottom: egui::Pos2::ZERO,
            bar_fit: BarFit::default(),
            layout_saved: layout.clone(),
            layout_pending: None,
            backdrop: crate::art::Backdrop::default(),
            playlist,
            view_b: ViewState::default(),
            link_view: true,
            link_playheads: true,
            focus_b: false,
            b_hold: None,
            playlist_rect: None,
            single_window,
        };
        if let Some(p) = opened_at_start {
            app.note_opened(&p);
        }
        app.apply_layout(&layout);
        let picker = app.browser.picker();
        app.markers.set_picker(picker.clone());
        app.settings_win.set_picker(picker);
        app.settings_win.set_update_checker(app.updates.checker());
        app
    }

    /// Panels, scope and compare settings from `l`.
    fn apply_layout(&mut self, l: &crate::state::Layout) {
        (self.show_info, self.show_hud, self.show_probe) = (l.info, l.hud, l.probe);
        self.skip_gaps = l.skip_gaps;
        self.timeline_tc = l.timeline_tc;
        self.all_frames = l.all_frames;
        self.markers.show = l.markers;
        self.show_check = l.check;
        self.playlist.show = l.playlist;
        self.dock.pinned = l.panel_pinned;
        self.dock.scopes_undocked = l.scopes_undocked;
        self.dock.scopes_window = Some(l.scopes_window).filter(|w| *w != [0.0; 4]);
        self.playlist.view = if l.playlist_flat { crate::playlist::View::Flat } else { crate::playlist::View::Grouped };
        crate::layout::apply_scopes(&mut self.scope, l);
        crate::layout::apply_compare(&mut self.ab, l);
    }

    /// The layout now (what `state.toml` remembers).
    fn layout(&self) -> crate::state::Layout {
        let mut l = crate::state::Layout { info: self.show_info, skip_gaps: self.skip_gaps, timeline_tc: self.timeline_tc, all_frames: self.all_frames, markers: self.markers.show, check: self.show_check, hud: self.show_hud, probe: self.show_probe, playlist: self.playlist.show, playlist_flat: self.playlist.view == crate::playlist::View::Flat, panel_pinned: self.dock.pinned, scopes_undocked: self.dock.scopes_undocked, scopes_window: self.dock.scopes_window.unwrap_or_default(), ..Default::default() };
        crate::layout::capture_scopes(&self.scope, &mut l);
        crate::layout::capture_compare(&self.ab, &mut l);
        l
    }

    /// Once per UI pass: write the layout once a change has stood for a second.
    fn remember_layout(&mut self, ctx: &egui::Context) {
        let now = self.layout();
        if now == self.layout_saved {
            self.layout_pending = None;
            return;
        }
        let since = match &self.layout_pending {
            Some((l, t)) if *l == now => *t,
            _ => {
                self.layout_pending = Some((now.clone(), Instant::now()));
                Instant::now()
            }
        };
        let wait = Duration::from_secs(1).saturating_sub(since.elapsed());
        if wait.is_zero() {
            self.luts.remember_layout(now.clone(), false);
            self.layout_saved = now;
            self.layout_pending = None;
        } else {
            ctx.request_repaint_after(wait);
        }
    }

    fn open(&mut self, path: PathBuf) {
        self.disc.close();
        let session = Session::open_cached(&path, &self.loader, self.disk.as_ref());
        self.show_session(session);
    }

    /// A disc was opened: it starts as on a player (first play, usually its menu).
    fn open_disc(&mut self, o: crate::disc::Opened, ctx: &egui::Context) {
        let fx = self.disc.open(o, ctx);
        self.disc_effects(fx);
    }

    /// Carry out what the disc's navigation asks for.
    fn disc_effects(&mut self, fx: Vec<crate::disc::Effect>) {
        use crate::disc::Effect;
        for e in fx {
            match e {
                Effect::Open { title, from, play } => {
                    let Some(origin) = self.disc.origin() else { continue };
                    let name = self.disc.name();
                    let session = Session::open_title(&title, &name, &origin, &self.loader);
                    self.show_session(session);
                    self.current = from;
                    self.play = Playback { playing: play, direction: 1, ..Default::default() };
                }
                Effect::Seek { from, play } => {
                    self.current = from;
                    self.play = Playback { playing: play, direction: 1, ..Default::default() };
                    self.sound.stop();
                }
                Effect::Pause { at } => {
                    if let Some(f) = at {
                        self.current = f;
                    }
                    self.play.playing = false;
                    self.sound.stop();
                }
                Effect::Warn(w) => self.warnings.push(w),
            }
        }
    }

    /// A sound file (picked in the audio menu, or dropped on pictures) plays with the open
    /// session: lined up by timecode if it is BWF and the frames have TC, else from the first
    /// frame. With no pictures open it opens on its own.
    fn attach_audio(&mut self, path: PathBuf) {
        if self.session.as_ref().is_none_or(Session::is_sound) {
            self.open(path);
            return;
        }
        let (first, _) = self.extent();
        let fps = self.fps();
        // The first frame's timecode, from the frame on screen.
        let tc = self.shown.as_ref().and_then(|s| Some(s.image.info.timecode?.offset(first - s.frame, fps)));
        self.sound.attach(path, first, tc, fps);
    }

    /// The folder of the frame on screen (for dialogs to start in).
    fn session_folder(&self) -> Option<PathBuf> {
        self.session.as_ref().and_then(|s| s.path_for(self.current).parent().map(std::path::Path::to_path_buf))
    }

    /// The file dialog for a sound file to attach.
    fn attach_dialog(&self, ctx: &egui::Context) {
        let (tx, ctx) = (self.open_tx.clone(), ctx.clone());
        self.browser.picker().request(crate::open_browser::Request {
            title: "Attach sound".into(),
            mode: crate::open_browser::Mode::Files { label: "sound files", exts: lantern_media::audio::AUDIO_EXTENSIONS },
            key: "sound",
            start: None,
            fallback: self.session_folder(),
            on_pick: Box::new(move |p| {
                let _ = tx.send(OpenMsg::Attach(p));
                ctx.request_repaint();
            }),
        });
    }

    /// Switch to an opened session (from here or handed over by a second launch).
    fn show_session(&mut self, session: Session) {
        // The playlist item being left opens at this frame next time.
        if self.session.is_some() {
            self.playlist.leave_a(self.current);
        }
        if !session.is_title() {
            self.playlist.mark_a(&session.path);
        }
        self.sound.reset();
        self.wave.reset();
        self.timeline.reset();
        self.tc_anchor = None;
        self.current = session.start_frame;
        self.session = Some(session);
        self.live_last = None;
        self.shown = None;
        self.play = Playback { playing: self.play_on_open, direction: 1, ..Default::default() };
        // A fixed rate is for this file only: each one opens at its own rate.
        self.fixed_fps = None;
        self.range_in = None;
        self.range_out = None;
        self.perf.first_frame = None;
        self.view.fit = true;
        self.view_b.fit = true;
        self.b_hold = None;
        // A marquee or crop belongs to the image it was drawn on.
        self.marquee.rect = None;
        self.crop = None;
        // B stays open and is lined up with the new A.
        if let Some(b) = &mut self.b {
            b.compare.resync(self.current);
        }
        self.apply_budgets();
    }

    /// Give up the folder being listed, if any (something else is being opened).
    fn cancel_opening(&mut self) {
        if let Some(o) = self.opening.take() {
            o.progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Once per UI pass: messages from the open threads, and the first image of a folder that
    /// is taking long to list.
    fn poll_opening(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.open_rx.try_recv() {
            match m {
                OpenMsg::Picked(p) => self.open_any(p, ctx),
                OpenMsg::Attach(p) => self.attach_audio(p),
                OpenMsg::First(id, p) => {
                    if let Some(o) = self.opening.as_mut().filter(|o| o.id == id) {
                        o.first = Some(p);
                    }
                }
                OpenMsg::Disc(id, r) => {
                    if !self.opening.as_ref().is_some_and(|o| o.id == id) {
                        continue;
                    }
                    let path = self.opening.take().expect("checked").path;
                    match r {
                        Ok(o) => {
                            self.open_disc(o, ctx);
                            self.note_opened(&path);
                        }
                        Err(e) => self.warnings.push(e),
                    }
                }
                OpenMsg::Resolved(id, r) => {
                    // A result for an open that was replaced since is dropped.
                    if !self.opening.as_ref().is_some_and(|o| o.id == id) {
                        continue;
                    }
                    let o = self.opening.take().expect("checked");
                    match r {
                        Ok(p) => {
                            self.open_resolved(&o, p.clone());
                            self.note_opened(&p);
                        }
                        Err(e) => self.warnings.push(e),
                    }
                }
            }
        }
        let Some(o) = &mut self.opening else { return };
        if !o.first_opened
            && o.started.elapsed() >= SHOW_FIRST_AFTER
            && let Some(first) = o.first.clone()
        {
            o.first_opened = true;
            self.open(first);
        }
        // Keep the elapsed time and the file count moving.
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    /// A listed folder's main sequence. If its first image is on screen already and belongs to
    /// that sequence, the session stays (no second read and listing); only the playhead moves to
    /// the sequence's first frame, unless the user has moved it.
    fn open_resolved(&mut self, o: &Opening, path: PathBuf) {
        let same = o.first_opened && self.session.as_ref().is_some_and(|s| lantern_media::same_sequence(&s.path, &path));
        if !same {
            self.open(path);
            return;
        }
        let start = self.session.as_ref().map(|s| s.start_frame);
        if let Some((frame, start)) = lantern_media::frame_of(&path).zip(start)
            && self.current == start
            && !self.play.playing
        {
            self.current = frame;
        }
    }

    /// Open `path` as B next to A. Image files and movies open at once; folders and other names
    /// are resolved on a background thread first (see `open_b_any`).
    fn open_b(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.session.is_none() {
            self.warnings.push("Compare: open A first, then the source to compare it with".into());
            return;
        }
        if lantern_media::audio::is_audio_path(&path) || self.session.as_ref().is_some_and(Session::is_sound) {
            self.warnings.push("Compare: A and B must be images or movies, not sound files".into());
            return;
        }
        self.close_b();
        let half = self.budget_total / 2;
        self.loader.set_budget(self.budget_total - half);
        let repaint = ctx.clone();
        let cfg = LoaderConfig { threads: self.read_threads, budget_bytes: half };
        let compare = Compare::open(&path, self.current, cfg, self.disk.as_ref(), move || repaint.request_repaint());
        self.b = Some(BSide { compare, shown: None, state: FrameState::NotCached, frame: self.current });
        self.playlist.mark_b(Some(&path));
        self.view_b = self.view;
        (self.link_view, self.link_playheads, self.b_hold) = (true, true, None);
        // The compare shader is built in the background while B's first frame loads.
        let repaint = ctx.clone();
        lantern_render::warm_compare(&self.render, move || repaint.request_repaint());
    }

    fn open_b_any(&mut self, path: PathBuf, ctx: &egui::Context) {
        if lantern_media::is_image_path(&path) {
            self.open_b(path, ctx);
            return;
        }
        let (tx, ctx) = (self.open_b_tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(lantern_media::resolve_open_path(&path));
            ctx.request_repaint();
        });
    }

    /// Close B and give A the whole budget again. B's cache is freed and its threads joined on a
    /// background thread. How they were shown (`ab`) stays for the next B.
    fn close_b(&mut self) {
        self.scope.source_b = false;
        self.playlist.mark_b(None);
        if let Some(b) = self.b.take() {
            let _ = std::thread::Builder::new().name("lantern-close-b".into()).spawn(move || drop(b));
        }
        self.info_b = false;
        self.apply_budgets();
    }

    /// Once per UI pass (and when B closes): the RAM budget of A's loader and B's. B shares the
    /// total with A by frame size. A movie gets at most `movie_budget` (decoding is fast, and
    /// filling half the RAM with a whole decoded movie only crowded out everything else); what
    /// it leaves goes to the other side.
    fn apply_budgets(&self) {
        let cap = |s: &Session, bytes: usize| if s.is_movie() { bytes.min(self.movie_budget) } else { bytes };
        let Some(a) = &self.session else {
            self.loader.set_budget(self.budget_total);
            return;
        };
        let Some(b) = &self.b else {
            self.loader.set_budget(cap(a, self.budget_total));
            return;
        };
        let a_size = self.shown.as_ref().map(|s| s.image.byte_size());
        let b_size = b.shown.as_ref().map(|s| s.image.byte_size());
        let (a_share, b_share) = lantern_media::compare::split_budget(self.budget_total, a_size, b_size);
        let (a_capped, b_capped) = (cap(a, a_share), cap(&b.compare.session, b_share));
        self.loader.set_budget(cap(a, a_capped + (b_share - b_capped)));
        b.compare.loader().set_budget(cap(&b.compare.session, b_capped + (a_share - a_capped)));
    }

    /// Once per UI pass: sync B to A, let B's loader follow A's playhead (`read_at`, as given to
    /// A's loader), and pick up B's frame.
    fn update_b(&mut self, read_at: i64, direction: i64, stride: i64) {
        // Playheads not linked: B's stays put while A's is moved (playing moves both).
        let before = self.b_hold.replace(self.current);
        if !self.link_playheads
            && !self.play.playing
            && let (Some(prev), Some(b)) = (before, &mut self.b)
            && prev != self.current
        {
            b.compare.nudge(prev - self.current);
        }
        let fps = self.fps();
        let a_range = self.session.as_ref().map(|s| s.scan_info()).filter(|i| i.done && i.error.is_none()).map(|i| (i.first, i.last));
        let Some(b) = &mut self.b else { return };
        let c = &mut b.compare;
        if let Some(s) = &self.shown {
            c.observe_a(s.frame, &s.image.info, fps);
        }
        c.update(a_range);
        c.follow(read_at, direction, stride);
        let (frame, state) = c.get(self.current);
        if let FrameState::Ready(img) = &state {
            c.observe_b(frame, &img.info, fps);
            if b.shown.as_ref().is_none_or(|s| s.frame != frame || !Arc::ptr_eq(&s.image, img)) {
                b.shown = Some(Shown { id: self.next_id, frame, image: img.clone() });
                self.next_id += 1;
            }
        }
        (b.frame, b.state) = (frame, state);
    }

    /// B's frame rate (its frames' own, else A's).
    fn fps_b(&self) -> f64 {
        let b = self.b.as_ref().and_then(|b| b.shown.as_ref());
        b.and_then(|s| s.image.info.frame_rate).filter(|f| *f > 0.0).unwrap_or_else(|| self.fps())
    }

    /// B's timecode for the current A frame.
    fn timecode_b(&self) -> Option<lantern_core::Timecode> {
        let b = self.b.as_ref()?;
        let s = b.shown.as_ref()?;
        Some(s.image.info.timecode?.offset(b.frame - s.frame, self.fps_b()))
    }

    /// Start or stop playback in `direction`.
    /// Plays whatever the buffer holds: realtime drops frames to keep time, all frames holds on
    /// a late one. Nothing open: nothing to play.
    fn toggle_play(&mut self, direction: i64) {
        let playing = !self.play.playing && self.session.is_some();
        self.play = Playback { playing, direction, ..Default::default() };
        // Started again by the playback tick when it plays forward with a track.
        self.sound.stop();
    }

    /// The frame rate in the bottom bar; a click picks a fixed rate to play at instead of the
    /// file's (gold while one is set).
    fn rate_menu(&mut self, ui: &mut Ui) {
        let file = self.fps();
        let text = match self.fixed_fps {
            Some(f) => RichText::new(format!("{} fps fixed", rate_text(f))).color(theme::ACCENT_TEXT),
            None => RichText::new(format!("{file:.3} fps")).weak(),
        };
        let mut pick = None;
        ui.menu_button(text, |ui| {
            if ui.selectable_label(self.fixed_fps.is_none(), format!("File's rate ({file:.3} fps)")).clicked() {
                pick = Some(None);
                ui.close();
            }
            ui.separator();
            for &f in PLAY_RATES {
                let on = self.fixed_fps.is_some_and(|x| (x - f).abs() < 1e-6);
                if ui.selectable_label(on, format!("{} fps", rate_text(f))).clicked() {
                    pick = Some(Some(f));
                    ui.close();
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Other");
                let r = ui.add(egui::DragValue::new(&mut self.custom_fps).speed(0.1).range(1.0..=240.0).max_decimals(3).suffix(" fps"));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Play at this rate").clicked() || enter {
                    pick = Some(Some(self.custom_fps));
                    ui.close();
                }
            });
        })
        .response
        .on_hover_text(format!(
            "Playback rate. Click to play at a fixed rate instead of the file's {file:.3} fps; timecode keeps the file's rate, \
             and sound is off while the rates differ. Shuttling ({} / {}) runs at 2× … 32× the file's rate.",
            self.keys.keys_text(Action::ShuttleForward),
            self.keys.keys_text(Action::ShuttleReverse)
        ));
        if let Some(p) = pick {
            self.set_fixed_fps(p);
        }
    }

    /// J / L: one step along the speed ladder towards `direction` (see `playback::shuttle_step`):
    /// L goes −4× → −2× → −1× → 1× → 2× … 32×, J the other way. Above 1× the speed is a multiple
    /// of the file's rate, setting a fixed rate aside until back at normal speed.
    fn shuttle(&mut self, direction: i64) {
        if self.session.is_none() {
            return;
        }
        let now = self.play.playing.then_some((self.play.direction, self.play.shuttle));
        let next = playback::shuttle_step(now, direction, MAX_SHUTTLE);
        if now == Some(next) {
            return;
        }
        self.play = Playback::start(next.0, next.1);
        self.sound.stop();
    }

    /// K: stop, and back to normal speed for the next Play.
    fn stop(&mut self) {
        self.play.playing = false;
        self.play.shuttle = 0;
        self.sound.stop();
    }

    /// Play at `fps` instead of the file's rate (`None`: the file's rate). Playing goes on from
    /// the frame on screen at the new rate.
    fn set_fixed_fps(&mut self, fps: Option<f64>) {
        let fps = fps.filter(|f| f.is_finite() && *f > 0.0).map(|f| f.clamp(1.0, 1000.0));
        if fps == self.fixed_fps {
            return;
        }
        self.fixed_fps = fps;
        if self.play.playing {
            self.play = Playback::start(self.play.direction, self.play.shuttle);
            self.sound.stop();
        }
    }

    /// The rate playback runs at: the file's rate times the shuttle speed, or at normal speed
    /// the fixed rate if one is set.
    fn play_fps(&self) -> f64 {
        // Following B's sound, the clock runs at B's rate (see `Sound::clock_fps`).
        let file = self.sound.clock_fps(self.fps());
        match (self.play.shuttle, self.fixed_fps) {
            (0, Some(f)) => f,
            (s, _) => file * f64::from(1u32 << s),
        }
    }

    /// Does playback run at another rate than the file's (shuttling, or a fixed rate that is not
    /// the file's)? Then there is no sound.
    fn varispeed(&self) -> bool {
        self.play.shuttle > 0 || self.fixed_fps.is_some_and(|f| (f - self.sound.clock_fps(self.fps())).abs() > 1e-3)
    }

    /// Does playback keep to the clock, dropping frames? Off ("Show all frames") at normal speed
    /// only: shuttling always keeps to the clock.
    fn realtime(&self) -> bool {
        !self.all_frames || self.play.shuttle > 0
    }

    /// A scan in progress: keep the UI looking (the watcher does not wake it), and move the
    /// playhead on to new frames when it is on the newest one and stopped (`live.follow`).
    fn follow_live_edge(&mut self, ctx: &egui::Context) {
        let Some(s) = &self.session else { return };
        let info = s.scan_info();
        if info.live.watching {
            ctx.request_repaint_after(Duration::from_millis(400));
        }
        if !info.done {
            return;
        }
        let prev = self.live_last.replace(info.last);
        if let Some(prev) = prev
            && info.last > prev
            && self.follow_live
            && !self.play.playing
            && self.current == prev
            && self.range_out.is_none()
        {
            self.current = info.last;
        }
    }

    /// Watch the open media for new frames, or stop (F5, the watch button).
    fn toggle_watch(&mut self) {
        if let Some(s) = &self.session
            && s.can_watch()
        {
            s.set_watching(Some(!s.watching()));
        }
    }

    /// Playing forward into a scan in progress (no out point): wait at the newest frame.
    fn holds_at_live_edge(&self) -> bool {
        self.follow_live
            && self.play.direction > 0
            && self.range_out.is_none()
            && self.session.as_ref().is_some_and(|s| s.scan_info().live.watching)
    }

    /// Is the playhead skipping gaps (on, and there are some)?
    fn skipping(&self) -> bool {
        self.skip_gaps && !self.gap_list.is_empty()
    }

    /// ... and is there a gap inside `range`?
    fn skipping_in(&self, range: (i64, i64)) -> bool {
        self.skipping() && self.gap_list.below(range.0) < self.gap_list.below(range.1 + 1)
    }

    /// What is missing, in A's frame numbers (A's gaps and B's), while skipping; else nothing.
    fn refresh_gaps(&mut self) {
        if !self.skip_gaps {
            if !self.gap_list.is_empty() {
                self.gap_list = Arc::default();
            }
        } else {
            let a = self.session.as_ref().map(|s| s.scan_info().gaps).unwrap_or_default();
            let merged = match &self.b {
                None => a,
                Some(b) => Arc::new(a.with(b.compare.timeline().1.runs().iter().copied())),
            };
            if *merged != *self.gap_list {
                self.gap_list = merged;
            }
        }
        // The loaders read ahead over the frames that are there, so a long gap does not use up
        // their window (the same list is a no-op).
        self.loader.set_skip(self.gap_list.clone());
        if let Some(b) = &mut self.b {
            b.compare.set_skip(self.gap_list.clone());
        }
    }

    /// Does the sequence (or B) have frames missing?
    fn has_gaps(&self) -> bool {
        self.session.as_ref().is_some_and(|s| !s.scan_info().gaps.is_empty()) || self.b.as_ref().is_some_and(|b| !b.compare.timeline().1.is_empty())
    }

    /// Switch between all frames and realtime; playing goes on from the frame on screen.
    fn set_all_frames(&mut self, on: bool) {
        if on == self.all_frames {
            return;
        }
        self.all_frames = on;
        self.sound.stop();
        if self.play.playing {
            self.play = Playback::start(self.play.direction, self.play.shuttle);
        }
    }

    fn set_skip_gaps(&mut self, on: bool) {
        self.skip_gaps = on;
        self.gap_note = None;
        self.refresh_gaps();
        // Standing on a gap: move to the frame that is there.
        if self.skipping() {
            let (first, last) = self.extent();
            self.current = playback::nearest_present(self.current, self.play.direction, (first, last), &self.gap_list);
        }
    }

    /// Remember a jump over a gap for the bottom bar ("gap 1234–1301 skipped").
    fn track_gap_note(&mut self) {
        let prev = std::mem::replace(&mut self.prev_current, self.current);
        if !self.skipping() || (self.current - prev).abs() < 2 {
            return;
        }
        let dir = (self.current - prev).signum();
        let (a, b) = (prev + dir, self.current - dir);
        let (lo, hi) = (a.min(b), a.max(b));
        if self.gap_list.run_at(lo).is_some_and(|r| r.1 >= hi) {
            self.gap_note = Some((lo, hi, Instant::now()));
        }
    }

    /// Frames playback loops over: the in/out range, or the whole sequence.
    fn play_range(&self) -> (i64, i64) {
        let (first, last) = self.extent();
        let a = self.range_in.unwrap_or(first).clamp(first, last);
        let b = self.range_out.unwrap_or(last).clamp(first, last);
        (a.min(b), a.max(b))
    }

    /// Open a file or a folder (dropped, picked or handed over). Image files open at once;
    /// anything else (a folder, or a name the UI cannot judge without asking the file system)
    /// is resolved on a background thread, so a slow share never blocks the UI; the viewer shows
    /// that it is opening until then. Any newer open replaces it (and stops its listing).
    fn open_any(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.cancel_opening();
        self.playlist.cancel_drop_open();
        if lantern_media::is_image_path(&path) {
            self.open(path.clone());
            self.note_opened(&path);
            return;
        }
        let id = self.next_open_id;
        self.next_open_id += 1;
        let progress = Arc::new(lantern_media::Resolving::default());
        self.opening = Some(Opening { id, path: path.clone(), started: Instant::now(), progress: progress.clone(), first: None, first_opened: false });
        let (tx, ctx) = (self.open_tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name("lantern-resolve".into()).spawn(move || {
            let first = |p: PathBuf| {
                let _ = tx.send(OpenMsg::First(id, p));
                ctx.request_repaint();
            };
            // A DVD or Blu-ray (a folder with VIDEO_TS or BDMV, such a folder, or an ISO image).
            if let Some(root) = lantern_media::disc::find_root(&path) {
                let _ = tx.send(OpenMsg::Disc(id, crate::disc::Opened::open(&root)));
                ctx.request_repaint();
                return;
            }
            let r = lantern_media::resolve_open_path_watched(&path, &progress, first);
            let _ = tx.send(OpenMsg::Resolved(id, r));
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            self.opening = None;
            self.warnings.push(format!("cannot open: {e}"));
        }
    }

    /// The file dialog for opening (files and folders in one window), starting where it was
    /// left, or in the open sequence's folder.
    fn open_dialog(&mut self, ctx: &egui::Context) {
        let (tx, ctx) = (self.open_tx.clone(), ctx.clone());
        self.browser.picker().request(crate::open_browser::Request {
            title: "Open".into(),
            mode: crate::open_browser::Mode::Media,
            key: "open",
            start: None,
            fallback: self.session_folder(),
            on_pick: Box::new(move |p| {
                let _ = tx.send(OpenMsg::Picked(p));
                ctx.request_repaint();
            }),
        });
    }

    /// Something was opened from outside (Explorer, a drop, the Open dialog): in single window
    /// mode it goes on the playlist.
    fn note_opened(&mut self, path: &std::path::Path) {
        if self.single_window {
            self.playlist.add_opened(path);
        } else {
            self.playlist.mark_a(path);
        }
    }

    /// Open a playlist item as A, where it was left.
    fn open_item(&mut self, item: crate::playlist::Item, ctx: &egui::Context) {
        use crate::playlist::Kind;
        self.cancel_opening();
        self.playlist.cancel_drop_open();
        if item.kind == Kind::Disc {
            // Resolved off the UI thread like any disc.
            self.open_any(item.path.clone(), ctx);
            return;
        }
        self.open(item.open_path());
        // A sequence opens at its frame; a movie or sound file is moved there.
        if matches!(item.kind, Kind::Movie | Kind::Sound)
            && let Some(f) = item.position
        {
            self.current = f.max(0);
        }
    }

    /// Compare A with a playlist item (opened as B).
    fn open_item_b(&mut self, item: crate::playlist::Item, ctx: &egui::Context) {
        if item.kind == crate::playlist::Kind::Disc {
            self.warnings.push("Compare: a disc cannot be B; open one of its titles' files instead".into());
            return;
        }
        self.open_b(item.first_path(), ctx);
    }

    /// The next (`step` 1) or previous (-1) playlist item, opened.
    fn open_neighbour(&mut self, step: i64, ctx: &egui::Context) {
        if let Some(item) = self.playlist.neighbour(step) {
            self.open_item(item, ctx);
        }
    }

    /// The Add dialog of the playlist (files or a folder).
    fn playlist_add_dialog(&self) {
        let add = self.playlist.adder();
        self.browser.picker().request(crate::open_browser::Request {
            title: "Add to playlist".into(),
            mode: crate::open_browser::Mode::Media,
            key: "playlist",
            start: None,
            fallback: self.session_folder(),
            on_pick: Box::new(add),
        });
    }

    fn playlist_panel(&mut self, ui: &mut Ui) {
        let hint = format!("{} / {}: next / previous item.", self.keys.hint(Action::PlaylistNext), self.keys.hint(Action::PlaylistPrevious));
        let act = self.playlist.panel(ui, self.b.is_some(), &hint);
        let ctx = ui.ctx().clone();
        match act {
            Some(crate::playlist_panel::PanelAction::Open(it)) => self.open_item(it, &ctx),
            Some(crate::playlist_panel::PanelAction::OpenB(it)) => self.open_item_b(it, &ctx),
            Some(crate::playlist_panel::PanelAction::Add) => self.playlist_add_dialog(),
            None => {}
        }
    }

    /// Once per UI pass: what the open A session knows about its length, for its playlist item.
    fn sync_playlist(&mut self) {
        let (Some(s), Some(shown)) = (&self.session, &self.shown) else { return };
        if self.playlist.a.is_none() || s.is_title() || s.is_sound() {
            return;
        }
        let info = s.scan_info();
        if info.done && info.error.is_none() && info.count > 0 {
            self.playlist.observe_a(info.first, info.last, info.count, &s.path_for(info.first), shown.image.info.frame_rate);
        }
    }

    fn extent(&self) -> (i64, i64) {
        match &self.session {
            Some(s) => {
                let info = s.scan_info();
                (info.first.min(self.current), info.last.max(self.current))
            }
            None => (0, 0),
        }
    }

    fn fps(&self) -> f64 {
        self.shown.as_ref().and_then(|s| s.image.info.frame_rate).filter(|f| *f > 0.0).unwrap_or(DEFAULT_FPS)
    }

    fn seek(&mut self, frame: i64) {
        let (first, last) = self.extent();
        self.current = frame.clamp(first, last);
    }

    /// Volume a step up or down (unmutes), remembered for the next run.
    fn change_volume(&mut self, steps: f32) {
        self.sound.step_volume(steps);
        self.luts.remember_volume(self.sound.volume());
    }

    /// Move the sound `frames` later (negative: earlier). While playing it restarts in place.
    fn nudge_audio(&mut self, frames: f64) {
        self.sound.offset += frames;
        if self.sound.started() {
            self.sound.stop();
        }
    }

    /// Turn key presses into actions through the key map (see `keymap.rs`).
    ///
    /// Only a focused text field keeps the keys. Any other focused widget gives its focus up:
    /// egui moves focus to the next button on Tab (our HUD key) and presses it on Space (play),
    /// so after Tab, Space opened the file dialog and no shortcut worked any more. Mapped keys are
    /// taken out of the input, so widgets never act on them as well.
    fn handle_keys(&mut self, ui: &Ui) {
        let ctx = ui.ctx();
        if ctx.text_edit_focused() || self.settings_win.capturing() || self.palette.is_open() {
            return;
        }
        // The Open browser takes the keys while it is up (only Ctrl+O closes it again).
        if self.browser.is_open() {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::O)) {
                self.browser.close();
            }
            return;
        }
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        // A disc menu on screen takes the arrow keys and Enter.
        self.disc.keys(ctx);
        // The playlist, last clicked in: Delete, Enter and Ctrl+A act on its selection.
        if self.playlist_rect.is_some() && self.playlist.focused {
            let (del, enter, all) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Delete),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                    i.consume_key(egui::Modifiers::COMMAND, egui::Key::A),
                )
            });
            if del {
                self.playlist.remove_selected();
            }
            if all {
                self.playlist.select_all();
            }
            if enter
                && let [one] = self.playlist.selection().as_slice()
            {
                self.open_item(one.clone(), ctx);
            }
        }
        let (actions, pasted) = self.take_actions(ctx);
        for a in actions {
            self.run(a, ui.ctx());
        }
        if let Some(t) = pasted {
            self.go_to(t);
        }
    }

    /// The actions of the keys pressed in the current window, taken out of its input, and a frame
    /// number or timecode pasted there.
    fn take_actions(&self, ctx: &egui::Context) -> (Vec<Action>, Option<crate::goto::Target>) {
        let keys = &self.keys;
        let paste = self.paste_to_jump && self.session.is_some();
        let mut pasted = None;
        let actions: Vec<Action> = ctx.input_mut(|i| {
            let mut out = Vec::new();
            i.events.retain(|e| {
                // Ctrl+V with a frame number or timecode on the clipboard: go there.
                if let egui::Event::Paste(text) = e
                    && paste
                    && let Some(t) = crate::goto::parse(text)
                {
                    pasted = Some(t);
                    return false;
                }
                let action = match e {
                    egui::Event::Key { key, physical_key, pressed: true, repeat, modifiers } => {
                        keys.pressed(*key, *physical_key, *modifiers).map(|a| (!*repeat || a.repeats()).then_some(a))
                    }
                    // egui turns Ctrl+C / Ctrl+X into these instead of key events.
                    egui::Event::Copy => keys.action(egui::Key::C, egui::Modifiers::COMMAND).map(Some),
                    egui::Event::Cut => keys.action(egui::Key::X, egui::Modifiers::COMMAND).map(Some),
                    _ => None,
                };
                // Mapped keys (also ignored repeats) are ours; everything else stays for egui.
                match action {
                    Some(a) => {
                        out.extend(a);
                        false
                    }
                    None => true,
                }
            });
            out
        });
        (actions, pasted)
    }

    /// Stop and go `n` frames on (negative: back).
    fn step_frames(&mut self, n: i64) {
        self.play.playing = false;
        self.sound.stop();
        // B's pane has the focus and the playheads are not linked: only B's moves.
        if self.b_focused() && !self.link_playheads {
            self.nudge_b(n);
            return;
        }
        let target = if self.skipping() { playback::step_present(self.current, n, self.extent(), &self.gap_list) } else { self.current + n };
        self.seek(target);
        // The new frame's sound, once.
        let fps = self.fps();
        self.sound.step(self.current, fps);
    }

    /// Right drag in the viewer: right steps forward, left back, a frame every few points.
    fn drag_step(&mut self, resp: &egui::Response) {
        const POINTS_PER_FRAME: f32 = 10.0;
        if resp.drag_started_by(egui::PointerButton::Secondary) {
            self.step_drag = 0.0;
        }
        if !resp.dragged_by(egui::PointerButton::Secondary) {
            return;
        }
        resp.ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        self.step_drag += resp.drag_delta().x;
        let n = (self.step_drag / POINTS_PER_FRAME).trunc();
        if n != 0.0 {
            self.step_drag -= n * POINTS_PER_FRAME;
            self.step_frames(n as i64);
        }
    }

    fn run(&mut self, action: Action, ctx: &egui::Context) {
        let (first, last) = self.extent();
        let toggle = |app: &mut Self, c: Channel| app.channel = if app.channel == c { Channel::Rgb } else { c };
        match action {
            Action::StepForward => self.step_frames(1),
            Action::StepBack => self.step_frames(-1),
            Action::StepForward10 => self.step_frames(10),
            Action::StepBack10 => self.step_frames(-10),
            Action::FirstFrame if self.b_focused() && !self.link_playheads => self.b_to_end(false),
            Action::LastFrame if self.b_focused() && !self.link_playheads => self.b_to_end(true),
            Action::FirstFrame if self.skipping() => self.seek(playback::nearest_present(first, 1, (first, last), &self.gap_list)),
            Action::LastFrame if self.skipping() => self.seek(playback::nearest_present(last, -1, (first, last), &self.gap_list)),
            Action::FirstFrame => self.seek(first),
            Action::LastFrame => self.seek(last),
            Action::SkipGaps => self.set_skip_gaps(!self.skip_gaps),
            Action::ToggleWatch => self.toggle_watch(),
            Action::Play => self.toggle_play(1),
            Action::PlayReverse => self.toggle_play(-1),
            Action::ShuttleForward => self.shuttle(1),
            Action::ShuttleReverse => self.shuttle(-1),
            Action::Stop => self.stop(),
            Action::AllFrames => self.set_all_frames(!self.all_frames),
            Action::SetIn => self.range_in = Some(self.current),
            Action::SetOut => self.range_out = Some(self.current),
            Action::ClearInOut => (self.range_in, self.range_out) = (None, None),
            Action::GoIn => self.go_to_point(self.range_in, "in"),
            Action::GoOut => self.go_to_point(self.range_out, "out"),
            Action::NextProblem => self.go_to_problem(1),
            Action::PreviousProblem => self.go_to_problem(-1),
            Action::GoTo => {
                // The field is in the bottom bar.
                self.dock.hidden = false;
                self.type_position = self.session.is_some();
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            Action::ChannelRed => toggle(self, Channel::Red),
            Action::ChannelGreen => toggle(self, Channel::Green),
            Action::ChannelBlue => toggle(self, Channel::Blue),
            Action::ChannelAlpha => toggle(self, Channel::Alpha),
            Action::ChannelLuma => toggle(self, Channel::Luma),
            Action::ChannelRgb => self.channel = Channel::Rgb,
            Action::Invert => self.invert = !self.invert,
            Action::Neutral => {
                (self.exposure, self.channel, self.invert) = (0.0, Channel::Rgb, false);
                self.luts.off();
            }
            // In difference mode the exposure keys set the difference gain instead.
            Action::ExposureUp if self.b.is_some() && self.ab.differencing() => self.ab.step_gain(true),
            Action::ExposureDown if self.b.is_some() && self.ab.differencing() => self.ab.step_gain(false),
            Action::ExposureUp => self.exposure += 0.5,
            Action::ExposureDown => self.exposure -= 0.5,
            Action::ExposureReset => self.exposure = 0.0,
            Action::ViewNext => self.set_view_transform(self.view_transform.next()),
            Action::LutToggle => self.warnings.extend(self.luts.toggle()),
            Action::LutNext => self.warnings.extend(self.luts.cycle(1)),
            Action::LutPrevious => self.warnings.extend(self.luts.cycle(-1)),
            Action::LutOpen => self.luts.open_dialog(&self.browser.picker()),
            Action::ClearMarquee => self.reset_marquee(),
            Action::ToggleMarqueeOverlay => self.marquee.visible = !self.marquee.visible,
            Action::CopyMarquee => self.copy_marquee(ctx),
            Action::CopyFrame => self.copy_position(ctx, false),
            Action::CopyTimecode => self.copy_position(ctx, true),
            Action::ToggleCrop => self.toggle_crop(),
            Action::Still => self.take_still(ctx),
            Action::Fit => self.for_views(|v| v.fit = true),
            Action::Zoom100 => self.for_views(|v| v.set_zoom(1.0)),
            Action::Zoom200 => self.for_views(|v| v.set_zoom(2.0)),
            Action::ProbeSize => {
                let i = probe::SIZES.iter().position(|s| *s == self.probe_size).map_or(0, |i| (i + 1) % probe::SIZES.len());
                self.probe_size = probe::SIZES[i];
            }
            Action::Fullscreen => {
                let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
            }
            Action::AlwaysOnTop => self.toggle_on_top(ctx),
            Action::ToggleInfo => self.toggle_panel(Panel::Info),
            Action::ToggleMarkers => self.toggle_panel(Panel::Markers),
            Action::ToggleCheck => self.toggle_panel(Panel::Check),
            Action::TogglePlaylist => self.toggle_panel(Panel::Playlist),
            Action::PlaylistNext => self.open_neighbour(1, ctx),
            Action::PlaylistPrevious => self.open_neighbour(-1, ctx),
            Action::OpenSettings => self.settings_win.toggle(ctx),
            Action::RunCheck => {
                if let Some(s) = &self.session {
                    self.check.start(s, self.check_level(), ctx);
                }
                self.show_panel(Panel::Check);
            }
            Action::AddMarker => {
                let env = self.marker_env();
                // Its comment is typed in the panel; with everything hidden it is only set.
                let hidden = self.dock.hidden;
                let added = self.markers.add(&env, !hidden);
                if !(hidden && added) {
                    self.show_panel(Panel::Markers);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                } else {
                    self.say(format!("Marker at frame {}", self.current), false);
                }
            }
            Action::EditMarker => {
                if self.markers.edit_at(self.current) {
                    self.show_panel(Panel::Markers);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                } else {
                    self.say("no marker at this frame".into(), true);
                }
            }
            Action::UndoMarkers => {
                let what = self.markers.undo();
                self.say(what, false);
            }
            Action::NextMarker => {
                if let Some(f) = self.markers.next_frame(self.current) {
                    self.play.playing = false;
                    self.seek(f);
                }
            }
            Action::PreviousMarker => {
                if let Some(f) = self.markers.previous_frame(self.current) {
                    self.play.playing = false;
                    self.seek(f);
                }
            }
            Action::ToggleScopes => self.toggle_panel(Panel::Scopes),
            Action::ScopesWindow => {
                self.dock.scopes_undocked = !(self.scope.show && self.dock.scopes_undocked);
                self.show_panel(Panel::Scopes);
            }
            Action::ToggleDisc if self.disc.is_open() => self.toggle_panel(Panel::Disc),
            Action::ToggleDisc => self.say("no disc is open".into(), true),
            Action::HideUi => {
                self.dock.hidden = !self.dock.hidden;
                self.toast = self.dock.hidden.then(|| {
                    let key = if self.keys.chords(Action::HideUi).is_empty() { Action::Search } else { Action::HideUi };
                    (format!("Bars and panels are hidden: {} shows them", self.keys.keys_text(key)), Instant::now())
                });
            }
            Action::Search => {
                self.palette.toggle();
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            Action::ToggleHud => self.show_hud = !self.show_hud,
            Action::ToggleProbe => self.show_probe = !self.show_probe,
            Action::ShowKeys => self.show_keys = !self.show_keys,
            Action::Open | Action::OpenFolder => self.open_dialog(ctx),
            Action::VolumeUp => self.change_volume(1.0),
            Action::VolumeDown => self.change_volume(-1.0),
            Action::Mute => self.sound.set_muted(!self.sound.muted()),
            Action::AudioLater => self.nudge_audio(1.0),
            Action::AudioEarlier => self.nudge_audio(-1.0),
            Action::AttachAudio => self.attach_dialog(ctx),
            Action::ToggleCompare => self.toggle_compare(ctx),
            Action::LinkPlayheads => self.link_playheads = !self.link_playheads,
            Action::ShowB if self.b.is_some() => self.ab.toggle_b(),
            Action::SideBySide if self.b.is_some() => self.ab.toggle_side_by_side(),
            Action::SideBySideStack if self.b.is_some() => {
                self.ab.stacked = !self.ab.stacked;
                self.ab.side_by_side = true;
            }
            Action::Wipe if self.b.is_some() => self.ab.toggle(lantern_render::CompareMode::Wipe),
            Action::WipeFlip if self.b.is_some() => {
                self.ab.wipe.flip();
                self.ab.side_by_side = false;
                self.ab.mode = lantern_render::CompareMode::Wipe;
            }
            Action::Blend if self.b.is_some() => self.ab.toggle(lantern_render::CompareMode::Blend),
            Action::BlendLess if self.b.is_some() => self.ab.step_blend(-0.1),
            Action::BlendMore if self.b.is_some() => self.ab.step_blend(0.1),
            Action::Difference if self.b.is_some() => self.ab.toggle(lantern_render::CompareMode::Difference),
            Action::DiffThreshold if self.b.is_some() => {
                self.ab.threshold_on = !(self.ab.threshold_on && self.ab.differencing());
                self.ab.side_by_side = false;
                self.ab.mode = lantern_render::CompareMode::Difference;
            }
            Action::Difference | Action::DiffThreshold => self.warnings.push("Compare: turn compare on first (select two playlist items, Ctrl+B)".into()),
            Action::ShowB
            | Action::SideBySide
            | Action::SideBySideStack
            | Action::Wipe
            | Action::WipeFlip
            | Action::Blend
            | Action::BlendLess
            | Action::BlendMore => {
                self.warnings.push("Compare: turn compare on first (select two playlist items, Ctrl+B)".into());
            }
            Action::BLater => self.nudge_b(1),
            Action::BEarlier => self.nudge_b(-1),
            Action::BLater10 => self.nudge_b(10),
            Action::BEarlier10 => self.nudge_b(-10),
        }
    }

    fn nudge_b(&mut self, frames: i64) {
        if let Some(b) = &mut self.b {
            b.compare.nudge(frames);
        }
    }

    /// B back to where the sync puts it.
    fn line_up_b(&mut self) {
        if let Some(b) = &mut self.b {
            b.compare.set_offset(0);
        }
    }

    /// B's pane has the focus (see `focus_b`).
    fn b_focused(&self) -> bool {
        self.b.is_some() && self.focus_b
    }

    /// B's playhead to B's first or last frame (A's stays).
    fn b_to_end(&mut self, last: bool) {
        let Some(b) = &mut self.b else { return };
        let info = b.compare.session.scan_info();
        let target = if last { info.last } else { info.first };
        let now = b.compare.b_frame(self.current);
        b.compare.nudge(target - now);
    }

    /// A zoom or fit from a key or the top bar: on the focused pane, and on the other one too
    /// while their views are linked (or not side by side, where B follows A's view).
    fn for_views(&mut self, f: impl Fn(&mut ViewState)) {
        let side_by_side = self.b.is_some() && self.ab.side_by_side;
        if !side_by_side || self.link_view || !self.focus_b {
            f(&mut self.view);
        }
        if side_by_side && (self.link_view || self.focus_b) {
            f(&mut self.view_b);
        }
    }

    /// A frame picked on B's timeline row: B's playhead goes there; linked, A's moves with it.
    fn pick_b(&mut self, f: i64) {
        let Some(b) = &mut self.b else { return };
        let Some(now) = b.compare.b_playhead(self.current) else { return };
        if self.link_playheads {
            self.seek_by_pointer(self.current + f - now);
        } else {
            self.play.playing = false;
            b.compare.nudge(f - now);
        }
    }

    /// Compare mode on (the two playlist items selected: A stays A if it is one of them) or off.
    fn toggle_compare(&mut self, ctx: &egui::Context) {
        if self.b.is_some() {
            self.close_b();
            return;
        }
        let sel = self.playlist.selection();
        let [first, second] = sel.as_slice() else {
            self.warnings.push("Compare: select two playlist items first (Ctrl+click), or Alt+click an item to compare A with it".into());
            return;
        };
        if [first, second].iter().any(|it| it.kind == crate::playlist::Kind::Disc || it.kind == crate::playlist::Kind::Sound) {
            self.warnings.push("Compare: discs and sound files cannot be compared; pick movies or sequences".into());
            return;
        }
        let (a, b) = if self.playlist.a == Some(second.id) { (second.clone(), first.clone()) } else { (first.clone(), second.clone()) };
        if self.playlist.a != Some(a.id) {
            self.open_item(a, ctx);
        }
        self.open_item_b(b, ctx);
    }

    /// Overview of all actions and their current keys (F1).
    fn keys_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_keys;
        let mut open_settings = false;
        let max_h = (ctx.content_rect().height() - 160.0).max(200.0);
        let settings_key = self.keys.keys_text(Action::OpenSettings);
        egui::Window::new("Keyboard & Mouse Shortcuts").open(&mut open).resizable(false).collapsible(false).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let reserve = if self.keys_filter.is_empty() { 0.0 } else { 26.0 };
                ui.add(egui::TextEdit::singleline(&mut self.keys_filter).hint_text("Search shortcuts…").desired_width((ui.available_width() - reserve).max(220.0)));
                if !self.keys_filter.is_empty() && ui.small_button("×").on_hover_text("Clear search").clicked() {
                    self.keys_filter.clear();
                }
            });
            ui.add_space(4.0);
            let q = self.keys_filter.trim().to_lowercase();
            let mut group = "";
            let mut any = false;
            // Taller than most screens: it scrolls, with the search bar and footer always in view.
            egui::ScrollArea::vertical().max_height(max_h).min_scrolled_height(max_h.min(420.0)).show(ui, |ui| {
                egui::Grid::new("keys").num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
                    for &a in Action::ALL {
                        let key_text = self.keys.keys_text(a);
                        if !q.is_empty()
                            && !a.label().to_lowercase().contains(&q)
                            && !a.group().to_lowercase().contains(&q)
                            && !key_text.to_lowercase().contains(&q)
                        {
                            continue;
                        }
                        any = true;
                        if a.group() != group {
                            if !group.is_empty() {
                                ui.allocate_space(vec2(1.0, 2.0));
                                ui.end_row();
                            }
                            group = a.group();
                            ui.label(RichText::new(group).strong());
                            ui.end_row();
                        }
                        ui.label(a.label());
                        ui.label(RichText::new(key_text).monospace());
                        ui.end_row();
                    }
                    let mouse: &[(&str, &str)] = &[
                        ("Zoom at cursor", "Wheel"),
                        ("Pan image", "Middle-drag"),
                        ("Step frames back / forward", "Right-drag left / right"),
                        ("Play / pause", "Right-click"),
                        ("Fit to window", "Double-click"),
                        ("Draw marquee", "Drag"),
                        ("Draw marquee at preset aspect", "Shift+Drag"),
                        ("Move marquee", "Ctrl+Drag"),
                        ("Compare with B", "Ctrl+Drop"),
                        ("Attach sound file to open picture", "Drop audio"),
                    ];
                    let mut mouse_head = false;
                    for &(label, gesture) in mouse {
                        if !q.is_empty()
                            && !"mouse".contains(&q)
                            && !label.to_lowercase().contains(&q)
                            && !gesture.to_lowercase().contains(&q)
                        {
                            continue;
                        }
                        any = true;
                        if !mouse_head {
                            if !group.is_empty() {
                                ui.allocate_space(vec2(1.0, 2.0));
                                ui.end_row();
                            }
                            mouse_head = true;
                            ui.label(RichText::new("Mouse").strong());
                            ui.end_row();
                        }
                        ui.label(label);
                        ui.label(RichText::new(gesture).monospace());
                        ui.end_row();
                    }
                });
                if !any {
                    ui.label(RichText::new("No shortcuts match the search.").weak());
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Rebind in Settings → Keys ({settings_key}) or [keys] in settings.toml.")).weak().small());
                if ui.small_button("Open Settings…").clicked() {
                    open_settings = true;
                }
            });
        });
        if open_settings {
            self.settings_win.open(ctx);
        }
        self.show_keys = open;
    }

    /// Clear the marquee, and with it the crop (which is cut from the marquee); the next one shows.
    fn reset_marquee(&mut self) {
        self.marquee.rect = None;
        self.marquee.visible = true;
        self.crop = None;
    }

    /// Crop to the marquee and fit it to the viewer; again: back to the whole frame.
    fn toggle_crop(&mut self) {
        if self.crop.is_some() {
            self.crop = None;
        } else if let Some(r) = self.marquee.rect {
            self.crop = Some(r);
        } else {
            self.warnings.push(format!("Nothing to crop to: draw a marquee first (drag on the image), then {}", self.keys.keys_text(Action::ToggleCrop)));
            return;
        }
        self.view.fit = true;
    }

    /// Save the frame as shown (the marquee only, when there is one; else the crop) as a PNG in
    /// Pictures\Lantern and copy it to the clipboard, off the UI thread. A's frame.
    fn take_still(&mut self, ctx: &egui::Context) {
        let (Some(s), Some(session)) = (&self.shown, &self.session) else {
            self.warnings.push("Still: no frame on screen".into());
            return;
        };
        let lut = self.luts.active().map(|l| l.1);
        let name = crate::still::still_name(&session.path_for(s.frame), session.is_sequence(), s.frame);
        let job = crate::still::StillJob {
            image: s.image.clone(),
            lut,
            gain: 2f32.powf(self.exposure),
            display: self.display_for(&s.image),
            channel: self.channel,
            deinterlace: self.deinterlace,
            area: self.marquee.rect.or(self.crop),
            name,
        };
        self.stills.take(job, ctx);
    }

    /// Copy the marquee as one line (size, offset, aspect, nearest standard).
    fn copy_marquee(&mut self, ctx: &egui::Context) {
        let (Some(r), Some(s)) = (self.marquee.rect, &self.shown) else { return };
        ctx.copy_text(r.describe(s.image.info.pixel_aspect, &self.marquee.aspects));
        self.copied = Some(("marquee".into(), Instant::now()));
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    /// Copy the frame number (`tc`: the timecode) of the frame on screen.
    fn copy_position(&mut self, ctx: &egui::Context, tc: bool) {
        if self.session.is_none() {
            return;
        }
        let text = if tc {
            match self.current_timecode() {
                Some(t) => t.to_string(),
                None => return self.note_position("no timecode to copy".into(), true),
            }
        } else {
            self.current.to_string()
        };
        ctx.copy_text(text.clone());
        self.note_position(format!("copied {text}"), false);
    }

    fn note_position(&mut self, text: String, problem: bool) {
        self.pos_note = Some((text, problem, Instant::now()));
    }

    /// A short note next to the frame number, or over the picture while the bars are hidden.
    fn say(&mut self, text: String, problem: bool) {
        if self.dock.hidden {
            self.toast = Some((text.clone(), Instant::now()));
        }
        self.note_position(text, problem);
    }

    /// Stop and go to the in or out point.
    fn go_to_point(&mut self, frame: Option<i64>, what: &str) {
        match frame {
            Some(f) => {
                self.play.playing = false;
                self.sound.stop();
                self.seek(f);
            }
            None => self.say(format!("no {what} point set"), true),
        }
    }

    /// Stop and go to the next (`dir` 1) or previous (-1) place with something wrong: frames
    /// missing (unless gaps are skipped) or unreadable, and what the check found.
    fn go_to_problem(&mut self, dir: i64) {
        let frames = self.loader.failed_frames();
        let mut found = self.check.findings();
        if self.skipping() {
            found.retain(|(first, _)| !self.gap_list.contains(*first));
        } else {
            found.extend_from_slice(self.loader.cached_frames().1.runs());
        }
        let all = crate::check::problems(frames, found);
        let at = if dir > 0 { all.iter().position(|(f, _)| *f > self.current) } else { all.iter().rposition(|(f, _)| *f < self.current) };
        match at {
            Some(i) => {
                self.play.playing = false;
                self.sound.stop();
                self.seek(all[i].0);
                self.say(format!("Problem {} of {}", i + 1, all.len()), false);
            }
            None if all.is_empty() => self.say(format!("no problems known; the check ({}) looks for them", self.keys.keys_text(Action::RunCheck)), false),
            None => self.say(if dir > 0 { "no problem after this frame".into() } else { "no problem before this frame".into() }, false),
        }
    }

    /// Go to a frame number or timecode typed or pasted (see `goto.rs`). Stops playback, like
    /// going to a marker; a frame outside the sequence is reported, not clamped to its end.
    fn go_to(&mut self, target: crate::goto::Target) {
        let here = self.current_timecode().map(|tc| (self.current, tc));
        let Some(f) = crate::goto::resolve(target, here, self.fps()) else {
            return self.note_position("no timecode here to go by".into(), true);
        };
        let (first, last) = self.extent();
        let scanned = self.session.as_ref().is_none_or(|s| s.scan_info().done);
        if scanned && !(first..=last).contains(&f) {
            let what = match target {
                crate::goto::Target::Tc(tc) => format!("TC {tc} (frame {f})"),
                crate::goto::Target::Frame(_) => format!("frame {f}"),
            };
            return self.note_position(format!("{what} is not in {first} – {last}"), true);
        }
        self.play.playing = false;
        self.sound.stop();
        self.seek(f);
        if self.skipping() {
            self.current = playback::nearest_present(self.current, 1, (first, last), &self.gap_list);
        }
    }

    /// Marquee controls in the top bar, as icons: the marquee menu (numbers, margins, preset, fit,
    /// copy, clear), crop on / off, overlay shown / hidden, and reset (marquee and crop).
    fn marquee_bar(&mut self, ui: &mut Ui) {
        use crate::marquee::nearest_standard;
        let dims = self.shown.as_ref().map(|s| (s.image.info.layout.width, s.image.info.layout.height, s.image.info.pixel_aspect));
        let aspects = self.marquee.aspects.clone();
        let mut preset = self.marquee.preset.min(aspects.len().saturating_sub(1));
        let mut rect = self.marquee.rect;
        let cropped = self.crop.is_some();
        let (mut copy, mut crop, mut clear) = (false, false, false);
        let (copy_hint, crop_hint, clear_hint) = (self.keys.hint(Action::CopyMarquee), self.keys.hint(Action::ToggleCrop), self.keys.hint(Action::ClearMarquee));
        let nearest = |a: f64| nearest_standard(a, &aspects).map(|(n, pct)| format!("  ≈ {n:.2} ({pct:+.1}%)")).unwrap_or_default();
        // Statistics over the marquee (maybe still for an older frame or marquee: shown dimmed).
        let stats = match (self.marquee.rect, &self.shown) {
            (Some(r), Some(s)) => self.stats.latest((s.id, r)).map(|(st, fresh, d)| (st.to_vec(), fresh, d, s.image.info.layout)),
            _ => None,
        };
        // Difference mode: the difference over the marquee too.
        let differencing = self.b.is_some() && self.ab.differencing();
        let diff_now = self.diff_key.as_ref().filter(|_| differencing).and_then(|k| self.diff.latest(k));
        let threshold = self.ab.threshold;

        // Stays open while numbers are typed; closes on a click outside or on Copy / Crop / Clear.
        let config = egui::containers::menu::MenuConfig::default().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        let marquee_button = egui::Button::selectable(rect.is_some(), "").min_size(ICON_BUTTON);
        let (button, _) = egui::containers::menu::MenuButton::from_button(marquee_button).config(config).ui(ui, |ui| {
            ui.set_min_width(300.0);
            match (rect.as_mut(), dims) {
                (Some(r), Some((iw, ih, par))) => {
                    egui::Grid::new("marquee-numbers").num_columns(4).spacing([10.0, 4.0]).show(ui, |ui| {
                        ui.label("X");
                        ui.add(egui::DragValue::new(&mut r.x).range(0..=iw - 1));
                        ui.label("Y");
                        ui.add(egui::DragValue::new(&mut r.y).range(0..=ih - 1));
                        ui.end_row();
                        ui.label("W");
                        ui.add(egui::DragValue::new(&mut r.w).range(1..=iw));
                        ui.label("H");
                        ui.add(egui::DragValue::new(&mut r.h).range(1..=ih));
                        ui.end_row();
                    });
                    let (l, rt, t, b) = r.margins(iw, ih);
                    ui.label(RichText::new(format!("margins  L {l}  R {rt}  T {t}  B {b}")).monospace());
                    let a = r.display_aspect(par);
                    ui.label(RichText::new(format!("aspect {a:.4}:1{}", nearest(a))).monospace().strong());
                    if par != 1.0 {
                        ui.label(RichText::new(format!("stored {:.4}, pixel aspect {par:.4}", r.w as f64 / r.h as f64)).monospace().weak());
                    }
                    ui.separator();
                    stats_grid(ui, stats.as_ref());
                    if differencing {
                        ui.separator();
                        ui.label(RichText::new("Difference A − B").strong());
                        diff_grid(ui, diff_now, threshold, "over the marquee");
                    }
                }
                _ => {
                    ui.label(RichText::new("Drag on the image to draw a marquee").weak());
                }
            }
            if !aspects.is_empty() {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.label("Preset");
                    for (i, a) in aspects.iter().enumerate() {
                        ui.selectable_value(&mut preset, i, format!("{a:.2}"));
                    }
                });
                ui.horizontal(|ui| {
                    let fit = ui.add_enabled(rect.is_some(), egui::Button::new("Fit inside"));
                    if fit.on_hover_text("Largest box of the preset aspect, centred in the marquee").clicked()
                        && let (Some(r), Some((_, _, par))) = (rect.as_mut(), dims)
                    {
                        *r = r.fit_aspect(aspects[preset], par);
                    }
                    ui.label(RichText::new("Shift+drag draws at the preset, Ctrl+drag moves it").weak().small());
                });
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.add_enabled(rect.is_some(), egui::Button::new("Copy")).on_hover_text(&copy_hint).clicked() {
                    copy = true;
                    ui.close();
                }
                if ui.add_enabled(rect.is_some() || cropped, egui::Button::selectable(cropped, "Crop")).on_hover_text(&crop_hint).clicked() {
                    crop = true;
                    ui.close();
                }
                if ui.add_enabled(rect.is_some(), egui::Button::new("Clear")).on_hover_text(&clear_hint).clicked() {
                    clear = true;
                    ui.close();
                }
            });
        });
        let color = if rect.is_some() { ui.visuals().selection.stroke.color } else { ui.style().interact(&button).fg_stroke.color };
        marquee_icon(ui.painter(), button.rect, color);
        button.on_hover_text("Marquee: measure a rectangle in image pixels (drag on the image). Click for its numbers, statistics and presets");

        // Crop on / off (the size shows in the marquee overlay).
        let hover = if cropped { format!("Crop on: only the marquee's area, fitted. Click: whole frame ({})", self.keys.keys_text(Action::ToggleCrop)) } else { crop_hint };
        if icon_button(ui, cropped, rect.is_some() || cropped, crop_icon).on_hover_text(hover).clicked() {
            crop = true;
        }
        // The overlay on / off: only what is drawn, the marquee stays.
        let shown = self.marquee.visible;
        let hover = format!("{} the marquee overlay; the marquee stays ({})", if shown { "Hide" } else { "Show" }, self.keys.keys_text(Action::ToggleMarqueeOverlay));
        if icon_button(ui, shown && rect.is_some(), rect.is_some(), |p, r, c| eye_icon(p, r, c, shown)).on_hover_text(hover).clicked() {
            self.marquee.visible = !shown;
        }
        let hover = format!("Reset: clear the marquee and the crop ({})", self.keys.keys_text(Action::ClearMarquee));
        if icon_button(ui, false, rect.is_some() || cropped, reset_icon).on_hover_text(hover).clicked() {
            clear = true;
        }
        if self.copied.as_ref().is_some_and(|(what, at)| what == "marquee" && at.elapsed() < Duration::from_secs(2)) {
            ui.label(RichText::new("copied").weak());
        }

        self.marquee.preset = preset;
        self.marquee.rect = match (rect, dims) {
            (Some(r), Some((iw, ih, _))) => r.clamp_to(iw, ih),
            (r, _) => r,
        };
        if clear {
            self.reset_marquee();
        }
        if copy {
            self.copy_marquee(ui.ctx());
        }
        if crop {
            self.toggle_crop();
        }
    }

    /// Advance playback. Slow storage: all frames holds on a late frame, realtime drops frames.
    fn tick_playback(&mut self, ctx: &egui::Context) {
        if !self.play.playing {
            self.loader.set_stride(1);
            self.sound.stop();
            return;
        }
        let fps = self.play_fps();
        let range = self.play_range();
        if self.current < range.0 || self.current > range.1 {
            self.current = if self.play.direction > 0 { range.0 } else { range.1 };
        }
        // At the newest frame of a scan in progress: wait for the next instead of looping.
        let hold = self.holds_at_live_edge();
        if hold && self.current >= range.1 {
            self.play.at_live_edge = true;
            self.play.next_due = None;
            self.play.clock = None;
            self.play.buffering = false;
            self.sound.stop();
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        self.play.at_live_edge = false;
        // Sound plays forward only, at the file's rate, and not over gaps that are being skipped
        // (it would run on through them).
        let with_sound = self.play.direction > 0 && !self.varispeed() && self.sound.ready() && !self.skipping_in(range);
        if !with_sound {
            self.sound.stop();
        } else if self.sound.started() && self.play.sound_frame.is_some_and(|f| f != self.current) {
            // The playhead was moved (timeline, keys): the sound starts again from there.
            self.sound.stop();
            self.play.next_due = None;
            self.play.clock = None;
        }
        match (self.realtime(), with_sound) {
            (true, _) => self.tick_drop_frames(ctx, fps, range, with_sound),
            (false, true) => self.tick_with_sound(ctx, fps, range),
            (false, false) => self.tick_every_frame(ctx, fps, range),
        }
        self.play.sound_frame = with_sound.then_some(self.current);
    }

    /// Can frame `f` be shown now? A's frame is in (or known missing or failed) and, with B open,
    /// so is B's frame for it (or there is none). Playback with two sources waits for both.
    fn frame_ready(&self, f: i64) -> bool {
        matches!(self.loader.get(f), FrameState::Ready(_) | FrameState::Missing | FrameState::Failed(_))
            && self.b.as_ref().is_none_or(|b| b.compare.ready(f))
    }

    /// Frames ready from `from` on in `dir` (at most `limit`, not past `end`): A's, or with B
    /// open the frames both have.
    fn buffered_ahead(&self, from: i64, dir: i64, end: i64, limit: usize) -> usize {
        let a = if self.skipping() { self.loader.ready_run_skipping(from, dir, end, limit) } else { self.loader.ready_run(from, dir, end, limit) };
        match &self.b {
            Some(b) => a.min(b.compare.ready_run(from, dir, end, limit)),
            None => a,
        }
    }

    /// The measured read rate playback plans with: A's, or the slower of A's and B's.
    fn read_fps(&self) -> Option<f64> {
        let a = self.loader.stats().read_fps;
        match &self.b {
            Some(b) => playback::slower(a, b.compare.loader().stats().read_fps),
            None => a,
        }
    }

    /// Every frame, following the sound: the frame on screen is the one being heard. A late
    /// frame pauses the sound until it is in.
    fn tick_with_sound(&mut self, ctx: &egui::Context, fps: f64, range: (i64, i64)) {
        self.loader.set_stride(1);
        let next = self.next_in(range);
        if !self.sound.started() {
            self.sound.start(next, fps);
        }
        let Some(heard) = self.sound.frame_now(fps) else {
            // Still filling its buffer (~20 ms).
            ctx.request_repaint_after(Duration::from_millis(2));
            return;
        };
        // When the next frame is due: when its sound begins. At the out point the next frame is
        // the in point: due when the last frame's sound is over, or at once if the sound already
        // restarted there (it is then before the current frame).
        let looped = next != self.current + 1;
        let sound_restarted = looped && heard < self.current as f64;
        let due_at = if looped && !sound_restarted { self.current as f64 + 1.0 } else { next as f64 };
        if heard < due_at && !self.sound.paused() {
            ctx.request_repaint_after(Duration::from_secs_f64(((due_at - heard) / fps).clamp(0.001, 1.0 / fps)));
            return;
        }
        match self.frame_ready(next) {
            true => {
                self.current = next;
                self.play.buffering = false;
                if looped && !sound_restarted {
                    // Back to the in point: so is the sound.
                    self.sound.start(next, fps);
                } else if self.sound.paused() {
                    self.sound.resume();
                }
                let due = ((next as f64 + 1.0 - heard.max(next as f64)) / fps).clamp(0.0, 1.0 / fps);
                ctx.request_repaint_after(Duration::from_secs_f64(due));
            }
            false => {
                // Late: the sound waits with the picture.
                self.sound.pause();
                self.play.buffering = true;
                ctx.request_repaint_after(Duration::from_millis(5));
            }
        }
    }

    /// The frame after the current one, looping inside `range`.
    fn next_in(&self, range: (i64, i64)) -> i64 {
        if self.skipping() {
            return playback::next_present(self.current, self.play.direction, range, &self.gap_list);
        }
        let next = self.current + self.play.direction;
        if next > range.1 {
            range.0
        } else if next < range.0 {
            range.1
        } else {
            next
        }
    }

    /// Show every frame at the frame rate, or as fast as they arrive: a late frame is waited for.
    fn tick_every_frame(&mut self, ctx: &egui::Context, fps: f64, range: (i64, i64)) {
        self.loader.set_stride(1);
        let period = Duration::from_secs_f64(1.0 / fps);
        let now = Instant::now();
        let due = *self.play.next_due.get_or_insert(now);
        if now >= due {
            let next = self.next_in(range);
            match self.frame_ready(next) {
                true => {
                    self.current = next;
                    self.play.buffering = false;
                    // If we fell far behind (slow storage), do not try to catch up in a burst.
                    let next_due = due + period;
                    self.play.next_due = Some(if now > next_due + period * 2 { now + period } else { next_due });
                }
                false => {
                    self.play.buffering = true;
                    self.play.next_due = Some(now);
                }
            }
        }
        let wait = self.play.next_due.map_or(period, |d| d.saturating_duration_since(Instant::now()));
        ctx.request_repaint_after(wait.min(period));
    }

    /// Keep realtime: the clock decides the frame, the loader reads every k-th frame (1 while a
    /// second is buffered ahead, else k from the measured read rate), and the newest frame that
    /// has arrived is shown. The frame number shown is always that of the image on screen.
    fn tick_drop_frames(&mut self, ctx: &egui::Context, fps: f64, range: (i64, i64), with_sound: bool) {
        let now = Instant::now();
        let dir = self.play.direction;
        let end = if dir > 0 { range.1 } else { range.0 };
        let buffered = self.buffered_ahead(self.current, dir, end, playback::buffer_probe(fps));
        let k = playback::drop_stride(fps, self.read_fps(), buffered);
        self.play.stride = k;
        self.loader.set_stride(k);
        if with_sound && !self.sound.started() {
            self.sound.start(self.current, fps);
            self.play.clock = Some((self.current, now));
        }
        let (origin, t0) = *self.play.clock.get_or_insert((self.current, now));
        // Skipping gaps: the clock counts the frames that are there, and `d` maps them to frame
        // numbers (frame numbers themselves, with no gaps to skip, and always with sound).
        let gaps = self.gap_list.clone();
        let skip = self.skipping_in(range);
        let d = if skip { playback::Dense { first: self.extent().0, gaps: &gaps } } else { playback::Dense::NONE };
        let range_i = if skip {
            match d.index_range(range) {
                Some(r) => r,
                None => return,
            }
        } else {
            range
        };
        // With sound, its clock decides the frame (sound never waits for pictures here). `position`:
        // the clock in frames, with the fraction, to wake up when the next frame is due.
        let position;
        let target = if with_sound {
            let Some(heard) = self.sound.frame_now(fps) else {
                ctx.request_repaint_after(Duration::from_millis(2));
                return;
            };
            position = heard;
            let t = heard.floor() as i64;
            if t > range.1 {
                self.sound.start(range.0, fps);
                self.play.clock = Some((range.0, now));
                range.0
            } else {
                t.max(range.0)
            }
        } else {
            let origin_i = if skip { d.index(origin) } else { origin };
            position = (now - t0).as_secs_f64() * fps;
            let t = playback::clock_frame(origin_i, now - t0, fps, dir, range_i);
            // Holding at the newest frame of a scan in progress: the clock stops there, it does
            // not wrap round to the first frame.
            if self.holds_at_live_edge() && t < origin_i { range_i.1 } else { t }
        };
        // The newest frame A has (and B too, with B open). One known to be missing or unreadable
        // counts: it is shown as such, not passed over with the picture before it left standing.
        let shown = |i: i64| {
            let f = d.frame(i);
            !matches!(self.loader.get(f), FrameState::Loading | FrameState::NotCached) && self.b.as_ref().is_none_or(|b| b.compare.ready(f))
        };
        if let Some(i) = playback::newest_ready(target, dir, 2 * k, range_i, shown) {
            self.current = d.frame(i);
        }
        let read = playback::grid_at_or_after(target, if skip { d.index(origin) } else { origin }, k, dir);
        self.play.read_head = Some(d.frame(if read > range_i.1 || read < range_i.0 { if dir > 0 { range_i.0 } else { range_i.1 } } else { read }));
        ctx.request_repaint_after(playback::until_next_frame(position, fps));
    }

    /// Point the loaders (A's and B's) at the current frame, and pick it up if it is in.
    fn sync_frame(&mut self) -> FrameState {
        // Drop-frame playback reads ahead of what is shown; otherwise the shown frame leads.
        let read_at = self.play.read_head.filter(|_| self.play.playing && self.realtime());
        let direction = if self.play.playing { self.play.direction } else { 0 };
        self.loader.set_playhead(read_at.unwrap_or(self.current), direction);
        let state = self.update_shown();
        let stride = if read_at.is_some() { self.play.stride.max(1) } else { 1 };
        self.update_b(read_at.unwrap_or(self.current), direction, stride);
        self.synced = self.current;
        state
    }

    /// Pick up the current frame if it has arrived. Keeps the previous image while loading.
    fn update_shown(&mut self) -> FrameState {
        let state = self.loader.get(self.current);
        if let FrameState::Ready(img) = &state {
            let changed = self.shown.as_ref().is_none_or(|s| s.frame != self.current || !Arc::ptr_eq(&s.image, img));
            if changed {
                self.shown = Some(Shown { id: self.next_id, frame: self.current, image: img.clone() });
                self.next_id += 1;
                if self.perf.first_frame.is_none()
                    && let Some(s) = &self.session
                {
                    self.perf.first_frame = Some((s.opened_at.elapsed(), self.perf.process_start.elapsed()));
                    crate::trace(self.perf.process_start, "first frame shown");
                }
            }
        }
        state
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        // Narrow windows: see `BarFit`.
        let level = self.bar_fit.level;
        ui.horizontal(|ui| {
            let start = ui.max_rect().left();
            let avail = ui.max_rect().width();
            let open = ui.button("Open…").on_hover_text(format!("{}; files and folders can also be dropped", self.keys.hint(Action::Open)));
            self.open_button_bottom = open.rect.left_bottom();
            if open.clicked() {
                self.open_dialog(ui.ctx());
            }
            ui.separator();
            if level >= 2 {
                self.channel_menu(ui);
            } else {
                self.channel_buttons(ui);
            }
            ui.separator();
            self.lut_menu(ui, level >= 1);
            self.view_menu(ui);
            self.audio_menu(ui);
            self.compare_button(ui, level >= 1);
            ui.separator();
            self.exposure_control(ui, level >= 1);
            ui.separator();
            if ui.selectable_label(self.view.fit, "Fit").on_hover_text(self.keys.hint(Action::Fit)).clicked() {
                self.for_views(|v| v.fit = true);
            }
            let is_100 = !self.view.fit && (self.view.zoom - 1.0).abs() < 0.005;
            if ui.selectable_label(is_100, "1:1").on_hover_text(self.keys.hint(Action::Zoom100)).clicked() {
                self.for_views(|v| v.set_zoom(1.0));
            }
            if level < 2 {
                ui.label(RichText::new(format!("{:.0}%", self.view.zoom * 100.0)).monospace())
                    .on_hover_text(format!("Wheel: zoom · Middle-drag: pan · Double-click: fit\n{}", self.keys.hint(Action::Zoom200)));
            }
            ui.separator();
            self.still_button(ui);
            ui.separator();
            self.marquee_bar(ui);
            let left_end = ui.min_rect().right();
            let right = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let edge = ui.max_rect().right();
                self.bar_right(ui);
                edge - ui.min_rect().left()
            });
            // Both groups and the gap between them: more than the bar has, and they overlap.
            let need = (left_end - start) + right.inner + 2.0 * ui.spacing().item_spacing.x;
            if self.bar_fit.update(need, avail) {
                ui.ctx().request_discard("top bar layout");
                // Should the frame's passes run out: settle on the next one.
                ui.ctx().request_repaint();
            }
            // What the most compact level needed when last drawn (not `need`: the level may have
            // just changed), plus the panel's margins.
            let compact = self.bar_fit.need[BarFit::LEVELS - 1];
            if compact > 0.0 {
                let min_width = (compact + ui.ctx().content_rect().width() - avail).ceil();
                if (min_width - self.bar_fit.min_width).abs() >= 1.0 {
                    self.bar_fit.min_width = min_width;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(min_width, crate::MIN_HEIGHT)));
                }
            }
        });
    }

    const CHANNELS: [(Channel, Action); 6] = [
        (Channel::Rgb, Action::ChannelRgb),
        (Channel::Red, Action::ChannelRed),
        (Channel::Green, Action::ChannelGreen),
        (Channel::Blue, Action::ChannelBlue),
        (Channel::Alpha, Action::ChannelAlpha),
        (Channel::Luma, Action::ChannelLuma),
    ];

    /// The channel buttons: RGB R G B A Y.
    fn channel_buttons(&mut self, ui: &mut Ui) {
        for (c, action) in Self::CHANNELS {
            // Selected: the selection text colour, so it reads on the selection fill.
            let color = match c {
                _ if self.channel == c => ui.visuals().selection.stroke.color,
                Channel::Red => theme::CHANNEL_R,
                Channel::Green => theme::CHANNEL_G,
                Channel::Blue => theme::CHANNEL_B,
                _ => ui.visuals().text_color(),
            };
            if ui.selectable_label(self.channel == c, RichText::new(c.label()).color(color).strong()).on_hover_text(self.keys.hint(action)).clicked() {
                self.channel = c;
            }
        }
    }

    /// The channel buttons folded into one menu, for a narrow window: gold when not RGB.
    fn channel_menu(&mut self, ui: &mut Ui) {
        let text = match self.channel {
            Channel::Rgb => RichText::new(Channel::Rgb.label()),
            c => RichText::new(c.label()).color(theme::ACCENT_TEXT).strong(),
        };
        ui.menu_button(text, |ui| {
            for (c, action) in Self::CHANNELS {
                if ui.selectable_label(self.channel == c, c.label()).on_hover_text(self.keys.hint(action)).clicked() {
                    self.channel = c;
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text("Channel shown");
    }

    /// "Exposure 0.00 EV" ("Exp" when `short`), in gold whenever non-zero so an offset is never
    /// forgotten during QC.
    fn exposure_control(&mut self, ui: &mut Ui, short: bool) {
        let exp_active = self.exposure.abs() > 1e-4;
        let reset = format!(
            "{}, {}\nDouble-click: reset to 0 ({})",
            self.keys.hint(Action::ExposureDown),
            self.keys.hint(Action::ExposureUp),
            self.keys.keys_text(Action::ExposureReset)
        );
        let word = if short { "Exp" } else { "Exposure" };
        let exp_text = if exp_active { RichText::new(word).color(crate::theme::ACCENT_TEXT).strong() } else { RichText::new(word) };
        let label = ui.add(egui::Label::new(exp_text).selectable(false).sense(Sense::click())).on_hover_text(&reset);
        let value = ui.add(egui::DragValue::new(&mut self.exposure).speed(0.05).range(-10.0..=10.0).suffix(" EV")).on_hover_text(&reset);
        if label.double_clicked() || value.double_clicked() {
            self.exposure = 0.0;
            value.surrender_focus();
        }
    }

    /// The right of the top bar, drawn right to left: Keys, Settings and the warnings.
    fn bar_right(&mut self, ui: &mut Ui) {
        let pin_hover = if self.on_top { "Always on top: on. Click to let other windows cover it." } else { "Always on top: keep the window above other windows" };
        let pin_hover = format!("{pin_hover} ({})", self.keys.keys_text(Action::AlwaysOnTop));
        if icon_button(ui, self.on_top, true, |p, r, c| pin_icon(p, r.center(), c, self.on_top)).on_hover_text(pin_hover).clicked() {
            self.toggle_on_top(ui.ctx());
        }
        if ui.selectable_label(self.palette.is_open(), "Search").on_hover_text(self.keys.hint(Action::Search)).clicked() {
            self.palette.toggle();
        }
        ui.toggle_value(&mut self.show_keys, "Keys").on_hover_text(self.keys.hint(Action::ShowKeys));
        if ui.selectable_label(self.settings_win.is_open(), "Settings").on_hover_text(self.keys.hint(Action::OpenSettings)).clicked() {
            self.settings_win.toggle(ui.ctx());
        }
        // Markers that are not on disk stay in the list until they are; the rest can be dismissed.
        let snapshot: Vec<String> = self.markers.save_problem().into_iter().chain(self.warnings.iter().cloned()).collect();
        if !snapshot.is_empty() {
            ui.separator();
            let text = format!("! {}", if snapshot.len() == 1 { "1 warning".into() } else { format!("{} warnings", snapshot.len()) });
            let mut dismiss = false;
            let mut copy_warn = false;
            let config = egui::containers::menu::MenuConfig::default().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
            let (btn, _) = egui::containers::menu::MenuButton::new(RichText::new(text).color(crate::theme::WARN_TEXT).strong())
                .config(config)
                .ui(ui, |ui| {
                    ui.set_max_width(440.0);
                    ui.label(RichText::new("Warnings").strong());
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        for w in &snapshot {
                            ui.label(RichText::new(w).color(crate::theme::WARN_TEXT));
                            ui.add_space(2.0);
                        }
                    });
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Copy all").clicked() {
                            copy_warn = true;
                        }
                        if ui.button("Dismiss all").clicked() {
                            dismiss = true;
                            ui.close();
                        }
                    });
                });
            btn.on_hover_text("Click to view, copy or dismiss warnings");
            if copy_warn {
                ui.ctx().copy_text(snapshot.join("\n"));
            }
            if dismiss {
                self.warnings.clear();
            }
        }
    }

    /// The bars are hidden: warnings still show, small, in the corner. A click brings the bars back.
    fn hidden_warnings(&mut self, ctx: &egui::Context) {
        let n = self.warnings.len() + self.markers.save_problem().is_some() as usize;
        if n == 0 {
            return;
        }
        egui::Area::new(egui::Id::unique("hidden-warnings")).anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -12.0]).show(ctx, |ui| {
            let text = RichText::new(format!("! {n} warning{}", if n == 1 { "" } else { "s" })).color(theme::WARN_TEXT).strong();
            if ui.button(text).on_hover_text("Show the bars and panels again").clicked() {
                self.dock.hidden = false;
            }
        });
    }

    /// Is `panel` open (it may be out of the way while playing)?
    fn is_open(&self, panel: Panel) -> bool {
        match panel {
            Panel::Scopes => self.scope.show,
            Panel::Markers => self.markers.show,
            Panel::Check => self.show_check,
            Panel::Info => self.show_info,
            Panel::Playlist => self.playlist.show,
            Panel::Disc => self.disc.show && self.disc.is_open(),
        }
    }

    fn set_open(&mut self, panel: Panel, open: bool) {
        match panel {
            Panel::Scopes => self.scope.show = open,
            Panel::Markers => self.markers.show = open,
            Panel::Check => self.show_check = open,
            Panel::Info => self.show_info = open,
            Panel::Playlist => self.playlist.show = open,
            Panel::Disc => self.disc.show = open,
        }
    }

    /// A panel's button or key.
    fn toggle_panel(&mut self, panel: Panel) {
        let open = self.dock.toggle(panel, self.is_open(panel), self.play.playing);
        self.set_open(panel, open);
    }

    /// Open `panel` (or bring it back, if playback put it away); never closes it.
    fn show_panel(&mut self, panel: Panel) {
        self.dock.toggle(panel, false, self.play.playing);
        self.set_open(panel, true);
    }

    /// The rail at the right edge: a button for every panel.
    fn rail(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = 4.0;
        let over = self.dock.over(self.play.playing);
        for panel in Panel::ALL {
            if panel == Panel::Disc && !self.disc.is_open() {
                continue;
            }
            // Between the docked panels and those over the picture.
            if panel == Panel::Check {
                ui.separator();
            }
            let open = self.is_open(panel);
            let lit = open && (!panel.is_over() || over == Some(panel));
            let badge = match panel {
                Panel::Check if self.check.running() => Some("…".to_string()),
                Panel::Check => self.check.findings_count().filter(|&n| n > 0).map(|n| if n > 99 { "99+".into() } else { n.to_string() }),
                _ => None,
            };
            let mut tip = match panel {
                Panel::Scopes => self.keys.hint(Action::ToggleScopes),
                Panel::Markers => self.keys.hint(Action::ToggleMarkers),
                Panel::Check => self.keys.hint(Action::ToggleCheck),
                Panel::Info => self.keys.hint(Action::ToggleInfo),
                Panel::Playlist => self.keys.hint(Action::TogglePlaylist),
                Panel::Disc => "The disc's titles, chapters and menus".into(),
            };
            if let (Panel::Check, Some(n)) = (panel, self.check.findings_count().filter(|&n| n > 0)) {
                tip += &format!("\n{n} finding{} in the last check", if n == 1 { "" } else { "s" });
            }
            if open && !lit {
                tip += "\nOut of the way while playing: click to show it, or pin it";
            }
            if crate::dock::rail_button(ui, panel, open, lit, badge.as_deref()).on_hover_text(tip).clicked() {
                self.toggle_panel(panel);
                ui.ctx().request_repaint();
            }
        }
    }

    /// A panel's first line: its name, `extra` buttons and a close button (right to left).
    fn panel_header(&mut self, ui: &mut Ui, panel: Panel, extra: impl FnOnce(&mut Self, &mut Ui)) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(panel.name()).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Close").clicked() {
                    self.set_open(panel, false);
                }
                extra(self, ui);
            });
        });
        ui.add_space(2.0);
    }

    /// Beside the picture: scopes and markers, stacked when both are open.
    fn docked(&mut self, ui: &mut Ui) {
        let scopes = self.scope.show && !self.dock.scopes_undocked;
        let markers = self.markers.show;
        if !scopes && !markers {
            return;
        }
        // Never more than half the window, so the picture always keeps the rest.
        let max = (ui.available_width() * 0.5).max(260.0);
        egui::Panel::right("dock").resizable(true).default_size(380.0).size_range(260.0..=max).show(ui, |ui| {
            if scopes && markers {
                let h = ui.available_height();
                let frame = egui::Frame::NONE.inner_margin(egui::Margin { bottom: 6, ..Default::default() });
                egui::Panel::top("dock-scopes").frame(frame).resizable(true).default_size(h * 0.6).size_range(120.0..=(h - 180.0).max(120.0)).show(ui, |ui| self.docked_scopes(ui));
                ui.add_space(6.0);
            } else if scopes {
                self.docked_scopes(ui);
            }
            if markers {
                self.panel_header(ui, Panel::Markers, |_, _| {});
                self.markers_panel(ui);
            }
        });
    }

    fn docked_scopes(&mut self, ui: &mut Ui) {
        self.panel_header(ui, Panel::Scopes, |app, ui| {
            if ui.small_button("Own window").on_hover_text("Show the scopes in a window of their own, for example on a second monitor").clicked() {
                app.dock.scopes_undocked = true;
                ui.ctx().request_repaint();
            }
        });
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.scopes_panel(ui));
    }

    /// The panel over the picture's edge (`area`: the viewer), if one shows.
    fn over_picture(&mut self, ui: &mut Ui, area: egui::Rect, panel: Option<Panel>) {
        (self.playlist_rect, self.covered) = (None, 0.0);
        let Some(panel) = panel else { return };
        let ui = &mut ui.new_child(egui::UiBuilder::new().max_rect(area).id_salt("over"));
        let max = (area.width() * 0.5).max(240.0);
        // The playlist at the left, as it was; the others next to the rail.
        let side = if panel == Panel::Playlist { egui::Panel::left("over-left") } else { egui::Panel::right("over-right") };
        let r = side.resizable(true).default_size(340.0).size_range(220.0..=max).show(ui, |ui| {
            // The picture beneath gets no clicks, drags or wheel through the panel.
            ui.interact(ui.max_rect().expand(8.0), ui.scope_id().with("back"), Sense::click_and_drag());
            self.panel_header(ui, panel, |app, ui| {
                let tip = if app.dock.pinned { "Pinned: stays while playing. Click to put it away during playback." } else { "Pin: keep this panel while playing" };
                if icon_button(ui, app.dock.pinned, true, |p, r, c| pin_icon(p, r.center(), c, app.dock.pinned)).on_hover_text(tip).clicked() {
                    app.dock.pinned = !app.dock.pinned;
                }
            });
            match panel {
                Panel::Check => self.check_panel(ui),
                Panel::Info => self.info_panel(ui),
                Panel::Playlist => self.playlist_panel(ui),
                Panel::Disc => {
                    let (fx, goto) = self.disc.panel(ui, self.current);
                    self.disc_effects(fx);
                    if let Some(f) = goto {
                        self.seek(f);
                    }
                }
                Panel::Scopes | Panel::Markers => {}
            }
        });
        if panel == Panel::Playlist {
            self.playlist_rect = Some(r.response.rect);
        } else {
            self.covered = r.response.rect.width();
        }
    }

    /// The scopes in their own window. It is drawn with this one; the measurement is made while
    /// this window paints, so after a new frame it needs one more pass to catch up.
    fn scopes_window(&mut self, ctx: &egui::Context) {
        if !self.scope.show || !self.dock.scopes_undocked {
            (self.scopes_start, self.scopes_drawn) = (None, None);
            return;
        }
        let [x, y, w, h] = match self.scopes_start {
            Some(s) => s,
            None => {
                let outer = ctx.input(|i| i.viewport().outer_rect);
                let at = outer.map_or(egui::pos2(100.0, 100.0), |r| egui::pos2(r.right() - 480.0, r.top() + 90.0));
                let s = crate::dock::reachable(self.dock.scopes_window, ctx.pixels_per_point()).unwrap_or([at.x, at.y, 420.0, 760.0]);
                self.scopes_start = Some(s);
                s
            }
        };
        let level = if self.on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
        let mut builder = egui::ViewportBuilder::default()
            .with_title("Lantern scopes")
            .with_position([x, y])
            .with_inner_size([w, h])
            .with_min_inner_size([260.0, 200.0])
            .with_drag_and_drop(false)
            .with_window_level(level);
        if let Some(icon) = self.icon.get_or_insert_with(crate::art::window_icon) {
            builder = builder.with_icon(icon.clone());
        }
        let mut actions = Vec::new();
        ctx.show_viewport_immediate(egui::ViewportId::from_hash_of("scopes"), builder, |ui, _| {
            let (close, outer, inner, minimized) = ui.ctx().input(|i| {
                let v = i.viewport();
                (v.close_requested(), v.outer_rect, v.inner_rect, v.minimized == Some(true))
            });
            if close {
                self.scope.show = false;
            }
            if let (Some(o), Some(i), false) = (outer, inner, minimized) {
                self.dock.scopes_window = Some([o.min.x, o.min.y, i.width(), i.height()]);
            }
            // Lantern's keys work here too.
            actions.extend(self.take_actions(ui.ctx()).0);
            egui::CentralPanel::default().show(ui, |ui| {
                ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                    if ui.small_button("Dock").on_hover_text("Back into Lantern's window, beside the picture").clicked() {
                        self.dock.scopes_undocked = false;
                        ctx.request_repaint();
                    }
                });
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.scopes_panel(ui));
            });
        });
        if !actions.is_empty() {
            for a in actions {
                self.run(a, ctx);
            }
            ctx.request_repaint();
        }
        if self.scopes_drawn != self.scope_key {
            self.scopes_drawn = self.scope_key;
            ctx.request_repaint();
        }
    }

    fn toggle_on_top(&mut self, ctx: &egui::Context) {
        self.on_top = !self.on_top;
        let level = if self.on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
    }

    fn set_view_transform(&mut self, v: ViewTransform) {
        self.view_transform = v;
        self.luts.remember_view(v);
    }

    /// The display math for a frame (A's or B's): the View choice, the frame's transfer, the LUT.
    /// The camera button (left of the marquee buttons); what came of it shows as a toast in the
    /// viewer ([`Self::still_toast`]).
    fn still_button(&mut self, ui: &mut Ui) {
        let area = if self.marquee.rect.is_some() { "the marquee" } else if self.crop.is_some() { "the cropped area" } else { "the frame" };
        let hover = format!("Still: save {area} as shown to Pictures\\Lantern and copy it ({})", self.keys.keys_text(Action::Still));
        if icon_button(ui, false, self.shown.is_some(), |p, r, c| camera_icon(p, r.center(), c)).on_hover_text(hover).clicked() {
            self.take_still(ui.ctx());
        }
    }

    /// A short note at the top right of the viewer: a still being saved, then where it went (or
    /// why not), fading out.
    fn still_toast(&self, ui: &Ui, rect: egui::Rect) {
        let (text, color, alpha) = if self.stills.is_busy() {
            ("Saving still…".to_string(), theme::TEXT_STRONG, 1.0)
        } else if let Some((r, at)) = self.stills.note.as_ref().filter(|(_, at)| at.elapsed() < crate::still::NOTE_TIME) {
            // Fully there, then fading over the last half second.
            let left = crate::still::NOTE_TIME.saturating_sub(at.elapsed()).as_secs_f32();
            if left < 0.5 {
                ui.ctx().request_repaint();
            }
            let alpha = (left / 0.5).min(1.0);
            match r {
                Ok((path, copied)) => {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let clip = if *copied { "copied to the clipboard" } else { "not copied (clipboard busy)" };
                    (format!("Still saved: {name}\n{clip}"), theme::TEXT_STRONG, alpha)
                }
                Err(e) => (format!("Still failed: {e}"), theme::WARN_TEXT, alpha),
            }
        } else if let Some((text, at)) = self.toast.as_ref().filter(|(_, at)| self.dock.hidden && at.elapsed() < crate::still::NOTE_TIME) {
            let left = crate::still::NOTE_TIME.saturating_sub(at.elapsed());
            ui.ctx().request_repaint_after(if left.as_secs_f32() < 0.5 { Duration::ZERO } else { left - Duration::from_millis(500) });
            (text.clone(), theme::TEXT_STRONG, (left.as_secs_f32() / 0.5).min(1.0))
        } else {
            return;
        };
        // Clear of the panel over the picture.
        let rect = egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x - self.covered, rect.max.y));
        let painter = ui.painter_at(rect);
        let color = color.gamma_multiply(alpha);
        let galley = painter.layout(text, FontId::proportional(14.0), color, (rect.width() - 60.0).max(100.0));
        // Below the A / B label when B is open.
        let top = rect.min.y + if self.b.is_some() { 40.0 } else { 12.0 };
        let at = egui::pos2(rect.max.x - 22.0 - galley.size().x, top + 8.0);
        let frame = egui::Rect::from_min_size(at, galley.size()).expand2(egui::vec2(10.0, 8.0));
        painter.rect_filled(frame, 6.0, Color32::from_black_alpha((205.0 * alpha) as u8));
        painter.rect_stroke(frame, 6.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER.gamma_multiply(alpha)), egui::StrokeKind::Inside);
        painter.galley(at, galley, color);
    }

    fn display_for(&self, image: &RawImage) -> Display {
        Display { invert: self.invert, ..self.view_transform.resolve(image.info.transfer, self.luts.active().is_some()) }
    }

    /// B's display math: its own view choice (or A's LUT), and A's inversion.
    fn b_display(&self, image: &RawImage, lut_on: bool) -> Display {
        Display { invert: self.invert, ..self.ab.b_view.resolve(image.info.transfer, lut_on) }
    }

    /// "View: …" menu in the top bar: Auto / sRGB / Rec.709 2.4 / Raw. The label says what is
    /// applied to the frame on screen.
    /// Sound: which track, attaching a file, volume, mute and offset.
    fn audio_menu(&mut self, ui: &mut Ui) {
        let label = self.sound.summary();
        let text = if self.sound.track().is_some() && !self.sound.muted() {
            RichText::new(label).color(crate::theme::ACCENT_TEXT).strong()
        } else {
            RichText::new(label)
        };
        let menu = ui.menu_button(text, |ui| {
            ui.set_min_width(300.0);
            let tracks = self.sound.tracks().to_vec();
            let selected = self.sound.selected();
            if tracks.is_empty() {
                ui.label(RichText::new("No sound").weak());
            }
            for (i, t) in tracks.iter().enumerate() {
                if ui.radio(selected == Some(i), &t.label).clicked() {
                    self.sound.select_track(Some(i));
                }
            }
            if !tracks.is_empty() && ui.radio(selected.is_none(), "Off").clicked() {
                self.sound.select_track(None);
            }
            if let Some(t) = self.sound.track() {
                let how = match t.sync {
                    AudioSync::Movie => "The movie's own sound, by timestamp.",
                    AudioSync::Timecode => "Lined up by timecode (BWF time reference).",
                    AudioSync::FirstFrame => "Starts at the first frame (no BWF timecode to line up by).",
                };
                ui.label(RichText::new(how).weak().small());
            }
            if ui.button("Attach sound file…").on_hover_text(self.keys.hint(Action::AttachAudio)).clicked() {
                self.attach_dialog(ui.ctx());
                ui.close();
            }
            ui.separator();
            let mut volume = self.sound.volume();
            let r = ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).text("Volume").show_value(false));
            if r.changed() {
                self.sound.set_volume(volume);
                self.sound.set_muted(false);
            }
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                self.luts.remember_volume(volume);
            }
            let mut muted = self.sound.muted();
            if ui.checkbox(&mut muted, "Mute").on_hover_text(self.keys.hint(Action::Mute)).changed() {
                self.sound.set_muted(muted);
            }
            ui.horizontal(|ui| {
                ui.label("Offset");
                let before = self.sound.offset;
                ui.add(egui::DragValue::new(&mut self.sound.offset).speed(0.1).max_decimals(2).suffix(" fr"))
                    .on_hover_text(format!("Positive: sound later. {}, {}", self.keys.hint(Action::AudioLater), self.keys.hint(Action::AudioEarlier)));
                if ui.button("0").on_hover_text("No offset").clicked() {
                    self.sound.offset = 0.0;
                }
                if self.sound.offset != before {
                    // Playing: the sound restarts at the new offset.
                    self.sound.stop();
                }
            });
            ui.label(RichText::new(format!("{}, {}", self.keys.hint(Action::VolumeUp), self.keys.hint(Action::VolumeDown))).weak().small());
            if let Some(e) = self.sound.error() {
                ui.colored_label(crate::theme::ERROR_TEXT, e);
            }
        });
        menu.response.on_hover_text(format!(
            "Sound track, volume, mute and sync offset\n{}; {}",
            self.keys.hint(Action::Mute),
            self.keys.hint(Action::AttachAudio)
        ));
    }

    /// "Compare" / "A/B: name" menu: open or close B, show A or B, how B is synced, its offset.
    /// The Compare switch: shown once the playlist has two items, usable with two selected.
    fn compare_button(&mut self, ui: &mut Ui, short: bool) {
        let on = self.b.is_some();
        if !on && self.playlist.items().len() < 2 {
            return;
        }
        let can = on || self.playlist.selected.len() == 2;
        let mut text = RichText::new(if short { "A/B" } else { "Compare" });
        if on {
            text = text.color(theme::COMPARE_B).strong();
        }
        let key = self.keys.keys_text(Action::ToggleCompare);
        let r = ui
            .add_enabled(can, egui::Button::new(text).selected(on))
            .on_hover_text(if on { format!("Compare mode off ({key})") } else { format!("Compare the two selected playlist items ({key})") })
            .on_disabled_hover_text("Select two playlist items (Ctrl+click) to compare them; Alt+click compares A with an item");
        if r.clicked() {
            self.toggle_compare(ui.ctx());
        }
    }

    /// The compare bar (under the top bar while comparing): how A and B are shown, the mode's
    /// options, B's look, and whether zoom / pan and the playheads move together.
    fn compare_bar(&mut self, ui: &mut Ui) {
        let Some(b) = &self.b else { return };
        let name_b = b.compare.session.display_name();
        let name_a = self.session.as_ref().map(|s| s.display_name()).unwrap_or_default();
        let mapping = b.compare.mapping();
        let diff_now = self.diff_key.as_ref().and_then(|k| self.diff.latest(k));
        let diff_area = if self.marquee.rect.is_some() { "over the marquee" } else { "over the whole frame" };
        let keys = &self.keys;
        let ab = &mut self.ab;
        let mut line_up = false;
        ui.horizontal_wrapped(|ui| {
            use CompareIcon as I;
            let modes = [
                (I::A, !ab.side_by_side && ab.mode == CompareMode::A, format!("A alone  {}", keys.hint(Action::ShowB))),
                (I::B, !ab.side_by_side && ab.mode == CompareMode::B, format!("B alone  {}", keys.hint(Action::ShowB))),
                (I::Wipe, !ab.side_by_side && ab.mode == CompareMode::Wipe, format!("Wipe: A on one side of a line, B on the other  {}", keys.hint(Action::Wipe))),
                (I::Blend, !ab.side_by_side && ab.mode == CompareMode::Blend, format!("Blend B over A  {}", keys.hint(Action::Blend))),
                (I::Difference, !ab.side_by_side && ab.mode == CompareMode::Difference, format!("Difference |A - B|  {}", keys.hint(Action::Difference))),
                (I::SideBySide, ab.side_by_side && !ab.stacked, format!("Side by side, left and right  {}", keys.hint(Action::SideBySide))),
                (I::Stacked, ab.side_by_side && ab.stacked, format!("Side by side, one above the other  {}", keys.hint(Action::SideBySideStack))),
            ];
            for (icon, selected, tip) in modes {
                if icon_button(ui, selected, true, |p, r, c| paint_compare_icon(p, r, c, icon)).on_hover_text(tip).clicked() {
                    match icon {
                        I::A => (ab.mode, ab.side_by_side) = (CompareMode::A, false),
                        I::B => (ab.mode, ab.side_by_side) = (CompareMode::B, false),
                        I::Wipe => (ab.mode, ab.side_by_side) = (CompareMode::Wipe, false),
                        I::Blend => (ab.mode, ab.side_by_side) = (CompareMode::Blend, false),
                        I::Difference => (ab.mode, ab.side_by_side) = (CompareMode::Difference, false),
                        I::SideBySide => (ab.side_by_side, ab.stacked) = (true, false),
                        I::Stacked => (ab.side_by_side, ab.stacked) = (true, true),
                    }
                }
            }
            ui.separator();
            match ab.mode {
                _ if ab.side_by_side => {}
                CompareMode::Wipe => {
                    if ui.button("Flip").on_hover_text(format!("Line vertical / horizontal  {}", keys.hint(Action::WipeFlip))).clicked() {
                        ab.wipe.flip();
                    }
                    if ui.button("Centre").on_hover_text("Line through the middle of A").clicked() {
                        ab.wipe.point = None;
                    }
                    if toggle_button(ui, ab.wipe.line, "Line").on_hover_text("Draw the line (drag it to move it, its round handle to turn it)").clicked() {
                        ab.wipe.line = !ab.wipe.line;
                    }
                }
                CompareMode::Blend => {
                    ui.add(egui::Slider::new(&mut ab.blend, 0.0..=1.0).text("B").custom_formatter(|v, _| format!("{:.0}%", v * 100.0)))
                        .on_hover_text(format!("{}, {}", keys.hint(Action::BlendLess), keys.hint(Action::BlendMore)));
                }
                CompareMode::Difference => {
                    if toggle_button(ui, ab.diff_raw, "Raw").on_hover_text("On: unpacked code values, no LUT, no exposure. Off: the values on screen, after each side's LUT or view").clicked() {
                        ab.diff_raw = !ab.diff_raw;
                    }
                    if toggle_button(ui, ab.diff_colour, "Colour").on_hover_text("On: per channel. Off: grey, the largest channel").clicked() {
                        ab.diff_colour = !ab.diff_colour;
                    }
                    ui.add_enabled_ui(!ab.threshold_on, |ui| {
                        ui.add(egui::Slider::new(&mut ab.diff_gain, 1.0..=64.0).logarithmic(true).text("Gain").custom_formatter(|v, _| format!("x{v:.0}")))
                            .on_hover_text(format!("{}, {}", keys.hint(Action::ExposureDown), keys.hint(Action::ExposureUp)));
                    });
                    if toggle_button(ui, ab.threshold_on, "Mark above").on_hover_text(format!("Pixels above the threshold in magenta over a dimmed A  {}", keys.hint(Action::DiffThreshold))).clicked() {
                        ab.threshold_on = !ab.threshold_on;
                    }
                    ui.add(egui::DragValue::new(&mut ab.threshold).speed(0.0005).range(0.0..=1.0).max_decimals(4))
                        .on_hover_text(format!("= {:.1} 10-bit codes", ab.threshold * 1023.0));
                    ui.menu_button("Stats", |ui| {
                        ui.set_min_width(260.0);
                        diff_grid(ui, diff_now, ab.threshold, diff_area);
                    });
                }
                _ => {}
            }
            ui.separator();
            if toggle_button(ui, ab.b_lut, "B: A's LUT").on_hover_text("B through A's LUT. Off: B gets its own view transform").clicked() {
                ab.b_lut = !ab.b_lut;
            }
            if !ab.b_lut {
                egui::ComboBox::from_id_salt("b-view").selected_text(format!("B view: {}", ab.b_view.label())).show_ui(ui, |ui| {
                    for v in ViewTransform::ALL {
                        ui.selectable_value(&mut ab.b_view, v, v.label());
                    }
                });
            }
            ui.separator();
            let side_by_side = ab.side_by_side;
            let r = ui.add_enabled(side_by_side, egui::Button::new("Link view").selected(self.link_view || !side_by_side));
            if r.on_hover_text("Zoom and pan act on both panes. Off: on the pane under the pointer only").on_disabled_hover_text("Side by side only: elsewhere B is drawn into A's view").clicked() {
                self.link_view = !self.link_view;
            }
            let how = match mapping.by {
                SyncBy::Provisional => "Syncing: waiting for a frame of each side and the folder listings.",
                SyncBy::Timecode => "Lined up by timecode.",
                SyncBy::FirstFrame => "First frame to first frame (no shared timecode).",
                SyncBy::Still => "B is a single image: shown with every frame.",
            };
            let link_tip = format!(
                "On: moving through A moves B along. Off: the pane under the pointer, or each row of the timeline, moves only its own playhead; playing moves both.\nB's handle on the timeline always moves B alone.\n{how}\n{}",
                keys.hint(Action::LinkPlayheads)
            );
            if toggle_button(ui, self.link_playheads, "Link playheads").on_hover_text(link_tip).clicked() {
                self.link_playheads = !self.link_playheads;
            }
            if mapping.by != SyncBy::Still {
                let off = mapping.offset;
                let text = if off == 0 { "B +0".to_string() } else { format!("B {off:+}") };
                ui.label(RichText::new(text).monospace().color(if off == 0 { theme::TEXT_WEAK } else { theme::COMPARE_B }))
                    .on_hover_text(format!("How far B is moved from where it lines up with A. Drag B's handle on the timeline to change it, or use {}, {}", keys.hint(Action::BLater), keys.hint(Action::BEarlier)));
                line_up = ui.add_enabled(off != 0, egui::Button::new("Line up")).on_hover_text("B back to +0").clicked();
            }
            ui.separator();
            ui.label(RichText::new(format!("A {}", truncate_name(&name_a, 40))).color(theme::COMPARE_A)).on_hover_text(name_a.clone());
            ui.label(RichText::new(format!("B {}", truncate_name(&name_b, 40))).color(theme::COMPARE_B)).on_hover_text(name_b.clone());
        });
        if line_up {
            self.line_up_b();
        }
    }

    fn view_menu(&mut self, ui: &mut Ui) {
        let transfer = self.shown.as_ref().map(|s| s.image.info.transfer);
        let wanted = self.view_transform.curve(transfer.unwrap_or(lantern_core::Transfer::Unknown));
        let lut_on = self.luts.active().is_some();
        let mut inv = if self.invert { ", inverted".to_string() } else { String::new() };
        if self.deinterlace.is_on() {
            inv += &format!(", deinterlaced ({})", self.deinterlace.short());
        }
        let label = match (self.view_transform, wanted, lut_on) {
            (_, lantern_render::Curve::None, _) if inv.is_empty() => RichText::new(format!("View: {}", self.view_transform.label())),
            (_, lantern_render::Curve::None, _) => RichText::new(format!("View: {}{inv}", self.view_transform.label())).color(crate::theme::ACCENT_TEXT).strong(),
            (_, c, true) if inv.is_empty() => RichText::new(format!("View: {} (LUT on)", c.label())),
            (_, c, true) => RichText::new(format!("View: {} (LUT on){inv}", c.label())).color(crate::theme::ACCENT_TEXT).strong(),
            (ViewTransform::Auto, c, false) => RichText::new(format!("View: {} (auto){inv}", c.label())).color(crate::theme::ACCENT_TEXT).strong(),
            (_, c, false) => RichText::new(format!("View: {}{inv}", c.label())).color(crate::theme::ACCENT_TEXT).strong(),
        };
        let menu = ui.menu_button(label, |ui| {
            ui.set_min_width(260.0);
            for v in ViewTransform::ALL {
                let what = match v {
                    ViewTransform::Auto => "sRGB for linear sources (EXR, float TIFF), others as they are",
                    ViewTransform::Srgb => "sRGB curve on every source",
                    ViewTransform::Rec709 => "BT.1886, gamma 2.4, on every source",
                    ViewTransform::Raw => "values to the screen as they are",
                };
                if ui.selectable_label(self.view_transform == v, v.label()).on_hover_text(what).clicked() {
                    self.set_view_transform(v);
                    ui.close();
                }
            }
            ui.separator();
            ui.checkbox(&mut self.invert, "Invert")
                .on_hover_text("Show 1 − value, after the LUT or view transform and exposure: a quick positive of a negative scan (no film-base or density correction). A and B, scopes, probe and stills alike. Not remembered.");
            // Always offered, without the source's field order: files and their decoded frames
            // often say "progressive" (or nothing) for interlaced material.
            ui.separator();
            ui.label("Deinterlace");
            self.deinterlace_choices(ui);
            ui.separator();
            ui.checkbox(&mut self.show_hud, "Technical readout").on_hover_text(self.keys.hint(Action::ToggleHud));
            ui.separator();
            ui.label(RichText::new("A LUT, when on, replaces the view transform.\nLinear sources: exposure applies before it.").weak().small());
            ui.label(RichText::new(self.keys.hint(Action::ViewNext)).weak().small());
        });
        let source = match transfer {
            Some(t) => format!("source transfer: {}", t.name()),
            None => "no frame".into(),
        };
        menu.response.on_hover_text(format!("{source}\n{}", self.keys.hint(Action::ViewNext)));
    }

    /// The Deinterlace choices in the View menu.
    fn deinterlace_choices(&mut self, ui: &mut Ui) {
        for d in Deinterlace::ALL {
            let what = match d {
                Deinterlace::Off => "The frame as it is: an interlaced source shows its combing",
                Deinterlace::Top => "Keep the top field (lines 0, 2, 4, …), interpolate the lines between: half the vertical detail, no combing",
                Deinterlace::Bottom => "Keep the bottom field (lines 1, 3, 5, …), interpolate the lines between",
                Deinterlace::Blend => "Blend the two fields (¼, ½, ¼ of three lines): full detail where nothing moves, a double image where something does",
            };
            let text = format!("{what}.\nOne frame at a time, no motion detection: a preview of the source deinterlaced. A and B, scopes and stills alike; the probe reads the file. Off at every start.");
            if ui.selectable_label(self.deinterlace == d, d.label()).on_hover_text(text).clicked() {
                self.deinterlace = d;
                ui.close();
            }
        }
    }

    /// "LUT: name" menu in the top bar: on/off, the LUTs in the folder, "Open LUT…".
    fn lut_menu(&mut self, ui: &mut Ui, short: bool) {
        let on = self.luts.active().is_some();
        let name = self.luts.name();
        let (len_on, len_off) = if short { (12, 10) } else { (22, 18) };
        let label = match (&name, on) {
            _ if self.luts.is_loading() => RichText::new("LUT: loading…").color(crate::theme::WARN_TEXT),
            (Some(n), true) => RichText::new(format!("LUT: {}", truncate_name(n, len_on))).color(crate::theme::ACCENT_TEXT).strong(),
            (Some(n), false) => RichText::new(format!("LUT: {} (off)", truncate_name(n, len_off))),
            (None, _) => RichText::new("LUT: none"),
        };
        let mut open_settings = false;
        let menu = ui.menu_button(label, |ui| {
            ui.set_min_width(260.0);
            let mut enabled = self.luts.enabled;
            let can_toggle = name.is_some() || self.luts.is_loading();
            let check = ui.add_enabled(can_toggle, egui::Checkbox::new(&mut enabled, "LUT on"));
            if check.on_hover_text(self.keys.hint(Action::LutToggle)).changed() {
                self.warnings.extend(self.luts.toggle());
            }
            ui.separator();
            let mut chosen = None;
            if !self.luts.recent().is_empty() {
                ui.label(RichText::new("Recent").weak().small());
                for p in self.luts.recent() {
                    let current = self.luts.is_current(p);
                    if ui.selectable_label(current, crate::luts::file_stem(p)).on_hover_text(p.display().to_string()).clicked() {
                        chosen = Some(p.clone());
                    }
                }
                ui.separator();
            }
            match &self.luts.listing {
                Listing::NoFolder => {
                    ui.label(RichText::new("No LUT folder configured. Set it in Settings → Start-up → LUT folder.").weak());
                    if ui.small_button("Open Settings…").clicked() {
                        open_settings = true;
                        ui.close();
                    }
                }
                Listing::Busy => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Listing the LUT folder…").weak());
                    });
                }
                Listing::Failed(e) => {
                    ui.colored_label(crate::theme::ERROR_TEXT, e);
                }
                Listing::Ready(list) if list.is_empty() => {
                    let folder = self.luts.folder().map(|f| f.display().to_string()).unwrap_or_default();
                    ui.label(RichText::new(format!("No .cube or .3dl files in {folder}")).weak());
                }
                Listing::Ready(list) => {
                    egui::ScrollArea::vertical().max_height(480.0).show(ui, |ui| {
                        for p in list {
                            let current = self.luts.is_current(p);
                            if ui.selectable_label(current, self.luts.menu_name(p)).on_hover_text(p.display().to_string()).clicked() {
                                chosen = Some(p.clone());
                            }
                        }
                    });
                    ui.label(RichText::new(format!("{}; {}", self.keys.hint(Action::LutNext), self.keys.hint(Action::LutPrevious))).weak().small());
                }
            }
            if let Some(p) = chosen {
                self.luts.choose(p);
                ui.close();
            }
            ui.separator();
            if ui.button("Open LUT…").on_hover_text(self.keys.hint(Action::LutOpen)).clicked() {
                self.luts.open_dialog(&self.browser.picker());
                ui.close();
            }
        });
        if open_settings {
            self.settings_win.open(ui.ctx());
        }
        let open = menu.inner.is_some();
        if open && !self.lut_menu_open {
            self.luts.refresh_list();
        }
        self.lut_menu_open = open;
        if let Some(c) = &self.luts.current {
            let title = if c.lut.title.is_empty() { String::new() } else { format!("\n{}", c.lut.title) };
            menu.response.on_hover_text(format!("{}{title}\n{}", c.path.display(), self.keys.hint(Action::LutToggle)));
        } else {
            menu.response.on_hover_text(format!(
                "No LUT loaded\n{}; {}; {}",
                self.keys.hint(Action::LutOpen),
                self.keys.hint(Action::LutNext),
                self.keys.hint(Action::LutPrevious)
            ));
        }
    }

    fn bottom_bar(&mut self, ui: &mut Ui) {
        if self.session.is_none() {
            ui.horizontal(|ui| {
                ui.add_enabled_ui(false, |ui| {
                    play_button(ui, false);
                });
                ui.label(
                    RichText::new(format!(
                        "No media open — press {} or drop files or folders here",
                        self.keys.keys_text(Action::Open)
                    ))
                    .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.updates.status_bar(ui) {
                        ui.separator();
                    }
                    if self.opening.is_some() {
                        self.opening_status(ui, crate::theme::ACCENT_TEXT);
                    } else {
                        self.drop_status(ui);
                    }
                });
            });
            return;
        }
        let (first, last) = self.extent();
        let scan = self.session.as_ref().map(|s| s.scan_info());
        ui.horizontal(|ui| {
            let tip = format!(
                "{}\n{}\n{}\n{}\n{}",
                self.keys.hint(Action::Play),
                self.keys.hint(Action::PlayReverse),
                self.keys.hint(Action::ShuttleForward),
                self.keys.hint(Action::ShuttleReverse),
                self.keys.hint(Action::Stop)
            );
            if play_button(ui, self.play.playing).on_hover_text(tip).clicked() {
                self.toggle_play(1);
            }
            let tip = format!(
                "{}\nOn: every frame is shown; when storage is slower than the frame rate, playback slows down with it.\n\
                 Off: playback keeps realtime and skips frames that would come too late. Frames buffered ahead \
                 (the green on the timeline) play in full, so waiting a moment before Play gives fluid playback.",
                self.keys.hint(Action::AllFrames)
            );
            if toggle_button(ui, self.all_frames, "Show all frames").on_hover_text(tip).clicked() {
                self.set_all_frames(!self.all_frames);
            }
            if self.has_gaps() {
                let tip = format!("{} Frames missing from the sequence are skipped; frame numbers and timecode stay the real ones.", self.keys.hint(Action::SkipGaps));
                if toggle_button(ui, self.skip_gaps, "Skip gaps").on_hover_text(tip).clicked() {
                    self.set_skip_gaps(!self.skip_gaps);
                }
            }
            let open = self.session.is_some();
            let strong = ui.visuals().strong_text_color();
            let hint = |what: &str| {
                format!(
                    "{what}: click to type or paste a frame number or a timecode, Enter goes there.\n\
                     Anywhere: {} copies the frame number, {} the timecode{}",
                    self.keys.keys_text(Action::CopyFrame),
                    self.keys.keys_text(Action::CopyTimecode),
                    if self.paste_to_jump { "; Ctrl+V goes to a pasted frame or timecode." } else { "." }
                )
            };
            let frame_hint = hint("Frame number");
            let tc_hint = hint("Timecode");
            if let Some((f, tc)) = self.shown.as_ref().and_then(|s| Some((s.frame, s.image.info.timecode?))) {
                self.tc_anchor = Some((f, tc));
            }
            let mut switch = position_prefix(ui, "FR", !self.timeline_tc);
            let typed = {
                let focus = self.type_position && !(self.timeline_tc && self.current_timecode().is_some());
                position_field(ui, "frame-field", &mut self.frame_text, &self.current.to_string(), strong, open, focus, &frame_hint)
            };
            let mut typed_tc = None;
            let type_position = std::mem::take(&mut self.type_position);
            if let Some(tc) = self.current_timecode() {
                switch |= position_prefix(ui, "TC", self.timeline_tc);
                let counted = self.tc_anchor.is_none();
                let tc_hint = if counted { format!("No timecode in the files: counted from 00:00:00:00 at the first frame.\n{tc_hint}") } else { tc_hint };
                typed_tc = position_field(ui, "tc-field", &mut self.tc_text, &tc.to_string(), strong, open, type_position && self.timeline_tc, &tc_hint);
            }
            self.timeline_tc ^= switch;
            if let Some(text) = typed.or(typed_tc) {
                match crate::goto::parse(&text) {
                    Some(t) => self.go_to(t),
                    None => self.note_position(format!("\"{}\" is not a frame number or timecode", text.trim()), true),
                }
            }
            if let Some((note, problem, at)) = &self.pos_note
                && at.elapsed() < Duration::from_secs(3)
            {
                let color = if *problem { theme::WARN_TEXT } else { ui.visuals().text_color() };
                ui.label(RichText::new(note).color(color));
                ui.ctx().request_repaint_after(Duration::from_secs(3).saturating_sub(at.elapsed()));
            }
            if let Some(b) = &self.b {
                let mut text = format!("B {}", b.frame);
                // No TC for a frame B does not have (it would only be extrapolated).
                if let Some(tc) = self.timecode_b().filter(|_| !b.compare.outside(b.frame)) {
                    text += &format!("  TC {tc}");
                }
                let m = b.compare.mapping();
                if m.offset != 0 {
                    text += &format!("  ({:+})", m.offset);
                }
                let color = if b.compare.outside(b.frame) { ui.visuals().weak_text_color() } else { theme::COMPARE_B };
                ui.separator();
                ui.label(RichText::new(text).monospace().size(15.0).color(color)).on_hover_text(format!(
                    "B's frame for this frame, {}. {}, {}",
                    m.by.label(),
                    self.keys.hint(Action::BLater),
                    self.keys.hint(Action::BEarlier)
                ));
                ui.separator();
            }
            if let Some((colour, title, comment)) = self.markers.at(self.current) {
                let rgb = colour.rgb();
                let text = if comment.is_empty() { title } else { format!("{title}: {comment}") };
                let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 14.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, 2.0, Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
                ui.label(RichText::new(text).color(theme::readable_swatch(rgb)));
                ui.separator();
            }
            ui.label(RichText::new(format!("{first} – {last}")).weak());
            self.rate_menu(ui);
            if self.skipping()
                && let Some((a, b, t)) = self.gap_note.filter(|(_, _, t)| t.elapsed() < Duration::from_secs(3))
            {
                ui.label(RichText::new(if a == b { format!("frame {a} skipped") } else { format!("frames {a}–{b} skipped") }).small().color(theme::WARN_TEXT));
                ui.ctx().request_repaint_after(Duration::from_secs(3).saturating_sub(t.elapsed()));
            }
            self.play_status(ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.updates.status_bar(ui) {
                    ui.separator();
                }
                let busy = crate::theme::ACCENT_TEXT;
                if self.opening.is_some() {
                    self.opening_status(ui, busy);
                } else if self.drop_status(ui) {
                } else if let Some(s) = &scan {
                    if s.done {
                        let gaps = s.gaps.len();
                        let plural = if s.count == 1 { "" } else { "s" };
                        let text = format!("{} frame{plural}{}", s.count, if gaps > 0 { format!(", {gaps} missing") } else { String::new() });
                        ui.label(RichText::new(text).weak()).on_hover_text(format!("Folder listed in {:.0} ms", s.elapsed.as_secs_f64() * 1000.0));
                        if let Some(e) = &s.error {
                            ui.colored_label(crate::theme::ERROR_TEXT, e);
                        }
                    } else {
                        // In right-to-left layout, add label first so the spinner sits to its left.
                        ui.label(RichText::new(format!("Scanning… {} files", s.count)).color(busy));
                        ui.add(egui::Spinner::new().color(busy));
                    }
                }
                self.probe_status(ui);
            });
        });
        let (cached, missing) = self.loader.cached_frames();
        let failed = self.loader.failed_frames();
        let range = (self.range_in.is_some() || self.range_out.is_some()).then(|| self.play_range());
        let ssd = self.session.as_ref().map(|s| s.ssd_runs()).unwrap_or_default();
        let b_line = self.b.as_ref().map(|b| b.compare.timeline());
        let b_playhead = self.b.as_ref().and_then(|b| b.compare.b_playhead(self.current));
        let b = b_line.as_ref().map(|(cached, missing, extent)| timeline::BTrack { cached, missing, extent: *extent, playhead: b_playhead });
        let mut marks = if self.markers.show_on_timeline() { self.markers.marks() } else { Vec::new() };
        marks.extend(self.check.marks());
        let (tc_frame, tc0) = self.tc_anchor.unwrap_or_else(|| (first, self.counted_timecode(first)));
        let fps = self.fps();
        // Nothing on screen yet: whether the files have timecode is not known.
        let tc = self.shown.is_some().then_some((tc_frame, tc0, fps));
        let scale = match tc {
            Some((frame, tc, fps)) if self.timeline_tc => Scale::Tc { frame, tc, fps },
            _ => Scale::Frames,
        };
        let data = TimelineData { first, last, current: self.current, cached: &cached, missing: &missing, failed: &failed, range, ssd: &ssd, scale, tc, b, marks: &marks };
        match timeline::show(ui, &mut self.timeline, &data) {
            Some(timeline::Pick::A(f)) => {
                let f = if self.skipping() { playback::nearest_present(f, self.play.direction, (first, last), &self.gap_list) } else { f };
                self.seek_by_pointer(f);
            }
            Some(timeline::Pick::B(f)) => self.pick_b(f),
            Some(timeline::Pick::MoveB(f)) => {
                self.play.playing = false;
                self.sound.stop();
                if let Some(now) = self.b.as_ref().and_then(|b| b.compare.b_playhead(self.current)) {
                    self.nudge_b(f - now);
                }
            }
            Some(timeline::Pick::LineUpB) => self.line_up_b(),
            None => {}
        }
    }

    /// Go to `f`, picked on the timeline or the waveform: playing goes on from there or stops
    /// (`playback.keep_playing_on_seek`).
    fn seek_by_pointer(&mut self, f: i64) {
        self.current = f;
        if self.play.playing && self.keep_playing_on_seek {
            // Playing goes on from the new frame (dragging holds it there until let go).
            self.play = Playback::start(self.play.direction, self.play.shuttle);
            self.sound.stop();
        } else {
            self.play.playing = false;
        }
    }

    /// The viewer of a sound file opened on its own: its waveform, following the playhead.
    fn sound_viewer(&mut self, ui: &Ui, rect: egui::Rect, resp: &egui::Response) {
        let Some(session) = self.session.as_ref() else { return };
        let info = session.scan_info();
        let fps = self.fps();
        // The waveform of the track playing (or the first stream).
        let track = self.sound.track().or_else(|| info.audio.first().cloned());
        let Some(track) = track else {
            let (msg, color) = match &info.error {
                Some(e) => (format!("Cannot read {}: {e}", session.display_name()), theme::ERROR_TEXT),
                None => (format!("Opening {}…", session.display_name()), theme::TEXT_SUBTLE),
            };
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, msg, FontId::proportional(18.0), color);
            return;
        };
        let stream = track.pieces.first().map_or(0, |p| p.stream);
        let repaint = ui.ctx().clone();
        let Some(waveform) = session.waveform(stream, move || repaint.request_repaint()) else { return };
        // While sound plays, the playhead follows it smoothly (between frames too).
        let frame = match self.sound.frame_now(fps).filter(|_| self.play.playing && self.sound.started()) {
            Some(f) => {
                ui.ctx().request_repaint();
                f
            }
            None => self.current as f64,
        };
        let offset = self.sound.offset;
        let (first, last) = self.extent();
        let range = (self.range_in.is_some() || self.range_out.is_some()).then(|| {
            let (a, b) = self.play_range();
            (track.time_of(a as f64, fps, offset), track.time_of(b as f64 + 1.0, fps, offset))
        });
        let tc0 = self.shown.as_ref().and_then(|s| Some(s.image.info.timecode?.offset(-s.frame, fps)));
        let name = session.display_name();
        let seek = {
            let peaks = waveform.peaks();
            let duration = peaks.expected.filter(|_| peaks.rate > 0).map_or((last + 1) as f64 / fps, |e| e as f64 / peaks.rate as f64);
            let input = crate::wave::WaveInput {
                peaks: &peaks,
                duration,
                now: track.time_of(frame, fps, offset),
                fps,
                t0: track.time_of(0.0, fps, offset),
                tc0,
                range,
                name: &name,
            };
            self.wave.show(ui, rect, resp, &input)
        };
        if let Some(t) = seek {
            let f = (track.frame_at(t, fps, offset).floor() as i64).clamp(first, last);
            if f != self.current {
                self.seek_by_pointer(f);
            }
        }
    }

    /// "Copy to SSD" for sequences on network drives (when an SSD cache is set up), with
    /// progress while copying.
    fn ssd_copy_status(&mut self, ui: &mut Ui) {
        let Some(s) = &self.session else { return };
        if !s.has_ssd_cache() {
            return;
        }
        let running = s.ssd_copy().filter(|p| !p.finished.load(std::sync::atomic::Ordering::Relaxed));
        match running {
            Some(p) => {
                use std::sync::atomic::Ordering::Relaxed;
                let (done, total) = (p.done.load(Relaxed), p.total);
                ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).desired_width(110.0).text(format!("SSD {done}/{total}")))
                    .on_hover_text(format!("Copying to the SSD cache: {:.1} GB so far", p.copied_bytes.load(Relaxed) as f64 / 1e9));
                ui.ctx().request_repaint_after(Duration::from_millis(250));
            }
            None => {
                let ranged = self.range_in.is_some() || self.range_out.is_some();
                let label = if ranged { "Copy in–out to SSD" } else { "Copy shot to SSD" };
                let ready = s.scan_info().done;
                let hover = "Copy every frame to the local SSD cache in the background, so the shot plays from local disk";
                if ui.add_enabled(ready, egui::Button::new(label).small()).on_hover_text(hover).clicked() {
                    let range = self.play_range();
                    if let Some(s) = &self.session {
                        s.copy_to_ssd(range);
                    }
                }
            }
        }
    }

    /// "Watch for changes" on / off (click or F5); while on and frames are arriving, the LIVE
    /// badge next to it. A "!" when watching hit a problem.
    fn live_status(&mut self, ui: &mut Ui) {
        let Some(s) = &self.session else { return };
        if !s.can_watch() {
            return;
        }
        let info = s.scan_info();
        let live = &info.live;
        let mut hover = String::new();
        if live.watching {
            hover.push_str(&format!("Watching for new and rescanned frames ({}).", live.how));
        } else {
            hover.push_str("Not watching for new frames.");
        }
        if let Some(t) = live.last_change {
            let secs = t.elapsed().as_secs();
            let ago = if secs < 120 { format!("{secs} s") } else { format!("{} min", secs / 60) };
            hover.push_str(&format!("\nLast new or changed frame {ago} ago."));
        }
        if live.replaced > 0 {
            hover.push_str(&format!("\n{} frame{} rescanned in place.", live.replaced, if live.replaced == 1 { "" } else { "s" }));
        }
        if let Some(n) = &live.note {
            hover.push_str(&format!("\n{n}."));
        }
        hover.push_str(&format!("\nClick or {}: {}.", self.keys.keys_text(Action::ToggleWatch), if live.watching { "stop watching" } else { "watch" }));
        let (watching, growing, problem) = (live.watching, live.growing, live.note.clone().filter(|_| !live.growing));
        // With B open the bar also holds B's frame, timecode and pixel values.
        let tight = self.b.is_some() && ui.ctx().content_rect().width() < 1600.0;
        if toggle_button(ui, watching, if tight { "Watch" } else { "Watch for changes" }).on_hover_text(hover).clicked() {
            self.toggle_watch();
        }
        if let Some(n) = problem {
            ui.label(RichText::new("!").color(theme::WARN_TEXT).strong()).on_hover_text(n);
        }
        if watching && growing {
            // A painted dot: the default fonts have no circle glyphs.
            let red = theme::STATUS_ALERT;
            let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 4.0, red);
            ui.label(RichText::new("LIVE").color(red).strong()).on_hover_text("Frames are arriving; playback follows the newest");
        }
    }

    /// The pixel probe's values under the cursor (bottom bar, right-to-left layout): R G B in the
    /// channel buttons' colours (one value for a mono image), A's and B's with B open.
    fn probe_status(&self, ui: &mut Ui) {
        if self.probe_now.is_empty() {
            return;
        }
        let font = FontId::monospace(13.0);
        let plain = ui.visuals().strong_text_color();
        let mut job = egui::text::LayoutJob::default();
        let add = |job: &mut egui::text::LayoutJob, text: &str, color: Color32| job.append(text, 0.0, egui::TextFormat::simple(font.clone(), color));
        for (i, (side, values)) in self.probe_now.iter().enumerate() {
            if i > 0 {
                add(&mut job, "  ", plain);
            }
            if let Some(side) = side {
                add(&mut job, &format!("{side} "), if *side == "B" { theme::COMPARE_B } else { theme::COMPARE_A });
            }
            let colors: &[Color32] = if values.len() == 1 { &[plain] } else { &[theme::CHANNEL_R, theme::CHANNEL_G, theme::CHANNEL_B] };
            for (k, (v, c)) in values.iter().zip(colors).enumerate() {
                add(&mut job, &format!("{}{}", if k > 0 { "  " } else { "" }, v.map_or_else(|| probe::NO_VALUE.to_string(), probe::value_text)), *c);
            }
        }
        let what = match self.probe_values {
            crate::settings::ProbeValues::Original => "the file's values, 0-1 (Y'CbCr converted to R'G'B')",
            crate::settings::ProbeValues::Shown => "the values on screen, after the LUT or view transform and exposure",
        };
        let area = if self.probe_size > 1 { format!(", the mean of {0}×{0} pixels", self.probe_size) } else { String::new() };
        let tip = format!(
            "Pixel probe: {what}{area}.\n{}\n{}\nSettings: its size and which values.",
            self.keys.hint(Action::ToggleProbe),
            self.keys.hint(Action::ProbeSize)
        );
        ui.separator();
        ui.add(egui::Label::new(job).selectable(false)).on_hover_text(tip);
    }

    /// In/out range, and what playback is doing (frames dropped, waiting for a frame).
    fn play_status(&mut self, ui: &mut Ui) {
        let amber = crate::theme::WARN_TEXT;
        if self.range_in.is_some() || self.range_out.is_some() {
            let (a, b) = self.play_range();
            ui.label(RichText::new(format!("in {a} · out {b}")).color(amber))
                .on_hover_text(format!("{}, {}, {}", self.keys.hint(Action::SetIn), self.keys.hint(Action::SetOut), self.keys.hint(Action::ClearInOut)));
            if ui.small_button("×").on_hover_text(self.keys.hint(Action::ClearInOut)).clicked() {
                (self.range_in, self.range_out) = (None, None);
            }
        }
        self.ssd_copy_status(ui);
        self.live_status(ui);
        if !self.play.playing {
            return;
        }
        if self.play.at_live_edge {
            ui.colored_label(amber, "waiting for new frames…");
        }
        if self.play.shuttle > 0 {
            let arrow = if self.play.direction < 0 { "◀◀" } else { "▶▶" };
            let mut tip = format!(
                "Shuttle: {}× the file's rate ({:.3} fps), every {} frame shown at most. {} / {} step the speed up / down (through normal speed into the other direction), {} stops, {} plays at normal speed.",
                1u32 << self.play.shuttle,
                self.play_fps(),
                ordinal(playback::shown_stride(self.play_fps())),
                self.keys.keys_text(Action::ShuttleForward),
                self.keys.keys_text(Action::ShuttleReverse),
                self.keys.keys_text(Action::Stop),
                self.keys.keys_text(Action::Play)
            );
            if self.all_frames {
                tip += "\nShow all frames applies again at normal speed.";
            }
            if self.fixed_fps.is_some() {
                tip += "\nThe fixed rate applies again at normal speed.";
            }
            ui.label(RichText::new(format!("{arrow} {}×", 1u32 << self.play.shuttle)).monospace().strong().color(theme::ACCENT_TEXT)).on_hover_text(tip);
        } else {
            // Normal speed: which way it plays, so a turn round at 1× (J / L) shows.
            let (arrow, way) = if self.play.direction < 0 { ("◀", "backwards") } else { ("▶", "forward") };
            let rate = self.fixed_fps.map_or(String::new(), |f| format!(" at the fixed {} fps", rate_text(f)));
            let tip = format!(
                "Playing {way} at normal speed{rate}. {} / {} step the speed up / down.",
                self.keys.keys_text(Action::ShuttleForward),
                self.keys.keys_text(Action::ShuttleReverse)
            );
            ui.label(RichText::new(arrow).monospace().strong().color(theme::ACCENT_TEXT)).on_hover_text(tip);
        }
        // Only what storage costs: shuttling shows every k-th frame anyway.
        if self.realtime() && self.play.stride > playback::shown_stride(self.play_fps()) {
            ui.colored_label(amber, format!("showing every {} frame", ordinal(self.play.stride)))
                .on_hover_text("Storage is slower than realtime; frames in between are skipped. Pause and let the buffer fill for fluid playback, or turn on Show all frames.");
        } else if !self.realtime() && self.play.buffering {
            ui.colored_label(amber, "waiting for frames…");
        }
    }

    /// What a change in the settings window affects at once; the rest is read at start-up.
    fn apply_live(&mut self, s: &crate::settings::Settings) {
        self.probe_size = s.probe.size;
        self.probe_values = s.probe.values;
        self.keep_playing_on_seek = s.playback.keep_playing_on_seek;
        lantern_media::sound_file::set_fps(s.audio.fps);
        self.play_on_open = s.playback.play_on_open;
        self.paste_to_jump = s.playback.paste_to_jump;
        self.full_path_in_title = s.app.full_path_in_title;
        self.follow_live = s.live.follow;
        if lantern_media::watch_mode() != s.live.watch.mode() {
            lantern_media::set_watch_mode(s.live.watch.mode());
            // Watching starts at once where the new mode wants it (stops by itself where not).
            if let Some(session) = &self.session {
                session.set_watching(None);
            }
        }
        self.markers.set_cfg(s.markers.clone());
        self.check.set_cfg(s.check.clone());
        self.check_cfg = s.check.clone();
        self.keys = Keymap::with_overrides(s.app.keymap, &s.key_overrides(), &mut Vec::new());
    }

    /// What the marker code needs to know about the open media.
    fn marker_env(&self) -> crate::markers::Env {
        let (first, last) = self.extent();
        let range = (self.range_in.is_some() || self.range_out.is_some()).then(|| self.play_range());
        crate::markers::Env { current: self.current, fps: self.fps(), tc: self.media_timecode(), first, last, range }
    }

    /// The level the keys and "on-open" use: the setting's.
    fn check_level(&self) -> lantern_check::Level {
        self.check_cfg.level.level()
    }

    fn markers_panel(&mut self, ui: &mut Ui) {
        let env = self.marker_env();
        let ctx = ui.ctx().clone();
        let goto = self.markers.panel(ui, &env, &ctx);
        self.go_to_mark(goto);
    }

    fn check_panel(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let goto = self.check.panel(ui, self.session.as_ref(), &mut self.markers, &ctx);
        self.go_to_mark(goto);
    }

    /// A marker or finding clicked in its panel: stop and show its frame.
    fn go_to_mark(&mut self, frame: Option<i64>) {
        if let Some(f) = frame {
            self.play.playing = false;
            self.seek(f);
        }
    }

    /// The current frame's timecode to show and go by: the files' own, or counted from
    /// 00:00:00:00 at the first frame when they have none. `None` while nothing is on screen yet,
    /// and on a frame without timecode among others that have it.
    fn current_timecode(&self) -> Option<lantern_core::Timecode> {
        self.media_timecode().or_else(|| {
            (self.shown.is_some() && self.tc_anchor.is_none()).then(|| self.counted_timecode(self.current))
        })
    }

    fn counted_timecode(&self, frame: i64) -> lantern_core::Timecode {
        lantern_core::Timecode::from_frames(frame - self.extent().0, self.fps(), false)
    }

    /// The current frame's timecode by the files themselves.
    fn media_timecode(&self) -> Option<lantern_core::Timecode> {
        let s = self.shown.as_ref()?;
        let tc = s.image.info.timecode?;
        Some(tc.offset(self.current - s.frame, self.fps()))
    }

    /// What the scopes measure: B's frame on screen when B is chosen and has one, else A's; the
    /// region in its pixels (B's: the marquee mapped through B's placement).
    fn scope_target(&self) -> Option<crate::scopes::Target> {
        let shown = self.shown.as_ref()?;
        if self.scope.source_b
            && let Some(bs) = self.b.as_ref().and_then(|b| b.shown.as_ref())
        {
            let (al, bl) = (&shown.image.info.layout, &bs.image.info.layout);
            let a_frame = Frame { width: al.width, height: al.height, par: shown.image.info.pixel_aspect };
            let b_frame = Frame { width: bl.width, height: bl.height, par: bs.image.info.pixel_aspect };
            let place = self.ab.place(a_frame, b_frame, self.marquee.rect);
            let region = self.scope.region_b(&bs.image, self.marquee.rect, place);
            return Some(crate::scopes::Target { id: bs.id, image: bs.image.clone(), region, b: true });
        }
        let region = self.scope.region(&shown.image, self.marquee.rect);
        Some(crate::scopes::Target { id: shown.id, image: shown.image.clone(), region, b: false })
    }

    /// Scope panel (O): histogram, waveform and vectorscope of A's or B's frame on screen, measured
    /// and drawn on the GPU, with their settings, graticules and the clip counts read back.
    fn scopes_panel(&mut self, ui: &mut Ui) {
        if !self.scope.warmed {
            self.scope.warmed = true;
            let ctx = ui.ctx().clone();
            lantern_render::warm_scopes(&self.render, move || ctx.request_repaint());
        }
        let target = self.scope_target();
        let b_open = self.b.as_ref().is_some_and(|b| b.shown.is_some());
        let s = &mut self.scope;
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(b_open, |ui| {
                ui.selectable_value(&mut s.source_b, false, " A ").on_hover_text("Measure A");
                let b_tip = if b_open {
                    "Measure B (its frame against A's; the marquee mapped onto B)"
                } else {
                    "Turn compare on (two playlist items, Ctrl+B) to measure B"
                };
                ui.selectable_value(&mut s.source_b, true, " B ").on_hover_text(b_tip);
            });
            ui.add_space(6.0);
            ui.radio_value(&mut s.displayed, false, "Raw").on_hover_text("The frame's own values (codes), before LUT, view transform and exposure");
            ui.radio_value(&mut s.displayed, true, "Displayed").on_hover_text("What is on screen: after the LUT or view transform, exposure and channel view");
            ui.add_space(6.0);
            ui.add_enabled(self.marquee.rect.is_some(), egui::Checkbox::new(&mut s.use_marquee, "Marquee")).on_hover_text("Measure only the marquee (e.g. the picture inside an overscan scan)");
        });
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut s.histogram, "Histogram");
            ui.checkbox(&mut s.waveform, "Waveform");
            ui.checkbox(&mut s.vectorscope, "Vectorscope");
        });
        let Some(target) = target else {
            ui.label(RichText::new("Open a frame to view scopes.").weak());
            return;
        };
        if !s.histogram && !s.waveform && !s.vectorscope {
            ui.label(RichText::new("Select a scope above to display it.").weak());
            return;
        }
        let max_code = if s.displayed { 0 } else { lantern_render::scopes::max_code_for(&target.image.info.layout) };
        // A level 0..1 as the axis shows it: the code (raw integer sources) or a percentage.
        let level_text = |v: f32| if max_code > 0 { format!("{:.0}", v * max_code as f32) } else { format!("{:.0}%", v * 100.0) };
        let region = target.region;
        let l = &target.image.info.layout;
        let whole = region.w == l.width && region.h == l.height;
        let what = if whole { format!("whole frame {} x {}", region.w, region.h) } else { format!("marquee {} x {} +{} +{}", region.w, region.h, region.x, region.y) };
        let source = if target.b { "B" } else { "A" };
        ui.label(RichText::new(format!("{source}: {} values, {what}", if s.displayed { "displayed" } else { "raw" })).small().weak());
        let ppp = ui.ctx().pixels_per_point();
        let grid = theme::GRID_LINE;
        let border = egui::Stroke::new(1.0, theme::BORDER_SUBTLE);
        let grat_color = theme::TEXT_WEAK;
        let width = ui.available_width();

        if s.histogram {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.radio_value(&mut s.luma, false, "RGB");
                ui.radio_value(&mut s.luma, true, "Luma");
                ui.add_space(6.0);
                ui.checkbox(&mut s.log, "Log").on_hover_text("Logarithmic count axis: small populations show too");
            });
            let (rect, _) = ui.allocate_exact_size(vec2(width, (width * 0.4).clamp(90.0, 240.0)), Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 2.0, theme::CANVAS_SCOPE);
            let kind = lantern_render::ScopeKind::Histogram { luma: s.luma, log: s.log };
            painter.add(lantern_render::ScopeCallback { kind, width: (rect.width() * ppp) as u32, height: (rect.height() * ppp) as u32 }.into_paint_callback(rect));
            for k in 0..=4 {
                let x = rect.left() + rect.width() * k as f32 / 4.0;
                painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], egui::Stroke::new(1.0, grid));
                let align = [Align2::LEFT_BOTTOM, Align2::CENTER_BOTTOM, Align2::CENTER_BOTTOM, Align2::CENTER_BOTTOM, Align2::RIGHT_BOTTOM][k];
                painter.text(egui::pos2(x, rect.bottom() - 2.0), align, level_text(k as f32 / 4.0), FontId::monospace(11.0), grat_color);
            }
            painter.rect_stroke(rect, 2.0, border, egui::StrokeKind::Inside);
            // Clip counts, read back from the GPU a frame or two after the histogram. Until the current
            // frame's arrive the last ones stay (during playback every frame is new, and swapping them
            // for "measuring…" made the lines flicker).
            let back = lantern_render::scope_readback(&self.render);
            if back.is_some_and(|r| Some(r.key) != self.scope_key) {
                ui.ctx().request_repaint_after(Duration::from_millis(30));
            }
            match back {
                Some(r) => {
                    let pct = |n: u32| 100.0 * n as f64 / r.total.max(1) as f64;
                    let (lo, hi) = if s.luma {
                        (format!("Y {:.3}%", pct(r.low[3])), format!("Y {:.3}%", pct(r.high[3])))
                    } else {
                        let f = |v: [u32; 4]| format!("R {:.3}%  G {:.3}%  B {:.3}%", pct(v[0]), pct(v[1]), pct(v[2]));
                        (f(r.low), f(r.high))
                    };
                    let (lo_name, hi_name) = if max_code > 0 { ("at 0", format!("at {max_code}")) } else { ("≤ 0", "≥ 1".to_string()) };
                    ui.label(RichText::new(format!("{lo_name:<8} {lo}")).monospace().small());
                    ui.label(RichText::new(format!("{hi_name:<8} {hi}")).monospace().small());
                }
                None => {
                    ui.label(RichText::new("Measuring…").small().weak());
                    ui.ctx().request_repaint_after(Duration::from_millis(30));
                }
            }
        }

        if s.waveform {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                for m in [crate::scopes::WaveMode::Luma, crate::scopes::WaveMode::Overlay, crate::scopes::WaveMode::Parade] {
                    ui.radio_value(&mut s.wave_mode, m, m.label());
                }
                ui.add_space(6.0);
                let r = ui
                    .add(egui::Slider::new(&mut s.brightness, 0.25..=4.0).logarithmic(true).show_value(false).text("Brightness"))
                    .on_hover_text("Waveform trace brightness (double-click to reset)");
                if r.double_clicked() {
                    s.brightness = 1.0;
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut s.cineon_lines, "Cineon 95/685").on_hover_text("10-bit Cineon black (95) and white (685): where a log scan's black and white should sit");
                ui.checkbox(&mut s.video_lines, "Video 16/235").on_hover_text("Video range black (16) and white (235) of 255");
                ui.checkbox(&mut s.lowpass, "Low pass").on_hover_text("Low-pass filter: each pixel counts as the mean of its neighbours on the line (about 1/250 of the frame's width), so grain and fine detail no longer thicken the trace and levels read more easily");
            });
            let (rect, _) = ui.allocate_exact_size(vec2(width, (width * 0.55).clamp(120.0, 340.0)), Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 2.0, theme::CANVAS_SCOPE);
            let kind = lantern_render::ScopeKind::Waveform { mode: s.wave_mode.id(), brightness: s.brightness };
            painter.add(lantern_render::ScopeCallback { kind, width: (rect.width() * ppp) as u32, height: (rect.height() * ppp) as u32 }.into_paint_callback(rect));
            let y_of = |v: f32| rect.bottom() - v * rect.height();
            for k in 0..=4 {
                let v = k as f32 / 4.0;
                painter.line_segment([egui::pos2(rect.left(), y_of(v)), egui::pos2(rect.right(), y_of(v))], egui::Stroke::new(1.0, grid));
                let align = if k == 4 { Align2::LEFT_TOP } else { Align2::LEFT_BOTTOM };
                painter.text(egui::pos2(rect.left() + 3.0, y_of(v)), align, level_text(v), FontId::monospace(11.0), grat_color);
            }
            let guide = |v: f32, color: Color32, label: &str| {
                painter.line_segment([egui::pos2(rect.left(), y_of(v)), egui::pos2(rect.right(), y_of(v))], egui::Stroke::new(1.0, color));
                painter.text(egui::pos2(rect.right() - 3.0, y_of(v)), Align2::RIGHT_BOTTOM, label, FontId::monospace(11.0), color);
            };
            if s.cineon_lines {
                let c = theme::ACCENT_GOLD;
                guide(95.0 / 1023.0, c, "95");
                guide(685.0 / 1023.0, c, "685");
            }
            if s.video_lines {
                let c = theme::COMPARE_A;
                guide(16.0 / 255.0, c, "16");
                guide(235.0 / 255.0, c, "235");
            }
            if s.wave_mode == crate::scopes::WaveMode::Parade {
                for k in 1..3 {
                    let x = rect.left() + rect.width() * k as f32 / 3.0;
                    painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], egui::Stroke::new(1.0, theme::BORDER_STRONG));
                }
            }
            // The image column under the pointer (in the viewer), as a line in the waveform.
            if let Some(x) = self.scope_hover_x.filter(|x| *x >= region.x as f32 && *x < (region.x + region.w) as f32) {
                let t = (x - region.x as f32) / region.w as f32;
                let sections = if s.wave_mode == crate::scopes::WaveMode::Parade { 3 } else { 1 };
                for k in 0..sections {
                    let sx = rect.left() + rect.width() * (k as f32 + t) / sections as f32;
                    painter.line_segment([egui::pos2(sx, rect.top()), egui::pos2(sx, rect.bottom())], egui::Stroke::new(1.0, Color32::from_white_alpha(88)));
                }
            }
            // The level under the pointer, backed by a dark pill and clamped inside the scope.
            if let Some(p) = ui.ctx().pointer_hover_pos().filter(|p| rect.contains(*p)) {
                let v = ((rect.bottom() - p.y) / rect.height()).clamp(0.0, 1.0);
                painter.line_segment([egui::pos2(rect.left(), p.y), egui::pos2(rect.right(), p.y)], egui::Stroke::new(1.0, theme::HAIRLINE));
                let g = painter.layout_no_wrap(level_text(v), FontId::monospace(11.5), theme::TEXT_STRONG);
                let min_x = rect.left() + 4.0;
                let max_x = (rect.right() - g.size().x - 4.0).max(min_x);
                let min_y = rect.top() + 4.0;
                let max_y = (rect.bottom() - g.size().y - 4.0).max(min_y);
                let at = egui::pos2((p.x + 8.0).clamp(min_x, max_x), (p.y - g.size().y - 4.0).clamp(min_y, max_y));
                let pill = egui::Rect::from_min_size(at, g.size()).expand(3.0);
                painter.rect_filled(pill, 3.0, theme::OVERLAY_BG);
                painter.rect_stroke(pill, 3.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
                painter.galley(at, g, theme::TEXT_STRONG);
            }
            painter.rect_stroke(rect, 2.0, border, egui::StrokeKind::Inside);
        }

        if s.vectorscope {
            use lantern_core::YuvMatrix;
            use lantern_render::scopes::{chroma, vec_pos};
            ui.separator();
            let name = |m: YuvMatrix| match m {
                YuvMatrix::Bt601 => "BT.601",
                YuvMatrix::Bt709 => "BT.709",
                YuvMatrix::Bt2020 => "BT.2020",
            };
            let source = crate::scopes::ScopeView { matrix: None, ..*s }.matrix_for(l);
            ui.horizontal_wrapped(|ui| {
                ui.label("Matrix");
                ui.radio_value(&mut s.matrix, None, format!("Auto ({})", name(source))).on_hover_text("The source's matrix (movies carry theirs), else BT.709");
                for m in [YuvMatrix::Bt601, YuvMatrix::Bt709, YuvMatrix::Bt2020] {
                    ui.radio_value(&mut s.matrix, Some(m), &name(m)[3..]).on_hover_text(name(m));
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Zoom");
                for z in [1.0, 2.0, 4.0, 8.0] {
                    ui.selectable_value(&mut s.vec_zoom, z, format!("×{z}")).on_hover_text("Magnify low saturation (faded prints, log scans)");
                }
                ui.add_space(6.0);
                let r = ui
                    .add(egui::Slider::new(&mut s.vec_brightness, 0.25..=4.0).logarithmic(true).show_value(false).text("Brightness"))
                    .on_hover_text("Vectorscope trace brightness (double-click to reset)");
                if r.double_clicked() {
                    s.vec_brightness = 1.0;
                }
            });
            if !s.displayed && target.image.info.transfer == lantern_core::Transfer::Log {
                ui.label(RichText::new("Raw log values: a compressed, low-saturation trace is expected (try ×4, or Displayed with a LUT).").small().weak());
            }
            let side = width.min(380.0);
            let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 2.0, theme::CANVAS_SCOPE);
            let kind = lantern_render::ScopeKind::Vectorscope { brightness: s.vec_brightness };
            painter.add(lantern_render::ScopeCallback { kind, width: (rect.width() * ppp) as u32, height: (rect.height() * ppp) as u32 }.into_paint_callback(rect));
            let (kr, kb) = s.matrix_for(l).kr_kb();
            let zoom = s.vec_zoom;
            let at = |cb: f32, cr: f32| {
                let (x, y) = vec_pos(cb, cr, zoom);
                rect.min + vec2(x, y) * rect.size()
            };
            // Centre cross and the 100 % saturation ring (|Cb, Cr| = 0.5).
            let centre = at(0.0, 0.0);
            painter.line_segment([egui::pos2(rect.left(), centre.y), egui::pos2(rect.right(), centre.y)], egui::Stroke::new(1.0, grid));
            painter.line_segment([egui::pos2(centre.x, rect.top()), egui::pos2(centre.x, rect.bottom())], egui::Stroke::new(1.0, grid));
            painter.circle_stroke(centre, (at(0.5, 0.0).x - centre.x).abs(), egui::Stroke::new(1.0, grid));
            // Skin-tone line: 123° from +Cb (the "I" line).
            let a = 123f32.to_radians();
            painter.line_segment([centre, at(a.cos(), a.sin())], egui::Stroke::new(1.0, theme::SCOPE_SKIN_LINE));
            // 75 % (filled) and 100 % (outlined, labelled) targets of the six bar colours.
            for (label, rgb) in [("R", [1.0, 0.0, 0.0]), ("Yl", [1.0, 1.0, 0.0]), ("G", [0.0, 1.0, 0.0]), ("Cy", [0.0, 1.0, 1.0]), ("B", [0.0, 0.0, 1.0]), ("Mg", [1.0, 0.0, 1.0])] {
                let colour = Color32::from_rgb((rgb[0] * 220.0) as u8 + 30, (rgb[1] * 220.0) as u8 + 30, (rgb[2] * 220.0) as u8 + 30);
                for amp in [0.75f32, 1.0] {
                    let (cb, cr) = chroma(rgb.map(|v: f32| v * amp), kr, kb);
                    let p = at(cb, cr);
                    if !rect.contains(p) {
                        continue;
                    }
                    let r = egui::Rect::from_center_size(p, vec2(9.0, 9.0));
                    if amp < 1.0 {
                        painter.rect_stroke(r, 0.0, egui::Stroke::new(1.0, colour.gamma_multiply(0.6)), egui::StrokeKind::Middle);
                    } else {
                        painter.rect_stroke(r.expand(2.0), 0.0, egui::Stroke::new(1.5, colour), egui::StrokeKind::Middle);
                        // The label outside the target, or inside where that leaves the scope.
                        let out = (p - centre).normalized() * 14.0;
                        let at_label = if rect.shrink(6.0).contains(p + out) { p + out } else { p - out };
                        painter.text(at_label, Align2::CENTER_CENTER, label, FontId::monospace(11.0), colour);
                    }
                }
            }
            painter.text(rect.left_bottom() + vec2(4.0, -3.0), Align2::LEFT_BOTTOM, format!("{} ×{zoom}", name(s.matrix_for(l))), FontId::monospace(11.0), grat_color);
            // Cb, Cr, saturation and hue under the pointer, backed by a pill and clamped inside the scope.
            if let Some(p) = ui.ctx().pointer_hover_pos().filter(|p| rect.contains(*p)) {
                let (c0x, c0y) = vec_pos(0.0, 0.0, zoom);
                let u = (p - rect.min) / rect.size();
                let cb = (u.x - c0x) * lantern_render::scopes::VEC_SPAN / zoom;
                let cr = (c0y - u.y) * lantern_render::scopes::VEC_SPAN / zoom;
                let hue = cr.atan2(cb).to_degrees().rem_euclid(360.0);
                let text = format!("Cb {cb:+.3}  Cr {cr:+.3}\nsat {:.3}  {hue:.0}°", cb.hypot(cr));
                let g = painter.layout_no_wrap(text, FontId::monospace(11.5), theme::TEXT_STRONG);
                let min_x = rect.left() + 4.0;
                let max_x = (rect.right() - g.size().x - 4.0).max(min_x);
                let min_y = rect.top() + 4.0;
                let max_y = (rect.bottom() - g.size().y - 4.0).max(min_y);
                let at = egui::pos2((p.x + 10.0).clamp(min_x, max_x), (p.y - g.size().y - 6.0).clamp(min_y, max_y));
                let pill = egui::Rect::from_min_size(at, g.size()).expand(3.0);
                painter.rect_filled(pill, 3.0, theme::OVERLAY_BG);
                painter.rect_stroke(pill, 3.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
                painter.galley(at, g, theme::TEXT_STRONG);
            }
            painter.rect_stroke(rect, 2.0, border, egui::StrokeKind::Inside);
        }
    }

    /// Metadata panel (I): a summary of the most useful fields, then every header field by group.
    /// A filter narrows both; clicking a value copies it.
    fn info_panel(&mut self, ui: &mut Ui) {
        if self.b.is_some() {
            ui.horizontal(|ui| {
                let a = crate::theme::tab_text(ui, !self.info_b, "A");
                ui.selectable_value(&mut self.info_b, false, a);
                let b_color = if self.info_b { ui.visuals().selection.stroke.color } else { theme::COMPARE_B };
                ui.selectable_value(&mut self.info_b, true, RichText::new("B").strong().color(b_color));
            });
        }
        let b = self.b.as_ref().filter(|_| self.info_b);
        let shown = match b {
            Some(b) => b.shown.as_ref(),
            None => self.shown.as_ref(),
        };
        let Some(shown) = shown else {
            let msg = if self.session.is_none() { "Open media to view metadata." } else { "Loading frame metadata…" };
            ui.label(RichText::new(msg).weak());
            return;
        };
        let (image, frame) = (shown.image.clone(), shown.frame);
        let path = match b {
            Some(b) => Some(b.compare.session.path_for(frame)),
            None => self.session.as_ref().map(|s| s.path_for(frame)),
        };
        let info = &image.info;
        let md = &info.metadata;

        ui.horizontal(|ui| {
            let reserve = if self.info_filter.is_empty() { 0.0 } else { 26.0 };
            ui.add(egui::TextEdit::singleline(&mut self.info_filter).hint_text("Filter metadata…").desired_width((ui.available_width() - reserve).max(80.0)));
            if !self.info_filter.is_empty() && ui.small_button("×").on_hover_text("Clear filter").clicked() {
                self.info_filter.clear();
            }
        });
        let filter = self.info_filter.clone();
        let mut copy: Option<(String, String)> = None;

        let scroll_h = (ui.available_height() - 32.0).max(80.0);
        egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(scroll_h).show(ui, |ui| {
            if let Some(p) = &path {
                let text = p.display().to_string();
                let resp = ui.add(egui::Label::new(RichText::new(&text).small().weak()).sense(Sense::click()));
                if resp.on_hover_text("Click to copy file path").clicked() {
                    copy = Some(("path".into(), text));
                }
            }
            let summary = meta::summary(info);
            let summary: Vec<(&str, &str)> = summary.iter().map(|(k, v)| (*k, v.as_str())).filter(|(k, v)| meta::matches(&filter, &["Summary", k, v])).collect();
            let mut matched_any = !summary.is_empty();
            if !summary.is_empty() {
                egui::CollapsingHeader::new(RichText::new("Summary").strong()).default_open(true).show(ui, |ui| meta_rows(ui, &summary, &mut copy));
            }
            for group in md.groups() {
                let rows: Vec<(&str, &str)> = md.entries.iter().filter(|e| e.group == group && meta::matches(&filter, &[e.group, e.key, &e.value])).map(|e| (e.key, e.value.as_str())).collect();
                if rows.is_empty() {
                    continue;
                }
                matched_any = true;
                egui::CollapsingHeader::new(RichText::new(group).strong()).default_open(true).show(ui, |ui| meta_rows(ui, &rows, &mut copy));
            }
            if !matched_any && !filter.trim().is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("No metadata matches the filter.").weak());
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Copy all").on_hover_text("Copy every header field, tab-separated").clicked() {
                let text = md.entries.iter().map(|e| format!("{}\t{}\t{}", e.group, e.key, e.value)).collect::<Vec<_>>().join("\n");
                copy = Some(("all fields".into(), text));
            }
            if let Some((what, at)) = &self.copied
                && at.elapsed() < Duration::from_secs(2)
            {
                ui.label(RichText::new(format!("Copied {what}")).color(crate::theme::OK_TEXT));
            }
        });
        if let Some((key, text)) = copy {
            ui.ctx().copy_text(text);
            self.copied = Some((key, Instant::now()));
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        }
    }

    fn viewer(&mut self, ui: &mut Ui, state: &FrameState) {
        let rect = ui.max_rect();
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, theme::VIEWER_BG);
        if self.session.is_none() {
            let art = self.backdrop.paint(ui.ctx(), &painter, rect);
            let prompt_w = 440.0_f32.min(rect.width() - 32.0).max(160.0);
            // Just below the backdrop (its lettering included), else below the centre.
            let below = art.map_or(rect.center().y + 40.0, |r| r.bottom() + 16.0);
            let prompt_y = below.min(rect.max.y - 92.0).max(rect.min.y + 20.0);
            let prompt_rect = egui::Rect::from_min_size(egui::pos2(rect.center().x - prompt_w * 0.5, prompt_y), vec2(prompt_w, 84.0));
            let mut open_clicked = false;
            let open_key = self.keys.keys_text(Action::Open);
            let keys_key = self.keys.keys_text(Action::ShowKeys);
            ui.scope_builder(egui::UiBuilder::new().max_rect(prompt_rect), |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Drop a frame, sequence, movie, sound file or folder here").weak());
                    ui.add_space(6.0);
                    if ui.button(format!("Open…  ({open_key})")).clicked() {
                        open_clicked = true;
                    }
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("Shortcuts: {keys_key}")).small().weak());
                });
            });
            if open_clicked {
                self.open_dialog(ui.ctx());
            }
            self.still_toast(ui, rect);
            return;
        }
        let resp = ui.interact(rect, ui.scope_id().with("viewer"), Sense::click_and_drag());
        if resp.clicked_by(egui::PointerButton::Secondary) {
            self.toggle_play(1);
        }
        // (The waveform of a sound file has its own drags.)
        if self.session.as_ref().is_some_and(|s| !s.is_sound()) {
            self.drag_step(&resp);
        }
        // Moved since this UI frame began (here, the timeline, a panel): show the new frame now. The
        // old one would come with a "Loading" note, flashing all through a drag over cached frames.
        let moved = (self.synced != self.current).then(|| self.sync_frame());
        if moved.is_some() {
            // The bars are drawn already, maybe with the old frame number.
            ui.ctx().request_repaint();
        }
        let state = moved.as_ref().unwrap_or(state);
        if self.session.as_ref().is_some_and(Session::is_sound) {
            self.sound_viewer(ui, rect, &resp);
            self.still_toast(ui, rect);
            return;
        }

        // A's frame sets the geometry. With B open, the compare shader draws B into it (B alone,
        // wipe or blend), or side by side B gets a second viewport with the same zoom and pan in
        // A's pixels. `b_side` is B when it is part of the picture.
        let side_by_side = self.b.is_some() && self.ab.side_by_side;
        let mode = if self.b.is_some() { self.ab.main_mode() } else { CompareMode::A };
        let b_side = self.b.as_ref().filter(|_| mode != CompareMode::A || side_by_side);
        let blend = self.ab.blend;
        let diff_label = if self.ab.threshold_on { format!("A − B > {:.4}", self.ab.threshold) } else { format!("A − B ×{}", self.ab.diff_gain) };
        let (main_rect, b_rect) = if side_by_side {
            let (a, b) = crate::viewer::split(rect, self.ab.stacked, 3.0);
            (a, Some(b))
        } else {
            (rect, None)
        };
        let (blue, orange) = (theme::COMPARE_A, theme::COMPARE_B);
        let side_label = |painter: &egui::Painter| {
            let Some(b) = &self.b else { return };
            let name = b.compare.session.display_name();
            let label = |r: egui::Rect, text: String, color: Color32| {
                let g = painter.layout_no_wrap(text, FontId::proportional(15.0), color);
                let at = egui::pos2(r.max.x.min(rect.max.x - self.covered) - 12.0 - g.size().x, r.min.y + 10.0);
                let pill = egui::Rect::from_min_size(at, g.size()).expand2(vec2(6.0, 3.0));
                painter.rect_filled(pill, 4.0, theme::OVERLAY_BG);
                painter.rect_stroke(pill, 4.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
                painter.galley(at, g, color);
            };
            if let Some(br) = b_rect {
                label(main_rect, "A".into(), blue);
                label(br, format!("B  {name}"), orange);
                return;
            }
            match mode {
                CompareMode::A => label(main_rect, "A".into(), blue),
                CompareMode::B => label(main_rect, format!("B  {name}"), orange),
                CompareMode::Wipe => label(main_rect, format!("A | B  {name}"), orange),
                CompareMode::Blend => label(main_rect, format!("A + B {:.0}%  {name}", blend * 100.0), orange),
                CompareMode::Difference => label(main_rect, format!("{diff_label}  {name}"), orange),
            };
        };
        let Some(shown) = self.shown.as_ref() else {
            let (msg, color) = match state {
                FrameState::Missing => (format!("Frame {} is missing", self.current), theme::WARN_TEXT),
                FrameState::Failed(e) => (format!("Cannot read frame {}: {e}", self.current), theme::ERROR_TEXT),
                _ => (format!("Loading frame {}…", self.current), theme::TEXT_SUBTLE),
            };
            let g = painter.layout(msg, FontId::proportional(18.0), color, (rect.width() - 80.0).max(200.0));
            let at = rect.center() - g.size() * 0.5;
            painter.galley(at, g, color);
            side_label(&painter);
            return;
        };

        let ppp = ui.ctx().pixels_per_point();
        let layout = shown.image.info.layout;
        let par = shown.image.info.pixel_aspect as f32;
        // Crop: show only that part of the image (dropped if a new image is too small for it).
        if self.crop.is_some_and(|c| !c.fits(layout.width, layout.height)) {
            self.crop = None;
        }
        let region = self.crop.map(|c| c.to_rect());
        // The viewport a screen point is in (side by side: A's or B's; both show A's pixels).
        let viewport_at = |p: egui::Pos2| b_rect.filter(|r| r.contains(p)).unwrap_or(main_rect);
        // The pane under the pointer has the focus (side by side); otherwise B has it when B is
        // what is shown.
        if self.b.is_none() {
            self.focus_b = false;
        } else if let Some(br) = b_rect {
            if let Some(h) = resp.hover_pos() {
                self.focus_b = br.contains(h);
            }
        } else {
            self.focus_b = mode == CompareMode::B;
        }
        let linked = self.link_view;

        // Navigation: wheel zooms around the cursor, drag pans: the pane under the pointer, and
        // the other one at the same place while the views are linked.
        if let Some(hover) = resp.hover_pos() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 {
                let vp = viewport_at(hover);
                let factor = (scroll / 200.0).exp();
                let on_b = b_rect == Some(vp);
                let panes = [(&mut self.view, Some(main_rect), !on_b || linked), (&mut self.view_b, b_rect, on_b || linked)];
                for (view, pane, on) in panes {
                    if let Some(pane) = pane.filter(|_| on) {
                        // The same place in the other pane (both show A's pixels, at one size).
                        let at = pane.min + (hover - vp.min);
                        view.place(pane, layout.width, layout.height, par, ppp, region);
                        view.zoom_at(pane, at, factor);
                    }
                }
            }
        }
        // Tools get the pointer first (the wipe line, then the marquee) in the viewport the press
        // started in; a drag they don't use pans.
        let tool_view = |place| ToolView { place, width: layout.width, height: layout.height, par: par as f64 };
        let input = ToolInput::read(ui.ctx());
        let tool_vp = input.press_origin.or(resp.hover_pos()).map_or(main_rect, viewport_at);
        let tool_on_b = b_rect == Some(tool_vp);
        let before = tool_view(if tool_on_b { &mut self.view_b } else { &mut self.view }.place(tool_vp, layout.width, layout.height, par, ppp, region));
        self.marquee.fit_image(layout.width, layout.height);
        // A disc menu's buttons follow the pointer; a click on one activates it.
        let menu_place = self.view.place(main_rect, layout.width, layout.height, par, ppp, region);
        self.disc.pointer(&resp, |p| menu_place.screen_to_image(p));
        let mut used = self.b.is_some() && tool_vp == main_rect && self.ab.input(&before, &resp, &input);
        if !used {
            used = self.marquee.input(&before, &resp, &input);
        }
        let (on_a, on_b) = (!tool_on_b || linked, b_rect.is_some() && (tool_on_b || linked));
        if resp.dragged() && !resp.dragged_by(egui::PointerButton::Secondary) && !used {
            for (on, view) in [(on_a, &mut self.view), (on_b, &mut self.view_b)] {
                if on {
                    view.pan += resp.drag_delta();
                    view.fit = false;
                }
            }
        }
        if resp.double_clicked() {
            for (on, view) in [(on_a, &mut self.view), (on_b, &mut self.view_b)] {
                if on {
                    view.fit = true;
                }
            }
        }
        if b_rect.is_none() {
            // B is drawn into A's view: its own follows A's for when side by side comes back.
            self.view_b = self.view;
        }

        let place = self.view.place(main_rect, layout.width, layout.height, par, ppp, region);
        let b_screen = b_rect.map(|r| self.view_b.place(r, layout.width, layout.height, par, ppp, region));
        // The image column under the pointer, in either viewport (both show A's pixels).
        self.scope_hover_x = resp.hover_pos().and_then(|h| [Some(place), b_screen].into_iter().flatten().find(|p| p.visible().contains(h)).map(|p| p.screen_to_image(h).x));
        let a_frame = Frame { width: layout.width, height: layout.height, par: shown.image.info.pixel_aspect };
        // B's frame (whenever B is open: the probe reads it in every mode), where it goes in A,
        // and how it looks.
        let b_view = self.b.as_ref().and_then(|b| {
            let bs = b.shown.as_ref()?;
            let bl = &bs.image.info.layout;
            let b_frame = Frame { width: bl.width, height: bl.height, par: bs.image.info.pixel_aspect };
            Some((bs, b_frame, self.ab.place(a_frame, b_frame, self.marquee.rect)))
        });
        let b_lut = if self.ab.b_lut { self.luts.active() } else { None };
        // A wipe line about 1.5 points wide, whatever the zoom.
        let points_per_px = place.image.width() / layout.width as f32;
        let (invert, b_view_choice) = (self.invert, self.ab.b_view);
        let compare_frame = |mode: CompareMode| {
            b_view.filter(|_| b_side.is_some()).map(|(bs, _, b_place)| lantern_render::CompareFrame {
                frame: Some((bs.id, bs.image.clone())),
                display: Display { invert, ..b_view_choice.resolve(bs.image.info.transfer, b_lut.is_some()) },
                lut: b_lut.clone(),
                uniform: CompareUniform { mode: mode.id(), ..self.ab.uniform(a_frame, b_place, 0.75 / points_per_px) },
            })
        };
        // Difference mode: its statistics over the marquee (or the whole frame), in the background.
        self.diff_key = None;
        if mode == CompareMode::Difference
            && let Some((bs, _, b_place)) = b_view
        {
            let a_lut = self.luts.active();
            let a_look = crate::diff::Look { lut: a_lut.clone(), display: self.display_for(&shown.image) };
            let b_look = crate::diff::Look { lut: b_lut.clone(), display: self.b_display(&bs.image, b_lut.is_some()) };
            let key = crate::diff::DiffKey {
                frames: (shown.id, bs.id),
                area: self.marquee.rect.unwrap_or(crate::marquee::PxRect { x: 0, y: 0, w: layout.width, h: layout.height }),
                place: b_place,
                raw: self.ab.diff_raw,
                threshold: self.ab.threshold,
                channel: self.channel,
                gain: 2f32.powf(self.exposure),
                looks: (a_lut.as_ref().map(|l| l.0), a_look.display, b_lut.as_ref().map(|l| l.0), b_look.display),
            };
            self.diff.request(key.clone(), (&shown.image, &bs.image), (a_look, b_look), ui.ctx());
            self.diff_key = Some(key);
        }
        // Scopes measure A's or B's frame on screen (computed in the main viewport's callback), each
        // with its own look; the column under the pointer goes into B's pixels when B is measured.
        let target = if self.scope.show { self.scope_target() } else { None };
        let scope_request = target.as_ref().map(|t| {
            let (lut, display) = if t.b {
                (b_lut.clone(), self.b_display(&t.image, b_lut.is_some()))
            } else {
                (self.luts.active(), self.display_for(&shown.image))
            };
            let look = crate::scopes::LookKey { lut: lut.as_ref().map(|l| l.0), display, exposure: self.exposure, channel: self.channel, deinterlace: self.deinterlace };
            let b = t.b.then(|| lantern_render::ScopeB { frame: (t.id, t.image.clone()), lut, display });
            self.scope.request(t, look, b)
        });
        self.scope_key = scope_request.as_ref().map(|r| r.key);
        if target.as_ref().is_some_and(|t| t.b)
            && let Some((_, b_frame, b_place)) = b_view
        {
            self.scope_hover_x = self.scope_hover_x.map(|x| (x - b_place.origin[0]) * b_frame.width as f32 / b_place.size[0]);
        }
        let callback = |place: crate::viewer::Placement, compare, slot| {
            let (ndc_origin, ndc_size) = place.ndc();
            ViewerCallback {
                frame: Some((shown.id, shown.image.clone())),
                ndc_origin,
                ndc_size,
                lut: self.luts.active(),
                channel: self.channel,
                exposure: self.exposure,
                display: self.display_for(&shown.image),
                nearest: self.view.zoom >= 1.0,
                compare,
                slot,
                scopes: if slot == 0 { scope_request.clone() } else { None },
                deinterlace: self.deinterlace,
            }
        };
        // Clipped to the shown part, so a crop hides the rest of the frame.
        let main_compare = if side_by_side { None } else { compare_frame(mode) };
        painter.with_clip_rect(place.visible()).add(callback(place, main_compare, 0).into_paint_callback(main_rect));
        if let (Some(br), Some(bp)) = (b_rect, b_screen) {
            painter.rect_filled(egui::Rect::from_min_max(egui::pos2(main_rect.max.x, rect.min.y), egui::pos2(br.min.x, rect.max.y)), 0.0, theme::BORDER_SUBTLE);
            painter.rect_filled(egui::Rect::from_min_max(egui::pos2(rect.min.x, main_rect.max.y), egui::pos2(rect.max.x, br.min.y)), 0.0, theme::BORDER_SUBTLE);
            // B's viewport: the compare shader in B mode (only once B has a frame).
            if let Some(cf) = compare_frame(CompareMode::B) {
                painter.with_clip_rect(bp.visible()).add(callback(bp, Some(cf), 1).into_paint_callback(br));
            }
            // Not linked: the pane that takes the keys and the wheel is outlined.
            if !self.link_view || !self.link_playheads {
                let (r, c) = if self.focus_b { (br, orange) } else { (main_rect, blue) };
                painter.rect_stroke(r.shrink(1.0), 0.0, egui::Stroke::new(1.5, c.gamma_multiply(0.8)), egui::StrokeKind::Inside);
            }
        }

        // Status overlays: A's frame missing; B's frame missing (covers B's picture in B mode and
        // side by side, a note in wipe and blend).
        let red = theme::STATUS_ALERT;
        let cover = |painter: &egui::Painter, area: egui::Rect, centre: egui::Pos2, text: String, reason: Option<&str>, color: Color32| {
            painter.rect_filled(area, 0.0, theme::OVERLAY_BG);
            let r = painter.text(centre, Align2::CENTER_CENTER, text, FontId::proportional(28.0), color);
            if let Some(reason) = reason {
                let g = painter.layout(reason.to_string(), FontId::proportional(15.0), theme::TEXT_STRONG, (area.width() - 40.0).max(120.0));
                painter.galley(egui::pos2(centre.x - g.size().x * 0.5, r.bottom() + 8.0), g, theme::TEXT_STRONG);
            }
        };
        // A frame the graphics card cannot take would leave the one before it standing.
        let refused = |img: &RawImage| lantern_render::GpuUnpacker::refusal(&self.gpu_limits, &img.info.layout, img.data().len());
        let bad_a = match state {
            FrameState::Missing => Some((format!("MISSING FRAME {}", self.current), None, red)),
            FrameState::Failed(e) => Some((format!("CANNOT READ FRAME {}", self.current), Some(e.clone()), theme::UNREADABLE)),
            _ => refused(&shown.image).map(|e| (format!("CANNOT SHOW FRAME {}", shown.frame), Some(e), theme::UNREADABLE)),
        };
        // Missing or unreadable: there is nothing to wait for.
        let missing_now = matches!(state, FrameState::Missing | FrameState::Failed(_));
        let b_missing = b_side.and_then(|b| match &b.state {
            FrameState::Missing | FrameState::Failed(_) if b.compare.outside(b.frame) => Some((format!("NO B FRAME (B {})", b.frame), None, red)),
            FrameState::Missing => Some((format!("MISSING B FRAME {}", b.frame), None, red)),
            FrameState::Failed(e) => Some((format!("CANNOT READ B FRAME {}", b.frame), Some(e.clone()), theme::UNREADABLE)),
            _ => {
                let s = b.shown.as_ref()?;
                refused(&s.image).map(|e| (format!("CANNOT SHOW B FRAME {}", s.frame), Some(e), theme::UNREADABLE))
            }
        });
        if let Some((text, reason, color)) = &bad_a {
            cover(&painter, place.visible(), main_rect.center(), text.clone(), reason.as_deref(), *color);
        }
        if let Some((text, reason, color)) = &b_missing {
            match (b_rect, b_screen) {
                (Some(br), Some(bp)) => cover(&painter, bp.visible(), br.center(), text.clone(), reason.as_deref(), *color),
                _ if bad_a.is_some() => {}
                _ if mode == CompareMode::B => cover(&painter, place.visible(), main_rect.center(), text.clone(), reason.as_deref(), *color),
                _ => {
                    painter.text(egui::pos2(main_rect.center().x, main_rect.min.y + 12.0), Align2::CENTER_TOP, text, FontId::proportional(18.0), *color);
                }
            }
        }
        {
            let (img, px) = (place.image, place.image_px);
            self.disc.draw(&painter.with_clip_rect(place.visible()), |p| img.min + (p.to_vec2() / px) * img.size());
        }
        self.marquee.draw(&tool_view(place), &painter);
        if let (Some(bp), Some(r)) = (b_screen, self.marquee.rect.filter(|_| self.marquee.visible)) {
            // The marquee mirrored on B, with its size in B's pixels.
            let s = tool_view(bp).screen_rect(r);
            painter.rect_stroke(s, 0.0, egui::Stroke::new(3.0, theme::OVERLAY_STROKE_SHADOW), egui::StrokeKind::Middle);
            painter.rect_stroke(s, 0.0, egui::Stroke::new(1.0, theme::ACCENT_GOLD), egui::StrokeKind::Middle);
            let in_b = b_view.and_then(|(_, b_frame, b_place)| crate::compare::marquee_in_b(r, b_place, b_frame));
            let text = match in_b {
                Some([x, y, w, h]) => format!("B  {w:.0} x {h:.0}  +{x:.0} +{y:.0}"),
                None => "B  (outside B)".into(),
            };
            let galley = painter.layout_no_wrap(text, FontId::monospace(13.0), theme::TEXT_STRONG);
            let at = egui::pos2((s.min.x).max(bp.viewer.min.x + 4.0), (s.min.y - galley.size().y - 4.0).max(bp.viewer.min.y + 4.0));
            let pill = egui::Rect::from_min_size(at, galley.size()).expand(3.0);
            painter.rect_filled(pill, 3.0, theme::OVERLAY_BG);
            painter.rect_stroke(pill, 3.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
            painter.galley(at, galley, theme::TEXT_STRONG);
        }
        if self.b.is_some() {
            self.ab.draw(&tool_view(place), &painter);
        }
        side_label(&painter);

        let loading_color = theme::WARN_TEXT;
        let paint_loading = |painter: &egui::Painter, r: egui::Rect, text: String| {
            let g = painter.layout_no_wrap(text, FontId::monospace(13.0), loading_color);
            let at = egui::pos2(r.min.x + 12.0, r.max.y - 12.0 - g.size().y);
            let pill = egui::Rect::from_min_size(at, g.size()).expand2(vec2(6.0, 3.0));
            painter.rect_filled(pill, 3.0, theme::OVERLAY_BG);
            painter.rect_stroke(pill, 3.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
            painter.galley(at, g, loading_color);
        };
        let mut loading = Vec::new();
        if !missing_now && shown.frame != self.current {
            loading.push(format!("Loading {}…", self.current));
        }
        if let Some(b) = b_side.filter(|_| b_missing.is_none())
            && b.shown.as_ref().is_none_or(|s| s.frame != b.frame)
        {
            let note = format!("Loading B {}…", b.frame);
            match b_rect {
                Some(br) => paint_loading(&painter, br, note),
                None => loading.push(note),
            }
        }
        if !loading.is_empty() {
            paint_loading(&painter, main_rect, loading.join("\n"));
        }

        // Pixel probe under the cursor (one pixel or the mean of a square, Shift+P cycles the
        // size), for the bottom bar. Exact: read from the file bytes, not the GPU texture. With B
        // open it reads A and B at the same point (B at its own pixel, through its placement), in
        // every mode.
        let (mut a_vals, mut b_vals) = (None, None);
        let hover = resp.hover_pos().filter(|h| self.show_probe && (place.visible().contains(*h) || b_screen.is_some_and(|bp| bp.visible().contains(*h))));
        if let Some(hover) = hover {
            let vp_place = if b_rect.is_some_and(|r| r.contains(hover)) { b_screen.unwrap_or(place) } else { place };
            let p = vp_place.screen_to_image(hover);
            let gain = 2f32.powf(self.exposure);
            let (x, y) = (p.x.floor(), p.y.floor());
            if x >= 0.0 && y >= 0.0 && (x as u32) < layout.width && (y as u32) < layout.height {
                let lut = self.luts.active();
                let display = self.display_for(&shown.image);
                let look = probe::Look { lut: lut.as_ref().map(|l| l.1.as_ref()), gain, display };
                let pr = probe::probe(&layout, shown.image.data(), x as u32, y as u32, self.probe_size, look);
                // The probed square (A's pixels), once it is big enough on screen to see.
                for vp in std::iter::once(place).chain(b_screen) {
                    let area = tool_view(vp).screen_rect(pr.area);
                    if self.probe_size > 1 && area.width() >= 6.0 {
                        painter.with_clip_rect(vp.visible()).rect_stroke(area, 0.0, egui::Stroke::new(1.0, blue), egui::StrokeKind::Outside);
                    }
                }
                a_vals = Some(pr.values(self.probe_values, layout.channels.is_mono()));
            }
            // B only when the B frame on screen is the one for this A frame (not a stale one kept
            // while B has no frame here or is still loading it).
            let b_current = b_view.filter(|(bs, ..)| self.b.as_ref().is_some_and(|b| b.frame == bs.frame && matches!(b.state, FrameState::Ready(_))));
            if let Some((bs, b_frame, b_place)) = b_current {
                let (uv, inside) = b_place.uv([p.x, p.y]);
                if inside {
                    let (bx, by) = (((uv[0] * b_frame.width as f32) as u32).min(b_frame.width - 1), ((uv[1] * b_frame.height as f32) as u32).min(b_frame.height - 1));
                    let bl = bs.image.info.layout;
                    let display = self.b_display(&bs.image, b_lut.is_some());
                    let look = probe::Look { lut: b_lut.as_ref().map(|l| l.1.as_ref()), gain, display };
                    let pr = probe::probe(&bl, bs.image.data(), bx, by, self.probe_size, look);
                    b_vals = Some(pr.values(self.probe_values, bl.channels.is_mono()));
                }
            }
        }
        // Probe on: always A's values (and B's with B open), dashes where the cursor is not on that
        // picture (0 would read as black), so the bar does not jump. No reading either from a
        // picture that is covered or not the current frame.
        let mut readings = Vec::new();
        if self.show_probe {
            let none = |mono: bool| vec![None; if mono { 1 } else { 3 }];
            let some = |v: Vec<f64>| v.into_iter().map(Some).collect::<Vec<_>>();
            let a_vals = a_vals.filter(|_| bad_a.is_none());
            readings.push((self.b.is_some().then_some("A"), a_vals.map_or_else(|| none(layout.channels.is_mono()), some)));
            if self.b.is_some() {
                let b_mono = b_view.is_some_and(|(bs, ..)| bs.image.info.layout.channels.is_mono());
                readings.push((Some("B"), b_vals.map_or_else(|| none(b_mono), some)));
            }
        }
        // The bottom bar was drawn before the viewer: draw again when what it shows changed.
        if readings != self.probe_now {
            self.probe_now = readings;
            ui.ctx().request_repaint();
        }

        if self.show_hud {
            self.hud(&painter, rect, shown);
        }
        self.still_toast(ui, rect);
    }

    /// A folder being opened, at the right of the bottom bar (right-to-left layout): spinner,
    /// what is happening in `color`, and Cancel. Details and the path on hover.
    fn opening_status(&mut self, ui: &mut Ui, color: Color32) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(o) = &self.opening else { return };
        let p = &o.progress;
        let secs = o.started.elapsed().as_secs_f64();
        let (short, detail) = if !p.is_folder.load(Relaxed) {
            ("waiting for the drive…".to_string(), format!("waiting for the drive  {secs:.1} s"))
        } else {
            let (files, images) = (p.listed.load(Relaxed), p.images.load(Relaxed));
            let what = if o.first_opened { "showing the first image found, still listing the folder" } else { "listing the folder" };
            (format!("scanning… {files} files"), format!("{what}: {files} files, {images} images  {secs:.1} s"))
        };
        let hover = format!("Opening {}\n{detail}", o.path.display());
        // Right-to-left: add Cancel, then label, then spinner so left-to-right reads [spinner] text [Cancel].
        let cancel = ui.add(egui::Button::new("Cancel").small()).on_hover_text("Stop opening this folder").clicked();
        ui.label(RichText::new(short).color(color)).on_hover_text(hover);
        ui.add(egui::Spinner::new().color(color));
        if cancel {
            self.cancel_opening();
        }
    }

    /// Files dropped on the viewer still being looked through for something to open (right to
    /// left, like `opening_status`). Returns whether it showed.
    fn drop_status(&mut self, ui: &mut Ui) -> bool {
        let Some(d) = self.playlist.dropped.as_ref().filter(|d| d.opens()) else { return false };
        let color = crate::theme::ACCENT_TEXT;
        let text = format!("looking through {} …", d.label);
        let cancel = ui.add(egui::Button::new("Cancel").small()).on_hover_text("Stop looking through the folders").clicked();
        ui.label(RichText::new(text).color(color)).on_hover_text("Every movie, sequence and disc found goes on the playlist; the first one opens");
        ui.add(egui::Spinner::new().color(color));
        if cancel {
            self.playlist.stop_scans();
            self.playlist.cancel_drop_open();
        }
        true
    }

    fn hud(&self, painter: &egui::Painter, rect: egui::Rect, shown: &Shown) {
        let l = &shown.image.info.layout;
        let stats = self.loader.stats();
        let (avg, max) = {
            let n = self.perf.ui_times.len().max(1) as f64;
            let sum: f64 = self.perf.ui_times.iter().map(|t| t.1.as_secs_f64()).sum();
            let max = self.perf.ui_times.iter().map(|t| t.1).max().unwrap_or_default();
            (sum / n * 1000.0, max.as_secs_f64() * 1000.0)
        };
        let mut lines = vec![
            format!(
                "{} x {}  {}  {}{}",
                l.width,
                l.height,
                l.describe(),
                if l.big_endian { "BE" } else { "LE" },
                if shown.image.info.pixel_aspect != 1.0 { format!("  PAR {:.3}", shown.image.info.pixel_aspect) } else { String::new() }
            ),
            format!("UI {avg:.2} ms avg / {max:.2} ms max (2 s)"),
            format!(
                "I/O {:.0} MB/s  {:.1} fr/s  last {:.0} ms  in flight {}  cancelled {}",
                stats.mb_per_sec,
                stats.frames_per_sec,
                stats.last_read.as_secs_f64() * 1000.0,
                stats.in_flight,
                stats.cancelled
            ),
            format!(
                "storage {}  (cache holds {} fr ahead)",
                stats.read_fps.map_or("not measured yet".into(), |r| format!("{r:.1} fr/s while reading")),
                stats.ahead_capacity
            ),
            format!(
                "cache {} fr  {:.1} / {:.1} GB",
                stats.frames,
                stats.bytes as f64 / 1e9,
                stats.budget as f64 / 1e9
            ),
        ];
        if let Some(d) = &self.disk {
            let s = d.stats();
            lines.push(format!(
                "SSD {:.1} / {:.0} GB{}  hits {}  misses {}  writes {}{}",
                s.bytes as f64 / 1e9,
                s.max_bytes as f64 / 1e9,
                if s.ready { "" } else { " (listing…)" },
                s.hits,
                s.misses,
                s.writes,
                if s.dropped + s.errors > 0 { format!("  skipped {}  errors {}", s.dropped, s.errors) } else { String::new() }
            ));
        }
        if let Some((open, process)) = self.perf.first_frame {
            lines.push(format!(
                "first frame {:.0} ms after open ({:.0} ms after launch)",
                open.as_secs_f64() * 1000.0,
                process.as_secs_f64() * 1000.0
            ));
        }
        if let Some(t) = self.sound.track() {
            let fps = self.fps();
            let state = match self.sound.frame_now(fps) {
                // Picture minus sound: positive when the picture is ahead.
                Some(heard) => format!("frame heard {:.2}, picture {:+.1} ms", heard, (self.current as f64 + 0.5 - heard) / fps * 1000.0),
                None if self.sound.started() => "starting".into(),
                None => "stopped".into(),
            };
            lines.push(format!("sound {}  {state}{}", t.label, if self.sound.paused() { " (paused)" } else { "" }));
        }
        if let Some(d) = self.session.as_ref().and_then(|s| s.decoder_status()) {
            lines.push(format!("decode {d}"));
        }
        if let Some(b) = &self.b {
            let m = b.compare.mapping();
            let what = b.shown.as_ref().map_or("loading".to_string(), |s| {
                let l = &s.image.info.layout;
                format!("{} x {}  {}", l.width, l.height, l.describe())
            });
            lines.push(format!(
                "B {}  {what}  frame {}  {}{}",
                b.compare.session.display_name(),
                b.frame,
                m.by.label(),
                if m.offset != 0 { format!("  offset {:+}", m.offset) } else { String::new() }
            ));
            let s = b.compare.loader().stats();
            lines.push(format!(
                "B I/O {:.0} MB/s  {:.1} fr/s  last {:.0} ms  in flight {}  cancelled {}  cache {} fr  {:.1} / {:.1} GB",
                s.mb_per_sec,
                s.frames_per_sec,
                s.last_read.as_secs_f64() * 1000.0,
                s.in_flight,
                s.cancelled,
                s.frames,
                s.bytes as f64 / 1e9,
                s.budget as f64 / 1e9
            ));
            if let Some(d) = b.compare.session.decoder_status() {
                lines.push(format!("B decode {d}"));
            }
            if let Some(note) = crate::compare::rate_note(shown.image.info.frame_rate, b.shown.as_ref().and_then(|s| s.image.info.frame_rate)) {
                lines.push(format!("B {note}"));
            }
        }
        lines.push(self.perf.gpu.clone());
        let text_color = theme::TEXT_STRONG;
        let galley = painter.layout_no_wrap(lines.join("\n"), FontId::monospace(12.5), text_color);
        let at = rect.left_top() + vec2(14.0, 12.0);
        let pill = egui::Rect::from_min_size(at, galley.size()).expand2(vec2(8.0, 6.0));
        painter.rect_filled(pill, 4.0, theme::OVERLAY_BG);
        painter.rect_stroke(pill, 4.0, egui::Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
        painter.galley(at, galley, text_color);
    }
}

impl eframe::App for LanternApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let t0 = Instant::now();
        let ctx = ui.ctx().clone();
        if self.perf.ui_times.is_empty() && self.next_id == 1 {
            crate::trace(self.perf.process_start, "first ui pass");
        }

        while let Ok(r) = self.handed_rx.try_recv() {
            match r {
                Ok(Handed::Session(s)) => {
                    self.cancel_opening();
                    self.playlist.cancel_drop_open();
                    self.disc.close();
                    let path = s.path.clone();
                    self.show_session(*s);
                    self.note_opened(&path);
                }
                Ok(Handed::Resolve(p)) => self.open_any(p, &ctx),
                Err(e) => self.warnings.push(e),
            }
        }
        self.poll_opening(&ctx);
        while let Ok(r) = self.open_b_rx.try_recv() {
            match r {
                Ok(p) => self.open_b(p, &ctx),
                Err(e) => self.warnings.push(e),
            }
        }
        self.playlist.poll();
        // Files dragged over the playlist panel: it shows where they will go. The window gets
        // no pointer moves meanwhile, so the cursor is asked of the system.
        let dragging_in = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let over_playlist = |ctx: &egui::Context, rect: Option<egui::Rect>| rect.is_some_and(|r| crate::playlist::os_cursor(ctx).is_some_and(|p| r.contains(p)));
        self.playlist.drop_hover = dragging_in && over_playlist(&ctx, self.playlist_rect);
        if dragging_in && self.playlist_rect.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| { let p = f.path(); (!p.as_os_str().is_empty()).then(|| p.to_path_buf()) }).collect());
        if !dropped.is_empty() && over_playlist(&ctx, self.playlist_rect) {
            self.playlist.drop_hover = false;
            self.playlist.add_paths(dropped);
        } else if let Some(p) = dropped.first().cloned() {
            let one_file = dropped.len() == 1 && lantern_media::is_image_path(&p);
            if ctx.input(|i| i.modifiers.ctrl) {
                // Dropped with Ctrl held: compare with it (B); it goes on the playlist too.
                self.playlist.add_paths(dropped);
                self.open_b_any(p, &ctx);
            } else if one_file && lantern_media::audio::is_audio_path(&p) && self.session.as_ref().is_some_and(|s| !s.is_sound()) {
                // A sound file dropped on pictures goes with them; opened (Ctrl+O, Explorer) it
                // opens on its own.
                self.attach_audio(p);
            } else if one_file {
                self.open_any(p, &ctx);
            } else if lantern_media::is_image_path(&p) {
                // Several files: the first opens at once, all go on the playlist (shown).
                self.open_any(p, &ctx);
                self.playlist.add_dropped(dropped, false);
            } else {
                // Folders: looked through on their own thread; the first find opens, and the
                // playlist shows when there is more than one.
                self.cancel_opening();
                self.playlist.add_dropped(dropped, true);
            }
        }
        if let Some(it) = self.playlist.take_open() {
            self.open_item(it, &ctx);
        }
        if let Some(w) = self.playlist.take_warning() {
            self.warnings.push(w);
        }

        if let Some(w) = self.sound.poll(self.session.as_ref(), &ctx) {
            self.warnings.push(w);
        }
        // B's own sound (a movie copy's) can be chosen in the audio menu, lined up with B.
        let b_audio = self.b.as_ref().and_then(|b| {
            let info = b.compare.session.scan_info();
            let lined_up = b.compare.mapping().by != SyncBy::Still;
            (info.done && !info.audio.is_empty() && lined_up).then(|| crate::sound::BAudio {
                tracks: info.audio.as_ref().clone(),
                shift: b.compare.b_frame(self.current) - self.current,
                fps: self.fps_b(),
            })
        });
        self.sound.set_b(b_audio);
        let lut_msgs = self.luts.poll();
        self.warnings.extend(lut_msgs);
        let still_msgs = self.stills.poll(&ctx);
        self.warnings.extend(still_msgs);
        self.warnings.extend(crate::state::take_failures());
        self.handle_keys(ui);
        self.refresh_gaps();
        self.follow_live_edge(&ctx);
        let before = self.current;
        self.tick_playback(&ctx);
        if self.disc.is_open() {
            let missing = match self.loader.get(self.current) {
                FrameState::Missing => Some(true),
                FrameState::Ready(_) | FrameState::Failed(_) => Some(false),
                _ => None,
            };
            let fx = self.disc.tick(&ctx, self.current, before, self.play.playing, self.play.direction * (1 << self.play.shuttle), missing);
            self.disc_effects(fx);
        }
        self.track_gap_note();
        let state = self.sync_frame();
        self.sync_playlist();
        let menv = self.marker_env();
        self.markers.add_key = self.keys.chords(Action::AddMarker).first().map(|c| c.to_string()).unwrap_or_default();
        self.markers.watch(self.session.as_ref(), &ctx);
        self.markers.tick(&menv, &ctx);
        self.check.tick(self.session.as_ref(), self.play.playing, &ctx);
        self.apply_budgets();
        // Marquee statistics run in the background for the frame on screen.
        if let (Some(r), Some(s)) = (self.marquee.rect, &self.shown) {
            self.stats.request((s.id, r), &s.image, &ctx);
        }

        let name = |s: &lantern_media::Session| if self.full_path_in_title { s.full_name() } else { s.display_name() };
        let title = match (&self.session, &self.b) {
            (Some(s), Some(b)) => format!("Lantern — {}  vs  {}", name(s), name(&b.compare.session)),
            (Some(s), None) => format!("Lantern — {}", name(s)),
            _ => "Lantern".into(),
        };
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }

        // One panel at a time over the picture, away while playing; it comes back while files are
        // dragged in, for the playlist to take them.
        let open = Panel::OVER.map(|p| self.is_open(p));
        for (p, open) in Panel::OVER.into_iter().zip(self.dock.settle(open, self.play.playing)) {
            if self.is_open(p) != open {
                self.set_open(p, open);
            }
        }
        let over = if dragging_in && self.playlist.show { Some(Panel::Playlist) } else { self.dock.over(self.play.playing) };
        if !self.dock.hidden {
            egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
            if self.b.is_some() {
                egui::Panel::top("compare-bar").show(ui, |ui| self.compare_bar(ui));
            }
            egui::Panel::bottom("bottom").show(ui, |ui| self.bottom_bar(ui));
            let frame = egui::Frame::NONE.fill(theme::PANEL_BG).inner_margin(egui::Margin::symmetric(3, 6));
            egui::Panel::right("rail").frame(frame).resizable(false).exact_size(crate::dock::RAIL).show(ui, |ui| self.rail(ui));
            self.docked(ui);
        }
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            let area = ui.max_rect();
            self.viewer(ui, &state);
            self.over_picture(ui, area, over);
        });
        if self.dock.hidden {
            self.hidden_warnings(&ctx);
        }
        self.scopes_window(&ctx);
        self.keys_window(&ctx);
        if let Some(a) = self.palette.show(&ctx, &self.keys) {
            self.run(a, &ctx);
            ctx.request_repaint();
        }
        if let Some(s) = self.settings_win.update(&ctx) {
            self.apply_live(&s);
        }
        // Last: it takes the requests everything above made this frame.
        self.browser.show(&ctx);
        if let Some(m) = self.browser.take_memory() {
            self.luts.remember_browser(m);
        }
        self.updates.popup(&ctx, self.open_button_bottom);
        let (update_err, close_for_update) = self.updates.show(&ctx);
        self.warnings.extend(update_err);
        if close_for_update {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Keep the HUD's UI timing live while loading.
        let busy = self.loader.stats().in_flight > 0
            || self.session.as_ref().is_some_and(|s| !s.scan_info().done)
            || self.b.as_ref().is_some_and(|b| b.compare.loader().stats().in_flight > 0 || !b.compare.session.scan_info().done);
        if busy && self.show_hud {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.remember_layout(&ctx);

        let now = Instant::now();
        self.perf.ui_times.push_back((now, now - t0));
        while self.perf.ui_times.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(2)) {
            self.perf.ui_times.pop_front();
        }
    }

    /// A layout change made in the last second is written now (a background write might not
    /// finish before the process ends).
    fn on_exit(&mut self) {
        while let Some(why) = self.markers.flush_all() {
            if !crate::ask_retry(&format!("The markers could not be saved:\n\n{why}\n\nTry again? Cancel closes Lantern without them.")) {
                break;
            }
        }
        if self.session.is_some() {
            self.playlist.leave_a(self.current);
        }
        self.playlist.flush();
        let now = self.layout();
        if now != self.layout_saved {
            self.luts.remember_layout(now, true);
        }
    }
}

/// A small camera (body, lens, viewfinder bump) centred on `c`, for the still button.
/// An on / off button that looks like one either way: framed when off, highlighted when on
/// (`selectable_label` is frameless when off, so it reads as text).
/// The compare bar's mode icons.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CompareIcon {
    A,
    B,
    Wipe,
    Blend,
    Difference,
    SideBySide,
    Stacked,
}

/// A small frame with what each mode shows: the letters in A's and B's colours, a split, an
/// overlap, a difference, two frames.
fn paint_compare_icon(p: &egui::Painter, r: egui::Rect, color: Color32, icon: CompareIcon) {
    use egui::{Rect, Stroke, StrokeKind, pos2};
    let (a, b) = (theme::COMPARE_A, theme::COMPARE_B);
    let font = FontId::proportional(10.5);
    let frame = Rect::from_center_size(r.center(), vec2(18.0, 12.0));
    let stroke = Stroke::new(1.1, color);
    let letter = |at: egui::Pos2, t: &str, c: Color32| {
        p.text(at, Align2::CENTER_CENTER, t, font.clone(), c);
    };
    match icon {
        CompareIcon::A | CompareIcon::B => {
            p.rect_stroke(frame, 1.5, stroke, StrokeKind::Inside);
            let (t, c) = if icon == CompareIcon::A { ("A", a) } else { ("B", b) };
            letter(frame.center(), t, c);
        }
        CompareIcon::Wipe => {
            let l = Rect::from_min_max(frame.min, pos2(frame.center().x, frame.max.y));
            p.rect_filled(l, 1.5, a.gamma_multiply(0.35));
            p.rect_filled(Rect::from_min_max(pos2(frame.center().x, frame.min.y), frame.max), 1.5, b.gamma_multiply(0.35));
            p.rect_stroke(frame, 1.5, stroke, StrokeKind::Inside);
            p.line_segment([pos2(frame.center().x + 3.0, frame.min.y), pos2(frame.center().x - 3.0, frame.max.y)], Stroke::new(1.4, color));
        }
        CompareIcon::Blend => {
            let r1 = Rect::from_min_size(frame.min, vec2(12.0, 9.0));
            let r2 = Rect::from_min_size(frame.min + vec2(6.0, 3.0), vec2(12.0, 9.0));
            p.rect_filled(r1.intersect(r2), 0.0, color.gamma_multiply(0.45));
            p.rect_stroke(r1, 1.0, Stroke::new(1.1, a), StrokeKind::Inside);
            p.rect_stroke(r2, 1.0, Stroke::new(1.1, b), StrokeKind::Inside);
        }
        CompareIcon::Difference => {
            p.rect_stroke(frame, 1.5, stroke, StrokeKind::Inside);
            // Speckles: what differs.
            for (dx, dy) in [(-5.0, -2.0), (-1.0, 2.5), (3.0, -1.5), (6.0, 2.0), (-6.0, 3.0), (1.0, -3.0)] {
                p.rect_filled(Rect::from_center_size(frame.center() + vec2(dx, dy), vec2(2.0, 2.0)), 0.0, b);
            }
        }
        CompareIcon::SideBySide | CompareIcon::Stacked => {
            let (r1, r2) = if icon == CompareIcon::SideBySide {
                (Rect::from_min_size(pos2(r.center().x - 10.0, r.center().y - 5.0), vec2(9.0, 10.0)), Rect::from_min_size(pos2(r.center().x + 1.0, r.center().y - 5.0), vec2(9.0, 10.0)))
            } else {
                (Rect::from_min_size(pos2(r.center().x - 6.0, r.center().y - 8.0), vec2(12.0, 7.5)), Rect::from_min_size(pos2(r.center().x - 6.0, r.center().y + 0.5), vec2(12.0, 7.5)))
            };
            p.rect_stroke(r1, 1.0, Stroke::new(1.1, a), StrokeKind::Inside);
            p.rect_stroke(r2, 1.0, Stroke::new(1.1, b), StrokeKind::Inside);
            let small = FontId::proportional(8.0);
            p.text(r1.center(), Align2::CENTER_CENTER, "A", small.clone(), a);
            p.text(r2.center(), Align2::CENTER_CENTER, "B", small, b);
        }
    }
}

fn toggle_button(ui: &mut Ui, on: bool, text: &str) -> egui::Response {
    ui.add(egui::Button::new(text).selected(on))
}

/// Size of the top bar's icon buttons.
const ICON_BUTTON: egui::Vec2 = egui::vec2(26.0, 18.0);

/// A top bar button showing a painted icon (`paint` gets the button's rect and the text colour).
fn icon_button(ui: &mut Ui, selected: bool, enabled: bool, paint: impl FnOnce(&egui::Painter, egui::Rect, Color32)) -> egui::Response {
    let button = ui.add_enabled(enabled, egui::Button::selectable(selected, "").min_size(ICON_BUTTON));
    let color = if !enabled {
        ui.visuals().widgets.noninteractive.fg_stroke.color.gamma_multiply(0.5)
    } else if selected {
        ui.visuals().selection.stroke.color
    } else {
        ui.style().interact(&button).fg_stroke.color
    };
    paint(ui.painter(), button.rect, color);
    button
}

/// A dashed rectangle: the marquee.
fn marquee_icon(painter: &egui::Painter, r: egui::Rect, color: Color32) {
    let b = egui::Rect::from_center_size(r.center(), egui::vec2(15.0, 10.0));
    let pts = [b.left_top(), b.right_top(), b.right_bottom(), b.left_bottom(), b.left_top()];
    painter.extend(egui::Shape::dashed_line(&pts, egui::Stroke::new(1.4, color), 3.0, 2.0));
}

/// Two crossed corner brackets: crop.
fn crop_icon(painter: &egui::Painter, r: egui::Rect, color: Color32) {
    let stroke = egui::Stroke::new(1.5, color);
    let c = r.center();
    let (h, i) = (7.0, 4.0);
    painter.line(vec![egui::pos2(c.x - i, c.y - h), egui::pos2(c.x - i, c.y + i), egui::pos2(c.x + h, c.y + i)], stroke);
    painter.line(vec![egui::pos2(c.x - h, c.y - i), egui::pos2(c.x + i, c.y - i), egui::pos2(c.x + i, c.y + h)], stroke);
}

/// An eye, struck through when `open` is false: the overlay shown or hidden.
fn eye_icon(painter: &egui::Painter, r: egui::Rect, color: Color32, open: bool) {
    let stroke = egui::Stroke::new(1.4, color);
    let c = r.center();
    let (w, h) = (8.0, 4.6);
    let lid = |sign: f32| {
        (0..=12)
            .map(|i| {
                let t = i as f32 / 12.0 * std::f32::consts::PI;
                egui::pos2(c.x - w * t.cos(), c.y + sign * h * t.sin())
            })
            .collect::<Vec<_>>()
    };
    painter.line(lid(-1.0), stroke);
    painter.line(lid(1.0), stroke);
    painter.circle_filled(c, 2.0, color);
    if !open {
        painter.line_segment([egui::pos2(c.x - 6.5, c.y + 6.0), egui::pos2(c.x + 6.5, c.y - 6.0)], egui::Stroke::new(1.6, color));
    }
}

/// An arrow going round anticlockwise: reset.
fn reset_icon(painter: &egui::Painter, r: egui::Rect, color: Color32) {
    use std::f32::consts::PI;
    let stroke = egui::Stroke::new(1.5, color);
    let c = r.center();
    let rad = 5.5;
    // Angles anticlockwise from the right, y up.
    let at = |a: f32| c + egui::vec2(a.cos(), -a.sin()) * rad;
    let (from, to) = (0.3 * PI, 1.9 * PI);
    painter.line((0..=20).map(|i| at(from + (to - from) * i as f32 / 20.0)).collect(), stroke);
    // Arrowhead at the open end, pointing on along the circle (clockwise there, back to the start).
    let tip = at(to);
    let dir = egui::vec2(-to.sin(), -to.cos()); // d/da of at(a), screen space
    let back = -dir * 3.5;
    let side = egui::vec2(-dir.y, dir.x) * 3.0;
    painter.add(egui::Shape::convex_polygon(vec![tip + dir * 2.0, tip + back + side, tip + back - side], color, egui::Stroke::NONE));
}

/// A push pin: upright and filled when `pinned`, tilted and hollow when not.
fn pin_icon(painter: &egui::Painter, c: egui::Pos2, color: Color32, pinned: bool) {
    let stroke = egui::Stroke::new(1.4, color);
    // Drawn upright around `c`, then turned 45° when not pinned.
    let (sin, cos) = if pinned { (0.0, 1.0) } else { (std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2) };
    let at = |x: f32, y: f32| c + egui::vec2(x * cos - y * sin, x * sin + y * cos);
    // Cap, body, collar, needle.
    let cap = [at(-3.5, -7.0), at(3.5, -7.0)];
    let body = vec![at(-2.0, -7.0), at(-2.0, -2.0), at(-5.0, 1.0), at(5.0, 1.0), at(2.0, -2.0), at(2.0, -7.0)];
    if pinned {
        painter.add(egui::Shape::convex_polygon(body.clone(), color, egui::Stroke::NONE));
    }
    painter.add(egui::Shape::closed_line(body, stroke));
    painter.line_segment(cap, stroke);
    painter.line_segment([at(0.0, 1.0), at(0.0, 7.5)], stroke);
}

fn camera_icon(painter: &egui::Painter, c: egui::Pos2, color: Color32) {
    let stroke = egui::Stroke::new(1.4, color);
    let body = egui::Rect::from_center_size(c + egui::vec2(0.0, 1.0), egui::vec2(15.0, 10.0));
    painter.rect_stroke(body, 2.0, stroke, egui::StrokeKind::Middle);
    let bump = egui::Rect::from_min_max(egui::pos2(c.x - 3.5, body.min.y - 2.5), egui::pos2(c.x + 2.5, body.min.y));
    painter.rect_filled(bump, 1.0, color);
    painter.circle_stroke(body.center(), 2.8, stroke);
}

/// Marquee statistics in the Marquee menu: per channel mean, min, max, standard deviation (codes)
/// and the mean as 0-1. Dimmed while newer numbers are being computed.
/// Half and float images show values instead of codes, with no 0-1 column.
type StatsView = (Vec<probe::ChannelStats>, bool, Duration, lantern_core::PixelLayout);

/// Metadata rows (key, value) that never get wider than the panel: keys in a column of up to
/// 40% of it, each value on one line, cut with "…" when it does not fit (tags can hold whole XML
/// documents). Hovering shows more of a long value; a click copies all of it.
/// "FR" / "TC" before the bottom bar's frame number and timecode, bright when the timeline's ruler
/// shows it; true when clicked (the ruler changes to the other).
fn position_prefix(ui: &mut Ui, text: &str, active: bool) -> bool {
    let color = if active { ui.visuals().strong_text_color() } else { ui.visuals().weak_text_color() };
    let label = egui::Label::new(RichText::new(text).monospace().size(15.0).color(color)).selectable(false).sense(Sense::click());
    ui.add(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(
            "Click: the timeline shows frame numbers or timecode.\n\
             On the timeline: wheel zooms, Shift+wheel or middle drag moves along, double click shows everything.",
        )
        .clicked()
}

/// A frame number or timecode in the bottom bar that reads like a label and can be typed or
/// pasted into: clicking selects it all, Enter returns the text typed, Escape or a click
/// elsewhere puts the current value back. While not focused it follows `value`.
/// `take_focus`: the keyboard goes there now (as a click does).
#[allow(clippy::too_many_arguments)]
fn position_field(ui: &mut Ui, salt: &str, buf: &mut String, value: &str, color: Color32, enabled: bool, take_focus: bool, hover: &str) -> Option<String> {
    let id = ui.make_persistent_id(salt);
    let focused = ui.memory(|m| m.has_focus(id));
    if !focused && buf != value {
        buf.clear();
        buf.push_str(value);
    }
    let font = egui::FontId::monospace(15.0);
    let chars = buf.chars().count().max(value.chars().count()).max(4);
    let width = ui.fonts_mut(|f| f.glyph_width(&font, '0')) * chars as f32 + 2.0;
    let edit = egui::TextEdit::singleline(buf)
        .id(id)
        .font(font)
        .text_color(color)
        .desired_width(width)
        .align(egui::Align2::LEFT_CENTER)
        .margin(egui::vec2(2.0, 0.0))
        .interactive(enabled);
    // Framed only while typed in; otherwise it reads like the label it replaces.
    let edit = if focused { edit } else { edit.frame(egui::Frame::NONE) };
    let r = ui.add(edit);
    if take_focus {
        r.request_focus();
    }
    if !focused && enabled && r.hovered() {
        // Subtle frame on hover hints that the frame number or timecode can be clicked to type/paste.
        ui.painter().rect_stroke(r.rect.expand2(vec2(2.0, 1.0)), 3.0, egui::Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Outside);
        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
    }
    let r = if focused { r } else { r.on_hover_text(hover) };
    if r.gained_focus() {
        // Typing replaces the value.
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
            let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(buf.chars().count()));
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), id);
        }
    }
    (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))).then(|| buf.clone())
}

fn meta_rows(ui: &mut Ui, rows: &[(&str, &str)], copy: &mut Option<(String, String)>) {
    /// Characters of a value shown in the row and in its tooltip (all of it is copied).
    const ROW_CHARS: usize = 400;
    const HOVER_CHARS: usize = 1500;
    let cut = |v: &str, n: usize| match v.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &v[..i]),
        None => v.to_string(),
    };
    let width = ui.available_width();
    let key_w = (width * 0.4).min(170.0);
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace).max(ui.text_style_height(&egui::TextStyle::Body)) + 2.0;
    for (i, (key, v)) in rows.iter().enumerate() {
        let (row, _) = ui.allocate_exact_size(egui::vec2(width, row_h), Sense::hover());
        if i % 2 == 1 {
            ui.painter().rect_filled(row, 0.0, ui.visuals().faint_bg_color);
        }
        let key_rect = egui::Rect::from_min_size(row.min, egui::vec2(key_w - 8.0, row_h));
        let value_rect = egui::Rect::from_min_max(egui::pos2(row.min.x + key_w, row.min.y), row.max);
        // Left-aligned in its column (`put()` centres short text).
        ui.scope_builder(egui::UiBuilder::new().max_rect(key_rect).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
            ui.add(egui::Label::new(RichText::new(*key).weak()).truncate());
        });
        let first_line = v.lines().next().unwrap_or("");
        let shown = cut(first_line, ROW_CHARS);
        let long = shown.len() < v.len();
        let label = egui::Label::new(RichText::new(if long && !shown.ends_with('…') { format!("{shown}…") } else { shown }).monospace())
            .truncate()
            .show_tooltip_when_elided(false)
            .sense(Sense::click());
        // Laid out left-aligned in its column (put() would centre a short value).
        let r = ui.scope_builder(egui::UiBuilder::new().max_rect(value_rect).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| ui.add(label)).inner;
        let chars = v.chars().count();
        let hover = if chars > 60 { format!("{}\n\nClick to copy all {chars} characters", cut(v, HOVER_CHARS)) } else { "Click to copy".into() };
        if r.on_hover_ui(|ui| {
            ui.set_max_width(520.0);
            ui.label(RichText::new(hover).monospace());
        })
        .clicked()
        {
            *copy = Some((key.to_string(), v.to_string()));
        }
    }
}

/// Difference statistics: mean and largest |A − B| per channel (0..1 and in 10-bit codes), and
/// the share of pixels above the threshold. Dimmed while newer numbers are being computed.
fn diff_grid(ui: &mut Ui, stats: Option<(crate::diff::DiffStats, bool, Duration)>, threshold: f32, area: &str) {
    let Some((s, fresh, took)) = stats else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new("computing the difference…").weak());
        });
        return;
    };
    let cell = |t: String| {
        let t = RichText::new(t).monospace();
        if fresh { t } else { t.weak() }
    };
    egui::Grid::new("diff-stats").num_columns(5).spacing([12.0, 2.0]).striped(true).show(ui, |ui| {
        for h in ["|A − B|", "mean", "max", "mean ×1023", "max ×1023"] {
            ui.label(RichText::new(h).weak());
        }
        ui.end_row();
        for (c, name) in ["R", "G", "B"].iter().enumerate() {
            ui.label(cell(name.to_string()));
            ui.label(cell(format!("{:.5}", s.mean[c])));
            ui.label(cell(format!("{:.4}", s.max[c])));
            ui.label(cell(format!("{:.2}", s.mean[c] * 1023.0)));
            ui.label(cell(format!("{:.0}", s.max[c] * 1023.0)));
            ui.end_row();
        }
    });
    ui.label(cell(format!("{:.3}% of {} pixels above {threshold:.4} ({})", s.above_share() * 100.0, s.count, s.above)));
    let note = if fresh { format!("{area}, {:.0} ms", took.as_secs_f64() * 1000.0) } else { "updating…".into() };
    ui.label(RichText::new(note).weak().small());
}

fn stats_grid(ui: &mut Ui, stats: Option<&StatsView>) {
    let Some((rows, fresh, took, layout)) = stats else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new("computing statistics…").weak());
        });
        return;
    };
    let cell = |s: String| {
        let t = RichText::new(s).monospace();
        if *fresh { t } else { t.weak() }
    };
    let float = layout.is_float();
    let max_code = layout.max_code() as f64;
    let heads: &[&str] = if float { &["", "mean", "min", "max", "σ"] } else { &["", "mean", "min", "max", "σ", "mean 0-1"] };
    egui::Grid::new("marquee-stats").num_columns(heads.len()).spacing([12.0, 2.0]).striped(true).show(ui, |ui| {
        for h in heads {
            ui.label(RichText::new(*h).weak());
        }
        ui.end_row();
        for (n, s) in layout.component_names().iter().zip(rows) {
            ui.label(cell(n.to_string()));
            if float {
                for v in [s.mean, s.min, s.max, s.std] {
                    ui.label(cell(format!("{v:.4}")));
                }
            } else {
                ui.label(cell(format!("{:.1}", s.mean)));
                ui.label(cell(format!("{:.0}", s.min)));
                ui.label(cell(format!("{:.0}", s.max)));
                ui.label(cell(format!("{:.1}", s.std)));
                ui.label(cell(format!("{:.4}", s.mean / max_code)));
            }
            ui.end_row();
        }
    });
    let note = if *fresh { format!("over the marquee, {:.0} ms", took.as_secs_f64() * 1000.0) } else { "updating…".into() };
    ui.label(RichText::new(note).weak().small());
}

/// Play / pause as a drawn symbol (the font has no glyph for them).
/// "2nd", "13th", "21st".
fn ordinal(k: i64) -> String {
    let suffix = match (k % 10, k % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{k}{suffix}")
}

/// A frame rate as people write it: "24", "23.976", "29.97".
fn rate_text(fps: f64) -> String {
    let t = format!("{fps:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn play_button(ui: &mut Ui, playing: bool) -> egui::Response {
    let h = ui.spacing().interact_size.y;
    let resp = ui.add(egui::Button::new("").min_size(egui::vec2(h * 1.4, h)));
    let color = ui.style().interact(&resp).fg_stroke.color;
    let c = resp.rect.center();
    let r = h * 0.28;
    let painter = ui.painter();
    if playing {
        let (w, gap) = (r * 0.55, r * 0.45);
        for x in [c.x - gap / 2.0 - w, c.x + gap / 2.0] {
            painter.rect_filled(egui::Rect::from_min_size(egui::pos2(x, c.y - r), egui::vec2(w, 2.0 * r)), 1.0, color);
        }
    } else {
        let pts = vec![egui::pos2(c.x - r * 0.8, c.y - r), egui::pos2(c.x + r, c.y), egui::pos2(c.x - r * 0.8, c.y + r)];
        painter.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
    }
    resp
}

/// How compact the top bar is: it measures itself every frame and steps to a more compact
/// layout when its left and right groups would overlap, back when the wider one fits again.
/// 0: everything spelled out. 1: shorter labels. 2: the panel toggles in a "Panels" menu.
/// 3: the channel buttons in one menu, no zoom percentage. Narrower than level 3 fits, the
/// window doesn't go: its minimum width follows what level 3 needs.
#[derive(Default)]
struct BarFit {
    level: usize,
    /// The width each level needed when last drawn (0: not drawn yet).
    need: [f32; BarFit::LEVELS],
    /// The window's minimum width as last set (0: not set; main.rs's applies).
    min_width: f32,
}

impl BarFit {
    const LEVELS: usize = 3;

    /// After drawing at the current level: `need` is the width it took, `avail` the bar's width.
    /// True when the level changed (the frame is then redrawn before it is shown).
    fn update(&mut self, need: f32, avail: f32) -> bool {
        self.need[self.level] = need;
        // Measure the most compact level once, right at the start: what it needs is the
        // window's minimum width, wanted before the window is first made narrow.
        let last = Self::LEVELS - 1;
        if self.need[last] == 0.0 {
            self.level = last;
            return true;
        }
        if need > avail && self.level < last {
            self.level += 1;
            return true;
        }
        if self.level > 0 {
            // A little slack, so a label a few pixels wider doesn't flip it back and forth.
            // Not measured yet: try it.
            let wider = self.need[self.level - 1];
            if wider == 0.0 || wider + 8.0 <= avail {
                self.level -= 1;
                return true;
            }
        }
        false
    }
}

/// Shorten a long label to at most `max_chars` characters, ending in "…" when cut.
fn truncate_name(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}
