//! Marquee: measure a rectangle in image pixels (size, offset, aspect), e.g. the picture area
//! inside an overscan.
//!
//! The rectangle always lies on whole image pixels: its edges snap to the pixel boundary nearest
//! the pointer at any zoom. Left drag draws (Shift locks the aspect to the chosen preset), edges
//! and corners can be dragged, Ctrl+drag moves it, Esc clears it (middle drag pans). It is kept
//! in image coordinates, so it stays put while stepping and playing.

use egui::{CursorIcon, FontId, Painter, Pos2, Rect, Stroke, Vec2, pos2, vec2};

use crate::theme;
use crate::tool::{ToolInput, ToolView, ViewerTool};

/// A rectangle of whole image pixels: `w` x `h` pixels starting at (`x`, `y`). Never empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PxRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Pixel boundary nearest to `v`, inside `0..=max`.
fn boundary(v: f32, max: u32) -> u32 {
    if v.is_nan() { 0 } else { (v.round().max(0.0) as u32).min(max) }
}

/// Span between two boundaries, at least one pixel, inside `0..=max`.
fn span(a: u32, b: u32, max: u32) -> (u32, u32) {
    let (lo, hi) = (a.min(b), a.max(b));
    if hi > lo {
        (lo, hi - lo)
    } else if lo < max {
        (lo, 1)
    } else {
        (max.saturating_sub(1), 1)
    }
}

impl PxRect {
    /// The rectangle between two image positions (dragged corners), snapped to pixel boundaries.
    pub fn from_drag(a: Vec2, b: Vec2, iw: u32, ih: u32) -> PxRect {
        let (x, w) = span(boundary(a.x, iw), boundary(b.x, iw), iw);
        let (y, h) = span(boundary(a.y, ih), boundary(b.y, ih), ih);
        PxRect { x, y, w, h }
    }

    /// As a rectangle in image pixel coordinates.
    pub fn to_rect(self) -> Rect {
        Rect::from_min_size(pos2(self.x as f32, self.y as f32), vec2(self.w as f32, self.h as f32))
    }

    /// Does it lie inside an image of `iw` x `ih`?
    pub fn fits(self, iw: u32, ih: u32) -> bool {
        self.x + self.w <= iw && self.y + self.h <= ih
    }

    /// Width / height as shown, i.e. with the pixel aspect applied.
    pub fn display_aspect(&self, par: f64) -> f64 {
        self.w as f64 * par / self.h as f64
    }

    /// Distance from each image edge: (left, right, top, bottom).
    pub fn margins(&self, iw: u32, ih: u32) -> (u32, u32, u32, u32) {
        (self.x, iw.saturating_sub(self.x + self.w), self.y, ih.saturating_sub(self.y + self.h))
    }

    /// Clamp into an image of `iw` x `ih` (after edits, or when the image size changes).
    pub fn clamp_to(self, iw: u32, ih: u32) -> Option<PxRect> {
        if iw == 0 || ih == 0 {
            return None;
        }
        let w = self.w.clamp(1, iw);
        let h = self.h.clamp(1, ih);
        Some(PxRect { x: self.x.min(iw - w), y: self.y.min(ih - h), w, h })
    }

    /// Largest rectangle of display aspect `aspect`, centred inside this one.
    pub fn fit_aspect(&self, aspect: f64, par: f64) -> PxRect {
        let r = aspect / par; // in stored pixels
        let (w, h) = if self.w as f64 / self.h as f64 > r {
            (((self.h as f64 * r).round() as u32).clamp(1, self.w), self.h)
        } else {
            (self.w, ((self.w as f64 / r).round() as u32).clamp(1, self.h))
        };
        PxRect { x: self.x + (self.w - w) / 2, y: self.y + (self.h - h) / 2, w, h }
    }

    /// One line for the clipboard, e.g. `3412 x 2490 +158 +0  aspect 1.370 (1.37 +0.0%)`.
    pub fn describe(&self, par: f64, standards: &[f64]) -> String {
        let a = self.display_aspect(par);
        let mut s = format!("{} x {} +{} +{}  aspect {a:.3}", self.w, self.h, self.x, self.y);
        if let Some((n, pct)) = nearest_standard(a, standards) {
            s += &format!(" ({n:.2} {pct:+.1}%)");
        }
        if par != 1.0 {
            s += &format!("  pixel aspect {par:.4}");
        }
        s
    }
}

