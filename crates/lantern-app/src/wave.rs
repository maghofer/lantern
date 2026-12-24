//! The viewer for a sound file opened on its own: its waveform, one lane per channel.
//!
//! On top, the whole file (all channels together) with the part shown below marked; under it a
//! time ruler and the lanes, centred on the playhead (at the file's ends the playhead moves off
//! centre instead). The wheel zooms (down to single frames, with frame lines), dragging moves
//! the sound under the playhead, a click goes to that point, a double click shows the whole
//! file. Samples at full scale are red. Lanes are named as the file names its channels, else
//! numbered; each shows its peak so far.

use egui::{Align2, Color32, FontId, Mesh, Rect, Response, Shape, Stroke, Ui, pos2, vec2};
use lantern_core::Timecode;
use lantern_media::waveform::Peaks;

use crate::theme;

/// Shortest stretch shown across the lanes, in seconds.
const MIN_SPAN: f64 = 0.01;

pub struct WaveView {
    /// Seconds across the lanes (`None`: the whole file).
    span: Option<f64>,
    /// A drag in the lanes: where it started (screen x) and the file time at the playhead then.
    drag: Option<(f32, f64)>,
}

impl Default for WaveView {
    fn default() -> Self {
        WaveView { span: Some(10.0), drag: None }
    }
}

/// What the view shows, from the app.
pub struct WaveInput<'a> {
    pub peaks: &'a Peaks,
    /// The file's length in seconds (from its header; the waveform may still be reading).
    pub duration: f64,
    /// File time at the playhead.
    pub now: f64,
    pub fps: f64,
    /// File time of frame 0, and its timecode if the file has one.
    pub t0: f64,
    pub tc0: Option<Timecode>,
    /// In and out points as file times (the start of the in frame, the end of the out frame).
    pub range: Option<(f64, f64)>,
    pub name: &'a str,
}

impl WaveView {
    /// Back to the default zoom (a new file).
    pub fn reset(&mut self) {
        *self = WaveView::default();
    }

    /// Draw into `rect` and handle the pointer; returns a file time to go to.
    pub fn show(&mut self, ui: &Ui, rect: Rect, resp: &Response, w: &WaveInput) -> Option<f64> {
        let painter = ui.painter_at(rect);
        let p = w.peaks;
        let start = p.start.min(w.t0);
        let duration = w.duration.max(p.duration()).max(1.0 / w.fps.max(1.0));
        let end = start + duration;
        let rect = rect.shrink2(vec2(12.0, 10.0));
        let overview = Rect::from_min_size(rect.min, vec2(rect.width(), 44.0));
        let ruler = Rect::from_min_size(pos2(rect.min.x, overview.max.y + 6.0), vec2(rect.width(), 18.0));
        let lanes = Rect::from_min_max(pos2(rect.min.x, ruler.max.y + 2.0), rect.max);
        let mut seek = None;

        // The stretch shown in the lanes.
        let span = self.span.map_or(duration, |s| s.clamp(MIN_SPAN, duration.max(MIN_SPAN)));
        let v0 = if span >= duration { start } else { (w.now - span / 2.0).clamp(start, end - span) };
        let x_of = |t: f64, r: Rect, a: f64, s: f64| r.min.x + ((t - a) / s) as f32 * r.width();
        let t_of = |x: f32, r: Rect, a: f64, s: f64| a + ((x - r.min.x) / r.width()) as f64 * s;

        // Pointer: wheel zooms, drag moves the sound under the playhead, click goes there.
        if let Some(h) = resp.hover_pos() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 && lanes.contains(h) {
                let s = (span * (-scroll as f64 / 200.0).exp()).clamp(MIN_SPAN, duration.max(MIN_SPAN));
                self.span = if s >= duration { None } else { Some(s) };
            }
        }
        let press = ui.input(|i| i.pointer.press_origin());
        if !resp.dragged() {
            self.drag = None;
        }
        if resp.double_clicked() && press.is_some_and(|p| lanes.contains(p)) {
            self.span = None;
        } else if resp.dragged() && let Some(o) = press {
            if overview.contains(o) {
                if let Some(h) = resp.interact_pointer_pos() {
                    seek = Some(t_of(h.x, overview, start, duration));
                }
            } else if lanes.contains(o)
                && let Some(h) = resp.interact_pointer_pos()
            {
                // Measured from where the drag started, so slow drags add up.
                let (x0, t0) = *self.drag.get_or_insert((o.x, w.now));
                seek = Some(t0 - (h.x - x0) as f64 / lanes.width() as f64 * span);
            }
        } else if resp.clicked() && let Some(h) = resp.interact_pointer_pos() {
            if overview.contains(h) {
                seek = Some(t_of(h.x, overview, start, duration));
            } else if lanes.contains(h) {
                seek = Some(t_of(h.x, lanes, v0, span));
            }
        }

