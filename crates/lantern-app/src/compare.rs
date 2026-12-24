//! How A and B are shown together: the mode (A, B, wipe, blend), the wipe line and its
//! tool, the blend opacity, B's placement in A and B's look (LUT, view transform). The pixels are
//! combined on the GPU (`lantern_render::compare`); this file only keeps the settings and turns
//! them into the shader's uniform.

use egui::{CursorIcon, Painter, Pos2, Stroke, Vec2, vec2};
use lantern_render::ViewTransform;
use lantern_render::compare::{BPlace, CompareMode, CompareUniform, DIFF_COLOUR, DIFF_RAW, DIFF_THRESHOLD, Frame, fit_b, wipe_normal};

use crate::marquee::PxRect;
use crate::theme;
use crate::tool::{ToolInput, ToolView, ViewerTool};

/// Screen distance (points) within which a press grabs the wipe line or its handle.
const GRAB: f32 = 7.0;
/// Distance (points) of the rotation handle from the line's centre point.
const HANDLE: f32 = 70.0;

/// The wipe line: a point in A's pixels (`None`: A's centre) and an angle (0: vertical, A left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Wipe {
    pub point: Option<[f32; 2]>,
    pub angle: f32,
    /// Draw the line (off for clean screenshots).
    pub line: bool,
}

impl Default for Wipe {
    fn default() -> Self {
        Wipe { point: None, angle: 0.0, line: true }
    }
}

impl Wipe {
    pub fn point_in(&self, width: u32, height: u32) -> [f32; 2] {
        self.point.unwrap_or([width as f32 / 2.0, height as f32 / 2.0])
    }

    /// Unit vector along the line, in A's pixels.
    fn along(&self) -> [f32; 2] {
        let n = wipe_normal(self.angle);
        [-n[1], n[0]]
    }

    /// Vertical ↔ horizontal (through the same point).
    pub fn flip(&mut self) {
        let vertical = (self.angle.sin()).abs() < std::f32::consts::FRAC_1_SQRT_2;
        self.angle = if vertical { std::f32::consts::FRAC_PI_2 } else { 0.0 };
    }
}

#[derive(Clone, Copy, Debug)]
enum Drag {
    Move,
    Rotate,
}

/// Everything about showing B against A, except B itself (`BSide` in app.rs).
#[derive(Debug)]
pub struct CompareView {
    pub mode: CompareMode,
    pub wipe: Wipe,
    /// B's opacity in blend mode.
    pub blend: f32,
    /// B goes through A's LUT (default off: a Rec.709 copy against a log scan with a print LUT).
    pub b_lut: bool,
    /// B's view transform when it has no LUT.
    pub b_view: ViewTransform,
    /// Side by side: A and B in two viewports with linked zoom and pan (overrides `mode`).
    pub side_by_side: bool,
    /// Side by side one above the other instead of left and right.
    pub stacked: bool,
    /// Difference: gain on |A − B| (×1 … ×64), per channel in colour (else the largest in grey),
    /// raw values (else displayed), and the threshold (on 0..1, before the gain) when it is on.
    pub diff_gain: f32,
    pub diff_colour: bool,
    pub diff_raw: bool,
    pub threshold_on: bool,
    pub threshold: f32,
    drag: Option<Drag>,
}

impl Default for CompareView {
    fn default() -> Self {
        CompareView {
            mode: CompareMode::A,
            wipe: Wipe::default(),
            blend: 0.5,
            b_lut: false,
            b_view: ViewTransform::Auto,
            side_by_side: false,
            stacked: false,
            diff_gain: 4.0,
            diff_colour: false,
            diff_raw: false,
            threshold_on: false,
            threshold: 0.02,
            drag: None,
        }
    }
}

impl CompareView {
    /// T: A ↔ B (from wipe or blend: B). Leaves side by side.
    pub fn toggle_b(&mut self) {
        let showing_b = self.mode == CompareMode::B && !self.side_by_side;
        self.side_by_side = false;
        self.mode = if showing_b { CompareMode::A } else { CompareMode::B };
    }

    /// Enter `mode`, or leave it for A if it is already on. Leaves side by side.
    pub fn toggle(&mut self, mode: CompareMode) {
        let on = self.mode == mode && !self.side_by_side;
        self.side_by_side = false;
        self.mode = if on { CompareMode::A } else { mode };
    }

    /// S: side by side on or off (off: back to the mode before).
    pub fn toggle_side_by_side(&mut self) {
        self.side_by_side = !self.side_by_side;
    }

    pub fn step_blend(&mut self, delta: f32) {
        self.side_by_side = false;
        self.mode = CompareMode::Blend;
        self.blend = ((self.blend + delta) * 20.0).round() / 20.0;
        self.blend = self.blend.clamp(0.0, 1.0);
    }