/// The label on the marquee: size, offset and the exact aspect of that size, e.g.
/// `3457 x 2464 +410 +420   1.4030:1`. No nearest standard here: on the image it read as the
/// measured aspect (the marquee panel and Ctrl+C still give it).
pub fn live_label(r: PxRect, par: f64) -> String {
    let a = r.display_aspect(par);
    let mut s = format!("{} x {} +{} +{}   {a:.4}:1", r.w, r.h, r.x, r.y);
    if par != 1.0 {
        s += &format!("   (pixel aspect {par:.4})");
    }
    s
}

/// The standard aspect closest to `aspect` and the difference in percent.
pub fn nearest_standard(aspect: f64, standards: &[f64]) -> Option<(f64, f64)> {
    standards
        .iter()
        .copied()
        .filter(|s| *s > 0.0)
        .min_by(|a, b| (aspect / a).ln().abs().total_cmp(&(aspect / b).ln().abs()))
        .map(|s| (s, (aspect / s - 1.0) * 100.0))
}

/// Drawing with the aspect locked: from boundary `anchor` towards `cursor`, the largest
/// rectangle of display aspect `aspect` the drag covers, kept inside the image.
pub fn constrained(anchor: Vec2, cursor: Vec2, aspect: f64, par: f64, iw: u32, ih: u32) -> PxRect {
    let (ax, ay) = (boundary(anchor.x, iw) as f64, boundary(anchor.y, ih) as f64);
    let r = aspect / par;
    let (dx, dy) = (cursor.x as f64 - ax, cursor.y as f64 - ay);
    let (mut w, mut h) = (dx.abs(), dy.abs());
    if h == 0.0 || w / h > r {
        h = w / r;
    } else {
        w = h * r;
    }
    let max_w = if dx < 0.0 { ax } else { iw as f64 - ax };
    let max_h = if dy < 0.0 { ay } else { ih as f64 - ay };
    if w > max_w {
        (w, h) = (max_w, max_w / r);
    }
    if h > max_h {
        (w, h) = (max_h * r, max_h);
    }
    let (w, h) = ((w.round() as u32).max(1), (h.round() as u32).max(1));
    let x = if dx < 0.0 { ax as u32 - w.min(ax as u32) } else { ax as u32 };
    let y = if dy < 0.0 { ay as u32 - h.min(ay as u32) } else { ay as u32 };
    PxRect { x, y, w, h }.clamp_to(iw, ih).expect("image is not empty")
}

/// Which edges a drag moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Edges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl Edges {
    fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }

    fn cursor(self) -> CursorIcon {
        match (self.left || self.right, self.top || self.bottom) {
            (true, true) if (self.left && self.top) || (self.right && self.bottom) => CursorIcon::ResizeNwSe,
            (true, true) => CursorIcon::ResizeNeSw,
            (true, false) => CursorIcon::ResizeHorizontal,
            _ => CursorIcon::ResizeVertical,
        }
    }
}

/// Edges of `screen` (the marquee on screen) within grabbing distance of `p`.
pub fn hit(screen: Rect, p: Pos2) -> Option<Edges> {
    const T: f32 = 6.0;
    let near = |a: f32, b: f32| (a - b).abs() <= T;
    let in_x = p.x >= screen.min.x - T && p.x <= screen.max.x + T;
    let in_y = p.y >= screen.min.y - T && p.y <= screen.max.y + T;
    let mut e = Edges {
        left: in_y && near(p.x, screen.min.x),
        right: in_y && near(p.x, screen.max.x),
        top: in_x && near(p.y, screen.min.y),
        bottom: in_x && near(p.y, screen.max.y),
    };
    // A tiny marquee: both sides are near; take the closer one.
    if e.left && e.right {
        let left_closer = (p.x - screen.min.x).abs() < (p.x - screen.max.x).abs();
        (e.left, e.right) = (left_closer, !left_closer);
    }
    if e.top && e.bottom {
        let top_closer = (p.y - screen.min.y).abs() < (p.y - screen.max.y).abs();
        (e.top, e.bottom) = (top_closer, !top_closer);
    }
    e.any().then_some(e)
}

/// Move the dragged `edges` of `r` to the boundary nearest `cursor`, keeping at least one pixel.
pub fn resize(r: PxRect, edges: Edges, cursor: Vec2, iw: u32, ih: u32) -> PxRect {
    let (mut x0, mut x1, mut y0, mut y1) = (r.x, r.x + r.w, r.y, r.y + r.h);
    let (bx, by) = (boundary(cursor.x, iw), boundary(cursor.y, ih));
    if edges.left {
        x0 = bx.min(x1 - 1);
    }
    if edges.right {
        x1 = bx.max(x0 + 1);
    }
    if edges.top {
        y0 = by.min(y1 - 1);
    }
    if edges.bottom {
        y1 = by.max(y0 + 1);
    }
    PxRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
}

