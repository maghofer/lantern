//! Difference statistics: mean and largest |A − B| per channel and the share of pixels
//! above the threshold, over the marquee or the whole frame, measured exactly as difference mode
//! shows it (`lantern_render::compare::diff`, on the same displayed or raw values). Runs on
//! background threads, one job at a time, like the marquee statistics.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use lantern_core::RawImage;
use lantern_lut::Lut;
use lantern_render::compare::{BPlace, Px, diff};
use lantern_render::{Channel, Display};

use crate::marquee::PxRect;

/// How one side looks (what its displayed values are).
#[derive(Clone)]
pub struct Look {
    pub lut: Option<(u64, Arc<Lut>)>,
    pub display: Display,
}

/// Everything the result depends on; a new job runs when any of it changes.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffKey {
    /// Ids of A's and B's frames on screen.
    pub frames: (u64, u64),
    /// Area in A's pixels.
    pub area: PxRect,
    pub place: BPlace,
    pub raw: bool,
    pub threshold: f32,
    pub channel: Channel,
    /// 2^exposure (displayed values only).
    pub gain: f32,
    /// LUT ids and display math of A and B (displayed values only).
    pub looks: (Option<u64>, Display, Option<u64>, Display),
}

/// Over the pixels of the area that have a B pixel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DiffStats {
    pub mean: [f64; 3],
    pub max: [f32; 3],
    /// Pixels whose largest channel difference is above the threshold.
    pub above: u64,
    pub count: u64,
}

impl DiffStats {
    fn merge(mut self, o: &DiffStats) -> DiffStats {
        for c in 0..3 {
            self.mean[c] += o.mean[c];
            self.max[c] = self.max[c].max(o.max[c]);
        }
        self.above += o.above;
        self.count += o.count;
        self
    }

    /// Share of pixels above the threshold, 0..1.
    pub fn above_share(&self) -> f64 {
        self.above as f64 / self.count.max(1) as f64
    }
}

/// The statistics over `area` (A's pixels): each A pixel against the B pixel the shader would
/// sample there (nearest), on up to `threads` threads.
pub fn diff_stats(a: &RawImage, b: &RawImage, key: &DiffKey, looks: (&Look, &Look), threads: usize) -> DiffStats {
    let r = key.area;
    let (la, lb) = (&a.info.layout, &b.info.layout);
    let (mono_a, mono_b) = (la.channels.is_mono(), lb.channels.is_mono());
    let (lut_a, lut_b) = (looks.0.lut.as_ref().map(|l| l.1.as_ref()), looks.1.lut.as_ref().map(|l| l.1.as_ref()));
    let rows = |y0: u32, y1: u32| {
        let mut s = DiffStats::default();
        for y in y0..y1 {
            for x in r.x..r.x + r.w {
                let (uv, inside) = key.place.uv([x as f32 + 0.5, y as f32 + 0.5]);
                if !inside {
                    continue;
                }
                let bx = ((uv[0] * lb.width as f32) as u32).min(lb.width - 1);
                let by = ((uv[1] * lb.height as f32) as u32).min(lb.height - 1);
                let pa = Px::new(la.rgba(a.data(), x, y), mono_a, lut_a, key.gain, looks.0.display, key.channel);
                let pb = Px::new(lb.rgba(b.data(), bx, by), mono_b, lut_b, key.gain, looks.1.display, key.channel);
                let d = diff(pa, pb, key.raw, key.channel);
                for (c, v) in d.iter().enumerate() {
                    s.mean[c] += *v as f64;
                    s.max[c] = s.max[c].max(*v);
                }
                if d[0].max(d[1]).max(d[2]) > key.threshold {
                    s.above += 1;
                }
                s.count += 1;
            }
        }
        s
    };
    let threads = threads.clamp(1, r.h.max(1) as usize) as u32;
    let per = r.h.div_ceil(threads);
    let parts: Vec<DiffStats> = std::thread::scope(|sc| {
        let rows = &rows;
        let hs: Vec<_> = (0..threads).map(|t| {
            let y0 = r.y + t * per;
            let y1 = (y0 + per).min(r.y + r.h);
            sc.spawn(move || rows(y0, y1))
        }).collect();
        hs.into_iter().map(|h| h.join().expect("difference thread")).collect()
    });
    let mut all = parts.iter().fold(DiffStats::default(), |a, p| a.merge(p));
    let n = all.count.max(1) as f64;
    all.mean = all.mean.map(|s| s / n);
    all
}

type Msg = (DiffKey, DiffStats, Duration);

