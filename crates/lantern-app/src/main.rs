//! Lantern: image sequence player and QC tool.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod art;
mod check;
mod disc;
mod dock;
mod compare;
mod filetypes;
mod goto;
mod http;
mod markers;
mod scopes;
mod diff;
mod install;
mod instance;
mod keymap;
mod layout;
mod luts;
mod marquee;
mod meta;
mod probe;
mod sound;
mod settings;
mod settings_edit;
mod open_browser;
mod palette;
mod playlist;
mod playlist_panel;
mod settings_window;
mod state;
mod still;
mod sysmem;
mod theme;
mod ruler;
mod timeline;
mod tool;
mod update;
mod viewer;
mod wave;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use lantern_media::{DiskCache, Loader, LoaderConfig, Session};

/// Threads one frame's CPU decode (compressed TIFF, EXR) may use while the window starts, and
/// after (see `lantern_io::set_decode_threads`).
const STARTUP_DECODE_THREADS: usize = 4;
const PLAYBACK_DECODE_THREADS: usize = 16;
/// The window's minimum height (its minimum width follows the top bar: see `app::BarFit`).
const MIN_HEIGHT: f32 = 320.0;

/// A message on stderr when LANTERN_TRACE is set.
pub fn trace_msg(what: &str) {
    if std::env::var_os("LANTERN_TRACE").is_some() {
        eprintln!("[lantern] {what}");
    }
}

/// Startup timing, printed when LANTERN_TRACE is set.
pub fn trace(start: Instant, what: &str) {
    if std::env::var_os("LANTERN_TRACE").is_some() {
        eprintln!("[lantern {:>7.1} ms] {what}", start.elapsed().as_secs_f64() * 1000.0);
    }
}

/// Warnings and errors of the libraries on stderr (with LANTERN_TRACE).
struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("[{} {}] {}", r.level(), r.target(), r.args());
        }
    }
    fn flush(&self) {}
}

/// GPU setup tuned for start-up time.
///
/// egui-wgpu enumerates all adapters anyway (about 250 ms with DX12 on a machine with a discrete and
/// an integrated GPU). The default path then calls `request_adapter`, which enumerates again. Picking
/// from the list we already have saves that second pass.
fn wgpu_options() -> egui_wgpu::WgpuConfiguration {
    use egui_wgpu::wgpu;
    let mut create = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    create.instance_descriptor.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12);
    create.native_adapter_selector = Some(Arc::new(|adapters, surface| {
        let rank = |a: &wgpu::Adapter| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            wgpu::DeviceType::VirtualGpu | wgpu::DeviceType::Other => 2,
            wgpu::DeviceType::Cpu => 3,
        };
        adapters
            .iter()
            .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
            .min_by_key(|a| rank(a))
            .cloned()
            .ok_or_else(|| "no GPU adapter can present to this window".to_string())
    }));
    // egui's defaults plus the features the viewer can use (float32 frames where filterable) and
    // the adapter's buffer and texture size limits (float 4K frames, 6K/8K scans).
    let base = create.device_descriptor.clone();
    create.device_descriptor = Arc::new(move |adapter| {
        let mut desc = base(adapter);
        desc.required_features |= lantern_render::wanted_features(adapter);
        desc.required_limits = lantern_render::wanted_limits(adapter, desc.required_limits.clone());
        desc
    });
    egui_wgpu::WgpuConfiguration { wgpu_setup: create.into(), ..Default::default() }
}