enum Drag {
    New { anchor: Vec2 },
    Resize { edges: Edges, orig: PxRect },
    Move { start: Vec2, orig: PxRect },
}

pub struct Marquee {
    pub rect: Option<PxRect>,
    drag: Option<Drag>,
    /// Standard aspects (display) for "nearest" and for Shift-drawing.
    pub aspects: Vec<f64>,
    /// Index into `aspects` used while Shift is held.
    pub preset: usize,
    /// Whether the overlay is drawn (hiding it keeps the marquee; drawing a new one shows it).
    pub visible: bool,
}

impl Marquee {
    pub fn new(aspects: Vec<f64>) -> Marquee {
        Marquee { rect: None, drag: None, aspects, preset: 0, visible: true }
    }

    pub fn preset_aspect(&self) -> Option<f64> {
        self.aspects.get(self.preset).copied()
    }

    /// Drop the marquee if it no longer fits the image (e.g. a new sequence of another size).
    pub fn fit_image(&mut self, iw: u32, ih: u32) {
        if let Some(r) = self.rect
            && (r.x + r.w > iw || r.y + r.h > ih)
        {
            self.rect = None;
        }
    }
}

impl ViewerTool for Marquee {
    fn input(&mut self, v: &ToolView, resp: &egui::Response, i: &ToolInput) -> bool {
        let (iw, ih) = (v.width, v.height);
        // A hidden marquee cannot be grabbed (drawing a new one, or Ctrl+drag, shows it).
        let screen = self.rect.filter(|_| self.visible).map(|r| v.screen_rect(r));
        // Pointer shape: what a left drag starting here would do (plain drawing keeps the
        // default arrow, so the wipe line's own pointer shows through).
        if self.drag.is_none()
            && let Some(p) = resp.hover_pos()
        {
            let icon = if i.modifiers.ctrl && self.rect.is_some() {
                Some(CursorIcon::Move)
            } else if i.modifiers.shift || i.modifiers.ctrl {
                Some(CursorIcon::Crosshair)
            } else {
                screen.and_then(|s| hit(s, p)).map(Edges::cursor)
            };
            if let Some(icon) = icon {
                resp.ctx.set_cursor_icon(icon);
            }
        }

        // Left drag draws (Shift: at the preset aspect), on an edge or corner resizes; Ctrl+drag
        // anywhere moves the whole marquee. Other buttons are left to the viewer (panning).
        if resp.drag_started_by(egui::PointerButton::Primary) {
            let start = i.press_origin.or(resp.interact_pointer_pos());
            if let Some(start) = start {
                let img = v.to_image(start);
                let edges = screen.and_then(|s| hit(s, start));
                self.visible = true;
                self.drag = Some(match (self.rect, edges) {
                    (Some(r), _) if i.modifiers.ctrl => Drag::Move { start: img, orig: r },
                    (Some(r), Some(e)) if !i.modifiers.shift => Drag::Resize { edges: e, orig: r },
                    _ => Drag::New { anchor: img },
                });
            }
        }

        if let (Some(d), Some(p)) = (&self.drag, resp.interact_pointer_pos()) {
            let cur = v.to_image(p);
            self.rect = Some(match *d {
                Drag::New { anchor } => match self.preset_aspect().filter(|_| i.modifiers.shift) {
                    Some(a) => constrained(anchor, cur, a, v.par, iw, ih),
                    None => PxRect::from_drag(anchor, cur, iw, ih),
                },
                Drag::Resize { edges, orig } => resize(orig, edges, cur, iw, ih),
                Drag::Move { start, orig } => {
                    let d = cur - start;
                    let x = (orig.x as f32 + d.x).round().clamp(0.0, (iw - orig.w) as f32) as u32;
                    let y = (orig.y as f32 + d.y).round().clamp(0.0, (ih - orig.h) as f32) as u32;
                    PxRect { x, y, ..orig }
                }
            });
        }
        let used = self.drag.is_some();
        if resp.drag_stopped() || !resp.dragged() {
            self.drag = None;
        }
        used
    }