    /// `]` / `[` in difference mode: the gain up or down by a factor 2, ×1 … ×64.
    pub fn step_gain(&mut self, up: bool) {
        self.diff_gain = if up { self.diff_gain * 2.0 } else { self.diff_gain / 2.0 }.clamp(1.0, 64.0);
    }

    /// Is difference mode what the main viewport shows?
    pub fn differencing(&self) -> bool {
        self.main_mode() == CompareMode::Difference
    }

    /// Where B goes in A: pixel for pixel when the sizes match, else fitted into the marquee or
    /// the whole frame.
    pub fn place(&self, a: Frame, b: Frame, marquee: Option<PxRect>) -> BPlace {
        let target = marquee.map(|r| [r.x as f64, r.y as f64, r.w as f64, r.h as f64]);
        fit_b(a, b, target)
    }

    /// The mode in effect in the main viewport (side by side: A there, B in the second).
    pub fn main_mode(&self) -> CompareMode {
        if self.side_by_side { CompareMode::A } else { self.mode }
    }

    /// The shader's uniform (`a_size` is filled in by the renderer). `line_half`: half the wipe
    /// line's width in A's pixels.
    pub fn uniform(&self, a: Frame, place: BPlace, line_half: f32) -> CompareUniform {
        CompareUniform {
            a_size: [a.width as f32, a.height as f32],
            b_origin: place.origin,
            b_size: place.size,
            wipe_point: self.wipe.point_in(a.width, a.height),
            wipe_normal: wipe_normal(self.wipe.angle),
            mode: self.mode.id(),
            blend: self.blend,
            line_half: if self.wipe.line { line_half } else { 0.0 },
            diff_gain: self.diff_gain,
            threshold: self.threshold,
            diff_flags: (self.diff_colour as u32 * DIFF_COLOUR) | (self.diff_raw as u32 * DIFF_RAW) | (self.threshold_on as u32 * DIFF_THRESHOLD),
        }
    }

    /// The wipe line's centre and handle on screen.
    fn handles(&self, v: &ToolView) -> (Pos2, Pos2) {
        let p = self.wipe.point_in(v.width, v.height);
        let centre = v.to_screen(Vec2::new(p[0], p[1]));
        // The handle sits HANDLE points along the line, measured on screen.
        let d = self.wipe.along();
        let probe = v.to_screen(Vec2::new(p[0] + d[0], p[1] + d[1])) - centre;
        let handle = centre + probe.normalized() * HANDLE;
        (centre, handle)
    }
}

/// The marquee (A's pixels) in B's pixels, through B's placement: x, y, w, h, clipped to B. `None`
/// when it misses B.
pub fn marquee_in_b(r: PxRect, place: BPlace, b: Frame) -> Option<[f64; 4]> {
    let sx = b.width as f64 / place.size[0] as f64;
    let sy = b.height as f64 / place.size[1] as f64;
    let x0 = ((r.x as f64 - place.origin[0] as f64) * sx).max(0.0);
    let y0 = ((r.y as f64 - place.origin[1] as f64) * sy).max(0.0);
    let x1 = (((r.x + r.w) as f64 - place.origin[0] as f64) * sx).min(b.width as f64);
    let y1 = (((r.y + r.h) as f64 - place.origin[1] as f64) * sy).min(b.height as f64);
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// A note when A and B state different frame rates: B is matched to A frame for frame, so it runs
/// faster or slower than its own rate (e.g. a 25 fps copy of a 24 fps scan: 4.2 % fast). `None`
/// when the rates agree or one of them is not stated (a sequence without a rate in its headers).
pub fn rate_note(a: Option<f64>, b: Option<f64>) -> Option<String> {
    let (a, b) = (a.filter(|f| *f > 0.0)?, b.filter(|f| *f > 0.0)?);
    if (a - b).abs() < 0.001 {
        return None;
    }
    let rate = |f: f64| if (f - f.round()).abs() < 0.0005 { format!("{f:.0}") } else { format!("{f:.3}") };
    Some(format!("rates differ: A {} fps, B {} fps; frame for frame, B plays {:+.1} %", rate(a), rate(b), (a / b - 1.0) * 100.0))
}

/// Distance from `p` to the line through `a` and `b` (screen points).
fn line_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let d = (b - a).normalized();
    let n = vec2(-d.y, d.x);
    (p - a).dot(n).abs()
}

