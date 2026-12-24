//! The window's layout between runs: which panels are open, the scope panel's and the compare
//! settings. Stored as plain values in `state.toml` (`state::Layout`); this turns them into the
//! app's own types and back, and picks the layout to start with (`[startup]` in the settings).

use lantern_core::YuvMatrix;
use lantern_render::ViewTransform;
use lantern_render::compare::CompareMode;

use crate::compare::CompareView;
use crate::scopes::{ScopeView, WaveMode};
use crate::settings::{MeasureSetting, RestoreSetting, Settings};
use crate::state::Layout;

/// The layout the settings give (`[scopes]`, `[compare]`; panels as built in).
pub fn defaults(s: &Settings) -> Layout {
    Layout {
        histogram: s.scopes.histogram,
        waveform: s.scopes.waveform,
        vectorscope: s.scopes.vectorscope,
        scope_displayed: s.scopes.measure == MeasureSetting::Displayed,
        scope_marquee: s.scopes.marquee,
        waveform_mode: s.scopes.waveform_mode.name().into(),
        vectorscope_zoom: s.scopes.vectorscope_zoom as f32,
        b_lut: s.compare.b_through_lut,
        difference_gain: s.compare.difference_gain,
        threshold: s.compare.threshold,
        skip_gaps: s.playback.gaps == crate::settings::GapSetting::Skip,
        all_frames: s.playback.all_frames,
        ..Layout::default()
    }
}

/// The layout to start with: the one last left (`restore = "last"`, when there is one), else the
/// settings' defaults.
pub fn initial(s: &Settings, saved: Option<&Layout>) -> Layout {
    match (s.startup.restore, saved) {
        (RestoreSetting::Last, Some(l)) => l.clone(),
        _ => defaults(s),
    }
}

fn wave_mode(name: &str) -> WaveMode {
    match name {
        "luma" => WaveMode::Luma,
        "rgb" => WaveMode::Overlay,
        _ => WaveMode::Parade,
    }
}

fn wave_name(m: WaveMode) -> &'static str {
    match m {
        WaveMode::Luma => "luma",
        WaveMode::Overlay => "rgb",
        WaveMode::Parade => "parade",
    }
}

fn matrix(name: &str) -> Option<YuvMatrix> {
    match name {
        "601" => Some(YuvMatrix::Bt601),
        "709" => Some(YuvMatrix::Bt709),
        "2020" => Some(YuvMatrix::Bt2020),
        _ => None,
    }
}

fn matrix_name(m: Option<YuvMatrix>) -> &'static str {
    match m {
        None => "auto",
        Some(YuvMatrix::Bt601) => "601",
        Some(YuvMatrix::Bt709) => "709",
        Some(YuvMatrix::Bt2020) => "2020",
    }
}

/// A value from the file, or `default` when it is not usable.
fn within(v: f32, range: std::ops::RangeInclusive<f32>, default: f32) -> f32 {
    if range.contains(&v) { v } else { default }
}

/// The scope panel's settings from `l` (the measured source is always A at start).
pub fn apply_scopes(s: &mut ScopeView, l: &Layout) {
    s.show = l.scopes;
    s.source_b = false;
    s.displayed = l.scope_displayed;
    s.use_marquee = l.scope_marquee;
    s.histogram = l.histogram;
    s.luma = l.histogram_luma;
    s.log = l.histogram_log;
    s.waveform = l.waveform;
    s.wave_mode = wave_mode(&l.waveform_mode);
    s.brightness = within(l.waveform_brightness, 0.25..=4.0, 1.0);
    s.cineon_lines = l.cineon_lines;
    s.video_lines = l.video_lines;
    s.lowpass = l.waveform_lowpass;
    s.vectorscope = l.vectorscope;
    s.matrix = matrix(&l.vectorscope_matrix);
    s.vec_zoom = if [1.0, 2.0, 4.0, 8.0].contains(&l.vectorscope_zoom) { l.vectorscope_zoom } else { 1.0 };
    s.vec_brightness = within(l.vectorscope_brightness, 0.25..=4.0, 1.0);
}

pub fn capture_scopes(s: &ScopeView, l: &mut Layout) {
    l.scopes = s.show;
    l.scope_displayed = s.displayed;
    l.scope_marquee = s.use_marquee;
    l.histogram = s.histogram;
    l.histogram_luma = s.luma;
    l.histogram_log = s.log;
    l.waveform = s.waveform;
    l.waveform_mode = wave_name(s.wave_mode).into();
    l.waveform_brightness = s.brightness;
    l.cineon_lines = s.cineon_lines;
    l.video_lines = s.video_lines;
    l.waveform_lowpass = s.lowpass;
    l.vectorscope = s.vectorscope;
    l.vectorscope_matrix = matrix_name(s.matrix).into();
    l.vectorscope_zoom = s.vec_zoom;
    l.vectorscope_brightness = s.vec_brightness;
}

