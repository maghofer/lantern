//! Viewer tools: things that take pointer input on the image and draw on top of it (marquee now;
//! probe, wipe and annotations later). Keeps that logic out of `app.rs`.

use egui::{Painter, Pos2, Rect, Vec2, pos2};

use crate::marquee::PxRect;
use crate::viewer::Placement;

/// Where the image is on screen this frame, and its size in image pixels.
#[derive(Clone, Copy, Debug)]
pub struct ToolView {
    pub place: Placement,
    pub width: u32,
    pub height: u32,
    pub par: f64,
}

impl ToolView {
    /// Image position (in pixels, fractional) under a screen point.
    pub fn to_image(self, p: Pos2) -> Vec2 {
        self.place.screen_to_image(p)
    }

    /// Screen point of an image position.
    pub fn to_screen(self, px: Vec2) -> Pos2 {
        let i = self.place.image;
        i.min + px / self.place.image_px * i.size()
    }

    pub fn screen_rect(self, r: PxRect) -> Rect {
        let a = self.to_screen(Vec2::new(r.x as f32, r.y as f32));
        let b = self.to_screen(Vec2::new((r.x + r.w) as f32, (r.y + r.h) as f32));
        Rect::from_min_max(pos2(a.x, a.y), pos2(b.x, b.y))
    }
}

/// The input a tool needs, copied out of egui (tools may call back into the context, which must
/// not happen while egui's input is borrowed).
#[derive(Clone, Copy, Debug)]
pub struct ToolInput {
    pub modifiers: egui::Modifiers,
    /// Where the current press started.
    pub press_origin: Option<Pos2>,
}

impl ToolInput {
    pub fn read(ctx: &egui::Context) -> ToolInput {
        ctx.input(|i| ToolInput { modifiers: i.modifiers, press_origin: i.pointer.press_origin() })
    }
}

pub trait ViewerTool {
    /// Pointer input on the viewer. Returns true if the tool used it (the viewer then doesn't pan).
    fn input(&mut self, view: &ToolView, resp: &egui::Response, input: &ToolInput) -> bool;
    /// Draw on top of the image.
    fn draw(&self, view: &ToolView, painter: &Painter);
}