/// Difference statistics on background threads: one job at a time; the last result stays (marked
/// stale) until the next one is in.
pub struct DiffRunner {
    running: bool,
    result: Option<Msg>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl DiffRunner {
    pub fn new() -> DiffRunner {
        let (tx, rx) = channel();
        DiffRunner { running: false, result: None, tx, rx }
    }

    /// Make sure statistics for `key` are computed or being computed. Call every UI pass while
    /// difference mode is on.
    pub fn request(&mut self, key: DiffKey, images: (&Arc<RawImage>, &Arc<RawImage>), looks: (Look, Look), ctx: &egui::Context) {
        while let Ok(r) = self.rx.try_recv() {
            self.running = false;
            self.result = Some(r);
        }
        if self.running || self.result.as_ref().is_some_and(|r| r.0 == key) || !key.area.fits(images.0.info.layout.width, images.0.info.layout.height) {
            return;
        }
        self.running = true;
        let (a, b, tx, ctx) = (images.0.clone(), images.1.clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let t = Instant::now();
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
            let s = diff_stats(&a, &b, &key, (&looks.0, &looks.1), threads);
            let r = key.area;
            crate::trace_msg(&format!("difference statistics {} x {} on {threads} threads: {:.1} ms", r.w, r.h, t.elapsed().as_secs_f64() * 1000.0));
            let _ = tx.send((key, s, t.elapsed()));
            ctx.request_repaint();
        });
    }

    /// The latest result, whether it is for `key`, and how long it took.
    pub fn latest(&self, key: &DiffKey) -> Option<(DiffStats, bool, Duration)> {
        self.result.as_ref().map(|(k, s, d)| (*s, k == key, *d))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_core::{ChannelLayout, Packing, PixelLayout};

    /// A 10-bit RGB image whose pixel (x, y) has codes from `code(x, y, c)`.
    fn image(w: u32, h: u32, code: impl Fn(u32, u32, u32) -> u32) -> RawImage {
        let layout = PixelLayout::interleaved(w, h, ChannelLayout::Rgb, 10, Packing::FilledA, true, PixelLayout::natural_stride(w, ChannelLayout::Rgb, 10, Packing::FilledA));
        let opts = lantern_io::dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
        lantern_io::dpx::decode(lantern_io::dpx::write(&opts, code)).unwrap()
    }

    fn key(w: u32, h: u32, raw: bool, threshold: f32) -> DiffKey {
        DiffKey {
            frames: (1, 2),
            area: PxRect { x: 0, y: 0, w, h },
            place: BPlace { origin: [0.0, 0.0], size: [w as f32, h as f32] },
            raw,
            threshold,
            channel: Channel::Rgb,
            gain: 1.0,
            looks: (None, Display::default(), None, Display::default()),
        }
    }

    #[test]
    fn hand_made_pair() {
        // B = A except: 8 pixels of a 10 x 10 frame have blue 100 codes higher (a retouch), and one
        // pixel's red is 400 codes lower.
        let a = image(10, 10, |_, _, _| 400);
        let b = image(10, 10, |x, y, c| match (x, y, c) {
            (2..=9, 5, 2) => 500,
            (9, 9, 0) => 0,
            _ => 400,
        });
        let look = Look { lut: None, display: Display::default() };
        let s = diff_stats(&a, &b, &key(10, 10, true, 0.05), (&look, &look), 3);
        assert_eq!(s.count, 100);
        let code = 1.0 / 1023.0;
        assert!((s.max[2] - 100.0 * code).abs() < 1e-6 && (s.max[0] - 400.0 * code).abs() < 1e-6, "{s:?}");
        assert!((s.mean[2] - 0.08 * 100.0 / 1023.0).abs() < 1e-7, "8 of 100 pixels differ by 100 codes: {s:?}");
        assert_eq!(s.above, 9, "8 retouched pixels (0.098) and the red one (0.39) are above 0.05");
        assert_eq!(s.above_share(), 0.09);
        // Same result on one thread and on many.
        assert_eq!(diff_stats(&a, &b, &key(10, 10, true, 0.05), (&look, &look), 1), s);
        // A higher threshold leaves only the red pixel.
        assert_eq!(diff_stats(&a, &b, &key(10, 10, true, 0.2), (&look, &look), 4).above, 1);
    }

    #[test]
    fn only_pixels_on_b_count() {
        let a = image(10, 10, |_, _, _| 400);
        let b = image(5, 10, |_, _, _| 400);
        let mut k = key(10, 10, false, 0.0);
        k.place = BPlace { origin: [5.0, 0.0], size: [5.0, 10.0] };
        let look = Look { lut: None, display: Display::default() };
        let s = diff_stats(&a, &b, &k, (&look, &look), 2);
        assert_eq!((s.count, s.above, s.max), (50, 0, [0.0; 3]));
    }
}
