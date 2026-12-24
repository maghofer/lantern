//! Timeline bar: frames in RAM (green) and on the SSD cache (blue), missing and unreadable frames, in/out range,
//! playhead and scrubbing, under a ruler of frame numbers or timecode.
//!
//! The wheel zooms around the pointer, Shift+wheel or a middle-button drag moves along, a double
//! click shows everything again. Zoomed in, the view follows the playhead when it moves out.

use lantern_core::Timecode;
use egui::{Align2, Color32, CursorIcon, FontId, PointerButton, Rect, Sense, Shape, Stroke, StrokeKind, Ui, pos2, vec2};

use crate::ruler::{self, Scale};
use crate::theme;

const RULER: f32 = 18.0;
/// Fewest frames across the bar.
const MIN_SPAN: f64 = 10.0;

pub struct TimelineData<'a> {
    pub first: i64,
    pub last: i64,
    pub current: i64,
    pub cached: &'a [i64],
    pub missing: &'a [i64],
    /// Frames that are there but could not be read.
    pub failed: &'a [i64],
    /// In and out point, if the play range is narrower than the sequence.
    pub range: Option<(i64, i64)>,
    /// Frames on the local SSD cache, as runs `(first, last)`.
    pub ssd: &'a [(i64, i64)],
    /// What the ruler counts in, and the timecode for the hover text.
    pub scale: Scale,
    pub tc: Option<(i64, Timecode, f64)>,
    /// B (compare mode), in A's frame numbers: a thin row above A's.
    pub b: Option<BTrack<'a>>,
    /// Markers: a tick in their colour, a bar for a range.
    pub marks: &'a [crate::markers::Mark],
}

/// B's row on the timeline, in A's frame numbers.
pub struct BTrack<'a> {
    /// A frames whose B frame is in RAM, and whose B frame is missing.
    pub cached: &'a [i64],
    pub missing: &'a [i64],
    /// The A frames B covers (first, last), once B is listed; outside it A has no B frame.
    pub extent: Option<(i64, i64)>,
    /// B's own playhead on its row (A's playhead plus the offset).
    pub playhead: Option<i64>,
}

/// A frame picked on the bar: on A's rows, or on B's row (B's playhead goes there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    A(i64),
    B(i64),
}

/// Contiguous runs of a sorted frame list: `(start, end)` inclusive.
fn runs(sorted: &[i64]) -> impl Iterator<Item = (i64, i64)> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        let start = *sorted.get(i)?;
        let mut end = start;
        i += 1;
        while sorted.get(i) == Some(&(end + 1)) {
            end += 1;
            i += 1;
        }
        Some((start, end))
    })
}

/// The part of the timeline shown.
#[derive(Default)]
pub struct TimelineView {
    /// Frame at the left edge and frames across (`None`: everything).
    zoom: Option<(f64, f64)>,
    /// The playhead at the last UI frame, to follow it when it moves.
    last_current: Option<i64>,
}

impl TimelineView {
    /// Everything again (new media).
    pub fn reset(&mut self) {
        *self = TimelineView::default();
    }

    /// The view of `n` frames from `first`: (left edge, frames across).
    fn get(&self, first: f64, n: f64) -> (f64, f64) {
        match self.zoom {
            Some((v0, span)) if span < n => (v0.clamp(first, first + n - span), span),
            _ => (first, n),
        }
    }

    fn set(&mut self, v0: f64, span: f64, first: f64, n: f64) {
        self.zoom = if span >= n { None } else { Some((v0.clamp(first, first + n - span), span)) };
    }

    /// `factor` times the frames across, keeping `at` (0 left, 1 right) where it is.
    fn zoom_by(&mut self, factor: f64, at: f64, first: f64, n: f64) {
        let (v0, span) = self.get(first, n);
        let new = (span * factor).clamp(MIN_SPAN.min(n), n);
        self.set(v0 + (span - new) * at, new, first, n);
    }

    fn pan(&mut self, frames: f64, first: f64, n: f64) {
        let (v0, span) = self.get(first, n);
        self.set(v0 + frames, span, first, n);
    }

