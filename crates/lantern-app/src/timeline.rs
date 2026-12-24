//! Timeline bar: frames in RAM (green) and on the SSD cache (blue), missing and unreadable frames, in/out range,
//! playhead and scrubbing, under a ruler of frame numbers or timecode.
//!
//! The wheel zooms around the pointer, Shift+wheel or a middle-button drag moves along, a double
//! click shows everything again. Zoomed in, the view follows the playhead when it moves out.

use lantern_core::{Gaps, Timecode};
use egui::{Align2, Color32, CursorIcon, FontId, PointerButton, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, pos2, vec2};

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
    pub missing: &'a Gaps,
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
    pub missing: &'a Gaps,
    /// The A frames B covers (first, last), once B is listed; outside it A has no B frame.
    pub extent: Option<(i64, i64)>,
    /// B's own playhead on its row (A's playhead plus the offset).
    pub playhead: Option<i64>,
}

/// What the pointer did on the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// A frame picked on A's rows.
    A(i64),
    /// A frame picked on B's row: B's playhead goes there.
    B(i64),
    /// B's handle dragged to this frame of its row: B moves alone, A stays.
    MoveB(i64),
    /// Double click on B's handle: back to where the sync puts it.
    LineUpB,
}

/// B's handle being dragged.
#[derive(Clone, Copy, Debug)]
struct Grab {
    /// Where B's playhead is, in frames with the fraction.
    at: f64,
    /// ... and how far that is from the pointer, so the handle does not jump when it is caught.
    from_pointer: f64,
}

impl Grab {
    /// The pointer is over frame `pointer` and moved `dx` points since the last time. `fine`:
    /// [`FINE`] points for each frame, however many frames a point of the bar holds.
    fn moved(&mut self, pointer: f64, dx: f64, per_px: f64, fine: bool) -> i64 {
        if fine {
            self.at += dx * per_px.min(1.0 / FINE);
            self.from_pointer = self.at - pointer;
        } else {
            self.at = pointer + self.from_pointer;
        }
        self.at.floor() as i64
    }
}

/// Points for one frame when B's handle is dragged with Shift.
const FINE: f64 = 6.0;

/// Height of B's row (compare mode), under the ruler; A's marks sit below it.
const B_ROW: f32 = 20.0;

