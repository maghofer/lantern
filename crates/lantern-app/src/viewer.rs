//! Viewer navigation: zoom/pan state and the mapping between screen and image pixels.
//!
//! The view centres on a *region* of the image: the whole frame, or a crop (the marquee). Fit fits
//! the region, pan moves it, 1:1 centres it.

use egui::{Pos2, Rect, Vec2, vec2};

#[derive(Clone, Copy, Debug)]
pub struct ViewState {
    /// Physical screen pixels per image pixel.
    pub zoom: f32,
    /// Offset of the region's centre from the viewer centre, in points.
    pub pan: Vec2,
    /// Re-fit on every frame (until the user zooms or pans).
    pub fit: bool,
}

impl Default for ViewState {
    fn default() -> Self {
        Self { zoom: 1.0, pan: Vec2::ZERO, fit: true }
    }
}

/// Where the image lands on screen for one frame.
#[derive(Clone, Copy, Debug)]
pub struct Placement {
    pub viewer: Rect,
    /// The whole image on screen (may extend far outside the viewer).
    pub image: Rect,
    /// The part of the image that is shown: the whole image, or the crop.
    pub shown: Rect,
    pub image_px: Vec2,
}

impl Placement {
    pub fn ndc(&self) -> ([f32; 2], [f32; 2]) {
        let v = self.viewer;
        let origin = [
            (self.image.min.x - v.min.x) / v.width() * 2.0 - 1.0,
            1.0 - (self.image.min.y - v.min.y) / v.height() * 2.0,
        ];
        let size = [self.image.width() / v.width() * 2.0, self.image.height() / v.height() * 2.0];
        (origin, size)
    }

    /// Image pixel under a screen position (may be outside the image).
    pub fn screen_to_image(self, p: Pos2) -> Vec2 {
        let rel = (p - self.image.min) / self.image.size();
        rel * self.image_px
    }

    /// What is actually visible of the image: the shown part inside the viewer.
    pub fn visible(self) -> Rect {
        self.shown.intersect(self.viewer)
    }
}

impl ViewState {
    /// `width`/`height` in image pixels, `pixel_aspect` widens anamorphic pixels. `region` (image
    /// pixels) is the part to fit and centre on; `None` is the whole image.
    pub fn place(&mut self, viewer: Rect, width: u32, height: u32, pixel_aspect: f32, ppp: f32, region: Option<Rect>) -> Placement {
        let image_px = vec2(width as f32, height as f32);
        let region = region.unwrap_or(Rect::from_min_size(Pos2::ZERO, image_px));
        let par = vec2(pixel_aspect, 1.0);
        let shown_display = region.size() * par;
        if self.fit {
            let z = (viewer.width() * ppp / shown_display.x).min(viewer.height() * ppp / shown_display.y);
            self.zoom = z.max(1e-4);
            self.pan = Vec2::ZERO;
        }
        let k = par * (self.zoom / ppp); // points per image pixel, per axis
        let min = viewer.center() + self.pan - region.center().to_vec2() * k;
        let image = Rect::from_min_size(min, image_px * k);
        let shown = Rect::from_min_size(min + region.min.to_vec2() * k, region.size() * k);
        Placement { viewer, image, shown, image_px }
    }

    /// Zoom by `factor` keeping the point under `cursor` fixed.
    pub fn zoom_at(&mut self, viewer: Rect, cursor: Pos2, factor: f32) {
        let new = (self.zoom * factor).clamp(0.01, 256.0);
        let c = cursor - viewer.center();
        self.pan = (self.pan - c) * (new / self.zoom) + c;
        self.zoom = new;
        self.fit = false;
    }

    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
        self.pan = Vec2::ZERO;
        self.fit = false;
    }
}

/// Side by side: the viewer split into two equal viewports, left/right (or top/bottom when
/// `stacked`), `gap` points apart.
pub fn split(viewer: Rect, stacked: bool, gap: f32) -> (Rect, Rect) {
    if stacked {
        let h = ((viewer.height() - gap) / 2.0).max(0.0);
        (Rect::from_min_size(viewer.min, vec2(viewer.width(), h)), Rect::from_min_max(Pos2::new(viewer.min.x, viewer.max.y - h), viewer.max))
    } else {
        let w = ((viewer.width() - gap) / 2.0).max(0.0);
        (Rect::from_min_size(viewer.min, vec2(w, viewer.height())), Rect::from_min_max(Pos2::new(viewer.max.x - w, viewer.min.y), viewer.max))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn split_halves_with_a_gap_and_links_the_view() {
        let (a, b) = split(viewer(), false, 2.0);
        assert_eq!(a, Rect::from_min_size(pos2(0.0, 0.0), vec2(499.0, 500.0)));
        assert_eq!(b, Rect::from_min_size(pos2(501.0, 0.0), vec2(499.0, 500.0)));
        let (a, b) = split(viewer(), true, 0.0);
        assert_eq!((a.height(), b.min.y), (250.0, 250.0));
        // One view state for both: the same image pixel sits at the same place in each viewport.
        let (a, b) = split(viewer(), false, 2.0);
        let mut v = ViewState::default();
        v.zoom_at(a, pos2(100.0, 100.0), 2.0);
        let (pa, pb) = (v.place(a, 4000, 1000, 1.0, 1.0, None), v.place(b, 4000, 1000, 1.0, 1.0, None));
        let px = vec2(1234.0, 567.0);
        let on_a = pa.image.min + px / pa.image_px * pa.image.size();
        let on_b = pb.image.min + px / pb.image_px * pb.image.size();
        assert_eq!(on_b - on_a, b.min - a.min);
    }

    fn viewer() -> Rect {
        Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 500.0))
    }

    #[test]
    fn whole_image_fits_and_centres() {
        let mut v = ViewState::default();
        let p = v.place(viewer(), 4000, 1000, 1.0, 1.0, None);
        assert_eq!(v.zoom, 0.25);
        assert_eq!(p.image, Rect::from_min_size(pos2(0.0, 125.0), vec2(1000.0, 250.0)));
        assert_eq!(p.shown, p.image);
    }

    #[test]
    fn crop_fits_and_centres_the_region() {
        let mut v = ViewState::default();
        // A 1000 x 1000 crop at (2000, 0) of a 4000 x 1000 image, in a 1000 x 500 viewer.
        let crop = Rect::from_min_size(pos2(2000.0, 0.0), vec2(1000.0, 1000.0));
        let p = v.place(viewer(), 4000, 1000, 1.0, 2.0, Some(crop));
        assert_eq!(v.zoom, 1.0); // 500 points x 2 px/point over 1000 image px
        assert_eq!(p.shown, Rect::from_min_size(pos2(250.0, 0.0), vec2(500.0, 500.0)));
        // The crop's corner maps back to its image pixel.
        assert_eq!(p.screen_to_image(p.shown.min), vec2(2000.0, 0.0));
        assert_eq!(p.visible(), p.shown);
        // 1:1 keeps the crop centred.
        v.set_zoom(4.0);
        let p = v.place(viewer(), 4000, 1000, 1.0, 2.0, Some(crop));
        assert_eq!(p.shown.center(), viewer().center());
        assert_eq!(p.shown.size(), vec2(2000.0, 2000.0));
    }

    #[test]
    fn anamorphic_crop() {
        let mut v = ViewState::default();
        let crop = Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 500.0));
        let p = v.place(viewer(), 1000, 1000, 2.0, 1.0, Some(crop));
        // 500 x 500 stored pixels show as 1000 x 500: exactly the viewer.
        assert_eq!(p.shown, viewer());
    }
}
