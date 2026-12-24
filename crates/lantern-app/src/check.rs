//! The sequence integrity check in the app: running `lantern-check` on a low-priority thread that
//! waits while playing, and its panel.
//!
//! The check never competes with playback: its readers are below normal priority and block while
//! the playhead is running, and a different sequence cancels it. Findings can become markers
//! (one by one or all), which then export to Resolve like any other.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::{Color32, RichText, Sense, Ui, vec2};
use lantern_check::{Control, Finding, Kind, Level, Report, Severity};
use lantern_markers::{Colour, Marker};
use lantern_media::Session;

use crate::markers::{Mark, Markers};
use crate::settings::{CheckSettings, CheckWhen};

enum State {
    Idle,
    Running,
    Done(Box<Report>, Level),
    Failed(String),
}

pub struct Check {
    cfg: CheckSettings,
    /// The sequence the state belongs to (directory, prefix, suffix); `None` for a movie or none.
    key: Option<String>,
    /// The check ran by itself for this sequence already (or was cancelled): do not start it again.
    auto_done: bool,
    state: State,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    progress: Arc<(AtomicUsize, AtomicUsize)>,
    result: Arc<Mutex<Option<Result<Report, String>>>>,
    status: Option<String>,
    /// The level of the run in progress (or the last one).
    run_level: Level,
}

fn key_of(s: &Session) -> Option<String> {
    let p = s.pattern.as_ref().filter(|_| s.is_sequence())?;
    Some(format!("{}|{}|{}", p.dir.display(), p.prefix, p.suffix))
}

/// The places to go through for "next problem": `frames` (single ones, in any order) joined into
/// runs, and `spans`; sorted, each start once (with its longest run).
pub fn problems(mut frames: Vec<i64>, mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    frames.sort_unstable();
    let mut runs: Vec<(i64, i64)> = Vec::new();
    for f in frames {
        match runs.last_mut() {
            Some((_, last)) if *last == f || *last + 1 == f => *last = f,
            _ => runs.push((f, f)),
        }
    }
    spans.extend(runs);
    spans.sort_unstable_by_key(|&(first, last)| (first, std::cmp::Reverse(last)));
    spans.dedup_by_key(|(first, _)| *first);
    spans
}

fn lower_priority() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: sets the priority of the calling thread.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

pub fn kind_label(k: Kind) -> &'static str {
    match k {
        Kind::Missing => "Missing frames",
        Kind::ZeroByte => "Empty file",
        Kind::SizeOutlier => "File size differs",
        Kind::Unreadable => "Unreadable file",
        Kind::Truncated => "Cut-off file",
        Kind::FormatChange => "Format change",
        Kind::TimecodeJump => "Timecode jump",
        Kind::KeycodeJump => "Keycode jump",
    }
}

fn severity_colour(s: Severity) -> Colour {
    match s {
        Severity::Error => Colour::Red,
        Severity::Warning => Colour::Yellow,
        Severity::Info => Colour::Blue,
    }
}

/// A finding as a marker: its frames, a colour for how bad it is, the kind as name, the text as comment.
pub fn to_marker(f: &Finding) -> Marker {
    Marker { duration: f.last - f.first + 1, name: kind_label(f.kind).to_string(), comment: f.text.clone(), ..Marker::new(f.first, severity_colour(f.severity)) }
}

impl Check {
    pub fn new(cfg: CheckSettings) -> Check {
        Check {
            cfg,
            key: None,
            auto_done: false,
            state: State::Idle,
            cancel: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            progress: Arc::new((AtomicUsize::new(0), AtomicUsize::new(0))),
            result: Arc::new(Mutex::new(None)),
            status: None,
            run_level: Level::Quick,
        }
    }

    pub fn set_cfg(&mut self, cfg: CheckSettings) {
        self.cfg = cfg;
    }

    pub fn running(&self) -> bool {
        matches!(self.state, State::Running)
    }

    /// Number of findings from the latest completed check, if any (for the Check button's badge).
    pub(crate) fn findings_count(&self) -> Option<usize> {
        match &self.state {
            State::Done(r, _) => Some(r.findings.len()),
            _ => None,
        }
    }