        // Overview: every channel together.
        painter.rect_filled(overview, 3.0, theme::PANEL_BG);
        let all = |a: f64, b: f64| (0..p.channels()).filter_map(|c| p.range(c, a, b)).reduce(|x, y| (x.0.min(y.0), x.1.max(y.1)));
        wave_mesh(&painter, overview, start, duration, &all, &|a, b| (0..p.channels()).any(|c| p.clips(c, a, b)));
        unread(&painter, overview, p, start, duration);
        if let Some((a, b)) = w.range {
            shade_outside(&painter, overview, x_of(a, overview, start, duration), x_of(b, overview, start, duration));
        }
        let shown = Rect::from_x_y_ranges(x_of(v0, overview, start, duration)..=x_of(v0 + span, overview, start, duration).max(x_of(v0, overview, start, duration) + 2.0), overview.y_range());
        painter.rect_stroke(shown, 2.0, Stroke::new(1.0, theme::TEXT_BODY), egui::StrokeKind::Inside);
        let px = x_of(w.now, overview, start, duration);
        painter.line_segment([pos2(px, overview.min.y), pos2(px, overview.max.y)], Stroke::new(1.5, theme::ACCENT_GOLD));
        let name_g = painter.layout_no_wrap(w.name.to_string(), FontId::proportional(12.5), theme::TEXT_BODY);
        let name_at = overview.min + vec2(6.0, 4.0);
        painter.rect_filled(Rect::from_min_size(name_at, name_g.size()).expand2(vec2(4.0, 1.0)), 2.0, theme::OVERLAY_BG);
        painter.galley(name_at, name_g, theme::TEXT_BODY);
        let status = match (&p.error, p.done, p.progress()) {
            (Some(e), ..) => Some((format!("Waveform: {e}"), theme::STATUS_ALERT)),
            (None, false, Some(f)) => Some((format!("Reading waveform… {:.0} %", f * 100.0), theme::WARN_TEXT)),
            (None, false, None) => Some(("Reading waveform…".to_string(), theme::WARN_TEXT)),
            _ => None,
        };
        if let Some((text, color)) = status {
            let g = painter.layout_no_wrap(text, FontId::proportional(12.0), color);
            let at = pos2(overview.max.x - 6.0 - g.size().x, overview.min.y + 4.0);
            painter.rect_filled(Rect::from_min_size(at, g.size()).expand2(vec2(4.0, 1.0)), 2.0, theme::OVERLAY_BG);
            painter.galley(at, g, color);
        }

        // Ruler: times (timecode where whole seconds are marked and the file has one).
        let per_s = lanes.width() as f64 / span;
        let step = [0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0]
            .into_iter()
            .find(|s| s * per_s >= 90.0)
            .unwrap_or(7200.0);
        let mut t = (v0 / step).ceil() * step;
        while t <= v0 + span {
            let x = x_of(t, lanes, v0, span);
            painter.line_segment([pos2(x, ruler.max.y - 5.0), pos2(x, ruler.max.y)], Stroke::new(1.0, theme::TEXT_MUTED));
            painter.text(pos2(x + 3.0, ruler.max.y - 2.0), Align2::LEFT_BOTTOM, time_label(t - w.t0, step, w.fps, w.tc0), FontId::monospace(11.5), theme::TEXT_SUBTLE);
            t += step;
        }

