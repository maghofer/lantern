//! Built-in pictures: the window icon and the faint backdrop of the empty viewer.

use std::sync::Arc;

use egui::{Color32, ColorImage, Context, Painter, Rect, TextureHandle, TextureOptions, pos2};

const ICON_PNG: &[u8] = include_bytes!("../../../assets/lantern-icon-256.png");
const BACKDROP_PNG: &[u8] = include_bytes!("../../../assets/backdrop.png");
/// How strongly the backdrop shows over the viewer's grey (0 none, 1 full).
/// The line drawing carries its own transparency, so this stays near the old engraving's 0.55.
const BACKDROP_STRENGTH: f32 = 0.55;
/// The backdrop's width in points (the texture has more pixels, for high-DPI screens).
const BACKDROP_WIDTH: f32 = 320.0;
/// Upward shift in points so the backdrop and the prompt below it sit optically centred together.
const BACKDROP_LIFT: f32 = 36.0;

/// Decodes an embedded PNG to 8-bit RGBA: (width, height, pixels).
fn decode(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use png::Transformations as T;
    let mut d = png::Decoder::new(std::io::Cursor::new(bytes));
    d.set_transformations(T::EXPAND | T::STRIP_16 | T::ALPHA);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0u8; r.output_buffer_size()?];
    let out = r.next_frame(&mut buf).ok()?;
    buf.truncate(out.buffer_size());
    let rgba = match out.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect(),
        _ => return None,
    };
    Some((out.width, out.height, rgba))
}

pub fn window_icon() -> Option<Arc<egui::IconData>> {
    let (width, height, rgba) = decode(ICON_PNG)?;
    Some(Arc::new(egui::IconData { rgba, width, height }))
}

/// The laterna magica scene shown, faint, where an image will go. Decoded on first use.
#[derive(Default)]
pub struct Backdrop {
    tex: Option<Option<TextureHandle>>,
}

impl Backdrop {
    /// Paints the backdrop centred in `rect` and returns where it went (None if it could not load).
    pub fn paint(&mut self, ctx: &Context, painter: &Painter, rect: Rect) -> Option<Rect> {
        let tex = self.tex.get_or_insert_with(|| {
            let (w, h, rgba) = decode(BACKDROP_PNG)?;
            let img = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            Some(ctx.load_texture("backdrop", img, TextureOptions::LINEAR))
        });
        let tex = tex.as_ref()?;
        // A fixed size, smaller if the viewer is, leaving room for the prompt below.
        let size = tex.size_vec2() * (BACKDROP_WIDTH / tex.size_vec2().x);
        let avail_h = (rect.height() - 110.0).max(rect.height() * 0.45);
        let fit = (rect.width() * 0.65 / size.x).min(avail_h * 0.72 / size.y).min(1.0);
        let drawn = size * fit;
        let lift = BACKDROP_LIFT.min((rect.height() - drawn.y - 110.0).max(0.0) * 0.5);
        let center = pos2(rect.center().x, rect.center().y - lift);
        let r = Rect::from_center_size(center, drawn);
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        painter.image(tex.id(), r, uv, Color32::from_white_alpha((BACKDROP_STRENGTH * 255.0) as u8));
        Some(r)
    }
}