    /// Call every frame: a different sequence cancels the check and clears its findings; with
    /// `when = "on-open"` a listed sequence is checked by itself; `playing` holds the readers.
    pub fn tick(&mut self, session: Option<&Session>, playing: bool, ctx: &egui::Context) {
        self.paused.store(playing, Ordering::Relaxed);
        let key = session.and_then(key_of);
        if key != self.key {
            self.cancel_run();
            self.key = key;
            self.state = State::Idle;
            self.status = None;
            self.auto_done = false;
        }
        let taken = self.result.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let (Some(r), true) = (taken, self.running()) {
            self.state = match r {
                Ok(report) => State::Done(Box::new(report), self.run_level),
                Err(e) => State::Failed(e),
            };
        }
        if self.cfg.when == CheckWhen::OnOpen
            && !self.auto_done
            && matches!(self.state, State::Idle)
            && let Some(s) = session
            && s.scan_info().done
            && self.key.is_some()
        {
            self.auto_done = true;
            self.start(s, self.cfg.level.level(), ctx);
        }
    }

    fn cancel_run(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Start a check of the open sequence (does nothing for a movie).
    pub fn start(&mut self, session: &Session, level: Level, ctx: &egui::Context) {
        let Some(pattern) = session.pattern.clone().filter(|_| session.is_sequence()) else {
            self.status = Some("The check runs on image sequences".into());
            return;
        };
        self.cancel_run();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.progress = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        self.result = Arc::new(Mutex::new(None));
        self.run_level = level;
        self.state = State::Running;
        self.status = None;
        let (paused, progress, result, ctx) = (self.paused.clone(), self.progress.clone(), self.result.clone(), ctx.clone());
        std::thread::spawn(move || {
            lower_priority();
            let cancelled = || cancel.load(Ordering::Relaxed);
            let pause = || {
                while paused.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            };
            let progress_fn = |done: usize, total: usize| {
                progress.0.store(done, Ordering::Relaxed);
                progress.1.store(total, Ordering::Relaxed);
                ctx.request_repaint();
            };
            let r = lantern_check::run(&pattern, level, 2, &Control { cancelled: &cancelled, pause: &pause, progress: &progress_fn, init: &lower_priority });
            if !cancel.load(Ordering::Relaxed) {
                *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            }
            ctx.request_repaint();
        });
    }

    /// Stop a running check.
    pub fn cancel(&mut self) {
        if self.running() {
            self.cancel_run();
            self.state = State::Idle;
            self.auto_done = true;
        }
    }

    /// Findings other than missing frames, for the timeline (missing frames already show there).
    pub fn marks(&self) -> Vec<Mark> {
        let State::Done(r, _) = &self.state else { return Vec::new() };
        r.findings
            .iter()
            .filter(|f| f.kind != Kind::Missing)
            .map(|f| Mark { start: f.first, end: f.last, rgb: severity_colour(f.severity).rgb(), label: format!("{}: {}", kind_label(f.kind), f.text) })
            .collect()
    }

    /// Everything the check found, as (first, last frame).
    pub fn findings(&self) -> Vec<(i64, i64)> {
        let State::Done(r, _) = &self.state else { return Vec::new() };
        r.findings.iter().map(|f| (f.first, f.last)).collect()
    }

    /// The Check panel. Returns a frame to go to.
    pub fn panel(&mut self, ui: &mut Ui, session: Option<&Session>, markers: &mut Markers, ctx: &egui::Context) -> Option<i64> {
        let mut goto = None;
        let Some(s) = session else {
            ui.label(RichText::new("Open an image sequence to run the integrity check.").weak());
            return None;
        };
        if key_of(s).is_none() {
            ui.label(RichText::new("The integrity check runs on image sequences (not movies or sound files).").weak());
            return None;
        }
        let session = s;
        ui.horizontal(|ui| {
            if self.running() {
                if ui.button("Cancel").clicked() {
                    self.cancel();
                }
                ui.spinner();
                let (d, t) = (self.progress.0.load(Ordering::Relaxed), self.progress.1.load(Ordering::Relaxed));
                ui.label(RichText::new(if t == 0 { "Listing…".to_string() } else { format!("{d} / {t} files") }).weak());
            } else {
                if ui.button("Check").on_hover_text("The folder listing only: missing frames, empty files, files of another size").clicked() {
                    self.start(session, Level::Quick, ctx);
                }
                if ui.button("Check headers").on_hover_text("Also reads the header of every DPX file: cut-off files, other size or bit depth, timecode and keycode jumps. Runs at low priority and waits while playing.").clicked() {
                    self.start(session, Level::Full, ctx);
                }
            }
        });
        if self.running() {
            let (d, t) = (self.progress.0.load(Ordering::Relaxed), self.progress.1.load(Ordering::Relaxed));
            if t > 0 {
                ui.add(egui::ProgressBar::new(d as f32 / t as f32).desired_height(14.0).show_percentage());
            }
            if self.paused.load(Ordering::Relaxed) {
                ui.label(RichText::new("Paused while playing").small().color(crate::theme::WARN_TEXT));
            }
        }
        if let Some(s) = &self.status {
            ui.label(RichText::new(s).small().color(crate::theme::OK_TEXT));
        }
        match &self.state {
            State::Idle => {
                ui.label(RichText::new("Not checked yet.").weak());
                ui.label(RichText::new("Check inspects the folder listing; Check headers also reads every DPX header (low priority, pauses while playing).").small().weak());
            }
            State::Running => {}
            State::Failed(e) => {
                ui.colored_label(crate::theme::ERROR_TEXT, format!("The check failed: {e}"));
            }
            State::Done(r, level) => {
                let n = r.findings.len();
                let errors = r.findings.iter().filter(|f| f.severity == Severity::Error).count();
                let warnings = r.findings.iter().filter(|f| f.severity == Severity::Warning).count();
                let how = match (level, r.headers) {
                    (Level::Full, 0) => "listing only (headers are read for DPX)".to_string(),
                    (Level::Full, h) => format!("{h} headers read"),
                    (Level::Quick, _) => "listing only".to_string(),
                };
                ui.label(RichText::new(format!("{} files, {how}, {:.1} s", r.files, r.elapsed.as_secs_f64())).small().weak());
                if n == 0 {
                    ui.label(RichText::new("No problems found.").color(crate::theme::OK_TEXT));
                } else {
                    let mut parts = Vec::new();
                    if errors > 0 {
                        parts.push(format!("{errors} error{}", if errors == 1 { "" } else { "s" }));
                    }
                    if warnings > 0 {
                        parts.push(format!("{warnings} warning{}", if warnings == 1 { "" } else { "s" }));
                    }
                    let detail = if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) };
                    let color = if errors > 0 { crate::theme::ERROR_TEXT } else { crate::theme::WARN_TEXT };
                    ui.label(RichText::new(format!("{n} finding{}{detail}", if n == 1 { "" } else { "s" })).color(color));
                    if ui.button(format!("Mark all {n} as markers")).on_hover_text("Red for errors, yellow for warnings; ones already there are skipped").clicked() {
                        let (added, there) = markers.add_many(r.findings.iter().map(to_marker).collect());
                        self.status = Some(format!("{added} marker{} added{}", if added == 1 { "" } else { "s" }, if there > 0 { format!(", {there} already there") } else { String::new() }));
                    }
                }
            }
        }
        ui.separator();
        let State::Done(report, _) = &self.state else { return None };
        let mut mark: Option<Finding> = None;
        egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
            for f in &report.findings {
                ui.horizontal(|ui| {
                    let [r, g, b] = severity_colour(f.severity).rgb();
                    let (rect, _) = ui.allocate_exact_size(vec2(6.0, 16.0), Sense::hover());
                    ui.painter().rect_filled(rect, 2.0, Color32::from_rgb(r, g, b));
                    let range = if f.first == f.last { f.first.to_string() } else { format!("{}–{}", f.first, f.last) };
                    if ui.selectable_label(false, RichText::new(range).monospace()).on_hover_text("Go to the first frame").clicked() {
                        goto = Some(f.first);
                    }
                    ui.label(RichText::new(kind_label(f.kind)).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("+ Marker").on_hover_text("Add a marker for this finding").clicked() {
                            mark = Some(f.clone());
                        }
                    });
                });
                ui.indent(("check-finding", f.first, f.last), |ui| {
                    ui.label(RichText::new(&f.text).small().weak());
                });
                ui.add_space(4.0);
            }
        });
        if let Some(f) = mark {
            let (added, _) = markers.add_many(vec![to_marker(&f)]);
            self.status = Some(if added == 1 { "Marker added".into() } else { "Already a marker there".into() });
        }
        goto
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_are_runs_and_findings_in_order() {
        // A gap, an unreadable frame, a frame listed twice; findings inside and outside the gap.
        let p = problems(vec![12, 40, 10, 11, 40], vec![(10, 10), (60, 60), (5, 90)]);
        assert_eq!(p, vec![(5, 90), (10, 12), (40, 40), (60, 60)]);
        assert!(problems(Vec::new(), Vec::new()).is_empty());
    }
}