    /// Bring the playhead back into view when it moved out: the next page, or around it after a
    /// jump further away.
    fn follow(&mut self, current: i64, first: f64, n: f64) {
        if self.last_current.replace(current) == Some(current) {
            return;
        }
        let (v0, span) = self.get(first, n);
        let c = current as f64;
        if c < v0 || c + 1.0 > v0 + span {
            let left = if c >= v0 + 2.0 * span || c < v0 - span { 0.5 } else if c < v0 { 0.9 } else { 0.1 };
            self.set(c + 0.5 - span * left, span, first, n);
        }
    }
}

/// Draws the bar and returns a new frame if the user clicked or dragged on it.
pub fn show(ui: &mut Ui, view: &mut TimelineView, d: &TimelineData<'_>) -> Option<Pick> {
    // B's row (compare mode) takes the top B_ROW points; A's marks sit below it.
    const B_ROW: f32 = 10.0;
    let height = RULER + 24.0 + if d.b.is_some() { B_ROW } else { 0.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click_and_drag());
    let (first, n) = (d.first as f64, (d.last - d.first + 1).max(1) as f64);
    let width = rect.width().max(1.0) as f64;
    view.follow(d.current, first, n);
    if let Some(h) = resp.hover_pos() {
        let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
        let factor = (-scroll.y as f64 / 200.0).exp() / pinch.max(0.01) as f64;
        if factor != 1.0 {
            view.zoom_by(factor, (h.x - rect.left()) as f64 / width, first, n);
        }
        if scroll.x != 0.0 {
            let span = view.get(first, n).1;
            view.pan(-scroll.x as f64 / width * span, first, n);
        }
    }
    if resp.dragged_by(PointerButton::Middle) {
        let span = view.get(first, n).1;
        view.pan(-resp.drag_delta().x as f64 / width * span, first, n);
    }
    if resp.double_clicked() {
        view.zoom = None;
    }
    // Scrubbing at (or past) an end of a zoomed bar moves along.
    if view.zoom.is_some()
        && resp.dragged_by(PointerButton::Primary)
        && let Some(pos) = resp.interact_pointer_pos()
    {
        const EDGE: f32 = 14.0;
        let past = (pos.x - (rect.right() - EDGE)).max(0.0) - (rect.left() + EDGE - pos.x).max(0.0);
        if past != 0.0 {
            let span = view.get(first, n).1;
            let dt = ui.input(|i| i.stable_dt).min(0.1);
            view.pan((past * 25.0 * dt) as f64 / width * span, first, n);
            ui.ctx().request_repaint();
        }
    }
    let (v0, vspan) = view.get(first, n);
    if resp.dragged_by(PointerButton::Middle) {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
    } else if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 3.0, theme::SURFACE_TRACK);

    let x = |f: i64| rect.left() + ((f as f64 - v0) / vspan * width) as f32;
    let frame_at = |px: f32| {
        let f = (v0 + (px - rect.left()) as f64 / width * vspan).floor() as i64;
        // Never out of the part shown (a drag may end outside the bar).
        f.clamp(d.first, d.last).clamp(v0.floor() as i64, (v0 + vspan).ceil() as i64 - 1)
    };
    // Cut off just outside the bar: zoomed in, a run can be millions of points wide, and the GPU
    // then draws its edges at a height that changes from frame to frame (flicker).
    let edges = (rect.left() - 8.0, rect.right() + 8.0);
    let span = |a: i64, b: i64, y0: f32, y1: f32| {
        let x0 = x(a).clamp(edges.0, edges.1);
        let x1 = x(b + 1).clamp(edges.0, edges.1).max(x0 + 1.0);
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    };
    let track = rect.top() + RULER;
    let a_top = track + if d.b.is_some() { B_ROW } else { 0.0 };
    let clipped = |a: i64, b: i64| (b >= d.first && a <= d.last).then(|| (a.max(d.first), b.min(d.last)));

    // Ruler: ticks and labels; the labelled ticks go on faintly through the rows below.
    p.rect_filled(Rect::from_min_max(rect.min, pos2(rect.right(), track)), 0.0, theme::PANEL_BG);
    let font = FontId::monospace(10.0);
    let chars = match d.scale {
        Scale::Frames => d.last.to_string().len().max(3),
        Scale::Tc { .. } => 11,
    };
    let label_w = ui.fonts_mut(|f| f.glyph_width(&font, '0')) * chars as f32 + 14.0;
    let per_px = vspan / width;
    for t in ruler::ticks(&d.scale, v0.floor() as i64, (v0 + vspan).ceil() as i64, label_w as f64 * per_px, 5.0 * per_px) {
        let tx = x(t.frame);
        if t.frame < d.first || t.frame > d.last {
            continue;
        }
        let len = if t.label.is_some() { RULER } else if t.half { 7.0 } else { 4.0 };
        if let Some(label) = t.label {
            p.line_segment([pos2(tx, track), pos2(tx, rect.bottom())], Stroke::new(1.0, theme::BORDER_SUBTLE));
            p.text(pos2(tx + 3.0, track - 1.0), Align2::LEFT_BOTTOM, label, font.clone(), theme::TEXT_WEAK);
        }
        p.line_segment([pos2(tx, rect.top()), pos2(tx, rect.top() + len)], Stroke::new(1.0, theme::BORDER_STRONG));
    }
    // Zoomed: which part of the whole is shown.
    if vspan < n {
        let x0 = rect.left() + ((v0 - first) / n * width) as f32;
        let w = ((vspan / n * width) as f32).max(8.0);
        let x0 = x0.min(rect.right() - w);
        p.rect_filled(Rect::from_min_size(pos2(x0, rect.top()), vec2(w, 3.0)), 1.0, theme::TEXT_MUTED);
    }
    p.line_segment([pos2(rect.left(), track), pos2(rect.right(), track)], Stroke::new(1.0, theme::BORDER_SUBTLE));

    // B: where it has frames (dark orange), what is in RAM (orange) and missing (red).
    if let Some(b) = &d.b {
        let (y0, y1) = (track + 2.0, track + B_ROW - 2.0);
        if let Some((a, z)) = b.extent.and_then(|(a, z)| clipped(a, z)) {
            p.rect_filled(span(a, z, y0, y1), 0.0, theme::COMPARE_B_DIM);
        }
        for (list, color) in [(b.cached, theme::COMPARE_B), (b.missing, theme::STATUS_ALERT)] {
            let mut v = list.to_vec();
            v.sort_unstable();
            v.dedup();
            for (a, z) in runs(&v).filter_map(|(a, z)| clipped(a, z)) {
                p.rect_filled(span(a, z, y0, y1), 0.0, color);
            }
        }
        p.line_segment([pos2(rect.left(), a_top), pos2(rect.right(), a_top)], Stroke::new(1.0, theme::BORDER_SUBTLE));
        p.text(pos2(rect.left() + 4.0, track + B_ROW * 0.5), Align2::LEFT_CENTER, "B", FontId::monospace(9.5), theme::COMPARE_B.gamma_multiply(0.75));
        p.text(pos2(rect.left() + 4.0, a_top + 11.0), Align2::LEFT_CENTER, "A", FontId::monospace(9.5), theme::TEXT_WEAK);
    }

    // On the SSD: a thin blue line above the green RAM-cache line.
    for &(a, b) in d.ssd {
        if b >= d.first && a <= d.last {
            p.rect_filled(span(a.max(d.first), b.min(d.last), rect.bottom() - 9.0, rect.bottom() - 7.0), 0.0, theme::CACHE_SSD);
        }
    }
    let mut cached = d.cached.to_vec();
    cached.sort_unstable();
    for (a, b) in runs(&cached) {
        p.rect_filled(span(a, b, rect.bottom() - 6.0, rect.bottom() - 1.0), 0.0, theme::CACHE_RAM);
    }
    let mut missing = d.missing.to_vec();
    missing.sort_unstable();
    missing.dedup();
    for (a, b) in runs(&missing) {
        if b >= d.first && a <= d.last {
            p.rect_filled(span(a, b, a_top + 1.0, a_top + 6.0), 0.0, theme::STATUS_ALERT);
        }
    }

    let mut failed = d.failed.to_vec();
    failed.sort_unstable();
    for (a, b) in runs(&failed) {
        if b >= d.first && a <= d.last {
            p.rect_filled(span(a, b, a_top + 1.0, a_top + 6.0), 0.0, theme::UNREADABLE);
        }
    }

    // Markers: ticks across the top of A's row, a thin bar under them for a range.
    for m in d.marks.iter().filter(|m| m.end >= d.first && m.start <= d.last) {
        let [r, g, b] = m.rgb;
        if m.end > m.start {
            p.rect_filled(span(m.start.max(d.first), m.end.min(d.last), a_top + 8.0, a_top + 11.0), 0.0, Color32::from_rgba_unmultiplied(r, g, b, 150));
        }
        let x0 = x(m.start.max(d.first));
        p.rect_filled(Rect::from_min_max(pos2(x0, a_top), pos2(x0 + 3.0, a_top + 8.0)), 0.0, Color32::from_rgb(r, g, b));
    }

    if let Some((i, o)) = d.range {
        // Dim what lies outside the play range and mark its ends with inward brackets.
        let shade = theme::OVERLAY_SHADE;
        if i > d.first {
            p.rect_filled(span(d.first, i - 1, rect.top(), rect.bottom()), 0.0, shade);
        }
        if o < d.last {
            p.rect_filled(span(o + 1, d.last, rect.top(), rect.bottom()), 0.0, shade);
        }
        let mark = Stroke::new(2.0, theme::ACCENT_GOLD);
        let xi = x(i);
        let xo = x(o + 1);
        p.line_segment([pos2(xi, rect.top()), pos2(xi, rect.bottom())], mark);
        p.line_segment([pos2(xi, rect.top() + 1.0), pos2(xi + 5.0, rect.top() + 1.0)], mark);
        p.line_segment([pos2(xi, rect.bottom() - 1.0), pos2(xi + 5.0, rect.bottom() - 1.0)], mark);
        p.line_segment([pos2(xo, rect.top()), pos2(xo, rect.bottom())], mark);
        p.line_segment([pos2(xo - 5.0, rect.top() + 1.0), pos2(xo, rect.top() + 1.0)], mark);
        p.line_segment([pos2(xo - 5.0, rect.bottom() - 1.0), pos2(xo, rect.bottom() - 1.0)], mark);
    }

    // Hover preview: hairline and frame/cache/marker readout so scrubbing is never blind.
    if resp.hovered()
        && let Some(pos) = resp.hover_pos()
    {
        p.line_segment([pos2(pos.x, rect.top()), pos2(pos.x, rect.bottom())], Stroke::new(1.0, theme::HAIRLINE));
        let hf = frame_at(pos.x);
        let mut tip = format!("Frame {hf}");
        if let Some((f, tc, fps)) = d.tc {
            tip += &format!("  ·  TC {}", tc.offset(hf - f, fps));
        }
        if missing.binary_search(&hf).is_ok() {
            tip += "  ·  missing";
        } else if failed.binary_search(&hf).is_ok() {
            tip += "  ·  cannot be read";
        } else if cached.binary_search(&hf).is_ok() {
            tip += "  ·  in RAM";
        } else if d.ssd.iter().any(|&(a, b)| hf >= a && hf <= b) {
            tip += "  ·  on SSD";
        }
        let mut shown_marks = 0usize;
        for m in d.marks.iter().filter(|m| m.end >= d.first && m.start <= d.last) {
            let x0 = x(m.start.max(d.first));
            let x1 = if m.end > m.start { x(m.end.min(d.last) + 1).max(x0 + 5.0) } else { x0 + 5.0 };
            if (hf >= m.start && hf <= m.end) || (pos.x >= x0 - 3.0 && pos.x <= x1) {
                tip.push('\n');
                tip.push_str(&m.label);
                shown_marks += 1;
                if shown_marks >= 3 {
                    break;
                }
            }
        }
        // At the pointer: the bar is as wide as the window, so a tooltip at its edge is far away.
        resp.clone().on_hover_text_at_pointer(tip);
    }

    // B's playhead: orange, on B's row, under the ruler.
    if let Some(bp) = d.b.as_ref().and_then(|b| b.playhead).filter(|f| (d.first..=d.last).contains(f)) {
        let bx = span(bp, bp, track, track + B_ROW).center().x;
        let orange = theme::COMPARE_B;
        p.line_segment([pos2(bx, track - 4.0), pos2(bx, track + B_ROW)], Stroke::new(2.0, orange));
        p.add(Shape::convex_polygon(vec![pos2(bx - 4.0, track - 5.0), pos2(bx + 4.0, track - 5.0), pos2(bx, track)], orange, Stroke::NONE));
    }
    let ph = span(d.current, d.current, rect.top(), rect.bottom());
    let cx = ph.center().x;
    p.rect_filled(ph, 0.0, Color32::from_white_alpha(55));
    p.line_segment([pos2(cx, rect.top()), pos2(cx, rect.bottom())], Stroke::new(1.5, theme::TEXT_STRONG));
    // A small cap makes the playhead easy to spot across a wide 4K bar.
    p.add(Shape::convex_polygon(vec![pos2(cx - 4.0, rect.top()), pos2(cx + 4.0, rect.top()), pos2(cx, rect.top() + 5.0)], theme::TEXT_STRONG, Stroke::NONE));
    p.rect_stroke(rect, 3.0, Stroke::new(1.0, theme::BORDER_STRONG), StrokeKind::Inside);

    let primary = ui.input(|i| i.pointer.primary_down());
    if ((resp.is_pointer_button_down_on() && primary) || resp.clicked())
        // The first click of a double click went to the frame; the zoom is another one by now.
        && !resp.double_clicked()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        // A press on B's row moves B's playhead, for the whole drag.
        let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
        let on_b = d.b.as_ref().is_some_and(|b| b.playhead.is_some()) && origin.y >= track && origin.y < track + B_ROW;
        let f = frame_at(pos.x);
        return Some(if on_b { Pick::B(f) } else { Pick::A(f) });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{TimelineView, runs};

    #[test]
    fn zoom_keeps_the_pointer_and_stays_inside() {
        let mut v = TimelineView::default();
        v.zoom_by(0.5, 0.25, 100.0, 1000.0);
        assert_eq!(v.get(100.0, 1000.0), (225.0, 500.0));
        v.pan(1e6, 100.0, 1000.0);
        assert_eq!(v.get(100.0, 1000.0), (600.0, 500.0));
        v.zoom_by(1e-9, 1.0, 100.0, 1000.0);
        assert_eq!(v.get(100.0, 1000.0), (1090.0, 10.0));
        v.zoom_by(1e9, 0.5, 100.0, 1000.0);
        assert_eq!(v.zoom, None);
    }

    #[test]
    fn follows_the_playhead_only_when_it_moves() {
        let mut v = TimelineView { zoom: Some((0.0, 100.0)), last_current: None };
        v.follow(50, 0.0, 1000.0);
        assert_eq!(v.zoom, Some((0.0, 100.0)));
        v.follow(100, 0.0, 1000.0);
        assert_eq!(v.zoom, Some((90.5, 100.0)), "next page");
        v.pan(300.0, 0.0, 1000.0);
        v.follow(100, 0.0, 1000.0);
        assert_eq!(v.zoom, Some((390.5, 100.0)), "looking elsewhere");
        v.follow(900, 0.0, 1000.0);
        assert_eq!(v.zoom, Some((850.5, 100.0)), "centred after a jump");
    }

    #[test]
    fn run_detection() {
        let v: Vec<_> = runs(&[1, 2, 3, 5, 7, 8]).collect();
        assert_eq!(v, vec![(1, 3), (5, 5), (7, 8)]);
    }
}