/// The compare settings from `l` (B's offset, placement and the wipe line's point start fresh).
pub fn apply_compare(c: &mut CompareView, l: &Layout) {
    c.mode = CompareMode::from_name(&l.compare_mode).unwrap_or_default();
    c.side_by_side = l.side_by_side;
    c.stacked = l.stacked;
    c.wipe.angle = if l.wipe_angle.is_finite() { l.wipe_angle } else { 0.0 };
    c.wipe.line = l.wipe_line;
    c.blend = within(l.blend, 0.0..=1.0, 0.5);
    c.b_lut = l.b_lut;
    c.b_view = ViewTransform::from_name(&l.b_view).unwrap_or_default();
    c.diff_gain = within(l.difference_gain, 1.0..=64.0, 4.0);
    c.diff_colour = l.difference_colour;
    c.diff_raw = l.difference_raw;
    c.threshold_on = l.threshold_on;
    c.threshold = within(l.threshold, 0.0..=1.0, 0.02);
}

pub fn capture_compare(c: &CompareView, l: &mut Layout) {
    l.compare_mode = c.mode.name().into();
    l.side_by_side = c.side_by_side;
    l.stacked = c.stacked;
    l.wipe_angle = c.wipe.angle;
    l.wipe_line = c.wipe.line;
    l.blend = c.blend;
    l.b_lut = c.b_lut;
    l.b_view = c.b_view.name().into();
    l.difference_gain = c.diff_gain;
    l.difference_colour = c.diff_colour;
    l.difference_raw = c.diff_raw;
    l.threshold_on = c.threshold_on;
    l.threshold = c.threshold;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_defaults_match_the_app() {
        // The layout of a fresh app (`ScopeView`, `CompareView` defaults) is `Layout::default()`.
        let mut l = Layout { info: false, hud: false, probe: true, ..Layout::default() };
        capture_scopes(&ScopeView::default(), &mut l);
        capture_compare(&CompareView::default(), &mut l);
        assert_eq!(l, Layout::default());
        assert_eq!(defaults(&Settings::default()), Layout::default(), "the settings' defaults are the built-in ones");
    }

    #[test]
    fn scope_and_compare_settings_round_trip() {
        let mut s = ScopeView { show: true, displayed: true, histogram: false, luma: true, wave_mode: WaveMode::Luma, brightness: 2.0, lowpass: true, vectorscope: true, matrix: Some(YuvMatrix::Bt2020), vec_zoom: 8.0, ..ScopeView::default() };
        s.source_b = true;
        let mut c = CompareView::default();
        (c.mode, c.side_by_side, c.blend, c.b_lut, c.diff_gain, c.threshold_on, c.threshold) = (CompareMode::Difference, true, 0.3, true, 16.0, true, 0.1);
        c.b_view = ViewTransform::from_name("rec709").unwrap();
        c.wipe.angle = 1.0;
        let mut l = Layout::default();
        capture_scopes(&s, &mut l);
        capture_compare(&c, &mut l);
        let (mut s2, mut c2) = (ScopeView::default(), CompareView::default());
        apply_scopes(&mut s2, &l);
        apply_compare(&mut c2, &l);
        assert_eq!(format!("{:?}", ScopeView { source_b: false, ..s }), format!("{s2:?}"), "all but the source (A at start)");
        assert_eq!(format!("{c:?}"), format!("{c2:?}"));
    }

    #[test]
    fn unusable_values_fall_back() {
        let l = Layout { waveform_mode: "?".into(), vectorscope_zoom: 3.0, waveform_brightness: f32::NAN, compare_mode: "x".into(), b_view: "?".into(), difference_gain: 1000.0, blend: -1.0, ..Layout::default() };
        let (mut s, mut c) = (ScopeView::default(), CompareView::default());
        apply_scopes(&mut s, &l);
        apply_compare(&mut c, &l);
        assert_eq!((s.wave_mode, s.vec_zoom, s.brightness), (WaveMode::Parade, 1.0, 1.0));
        assert_eq!((c.mode, c.diff_gain, c.blend), (CompareMode::A, 4.0, 0.5));
    }

    #[test]
    fn start_from_last_or_defaults() {
        let saved = Layout { scopes: true, vectorscope: true, ..Layout::default() };
        let mut s = Settings::default();
        s.scopes.waveform = false;
        assert_eq!(initial(&s, Some(&saved)), saved, "restore = last");
        assert!(!initial(&s, None).waveform, "nothing saved yet: the settings");
        s.startup.restore = RestoreSetting::Default;
        let l = initial(&s, Some(&saved));
        assert!(!l.scopes && !l.vectorscope && !l.waveform, "restore = default ignores what was saved");
    }
}