/// The wipe tool: dragging the line moves it, dragging the round handle turns it (Shift: in 15°
/// steps). Only in wipe mode; other drags go on to the marquee and panning.
impl ViewerTool for CompareView {
    fn input(&mut self, v: &ToolView, resp: &egui::Response, i: &ToolInput) -> bool {
        if self.main_mode() != CompareMode::Wipe {
            self.drag = None;
            return false;
        }
        let (centre, handle) = self.handles(v);
        let grab = |p: Pos2| {
            if self.wipe.line && p.distance(handle) < GRAB + 2.0 {
                Some(Drag::Rotate)
            } else if line_distance(p, centre, handle) < GRAB {
                Some(Drag::Move)
            } else {
                None
            }
        };
        if self.drag.is_none()
            && !i.modifiers.ctrl
            && let Some(p) = resp.hover_pos()
        {
            match grab(p) {
                Some(Drag::Rotate) => resp.ctx.set_cursor_icon(CursorIcon::Grab),
                Some(Drag::Move) => resp.ctx.set_cursor_icon(CursorIcon::Move),
                None => {}
            }
        }
        if resp.drag_started_by(egui::PointerButton::Primary) && !i.modifiers.ctrl {
            self.drag = i.press_origin.or(resp.interact_pointer_pos()).and_then(grab);
        }
        if let (Some(d), Some(p)) = (self.drag, resp.interact_pointer_pos()) {
            let cur = v.to_image(p);
            match d {
                Drag::Move => self.wipe.point = Some([cur.x.clamp(0.0, v.width as f32), cur.y.clamp(0.0, v.height as f32)]),
                Drag::Rotate => {
                    let c = self.wipe.point_in(v.width, v.height);
                    let (dx, dy) = (cur.x - c[0], cur.y - c[1]);
                    if dx.hypot(dy) > 1e-3 {
                        // `along` is (-sin a, cos a): the pointer gives the line's direction.
                        let mut a = (-dx).atan2(dy);
                        if i.modifiers.shift {
                            let step = 15f32.to_radians();
                            a = (a / step).round() * step;
                        }
                        self.wipe.angle = a;
                    }
                }
            }
        }
        let used = self.drag.is_some();
        if resp.drag_stopped() || !resp.dragged() {
            self.drag = None;
        }
        used
    }

    fn draw(&self, v: &ToolView, painter: &Painter) {
        if self.main_mode() != CompareMode::Wipe || !self.wipe.line {
            return;
        }
        // The line itself is drawn by the shader (in the image); here only its handle.
        let (centre, handle) = self.handles(v);
        painter.line_segment([centre, handle], Stroke::new(1.0, theme::COMPARE_B.gamma_multiply(0.6)));
        painter.circle(handle, 6.0, theme::OVERLAY_SHADE, Stroke::new(1.5, theme::COMPARE_B));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32) -> Frame {
        Frame { width, height, par: 1.0 }
    }

    #[test]
    fn toggles() {
        let mut c = CompareView::default();
        c.toggle_b();
        assert_eq!(c.mode, CompareMode::B);
        c.toggle_b();
        assert_eq!(c.mode, CompareMode::A);
        c.toggle(CompareMode::Wipe);
        assert_eq!(c.mode, CompareMode::Wipe);
        c.toggle_b();
        assert_eq!(c.mode, CompareMode::B, "from wipe, T shows B");
        c.toggle(CompareMode::Blend);
        c.toggle(CompareMode::Blend);
        assert_eq!(c.mode, CompareMode::A);
    }

    #[test]
    fn side_by_side_overrides_and_mode_keys_leave_it() {
        let mut c = CompareView::default();
        c.toggle(CompareMode::Wipe);
        c.toggle_side_by_side();
        assert_eq!((c.main_mode(), c.mode), (CompareMode::A, CompareMode::Wipe));
        c.toggle_side_by_side();
        assert_eq!(c.main_mode(), CompareMode::Wipe, "back to the mode before");
        c.toggle_side_by_side();
        c.toggle(CompareMode::Wipe);
        assert_eq!((c.side_by_side, c.main_mode()), (false, CompareMode::Wipe), "W from side by side: wipe, not off");
        c.toggle_side_by_side();
        c.toggle_b();
        assert_eq!((c.side_by_side, c.main_mode()), (false, CompareMode::B));
    }