    fn draw(&self, v: &ToolView, painter: &Painter) {
        let Some(r) = self.rect.filter(|_| self.visible) else { return };
        let s = v.screen_rect(r);
        let visible = v.place.visible();
        // Darken the image outside the marquee.
        let shade = theme::OVERLAY_SHADE;
        for band in [
            Rect::from_min_max(visible.min, pos2(visible.max.x, s.min.y)),
            Rect::from_min_max(pos2(visible.min.x, s.max.y), visible.max),
            Rect::from_min_max(pos2(visible.min.x, s.min.y), pos2(s.min.x, s.max.y)),
            Rect::from_min_max(pos2(s.max.x, s.min.y), pos2(visible.max.x, s.max.y)),
        ] {
            let band = band.intersect(visible);
            if band.is_positive() {
                painter.rect_filled(band, 0.0, shade);
            }
        }
        painter.rect_stroke(s, 0.0, Stroke::new(3.0, theme::OVERLAY_STROKE_SHADOW), egui::StrokeKind::Middle);
        painter.rect_stroke(s, 0.0, Stroke::new(1.0, theme::ACCENT_GOLD), egui::StrokeKind::Middle);

        let label = live_label(r, v.par);
        let font = FontId::monospace(13.0);
        let galley = painter.layout_no_wrap(label, font, theme::ACCENT_TEXT);
        // Above the box if there is room, else just inside it; clamped horizontally to the viewer.
        let above = s.min.y - galley.size().y - 6.0 >= v.place.viewer.min.y;
        let at = if above { s.min + vec2(0.0, -galley.size().y - 4.0) } else { s.min + vec2(4.0, 4.0) };
        let min_x = v.place.viewer.min.x + 4.0;
        let max_x = (v.place.viewer.max.x - galley.size().x - 4.0).max(min_x);
        let at = pos2(at.x.clamp(min_x, max_x), at.y);
        let pill = Rect::from_min_size(at, galley.size()).expand(3.0);
        painter.rect_filled(pill, 3.0, theme::OVERLAY_BG);
        painter.rect_stroke(pill, 3.0, Stroke::new(1.0, theme::OVERLAY_BORDER), egui::StrokeKind::Inside);
        painter.galley(at, galley, theme::ACCENT_TEXT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn drag_snaps_to_nearest_boundaries() {
        // Corners at 10.4 and 20.6 snap to 10 and 21, in either drag direction.
        assert_eq!(PxRect::from_drag(vec2(10.4, 5.2), vec2(20.6, 9.9), 100, 50), r(10, 5, 11, 5));
        assert_eq!(PxRect::from_drag(vec2(20.6, 9.9), vec2(10.4, 5.2), 100, 50), r(10, 5, 11, 5));
        // Outside the image: clamped.
        assert_eq!(PxRect::from_drag(vec2(-30.0, -1.0), vec2(500.0, 80.0), 100, 50), r(0, 0, 100, 50));
        // No movement: one pixel, also at the far edge.
        assert_eq!(PxRect::from_drag(vec2(3.0, 3.0), vec2(3.2, 3.1), 100, 50), r(3, 3, 1, 1));
        assert_eq!(PxRect::from_drag(vec2(100.0, 50.0), vec2(100.0, 50.0), 100, 50), r(99, 49, 1, 1));
    }

    #[test]
    fn snapping_is_independent_of_zoom() {
        // The same image point reached through different zooms and pans gives the same pixels.
        for zoom in [0.07f32, 0.33, 1.0, 2.0, 8.0, 31.0] {
            for pan in [vec2(0.0, 0.0), vec2(-123.4, 56.7)] {
                let screen_of = |px: Vec2| pos2(40.0, 30.0) + pan + px * zoom;
                let image_of = |p: Pos2| (p - pos2(40.0, 30.0) - pan) / zoom;
                let a = image_of(screen_of(vec2(158.3, 0.2)));
                let b = image_of(screen_of(vec2(3569.6, 2479.7)));
                assert_eq!(PxRect::from_drag(a, b, 3728, 2480), r(158, 0, 3412, 2480), "zoom {zoom}");
            }
        }
    }

    #[test]
    fn aspect_margins_and_text() {
        let m = r(158, 0, 3412, 2480);
        assert!((m.display_aspect(1.0) - 1.3758).abs() < 1e-4);
        assert_eq!(m.margins(3728, 2480), (158, 158, 0, 0));
        let std = [1.33, 1.37, 1.66, 1.78, 1.85, 2.39];
        assert_eq!(m.describe(1.0, &std), "3412 x 2480 +158 +0  aspect 1.376 (1.37 +0.4%)");
        // Anamorphic 2:1 pixels: 1828 x 1556 stored shows as 2.35.
        let a = r(0, 0, 1828, 1556);
        assert!((a.display_aspect(2.0) - 2.3496).abs() < 1e-4);
        assert_eq!(a.describe(2.0, &std), "1828 x 1556 +0 +0  aspect 2.350 (2.39 -1.7%)  pixel aspect 2.0000");
    }

    #[test]
    fn live_label_is_the_exact_aspect() {
        assert_eq!(live_label(r(378, 401, 3513, 2533), 1.0), "3513 x 2533 +378 +401   1.3869:1");
        assert_eq!(live_label(r(0, 0, 1828, 1556), 2.0), "1828 x 1556 +0 +0   2.3496:1   (pixel aspect 2.0000)");
    }

    #[test]
    fn nearest_standard_by_ratio() {
        let std = [1.33, 1.37, 1.66, 1.78, 1.85, 2.39];
        assert_eq!(nearest_standard(1.36, &std).unwrap().0, 1.37);
        assert_eq!(nearest_standard(1.75, &std).unwrap().0, 1.78);
        assert_eq!(nearest_standard(3.0, &std).unwrap().0, 2.39);
        assert!(nearest_standard(1.5, &[]).is_none());
    }

    #[test]
    fn constrained_drawing_keeps_the_aspect_and_the_image() {
        // 1.85 from (100, 100) dragging right/down: width wins when the drag is wide.
        let c = constrained(vec2(100.0, 100.0), vec2(1950.0, 300.0), 1.85, 1.0, 4096, 3112);
        assert_eq!((c.x, c.y, c.w), (100, 100, 1850));
        assert!((c.display_aspect(1.0) - 1.85).abs() < 1e-3);
        // Dragging up/left from near the corner: limited by the image edge.
        let c = constrained(vec2(200.0, 50.0), vec2(-500.0, -500.0), 2.39, 1.0, 4096, 3112);
        // The 50 px above the anchor limit it: 50 high, 2.39 x 50 = 120 wide, ending at the anchor.
        assert_eq!(c, r(80, 0, 120, 50));
        // Anamorphic: display aspect 2.39 with 2:1 pixels is 1.195 stored.
        let c = constrained(vec2(0.0, 0.0), vec2(1195.0, 1000.0), 2.39, 2.0, 4096, 3112);
        assert!((c.display_aspect(2.0) - 2.39).abs() < 2e-3, "{c:?}");
    }

    #[test]
    fn fit_aspect_inside() {
        let m = r(158, 0, 3412, 2480);
        let f = m.fit_aspect(1.85, 1.0);
        assert_eq!((f.w, f.h), (3412, 1844));
        assert_eq!((f.x, f.y), (158, 318));
        let f = m.fit_aspect(1.33, 1.0);
        assert_eq!((f.w, f.h), (3298, 2480));
        assert_eq!(f.x, 158 + (3412 - 3298) / 2);
    }

    #[test]
    fn hit_and_resize() {
        let s = Rect::from_min_max(pos2(100.0, 100.0), pos2(300.0, 200.0));
        assert_eq!(hit(s, pos2(103.0, 150.0)), Some(Edges { left: true, ..Default::default() }));
        assert_eq!(hit(s, pos2(298.0, 204.0)), Some(Edges { right: true, bottom: true, ..Default::default() }));
        assert_eq!(hit(s, pos2(200.0, 150.0)), None);
        assert_eq!(hit(s, pos2(90.0, 150.0)), None);
        // Tiny marquee: the closer edge only.
        let t = Rect::from_min_max(pos2(100.0, 100.0), pos2(104.0, 104.0));
        let e = hit(t, pos2(101.0, 103.5)).unwrap();
        assert!(e.left && !e.right && e.bottom && !e.top);

        let m = r(10, 10, 20, 20);
        let left = Edges { left: true, ..Default::default() };
        assert_eq!(resize(m, left, vec2(4.6, 0.0), 100, 100), r(5, 10, 25, 20));
        // Dragging an edge past the other one stops one pixel short.
        assert_eq!(resize(m, left, vec2(80.0, 0.0), 100, 100), r(29, 10, 1, 20));
        let br = Edges { right: true, bottom: true, ..Default::default() };
        assert_eq!(resize(m, br, vec2(500.0, 41.2), 100, 100), r(10, 10, 90, 31));
    }

    #[test]
    fn clamp_and_fit_image() {
        assert_eq!(r(90, 0, 20, 10).clamp_to(100, 100), Some(r(80, 0, 20, 10)));
        assert_eq!(r(0, 0, 500, 10).clamp_to(100, 100), Some(r(0, 0, 100, 10)));
        let mut m = Marquee::new(vec![1.85]);
        m.rect = Some(r(3000, 0, 700, 2480));
        m.fit_image(3728, 2480);
        assert!(m.rect.is_some());
        m.fit_image(2048, 1556);
        assert!(m.rect.is_none());
    }
}