fn main() -> eframe::Result {
    let process_start = Instant::now();
    // A copy of Lantern that only installs an update.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == install::HELPER_ARG) {
        install::helper(&args.collect::<Vec<_>>());
        return Ok(());
    }
    let update_failed = install::after_update();
    if std::env::var_os("LANTERN_TRACE").is_some() {
        // wgpu and egui report errors (a rejected draw, a lost device) through `log`.
        let _ = log::set_logger(&StderrLog).map(|()| log::set_max_level(log::LevelFilter::Warn));
    }
    if let Some(age) = sysmem::process_age() {
        trace(process_start, &format!("main() started {:.1} ms after the process was created", age.as_secs_f64() * 1000.0));
    }

    let settings::Loaded { settings, mut warnings } = settings::load();
    warnings.extend(update_failed);
    lantern_media::set_hw_decode(settings.movie.hw_decode.on());
    lantern_media::sound_file::set_fps(settings.audio.fps);
    lantern_media::set_watch_mode(settings.live.watch.mode());
    trace(process_start, "settings loaded");

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let new_window = args.iter().any(|a| a == "--new-window");
    // Absolute, so a running instance with another working directory finds the same file.
    let paths: Vec<PathBuf> =
        args.iter().filter(|a| *a != "--new-window").map(|a| std::path::absolute(a).unwrap_or_else(|_| a.into())).collect();

    // A second launch hands its file to the running window and exits before any GPU or window work.
    let mut listener = None;
    if settings.app.single_instance && !new_window {
        match instance::start(&paths) {
            instance::Start::Forwarded => {
                trace(process_start, &format!("handed over to the running Lantern at unix {} ms", unix_ms()));
                return Ok(());
            }
            instance::Start::Primary(l) => listener = l,
        }
        trace(process_start, "single instance: this is the running Lantern");
    }

    // Few decode threads while the window and GPU start (more slowed them); raised once they are up.
    lantern_io::set_decode_threads(STARTUP_DECODE_THREADS);
    let total = sysmem::total_physical_bytes().unwrap_or(16 << 30);
    let loader = Arc::new(Loader::new(LoaderConfig {
        threads: settings.cache.read_threads,
        budget_bytes: settings.ram_budget(total),
    }));

    // SSD cache for network files: creating the folder is local and quick; existing entries are
    // listed in the background.
    let keys = keymap::Keymap::with_overrides(settings.app.keymap, &settings.key_overrides(), &mut warnings);
    let disk = settings.ssd_cache.dir().and_then(|dir| match DiskCache::open(&dir, settings.ssd_cache.max_bytes()) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            warnings.push(format!("SSD cache {} cannot be used: {e}", dir.display()));
            None
        }
    });

    // Sessions opened off the UI thread (folders, hand-overs) go to the UI through this channel;
    // `Err` is a message for the top bar.
    let (handed_tx, handed_rx) = std::sync::mpsc::channel::<Result<app::Handed, String>>();
    let window: Arc<OnceLock<(egui::Context, Option<isize>)>> = Arc::default();
    let opener = Opener { loader: loader.clone(), disk: disk.clone(), tx: handed_tx, window: window.clone() };

    // Start reading the clicked frame *before* the window and GPU are initialised: the two
    // overlap, so the first frame is often ready by the time the window is. A folder is listed
    // in the background instead, so an unreachable share never delays the window.
    let session = paths.first().and_then(|p| opener.open(p.clone()));
    trace(process_start, "loader started, first read queued");
    // The remembered LUT loads (and the LUT folder is listed) while the window starts.
    let restore = settings.startup.restore == settings::RestoreSetting::Last;
    let luts = luts::Luts::start(settings.lut.dir(), state::default_path(), restore);
    let layout = layout::initial(&settings, luts.saved_layout());
    let aspects = settings.marquee.aspects.clone();

    // Hand-overs from later launches: the instance thread opens the session itself (the read
    // starts at once, whatever the UI is doing) and passes it to the UI to show.
    if let Some(listener) = listener {
        let window = window.clone();
        listener.serve(move |paths| {
            if let Some(p) = paths.first() {
                if let Some(s) = opener.open(p.clone()) {
                    let _ = opener.tx.send(Ok(app::Handed::Session(Box::new(s))));
                }
                if std::env::var_os("LANTERN_TRACE").is_some() {
                    eprintln!("[lantern] hand-over: read queued at unix {} ms", unix_ms());
                }
            }
            if let Some((ctx, hwnd)) = window.get() {
                if let Some(hwnd) = hwnd {
                    instance::bring_to_front(*hwnd);
                }
                ctx.request_repaint();
            }
        });
    }

    let mut viewport = egui::ViewportBuilder::default();
    if let Some(icon) = art::window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_title("Lantern")
            .with_inner_size([1600.0, 1000.0])
            .with_min_inner_size([480.0, MIN_HEIGHT])
            .with_drag_and_drop(true),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(),
        ..Default::default()
    };

    eframe::run_native(
        "Lantern",
        options,
        Box::new(move |cc| {
            trace(process_start, "window + GPU ready");
            lantern_io::set_decode_threads(PLAYBACK_DECODE_THREADS);
            let rs = cc.wgpu_render_state.as_ref().ok_or("Lantern needs the wgpu renderer")?;
            lantern_render::register(rs);
            let ctx = cc.egui_ctx.clone();
            loader.set_notify(move || ctx.request_repaint());
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            theme::apply(&cc.egui_ctx);
            // The top bar may step through all its layouts in one frame (see `app::BarFit`):
            // enough passes that it settles before anything is shown.
            cc.egui_ctx.options_mut(|o| o.max_passes = std::num::NonZeroUsize::new(6).unwrap());
            let _ = window.set((cc.egui_ctx.clone(), native_window(cc)));
            luts.set_repaint(cc.egui_ctx.clone());
            // A detached thread that waits before its first look.
            let updates = update::Updates::start(update::Source::new(&settings.update.folder), settings.update.check, &cc.egui_ctx);
            let start = app::Startup {
                loader,
                disk,
                session,
                handed_rx,
                process_start,
                warnings,
                keys,
                luts,
                aspects,
                probe_size: settings.probe.size,
                probe_values: settings.probe.values,
                read_threads: settings.cache.read_threads,
                movie_budget: settings.movie_budget(total),
                layout,
                markers: settings.markers.clone(),
                check: settings.check.clone(),
                playback: settings.playback.clone(),
                full_path_in_title: settings.app.full_path_in_title,
                follow_live: settings.live.follow,
                updates,
                playlist: playlist::Playlist::start(playlist::default_path(), &cc.egui_ctx),
                single_window: settings.app.single_instance,
            };
            Ok(Box::new(app::LanternApp::new(start, rs)))
        }),
    )
}