    #[test]
    fn marquee_maps_into_b_pixels() {
        // Same size: the same rectangle.
        let same = BPlace { origin: [0.0, 0.0], size: [3728.0, 2480.0] };
        let r = PxRect { x: 100, y: 50, w: 400, h: 300 };
        assert_eq!(marquee_in_b(r, same, Frame { width: 3728, height: 2480, par: 1.0 }), Some([100.0, 50.0, 400.0, 300.0]));
        // A 1920 x 1080 copy placed at (200, 400), 3600 x 2025 in A: B pixels are 1.875 A pixels.
        let copy = BPlace { origin: [200.0, 400.0], size: [3600.0, 2025.0] };
        let b = Frame { width: 1920, height: 1080, par: 1.0 };
        let m = marquee_in_b(PxRect { x: 200, y: 400, w: 1875, h: 1125 }, copy, b).unwrap();
        assert!((m[2] - 1000.0).abs() < 1e-9 && (m[3] - 600.0).abs() < 1e-9 && m[0] == 0.0 && m[1] == 0.0, "{m:?}");
        // Partly outside B: clipped; wholly outside: none.
        let m = marquee_in_b(PxRect { x: 0, y: 0, w: 400, h: 600 }, copy, b).unwrap();
        assert_eq!((m[0], m[1]), (0.0, 0.0));
        assert!((m[2] - 200.0 / 1.875).abs() < 1e-9);
        assert_eq!(marquee_in_b(PxRect { x: 0, y: 0, w: 100, h: 100 }, copy, b), None);
    }

    #[test]
    fn blend_steps_in_five_percent_and_clamps() {
        let mut c = CompareView::default();
        c.step_blend(0.1);
        assert_eq!((c.mode, c.blend), (CompareMode::Blend, 0.6));
        for _ in 0..10 {
            c.step_blend(0.1);
        }
        assert_eq!(c.blend, 1.0);
        c.blend = 0.03;
        c.step_blend(-0.1);
        assert_eq!(c.blend, 0.0);
    }

    #[test]
    fn difference_gain_and_flags() {
        let mut c = CompareView::default();
        c.step_gain(true);
        assert_eq!(c.diff_gain, 8.0);
        for _ in 0..10 {
            c.step_gain(true);
        }
        assert_eq!(c.diff_gain, 64.0);
        for _ in 0..10 {
            c.step_gain(false);
        }
        assert_eq!(c.diff_gain, 1.0);
        c.toggle(CompareMode::Difference);
        assert!(c.differencing());
        (c.diff_colour, c.diff_raw, c.threshold_on) = (true, false, true);
        let u = c.uniform(frame(10, 10), BPlace { origin: [0.0, 0.0], size: [10.0, 10.0] }, 1.0);
        assert_eq!((u.mode, u.diff_flags, u.diff_gain, u.threshold), (CompareMode::Difference.id(), DIFF_COLOUR | DIFF_THRESHOLD, 1.0, 0.02));
        c.toggle_side_by_side();
        assert!(!c.differencing(), "side by side shows A and B, not the difference");
    }

    #[test]
    fn wipe_defaults_to_the_centre_and_flips() {
        let mut c = CompareView::default();
        let u = c.uniform(frame(100, 50), BPlace { origin: [0.0, 0.0], size: [100.0, 50.0] }, 1.0);
        assert_eq!((u.wipe_point, u.wipe_normal, u.line_half), ([50.0, 25.0], [1.0, 0.0], 1.0));
        c.wipe.flip();
        let u = c.uniform(frame(100, 50), BPlace { origin: [0.0, 0.0], size: [100.0, 50.0] }, 1.0);
        assert!(u.wipe_normal[0].abs() < 1e-6 && (u.wipe_normal[1] - 1.0).abs() < 1e-6, "{u:?}");
        c.wipe.flip();
        assert_eq!(c.wipe.angle, 0.0);
        c.wipe.line = false;
        assert_eq!(c.uniform(frame(100, 50), BPlace { origin: [0.0, 0.0], size: [1.0, 1.0] }, 1.0).line_half, 0.0);
    }

    #[test]
    fn place_uses_the_marquee() {
        let c = CompareView::default();
        let marquee = PxRect { x: 200, y: 400, w: 3600, h: 2025 };
        let p = c.place(frame(4096, 3112), frame(1920, 1080), Some(marquee));
        assert_eq!(p.origin, [200.0, 400.0]);
    }

    #[test]
    fn rate_note_only_when_both_rates_differ() {
        assert_eq!(rate_note(Some(24.0), Some(24.0)), None);
        assert_eq!(rate_note(None, Some(25.0)), None, "A states no rate");
        assert_eq!(rate_note(Some(24.0), Some(0.0)), None);
        assert_eq!(rate_note(Some(25.0), Some(24.0)).as_deref(), Some("rates differ: A 25 fps, B 24 fps; frame for frame, B plays +4.2 %"));
        assert_eq!(rate_note(Some(24.0), Some(25.0)).as_deref(), Some("rates differ: A 24 fps, B 25 fps; frame for frame, B plays -4.0 %"));
        assert!(rate_note(Some(24000.0 / 1001.0), Some(24.0)).unwrap().contains("A 23.976 fps"));
    }
}
