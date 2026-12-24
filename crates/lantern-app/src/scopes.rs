//! The scope panel's settings (histogram, waveform, vectorscope, A or B): what is
//! measured (A's or B's frame, raw or displayed), over which region (the marquee or the whole frame),
//! which scopes, and how they are drawn. The measuring and drawing happen on the GPU (`lantern_render::scopes`); this
//! builds the request.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use lantern_core::{PixelLayout, PlanarColor, Planes, RawImage, YuvMatrix};
use lantern_render::scopes::{HistParams, VecParams, WAVE_B, WAVE_G, WAVE_LUMA, WAVE_R, WaveParams, max_code_for};
use lantern_render::compare::{BPlace, Frame};
use lantern_render::{Channel, Deinterlace, Display, ScopeB, ScopeRequest};

use crate::marquee::PxRect;

/// How the waveform shows the channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaveMode {
    Luma,
    /// R, G, B on top of each other.
    Overlay,
    /// R, G, B side by side.
    Parade,
}

impl WaveMode {
    /// Value of `WaveDraw::mode` in `wave_draw.wgsl`.
    pub fn id(self) -> u32 {
        match self {
            WaveMode::Luma => 0,
            WaveMode::Overlay => 1,
            WaveMode::Parade => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WaveMode::Luma => "Luma",
            WaveMode::Overlay => "RGB",
            WaveMode::Parade => "Parade",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScopeView {
    /// The panel is open.
    pub show: bool,
    /// Measure B (when open) instead of A.
    pub source_b: bool,
    /// Measure the displayed image (after LUT/view/exposure/channel) instead of the raw frame.
    pub displayed: bool,
    /// Measure the marquee when one is drawn (else the whole frame).
    pub use_marquee: bool,
    /// The scopes shown (both: stacked).
    pub histogram: bool,
    pub waveform: bool,
    /// Histogram: luma only (else R, G, B overlaid), log count axis.
    pub luma: bool,
    pub log: bool,
    /// Waveform: channels, brightness (1: default), and guide lines: Cineon 10-bit black and white
    /// (95, 685) for log scans, and video range (16, 235 of 255).
    pub wave_mode: WaveMode,
    pub brightness: f32,
    pub cineon_lines: bool,
    pub video_lines: bool,
    /// Waveform: horizontal low-pass filter (fine detail and grain smoothed out of the trace).
    pub lowpass: bool,
    /// Vectorscope: shown, the matrix (`None`: the source's), zoom (1, 2, 4, 8) and brightness.
    pub vectorscope: bool,
    pub matrix: Option<YuvMatrix>,
    pub vec_zoom: f32,
    pub vec_brightness: f32,
    /// The GPU side was asked to build its pipelines.
    pub warmed: bool,
}

impl Default for ScopeView {
    fn default() -> Self {
        ScopeView {
            show: false,
            source_b: false,
            displayed: false,
            use_marquee: true,
            histogram: true,
            waveform: true,
            luma: false,
            log: false,
            wave_mode: WaveMode::Parade,
            brightness: 1.0,
            cineon_lines: false,
            video_lines: false,
            lowpass: false,
            vectorscope: false,
            matrix: None,
            vec_zoom: 1.0,
            vec_brightness: 1.0,
            warmed: false,
        }
    }
}

/// What the scopes measure this frame: A's or B's frame on screen, and the region in its pixels.
#[derive(Clone)]
pub struct Target {
    pub id: u64,
    pub image: Arc<RawImage>,
    pub region: PxRect,
    pub b: bool,
}

/// What the displayed values depend on (for the request key).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LookKey {
    pub lut: Option<u64>,
    pub display: Display,
    pub exposure: f32,
    pub channel: Channel,
    /// Changes the frame measured, raw or displayed.
    pub deinterlace: Deinterlace,
}

impl ScopeView {
    /// The region measured: the marquee (when on, drawn and inside the frame) or the whole frame.
    pub fn region(&self, image: &RawImage, marquee: Option<PxRect>) -> PxRect {
        let l = &image.info.layout;
        marquee
            .filter(|r| self.use_marquee && r.fits(l.width, l.height))
            .unwrap_or(PxRect { x: 0, y: 0, w: l.width, h: l.height })
    }

    /// B's region: the marquee (A's pixels) mapped through B's placement into B's pixels, so it
    /// covers the same picture; the whole of B without a marquee or when it misses B.
    pub fn region_b(&self, image: &RawImage, marquee: Option<PxRect>, place: BPlace) -> PxRect {
        let l = &image.info.layout;
        let b = Frame { width: l.width, height: l.height, par: image.info.pixel_aspect };
        marquee
            .filter(|_| self.use_marquee)
            .and_then(|r| region_in_b(r, place, b))
            .unwrap_or(PxRect { x: 0, y: 0, w: l.width, h: l.height })
    }

    /// The waveform's channels for its mode.
    fn wave_channels(&self) -> u32 {
        match self.wave_mode {
            WaveMode::Luma => WAVE_LUMA,
            WaveMode::Overlay | WaveMode::Parade => WAVE_R | WAVE_G | WAVE_B,
        }
    }

    /// The request for `target` (its `id` changes with the image), `look` being the target's;
    /// `b` carries B's frame and look when the target is B.
    pub fn request(&self, target: &Target, look: LookKey, b: Option<ScopeB>) -> ScopeRequest {
        let (id, image, r) = (target.id, &*target.image, target.region);
        let region = [r.x, r.y, r.w, r.h];
        // Displayed values are 0..1 floats; raw ones bin by the source's codes.
        let max_code = if self.displayed { 0 } else { max_code_for(&image.info.layout) };
        let hist = self.histogram.then(|| HistParams::new(region, max_code));
        let wave = self.waveform.then(|| WaveParams::new(region, self.wave_channels()).with_lowpass(self.lowpass, image.info.layout.width));
        let vec = self.vectorscope.then(|| VecParams::new(region, self.vec_zoom, self.matrix_for(&image.info.layout).kr_kb()));
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (b.is_some(), id, region, self.displayed, hist.is_some(), wave.map(|w| (w.channels, w.lowpass)), look.deinterlace).hash(&mut h);
        vec.map(|v| (v.zoom.to_bits(), v.kr.to_bits(), v.kb.to_bits())).hash(&mut h);
        if self.displayed {
            (look.lut, look.display.curve.id(), look.display.exposure_first, look.display.invert, look.exposure.to_bits(), look.channel.id()).hash(&mut h);
        }
        ScopeRequest { key: h.finish(), displayed: self.displayed, b, hist, wave, vec }
    }

    /// The matrix the vectorscope uses: the chosen one, else the source's (Y'CbCr movies carry
    /// theirs), else BT.709.
    pub fn matrix_for(&self, layout: &PixelLayout) -> YuvMatrix {
        let source = match layout.planes {
            Planes::Planar(p) => match p.color {
                PlanarColor::Yuv(m) => Some(m),
                PlanarColor::Gbr | PlanarColor::Xyz | PlanarColor::Bayer(..) => None,
            },
            Planes::Interleaved => None,
        };
        self.matrix.or(source).unwrap_or(YuvMatrix::Bt709)
    }
}

/// The marquee (A's pixels) in B's pixels through B's placement, rounded to whole pixels and
/// clipped to B; `None` when it misses B.
pub fn region_in_b(r: PxRect, place: BPlace, b: Frame) -> Option<PxRect> {
    let [x, y, w, h] = crate::compare::marquee_in_b(r, place, b)?;
    let (x0, y0) = (x.round() as u32, y.round() as u32);
    let (x1, y1) = (((x + w).round() as u32).min(b.width), ((y + h).round() as u32).min(b.height));
    (x1 > x0 && y1 > y0).then_some(PxRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_core::{ChannelLayout, ImageInfo, Packing, PixelLayout, Transfer};

    fn image(bits: u8) -> Arc<RawImage> {
        let layout = PixelLayout::interleaved(100, 50, ChannelLayout::Rgb, bits, Packing::FilledA, true, PixelLayout::natural_stride(100, ChannelLayout::Rgb, bits, Packing::FilledA));
        let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Log, metadata: Default::default() };
        Arc::new(RawImage::decoded(info, vec![0; layout.data_len()]))
    }

    fn image_sized(w: u32, h: u32) -> Arc<RawImage> {
        let layout = PixelLayout::interleaved(w, h, ChannelLayout::Rgb, 10, Packing::FilledA, true, PixelLayout::natural_stride(w, ChannelLayout::Rgb, 10, Packing::FilledA));
        let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Log, metadata: Default::default() };
        Arc::new(RawImage::decoded(info, vec![0; layout.data_len()]))
    }

    fn look(exposure: f32) -> LookKey {
        LookKey { lut: None, display: Display::default(), exposure, channel: Channel::Rgb, deinterlace: Deinterlace::Off }
    }

    /// A's request (`id`, `img`, the marquee) as the app makes it.
    fn req(s: &ScopeView, id: u64, img: &Arc<RawImage>, marquee: Option<PxRect>, look: LookKey) -> ScopeRequest {
        let target = Target { id, image: img.clone(), region: s.region(img, marquee), b: false };
        s.request(&target, look, None)
    }

    #[test]
    fn region_and_binning() {
        let s = ScopeView::default();
        let img = image(12);
        let m = PxRect { x: 10, y: 5, w: 30, h: 20 };
        let r = req(&s, 1, &img, Some(m), look(0.0));
        assert_eq!((r.hist.unwrap().x0, r.hist.unwrap().y0, r.hist.unwrap().w, r.hist.unwrap().h, r.hist.unwrap().max_code, r.hist.unwrap().bins), (10, 5, 30, 20, 4095, 1024));
        let whole = req(&ScopeView { use_marquee: false, ..s }, 1, &img, Some(m), look(0.0));
        assert_eq!((whole.hist.unwrap().w, whole.hist.unwrap().h), (100, 50));
        // A marquee from another, larger image does not fit: the whole frame.
        let big = PxRect { x: 0, y: 0, w: 4000, h: 3000 };
        assert_eq!(req(&s, 1, &img, Some(big), look(0.0)).hist.unwrap().w, 100);
        let d = req(&ScopeView { displayed: true, ..s }, 1, &img, None, look(0.0));
        assert_eq!((d.displayed, d.hist.unwrap().max_code, d.hist.unwrap().bins), (true, 0, 1024));
        assert_eq!(req(&s, 1, &image(8), None, look(0.0)).hist.unwrap().bins, 256);
    }

    #[test]
    fn key_follows_what_changes_the_result() {
        let s = ScopeView::default();
        let img = image(10);
        let k = |s: &ScopeView, id, exposure| req(s, id, &img, None, look(exposure)).key;
        assert_eq!(k(&s, 1, 0.0), k(&s, 1, 0.0));
        assert_ne!(k(&s, 1, 0.0), k(&s, 2, 0.0), "another frame");
        assert_eq!(k(&s, 1, 0.0), k(&s, 1, 1.0), "raw values ignore exposure");
        let d = ScopeView { displayed: true, ..s };
        assert_ne!(k(&d, 1, 0.0), k(&d, 1, 1.0), "displayed values follow exposure");
        assert_ne!(k(&s, 1, 0.0), k(&d, 1, 0.0), "raw vs displayed");
        let luma = ScopeView { wave_mode: WaveMode::Luma, ..s };
        assert_ne!(k(&s, 1, 0.0), k(&luma, 1, 0.0), "the waveform's channels");
        let parade_overlay = ScopeView { wave_mode: WaveMode::Overlay, ..s };
        assert_eq!(k(&s, 1, 0.0), k(&parade_overlay, 1, 0.0), "parade and overlay measure the same");
        assert_ne!(k(&s, 1, 0.0), k(&ScopeView { waveform: false, ..s }, 1, 0.0), "scopes shown");
        assert_ne!(k(&s, 1, 0.0), k(&ScopeView { lowpass: true, ..s }, 1, 0.0), "the waveform's low-pass filter");
    }

    #[test]
    fn waveform_request() {
        let img = image(12);
        let s = ScopeView { histogram: false, ..ScopeView::default() };
        let r = req(&s, 1, &img, Some(PxRect { x: 10, y: 5, w: 30, h: 20 }), look(0.0));
        assert!(r.hist.is_none());
        let w = r.wave.unwrap();
        assert_eq!((w.x0, w.w, w.cols, w.channels), (10, 30, 30, WAVE_R | WAVE_G | WAVE_B), "a narrow region: one scope column per image column");
        let w = req(&ScopeView { wave_mode: WaveMode::Luma, ..s }, 1, &img, None, look(0.0)).wave.unwrap();
        assert_eq!((w.cols, w.channels), (100, WAVE_LUMA));
    }

    #[test]
    fn vectorscope_matrix_and_request() {
        let img = image(10);
        let s = ScopeView { vectorscope: true, ..ScopeView::default() };
        // An RGB source: BT.709 unless chosen otherwise.
        assert_eq!(s.matrix_for(&img.info.layout), YuvMatrix::Bt709);
        let v = req(&s, 1, &img, None, look(0.0)).vec.unwrap();
        assert_eq!((v.kr, v.kb, v.zoom, v.w), (0.2126, 0.0722, 1.0, 100));
        let s601 = ScopeView { matrix: Some(YuvMatrix::Bt601), ..s };
        assert_eq!(req(&s601, 1, &img, None, look(0.0)).vec.unwrap().kr, 0.299);
        // A Y'CbCr movie frame brings its own matrix.
        let yuv = PixelLayout::planar_tight(16, 8, ChannelLayout::Rgb, 10, PlanarColor::Yuv(YuvMatrix::Bt2020), lantern_core::Range::Limited, (1, 0));
        assert_eq!(s.matrix_for(&yuv), YuvMatrix::Bt2020);
        assert_eq!(s601.matrix_for(&yuv), YuvMatrix::Bt601, "a chosen matrix wins");
        // Zoom and matrix change the key; hidden, no vectorscope is asked for.
        let k = |s: &ScopeView| req(s, 1, &img, None, look(0.0)).key;
        assert_ne!(k(&s), k(&ScopeView { vec_zoom: 4.0, ..s }));
        assert_ne!(k(&s), k(&s601));
        assert!(req(&ScopeView::default(), 1, &img, None, look(0.0)).vec.is_none());
    }

    #[test]
    fn b_region_follows_the_placement() {
        use lantern_render::compare::fit_b;
        let s = ScopeView::default();
        let m = PxRect { x: 100, y: 50, w: 200, h: 100 };
        let frame = |w, h| Frame { width: w, height: h, par: 1.0 };
        // Same size: pixel for pixel, the marquee as it is.
        let same = fit_b(frame(400, 300), frame(400, 300), None);
        assert_eq!(region_in_b(m, same, frame(400, 300)), Some(m));
        // B half the size, fitted to A's frame: the marquee halved.
        let half = fit_b(frame(400, 300), frame(200, 150), None);
        assert_eq!(region_in_b(m, half, frame(200, 150)), Some(PxRect { x: 50, y: 25, w: 100, h: 50 }));
        // Another aspect (B 16:9 in a 4:3 A, letterboxed): the marquee's rows move by B's top offset.
        let wide = fit_b(frame(400, 300), frame(1600, 900), None);
        let r = region_in_b(m, wide, frame(1600, 900)).unwrap();
        assert_eq!((r.x, r.w), (400, 800));
        assert_eq!((r.y, r.h), (200 - 150, 400), "A's rows 50..150 are B's 50..450 below a 37.5-row band");
        // Clipped to B, and None when the marquee misses B.
        assert_eq!(region_in_b(PxRect { x: 0, y: 0, w: 400, h: 20 }, wide, frame(1600, 900)), None);
        // With a marquee B is fitted into it: then the marquee is the whole of B.
        let into = fit_b(frame(400, 300), frame(200, 100), Some([100.0, 50.0, 200.0, 100.0]));
        let img_b = image_sized(200, 100);
        assert_eq!(s.region_b(&img_b, Some(m), into), PxRect { x: 0, y: 0, w: 200, h: 100 });
        // Marquee off: the whole of B.
        assert_eq!(ScopeView { use_marquee: false, ..s }.region_b(&img_b, Some(m), half), PxRect { x: 0, y: 0, w: 200, h: 100 });
    }

    #[test]
    fn b_request_names_its_source() {
        let s = ScopeView::default();
        let img = image(10);
        let region = PxRect { x: 0, y: 0, w: 100, h: 50 };
        let a = Target { id: 7, image: img.clone(), region, b: false };
        let b = Target { b: true, ..a.clone() };
        let scope_b = || Some(ScopeB { frame: (7, img.clone()), lut: None, display: Display::default() });
        let ra = s.request(&a, look(0.0), None);
        let rb = s.request(&b, look(0.0), scope_b());
        assert!(ra.b.is_none() && rb.b.is_some());
        assert_ne!(ra.key, rb.key, "same id and region, other source");
    }
}