/// Width of the A and B handles.
const HANDLE: f32 = 18.0;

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
    /// B's handle, while it is dragged.
    b_grab: Option<Grab>,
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
    // Scrubbing at (or past) an end of a zoomed bar moves along.
    if view.zoom.is_some()
        && resp.dragged_by(PointerButton::Primary)
        && !(view.b_grab.is_some() && ui.input(|i| i.modifiers.shift))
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

    // B's handle: on its own row, held at the bar's end when B's playhead is outside the part shown.
    let row_b = rect.top() + RULER..rect.top() + RULER + B_ROW;
    let handle_x = d.b.as_ref().and_then(|b| b.playhead).map(|f| {
        let x = rect.left() as f64 + (f as f64 + 0.5 - v0) / vspan * width;
        (x as f32).clamp(rect.left() + HANDLE * 0.5, rect.right() - HANDLE * 0.5)
    });
    let on_handle = |p: Pos2| handle_x.is_some_and(|x| (p.x - x).abs() <= HANDLE * 0.5 + 4.0 && row_b.contains(&p.y));
    let (pressed, down, fine) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.modifiers.shift));
    if !down {
        view.b_grab = None;
    }
    let mut pick = None;
    let line_up = resp.double_clicked() && resp.interact_pointer_pos().is_some_and(on_handle);
    if line_up {
        view.b_grab = None;
        pick = Some(Pick::LineUpB);
    } else if let (true, Some(pos), Some(at)) = (down && resp.is_pointer_button_down_on(), resp.interact_pointer_pos(), d.b.as_ref().and_then(|b| b.playhead)) {
        let over = |x: f32| v0 + (x - rect.left()) as f64 / width * vspan;
        let pointer = over(pos.x);
        // From where it was pressed: a slow frame can bring the first movement along with it.
        if let (true, Some(origin)) = (pressed, ui.input(|i| i.pointer.press_origin()).filter(|&p| on_handle(p))) {
            view.b_grab = Some(Grab { at: at as f64 + 0.5, from_pointer: at as f64 + 0.5 - over(origin.x) });
        }
        if let Some(g) = &mut view.b_grab {
            let dx = ui.input(|i| i.pointer.delta().x) as f64;
            let to = g.moved(pointer, if pressed { 0.0 } else { dx }, vspan / width, fine);
            // Not so far that no frame of B is left beside A.
            let (lo, hi) = d.b.as_ref().and_then(|b| b.extent).unwrap_or((d.first, d.last));
            let to = to.clamp(lo.min(d.first), hi.max(d.last));
            pick = (to != at).then_some(Pick::MoveB(to));
        }
    }
    let grabbed = view.b_grab.is_some();
    let over_handle = grabbed || (!down && resp.hover_pos().is_some_and(on_handle));

    if grabbed || resp.dragged_by(PointerButton::Middle) {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if over_handle {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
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
        // A strip at the row's lower edge, as A's is, so B's handle stands out from it.
        let (y0, y1) = (a_top - 6.0, a_top - 1.0);
        if let Some((a, z)) = b.extent.and_then(|(a, z)| clipped(a, z)) {
            p.rect_filled(span(a, z, y0, y1), 0.0, theme::COMPARE_B_DIM);
        }
        let mut cached = b.cached.to_vec();
        cached.sort_unstable();
        for (a, z) in runs(&cached).filter_map(|(a, z)| clipped(a, z)) {
            p.rect_filled(span(a, z, y0, y1), 0.0, theme::COMPARE_B);
        }
        for (a, z) in b.missing.runs().iter().filter_map(|&(a, z)| clipped(a, z)) {
            p.rect_filled(span(a, z, y0, y1), 0.0, theme::STATUS_ALERT);
        }
        p.line_segment([pos2(rect.left(), a_top), pos2(rect.right(), a_top)], Stroke::new(1.0, theme::BORDER_SUBTLE));
        if b.playhead.is_none() {
            // A still has no handle: its letter marks the row.
            p.text(pos2(rect.left() + 4.0, track + 7.0), Align2::LEFT_CENTER, "B", FontId::monospace(9.5), theme::COMPARE_B.gamma_multiply(0.75));
        }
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
    for &(a, b) in d.missing.runs() {
        if b >= d.first && a <= d.last {
            p.rect_filled(span(a.max(d.first), b.min(d.last), a_top + 1.0, a_top + 6.0), 0.0, theme::STATUS_ALERT);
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
    if over_handle && !grabbed {
        let off = d.b.as_ref().and_then(|b| b.playhead).map_or(0, |f| f - d.current);
        let now = if off == 0 { "B is lined up with A.".to_string() } else { format!("B is {off:+} from where it lines up with A. Double click: back in line.") };
        resp.clone().on_hover_text_at_pointer(format!("Drag to move B alone; A stays.\nWith Shift: frame by frame.\n{now}"));
    } else if resp.hovered()
        && !grabbed
        && let Some(pos) = resp.hover_pos()
    {
        p.line_segment([pos2(pos.x, rect.top()), pos2(pos.x, rect.bottom())], Stroke::new(1.0, theme::HAIRLINE));
        let hf = frame_at(pos.x);
        let mut tip = format!("Frame {hf}");
        if let Some((f, tc, fps)) = d.tc {
            tip += &format!("  ·  TC {}", tc.offset(hf - f, fps));
        }
        if d.missing.contains(hf) {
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

    let ph = span(d.current, d.current, rect.top(), rect.bottom());
    let cx = ph.center().x;
    p.rect_filled(ph, 0.0, Color32::from_white_alpha(55));
    p.line_segment([pos2(cx, rect.top()), pos2(cx, rect.bottom())], Stroke::new(1.5, theme::TEXT_STRONG));
    let handle = |r: Rect, name: &str, fill: Color32| {
        p.rect_filled(r.expand(1.0), 4.0, theme::SURFACE_WELL);
        p.rect_filled(r, 3.0, fill);
        p.text(r.center(), Align2::CENTER_CENTER, name, FontId::monospace(11.0), theme::SURFACE_WELL);
    };
    if let (Some(b), Some(hx)) = (&d.b, handle_x) {
        // Two playheads: each has a handle with its letter, A's on the ruler, B's on B's row, and
        // the distance between them is written beside B's.
        if (rect.left()..=rect.right()).contains(&cx) {
            let x = cx.clamp(rect.left() + HANDLE * 0.5, rect.right() - HANDLE * 0.5);
            handle(Rect::from_center_size(pos2(x, rect.top() + 7.0), vec2(HANDLE, 13.0)), "A", theme::TEXT_STRONG);
        }
        let orange = if over_handle { theme::COMPARE_B_HOT } else { theme::COMPARE_B };
        let r = Rect::from_center_size(pos2(hx, track + B_ROW * 0.5), vec2(HANDLE, B_ROW - 4.0));
        let off = b.playhead.map_or(0, |f| f - d.current);
        if off != 0 {
            let y = r.center().y;
            let to = cx.clamp(rect.left(), rect.right());
            p.line_segment([pos2(hx, y), pos2(to, y)], Stroke::new(1.5, orange));
            // On the side away from A, unless the bar ends there.
            let text = p.layout_no_wrap(format!("{off:+}"), FontId::monospace(11.0), orange);
            let w = text.size().x + 8.0;
            let right = if off > 0 { r.right() + 3.0 + w <= rect.right() } else { r.left() - 3.0 - w < rect.left() };
            let x0 = if right { r.right() + 3.0 } else { r.left() - 3.0 - w };
            let plate = Rect::from_min_size(pos2(x0, r.top()), vec2(w, r.height()));
            p.rect_filled(plate, 3.0, theme::SURFACE_WELL);
            p.galley(pos2(x0 + 4.0, y - text.size().y * 0.5), text, orange);
        }
        handle(r, "B", orange);
    } else {
        // A small cap makes the playhead easy to spot across a wide 4K bar.
        p.add(Shape::convex_polygon(vec![pos2(cx - 4.0, rect.top()), pos2(cx + 4.0, rect.top()), pos2(cx, rect.top() + 5.0)], theme::TEXT_STRONG, Stroke::NONE));
    }
    p.rect_stroke(rect, 3.0, Stroke::new(1.0, theme::BORDER_STRONG), StrokeKind::Inside);

    if line_up || grabbed {
        return pick;
    }
    if resp.double_clicked() {
        view.zoom = None;
    }
    if ((resp.is_pointer_button_down_on() && down) || resp.clicked())
        // The first click of a double click went to the frame; the zoom is another one by now.
        && !resp.double_clicked()
        && let Some(pos) = resp.interact_pointer_pos()
    {
        // A press on B's row moves B's playhead, for the whole drag.
        let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
        let on_b = d.b.as_ref().is_some_and(|b| b.playhead.is_some()) && row_b.contains(&origin.y);
        // Letting go of B's handle is not a click on its row.
        if resp.clicked() && !down && on_handle(origin) {
            return None;
        }
        let f = frame_at(pos.x);
        return Some(if on_b { Pick::B(f) } else { Pick::A(f) });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut v = TimelineView { zoom: Some((0.0, 100.0)), last_current: None, b_grab: None };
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
    fn b_handle_follows_the_pointer_and_shift_moves_it_slowly() {
        // 50 frames per point; caught 100 frames beside its middle: it does not jump.
        let mut g = Grab { at: 1000.5, from_pointer: 100.0 };
        assert_eq!(g.moved(900.5, 0.0, 50.0, false), 1000);
        assert_eq!(g.moved(1000.5, 2.0, 50.0, false), 1100);
        // With Shift the same way on the bar is a few frames.
        assert_eq!(g.moved(1000.5 + 50.0 * 2.0 * FINE, 2.0 * FINE, 50.0, true), 1102);
        // Shift let go: on from there, without a jump.
        assert_eq!(g.moved(1000.5 + 50.0 * 2.0 * FINE, 0.0, 50.0, false), 1102);
        // Zoomed in further than that, Shift changes nothing.
        let mut g = Grab { at: 10.5, from_pointer: 0.0 };
        assert_eq!(g.moved(11.5, 20.0, 0.05, true), 11);
    }

    /// The bar with A and B of 1000 frames, one point each, driven by pointer events.
    struct Bar {
        ctx: egui::Context,
        view: TimelineView,
        time: f64,
        a: i64,
        b: i64,
        area: egui::Rect,
    }

    impl Bar {
        fn new() -> Self {
            let mut bar = Bar { ctx: egui::Context::default(), view: TimelineView::default(), time: 0.0, a: 500, b: 500, area: egui::Rect::NOTHING };
            bar.frame(vec![], egui::Modifiers::NONE);
            bar
        }

        fn frame(&mut self, mut events: Vec<egui::Event>, modifiers: egui::Modifiers) -> Option<Pick> {
            events.insert(0, egui::Event::ModifiersChanged(modifiers));
            self.time += 0.05;
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 200.0));
            let input = egui::RawInput { screen_rect: Some(screen), time: Some(self.time), events, ..Default::default() };
            let missing = lantern_core::Gaps::default();
            let mut pick = None;
            let mut out = self.ctx.clone().run_ui(input, |ui| {
                self.area = ui.available_rect_before_wrap();
                let b = BTrack { cached: &[], missing: &missing, extent: Some((0, 999)), playhead: Some(self.b) };
                let d = TimelineData {
                    first: 0,
                    last: 999,
                    current: self.a,
                    cached: &[],
                    missing: &missing,
                    failed: &[],
                    range: None,
                    ssd: &[],
                    scale: Scale::Frames,
                    tc: None,
                    b: Some(b),
                    marks: &[],
                };
                pick = show(ui, &mut self.view, &d);
            });
            out.textures_delta.clear();
            // What the window does with it, A and B linked.
            match pick {
                Some(Pick::A(f)) => (self.a, self.b) = (f, self.b + f - self.a),
                Some(Pick::B(f)) => (self.a, self.b) = (self.a + f - self.b, f),
                Some(Pick::MoveB(f)) => self.b = f,
                Some(Pick::LineUpB) => self.b = self.a,
                None => {}
            }
            pick
        }

        /// The middle of a frame, on B's row or on A's.
        fn at(&self, frame: i64, b: bool) -> egui::Pos2 {
            let y = self.area.top() + RULER + if b { B_ROW * 0.5 } else { B_ROW + 14.0 };
            egui::pos2(self.area.left() + (frame as f32 + 0.5) / 1000.0 * self.area.width(), y)
        }

        fn button(&mut self, pos: egui::Pos2, pressed: bool, modifiers: egui::Modifiers) {
            self.frame(vec![egui::Event::PointerMoved(pos)], modifiers);
            self.frame(vec![egui::Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers }], modifiers);
        }

        fn drag(&mut self, from: egui::Pos2, to: egui::Pos2, modifiers: egui::Modifiers) {
            self.button(from, true, modifiers);
            for i in 1..=10 {
                self.frame(vec![egui::Event::PointerMoved(from + (to - from) * (i as f32 / 10.0))], modifiers);
            }
            self.button(to, false, modifiers);
            self.frame(vec![], modifiers);
        }

        fn click(&mut self, pos: egui::Pos2) {
            self.button(pos, true, egui::Modifiers::NONE);
            self.button(pos, false, egui::Modifiers::NONE);
            self.frame(vec![], egui::Modifiers::NONE);
        }
    }

    #[test]
    fn dragging_b_s_handle_moves_b_alone() {
        let mut bar = Bar::new();
        // Caught beside its middle: it neither jumps nor takes A along.
        let grip = bar.at(500, true) + egui::vec2(8.0, 0.0);
        bar.button(grip, true, egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (500, 500));
        bar.button(grip, false, egui::Modifiers::NONE);
        bar.frame(vec![], egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (500, 500), "a press on the handle without moving changes nothing");
        bar.time += 2.0;
        let (from, to) = (bar.at(500, true), bar.at(620, true));
        bar.drag(from, to, egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (500, 620));
        // The pointer may leave the row (and the bar) on the way.
        bar.time += 2.0;
        let (from, to) = (bar.at(620, true), bar.at(480, false) + egui::vec2(0.0, 90.0));
        bar.drag(from, to, egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (500, 480));
        // Press and movement in one slow frame.
        bar.time += 2.0;
        let (from, to) = (bar.at(480, true), bar.at(490, true));
        bar.frame(vec![egui::Event::PointerMoved(from)], egui::Modifiers::NONE);
        let press = egui::Event::PointerButton { pos: from, button: PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE };
        bar.frame(vec![press, egui::Event::PointerMoved(to)], egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (500, 490));
        bar.drag(to, bar.at(480, true), egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (500, 480));
        // Twice clicked: back in line.
        bar.time += 2.0;
        let on = bar.at(480, true);
        bar.click(on);
        bar.click(on);
        assert_eq!((bar.a, bar.b), (500, 500));
        assert!(bar.view.zoom.is_none() && bar.view.b_grab.is_none());
    }

    #[test]
    fn shift_drags_b_frame_by_frame() {
        let mut bar = Bar::new();
        let (from, to) = (bar.at(500, true), bar.at(500, true) + egui::vec2(6.0 * FINE as f32, 0.0));
        bar.drag(from, to, egui::Modifiers::SHIFT);
        assert_eq!(bar.a, 500);
        assert!((505..=506).contains(&bar.b), "{}", bar.b);
    }

    #[test]
    fn the_rows_beside_b_s_handle_work_as_before() {
        let mut bar = Bar::new();
        let on = bar.at(300, true);
        bar.click(on);
        assert_eq!((bar.a, bar.b), (300, 300));
        // A's playhead is caught on its own row, right under B's handle.
        bar.time += 2.0;
        let (from, to) = (bar.at(300, false), bar.at(700, false));
        bar.drag(from, to, egui::Modifiers::NONE);
        assert_eq!((bar.a, bar.b), (700, 700));
    }

    #[test]
    fn run_detection() {
        let v: Vec<_> = runs(&[1, 2, 3, 5, 7, 8]).collect();
        assert_eq!(v, vec![(1, 3), (5, 5), (7, 8)]);
    }
}