/// Opens paths from outside the UI (command line, hand-overs).
struct Opener {
    loader: Arc<Loader>,
    disk: Option<Arc<DiskCache>>,
    tx: std::sync::mpsc::Sender<Result<app::Handed, String>>,
    window: Arc<OnceLock<(egui::Context, Option<isize>)>>,
}

impl Opener {
    /// An image file opens at once (no I/O) and is returned. Anything else, typically a folder,
    /// goes to the UI, which resolves it in the background (that may take long on a slow share),
    /// shows that it is opening, and drops it if something else is opened meanwhile.
    fn open(&self, path: PathBuf) -> Option<Session> {
        // Sound files too: opened on their own, they show their waveform.
        if lantern_media::is_image_path(&path) {
            return Some(Session::open_cached(&path, &self.loader, self.disk.as_ref()));
        }
        let _ = self.tx.send(Ok(app::Handed::Resolve(path)));
        if let Some((ctx, _)) = self.window.get() {
            ctx.request_repaint();
        }
        None
    }
}

/// A message with Retry and Cancel, for when the window is closing already. True for Retry.
pub fn ask_retry(text: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDRETRY, MB_ICONWARNING, MB_RETRYCANCEL, MB_SETFOREGROUND, MB_TASKMODAL, MessageBoxW};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Lantern"));
    // SAFETY: both strings are NUL-terminated and outlive the call; no owner window.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_RETRYCANCEL | MB_ICONWARNING | MB_TASKMODAL | MB_SETFOREGROUND) == IDRETRY }
}

/// A message for when there is no window to show it in.
pub fn tell(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TASKMODAL, MessageBoxW};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Lantern"));
    // SAFETY: both strings are NUL-terminated and outlive the call; no owner window.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONWARNING | MB_TASKMODAL | MB_SETFOREGROUND) };
}

/// The Win32 window handle, for focusing the window from the instance thread.
fn native_window(cc: &eframe::CreationContext) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
        _ => None,
    }
}

fn unix_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}