        // Lanes, one per channel.
        let n = p.channels().max(1);
        let gap = 4.0;
        let lane_h = ((lanes.height() - gap * (n - 1) as f32) / n as f32).max(8.0);
        let frame_px = per_s / w.fps;
        for c in 0..p.channels() {
            let lane = Rect::from_min_size(pos2(lanes.min.x, lanes.min.y + c as f32 * (lane_h + gap)), vec2(lanes.width(), lane_h));
            painter.rect_filled(lane, 3.0, theme::SURFACE_TRACK);
            let mid = lane.center().y;
            for (level, color) in [(0.5, theme::BORDER_SUBTLE), (-0.5, theme::BORDER_SUBTLE), (0.0, theme::BORDER_STRONG)] {
                let y = mid - level * lane.height() / 2.0;
                painter.line_segment([pos2(lane.min.x, y), pos2(lane.max.x, y)], Stroke::new(1.0, color));
            }
            // Frame lines, once frames are wide enough to tell apart.
            if frame_px >= 6.0 {
                let mut f = ((v0 - w.t0) * w.fps).ceil();
                while w.t0 + f / w.fps <= v0 + span {
                    let x = x_of(w.t0 + f / w.fps, lane, v0, span);
                    painter.line_segment([pos2(x, lane.min.y), pos2(x, lane.max.y)], Stroke::new(1.0, theme::BORDER_SUBTLE));
                    f += 1.0;
                }
            }
            wave_mesh(&painter, lane, v0, span, &|a, b| p.range(c, a, b), &|a, b| p.clips(c, a, b));
            unread(&painter, lane, p, v0, span);
            if let Some((a, b)) = w.range {
                shade_outside(&painter, lane, x_of(a, lane, v0, span), x_of(b, lane, v0, span));
            }
            let peak = p.peak.get(c).copied().unwrap_or(0.0);
            let db = if peak > 0.0 { format!("{:.1} dB", 20.0 * peak.log10()) } else { "−∞ dB".into() };
            let clipped = p.clipped.get(c).copied().unwrap_or(0);
            let label = painter.text(lane.min + vec2(6.0, 4.0), Align2::LEFT_TOP, &p.names[c], FontId::proportional(14.0), theme::TEXT_STRONG);
            let peak_at = pos2(label.max.x + 10.0, lane.min.y + 6.0);
            let peak_r = painter.text(peak_at, Align2::LEFT_TOP, format!("peak {db}"), FontId::monospace(11.5), theme::TEXT_SUBTLE);
            if clipped > 0 {
                painter.text(pos2(peak_r.max.x + 10.0, peak_at.y), Align2::LEFT_TOP, format!("{clipped} samples at full scale"), FontId::monospace(11.5), theme::STATUS_ALERT);
            }
        }
        if p.channels() == 0 && p.error.is_none() {
            painter.text(lanes.center(), Align2::CENTER_CENTER, "Reading the sound file…", FontId::proportional(18.0), theme::TEXT_SUBTLE);
        }
        if lanes.height() >= 60.0 && lanes.width() >= 360.0 {
            painter.text(
                pos2(lanes.min.x + 6.0, lanes.max.y - 4.0),
                Align2::LEFT_BOTTOM,
                "Wheel: zoom  ·  Drag: pan  ·  Click: seek  ·  Double-click: whole file",
                FontId::proportional(11.5),
                theme::TEXT_MUTED,
            );
        }
        let x = x_of(w.now, lanes, v0, span);
        if lanes.x_range().contains(x) {
            painter.line_segment([pos2(x, ruler.min.y), pos2(x, lanes.max.y)], Stroke::new(1.5, theme::ACCENT_GOLD));
        }
        // Time under the pointer.
        if let Some(h) = resp.hover_pos().filter(|h| lanes.contains(*h)) {
            let t = t_of(h.x, lanes, v0, span);
            painter.line_segment([pos2(h.x, lanes.min.y), pos2(h.x, lanes.max.y)], Stroke::new(1.0, theme::HAIRLINE));
            let frame = ((t - w.t0) * w.fps).floor() as i64;
            let text = format!("{}  frame {frame}", time_label(t - w.t0, 0.001, w.fps, None));
            let at = pos2(h.x + 8.0, lanes.max.y - 6.0);
            let g = painter.layout_no_wrap(text, FontId::monospace(11.0), theme::TEXT_STRONG);
            let at = pos2(at.x.min(lanes.max.x - g.size().x - 4.0), at.y - g.size().y);
            let pill = Rect::from_min_size(at, g.size()).expand(3.0);
            painter.rect_filled(pill, 3.0, theme::OVERLAY_BG);
            painter.rect_stroke(pill, 3.0, Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
            painter.galley(at, g, theme::TEXT_STRONG);
        }
        seek.map(|t| t.clamp(start, end))
    }
}

/// One column per screen pixel: the lowest to highest sample in it (red where it reaches full
/// scale), as one mesh.
fn wave_mesh(painter: &egui::Painter, r: Rect, t0: f64, span: f64, range: &dyn Fn(f64, f64) -> Option<(f32, f32)>, clips: &dyn Fn(f64, f64) -> bool) {
    let ppp = painter.ctx().pixels_per_point();
    let cols = (r.width() * ppp).max(1.0) as usize;
    let col_w = r.width() / cols as f32;
    let half = r.height() / 2.0 - 1.0;
    let mid = r.center().y;
    let mut mesh = Mesh::default();
    for i in 0..cols {
        let a = t0 + span * i as f64 / cols as f64;
        let b = t0 + span * (i + 1) as f64 / cols as f64;
        let Some((lo, hi)) = range(a, b) else { continue };
        let x = r.min.x + i as f32 * col_w;
        // At least a pixel high, so silence still shows as a line.
        let (y0, y1) = (mid - hi * half, mid - lo * half);
        let (y0, y1) = if y1 - y0 < 1.0 / ppp { (mid - 0.5 / ppp, mid + 0.5 / ppp) } else { (y0, y1) };
        let color = if clips(a, b) { theme::STATUS_ALERT } else { theme::WAVE_TRACE };
        mesh.add_colored_rect(Rect::from_min_max(pos2(x, y0), pos2(x + col_w, y1)), color);
    }
    painter.add(Shape::mesh(mesh));
}

/// Grey over the part of `r` not read yet.
fn unread(painter: &egui::Painter, r: Rect, p: &Peaks, t0: f64, span: f64) {
    if p.done {
        return;
    }
    let x = r.min.x + ((p.start + p.duration() - t0) / span) as f32 * r.width();
    if x < r.max.x {
        painter.rect_filled(Rect::from_min_max(pos2(x.max(r.min.x), r.min.y), r.max), 0.0, Color32::from_white_alpha(10));
    }
}

/// Darken what is outside the in and out points (screen x).
fn shade_outside(painter: &egui::Painter, r: Rect, a: f32, b: f32) {
    let dark = theme::OVERLAY_SHADE;
    if a > r.min.x {
        painter.rect_filled(Rect::from_min_max(r.min, pos2(a.min(r.max.x), r.max.y)), 0.0, dark);
    }
    if b < r.max.x {
        painter.rect_filled(Rect::from_min_max(pos2(b.max(r.min.x), r.min.y), r.max), 0.0, dark);
    }
}

/// A ruler label for `t` seconds after frame 0: timecode when marks are whole seconds or more
/// apart and the file has one, else hours, minutes, seconds (with as many decimals as `step` needs).
fn time_label(t: f64, step: f64, fps: f64, tc0: Option<Timecode>) -> String {
    if let Some(tc) = tc0.filter(|_| step >= 1.0) {
        return tc.offset((t * fps).round() as i64, fps).to_string();
    }
    let decimals = if step >= 1.0 { 0 } else if step >= 0.1 { 1 } else if step >= 0.01 { 2 } else { 3 };
    let sign = if t < 0.0 { "-" } else { "" };
    let t = t.abs();
    let h = (t / 3600.0).floor();
    let m = ((t - h * 3600.0) / 60.0).floor();
    let s = t - h * 3600.0 - m * 60.0;
    let width = if decimals > 0 { 3 + decimals } else { 2 };
    if h > 0.0 { format!("{sign}{h}:{m:02}:{s:0width$.decimals$}") } else { format!("{sign}{m}:{s:0width$.decimals$}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(time_label(75.0, 5.0, 25.0, None), "1:15");
        assert_eq!(time_label(75.25, 0.05, 25.0, None), "1:15.25");
        assert_eq!(time_label(3725.5, 0.5, 25.0, None), "1:02:05.5");
        assert_eq!(time_label(2.0, 1.0, 25.0, Some(Timecode::new(10, 0, 0, 0))), "10:00:02:00");
        assert_eq!(time_label(0.0004, 0.001, 25.0, None), "0:00.000");
    }
}
