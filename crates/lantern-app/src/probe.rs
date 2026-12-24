//! Pixel probe: exact values under the cursor (single pixel or an area average, shown in the
//! bottom bar) and statistics over the marquee.
//!
//! Everything reads the frame's own values through `PixelLayout::sample` / `value` / `rgba` (the
//! CPU reference of the GPU unpack), so the numbers are exact whatever the GPU's texture precision.
//! The displayed value repeats the display shader's math on the CPU
//! (`lantern_render::display_rgb`): mono to grey, exposure, LUT or view transform.

use lantern_core::PixelLayout;
use lantern_lut::Lut;
use lantern_render::{Display, display_rgb};

use crate::marquee::PxRect;
use crate::settings::ProbeValues;

/// Probe sizes cycled by the probe-size key (odd, so the cursor pixel is the centre).
pub const SIZES: &[u32] = &[1, 3, 5, 9, 15];

/// How the frame is shown: what the probe's "shown" values go through.
#[derive(Clone, Copy)]
pub struct Look<'a> {
    pub lut: Option<&'a Lut>,
    /// 2^exposure.
    pub gain: f32,
    pub display: Display,
}

impl Default for Look<'_> {
    fn default() -> Self {
        Look { lut: None, gain: 1.0, display: Display::default() }
    }
}

/// The probe's result at one position.
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    /// The pixels averaged (the square clipped to the image).
    pub area: PxRect,
    /// Pixels averaged (fewer than size² at the image border).
    pub count: u32,
    /// Mean R'G'B' of the file, 0-1: integers divided by the maximum code, Y'CbCr converted,
    /// half/float as stored. Mono: grey in all three.
    pub rgb: [f64; 3],
    /// Mean displayed RGB (after LUT and exposure, not clamped).
    pub shown: [f64; 3],
}

impl Probe {
    /// The values the bottom bar shows: R, G, B, or one for a mono image.
    pub fn values(&self, which: ProbeValues, mono: bool) -> Vec<f64> {
        let v = match which {
            ProbeValues::Original => self.rgb,
            ProbeValues::Shown => self.shown,
        };
        if mono { vec![v[0]] } else { v.to_vec() }
    }
}

/// Probe a `size` x `size` area centred on (`x`, `y`), clipped to the image.
pub fn probe(layout: &PixelLayout, data: &[u8], x: u32, y: u32, size: u32, look: Look) -> Probe {
    let h = size / 2;
    let (x0, x1) = (x.saturating_sub(h), (x + h).min(layout.width - 1));
    let (y0, y1) = (y.saturating_sub(h), (y + h).min(layout.height - 1));
    let mono = layout.channels.is_mono();
    let (mut rgb, mut shown, mut count) = ([0f64; 3], [0f64; 3], 0u32);
    for py in y0..=y1 {
        for px in x0..=x1 {
            let v = layout.rgba(data, px, py);
            let d = display_rgb(v, mono, look.lut, look.gain, look.display);
            for c in 0..3 {
                rgb[c] += v[c] as f64;
                shown[c] += d[c] as f64;
            }
            count += 1;
        }
    }
    let k = count as f64;
    Probe { area: PxRect { x: x0, y: y0, w: x1 - x0 + 1, h: y1 - y0 + 1 }, count, rgb: rgb.map(|s| s / k), shown: shown.map(|s| s / k) }
}

/// In place of a value: as wide as one.
pub const NO_VALUE: &str = "   -  ";

/// Four decimals, as the bottom bar shows a value.
pub fn value_text(v: f64) -> String {
    format!("{v:.4}")
}

/// Statistics of one component over an area: codes for integers, values for half/float.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelStats {
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    /// Standard deviation (population).
    pub std: f64,
}

/// Per-component running sums. Integer codes are summed exactly, so splitting the work never
/// changes the result; half/float values are summed as `f64`.
#[derive(Clone, Debug)]
struct Acc {
    min: Vec<f64>,
    max: Vec<f64>,
    sum: Vec<u64>,
    sum_sq: Vec<u128>,
    fsum: Vec<f64>,
    fsum_sq: Vec<f64>,
    count: u64,
}

impl Acc {
    fn new(n: usize) -> Acc {
        Acc { min: vec![f64::INFINITY; n], max: vec![f64::NEG_INFINITY; n], sum: vec![0; n], sum_sq: vec![0; n], fsum: vec![0.0; n], fsum_sq: vec![0.0; n], count: 0 }
    }

    fn merge(mut self, o: &Acc) -> Acc {
        for c in 0..self.min.len() {
            self.min[c] = self.min[c].min(o.min[c]);
            self.max[c] = self.max[c].max(o.max[c]);
            self.sum[c] += o.sum[c];
            self.sum_sq[c] += o.sum_sq[c];
            self.fsum[c] += o.fsum[c];
            self.fsum_sq[c] += o.fsum_sq[c];
        }
        self.count += o.count;
        self
    }
}

fn accumulate(layout: &PixelLayout, data: &[u8], r: PxRect, rows: std::ops::Range<u32>) -> Acc {
    let n = layout.channels.count() as usize;
    let float = layout.is_float();
    let mut a = Acc::new(n);
    for y in rows {
        for x in r.x..r.x + r.w {
            for c in 0..n {
                if float {
                    let v = layout.value(data, x, y, c as u32) as f64;
                    a.min[c] = a.min[c].min(v);
                    a.max[c] = a.max[c].max(v);
                    a.fsum[c] += v;
                    a.fsum_sq[c] += v * v;
                } else {
                    let v = layout.sample(data, x, y, c as u32);
                    a.min[c] = a.min[c].min(v as f64);
                    a.max[c] = a.max[c].max(v as f64);
                    a.sum[c] += v as u64;
                    a.sum_sq[c] += (v as u64 * v as u64) as u128;
                }
            }
        }
        a.count += r.w as u64;
    }
    a
}

/// Statistics per component (storage order) over `r`, split over up to `threads` threads.
pub fn stats(layout: &PixelLayout, data: &[u8], r: PxRect, threads: usize) -> Vec<ChannelStats> {
    let threads = threads.clamp(1, r.h as usize) as u32;
    let rows_per = r.h.div_ceil(threads);
    let parts: Vec<Acc> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let start = r.y + t * rows_per;
                let end = (start + rows_per).min(r.y + r.h);
                s.spawn(move || accumulate(layout, data, r, start..end))
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("stats thread")).collect()
    });
    let n = layout.channels.count() as usize;
    let all = parts.iter().fold(Acc::new(n), |a, p| a.merge(p));
    let count = all.count.max(1) as f64;
    let float = layout.is_float();
    (0..n)
        .map(|c| {
            let (sum, sum_sq) = if float { (all.fsum[c], all.fsum_sq[c]) } else { (all.sum[c] as f64, all.sum_sq[c] as f64) };
            let mean = sum / count;
            let var = (sum_sq / count - mean * mean).max(0.0);
            ChannelStats { min: all.min[c], max: all.max[c], mean, std: var.sqrt() }
        })
        .collect()
}

/// Which statistics: (id of the frame on screen, marquee).
pub type StatsKey = (u64, PxRect);

type StatsMsg = (StatsKey, Vec<ChannelStats>, std::time::Duration);

/// Marquee statistics on background threads: one job at a time; when the frame or marquee changes
/// mid-job, the next job starts when it finishes, so during playback it updates as fast as it can
/// without piling up work. The UI keeps showing the last result (marked stale) meanwhile.
pub struct StatsRunner {
    running: bool,
    result: Option<StatsMsg>,
    tx: std::sync::mpsc::Sender<StatsMsg>,
    rx: std::sync::mpsc::Receiver<StatsMsg>,
}

impl StatsRunner {
    pub fn new() -> StatsRunner {
        let (tx, rx) = std::sync::mpsc::channel();
        StatsRunner { running: false, result: None, tx, rx }
    }

    /// Make sure statistics for `key` are computed or being computed. Call every frame while there
    /// is a marquee.
    pub fn request(&mut self, key: StatsKey, image: &std::sync::Arc<lantern_core::RawImage>, ctx: &egui::Context) {
        while let Ok(r) = self.rx.try_recv() {
            self.running = false;
            self.result = Some(r);
        }
        if self.running || self.result.as_ref().is_some_and(|r| r.0 == key) || !key.1.fits(image.info.layout.width, image.info.layout.height) {
            return;
        }
        self.running = true;
        let (image, tx, ctx) = (image.clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let t = std::time::Instant::now();
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
            let s = stats(&image.info.layout, image.data(), key.1, threads);
            let r = key.1;
            crate::trace_msg(&format!("marquee statistics {} x {} on {threads} threads: {:.1} ms", r.w, r.h, t.elapsed().as_secs_f64() * 1000.0));
            let _ = tx.send((key, s, t.elapsed()));
            ctx.request_repaint();
        });
    }

    /// The latest statistics, whether they are for `key` (false: stale, a newer job is due), and how
    /// long they took.
    pub fn latest(&self, key: StatsKey) -> Option<(&[ChannelStats], bool, std::time::Duration)> {
        self.result.as_ref().map(|(k, s, d)| (s.as_slice(), *k == key, *d))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_core::{ChannelLayout, Packing, PlanarColor, Range, SampleType, YuvMatrix};
    use lantern_io::dpx;

    fn image(channels: ChannelLayout, bits: u8, packing: Packing, w: u32, h: u32) -> (PixelLayout, lantern_core::RawImage) {
        let layout = PixelLayout::interleaved(w, h, channels, bits, packing, true, PixelLayout::natural_stride(w, channels, bits, packing));
        let opts = dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
        let file = dpx::write(&opts, |x, y, c| code(x, y, c, bits));
        (layout, dpx::decode(file).unwrap())
    }

    #[test]
    fn yuv_probe_shows_converted_rgb() {
        // 2x1 4:2:2 10-bit BT.709 limited: Y 940 (white) and 64 (black), neutral chroma.
        let l = PixelLayout::planar_tight(2, 1, ChannelLayout::Rgb, 10, PlanarColor::Yuv(YuvMatrix::Bt709), Range::Limited, (1, 0));
        let data: Vec<u8> = [940u16, 64, 512, 512].iter().flat_map(|v| v.to_le_bytes()).collect();
        let p = probe(&l, &data, 0, 0, 1, Look::default());
        assert!(p.rgb.iter().chain(&p.shown).all(|v| (v - 1.0).abs() < 1e-6), "{p:?}");
        let text: Vec<String> = p.values(ProbeValues::Original, false).into_iter().map(value_text).collect();
        assert_eq!(text, ["1.0000"; 3]);
        let s = stats(&l, &data, PxRect { x: 0, y: 0, w: 2, h: 1 }, 2);
        assert_eq!((s[0].min, s[0].max, s[0].mean), (64.0, 940.0, 502.0));
    }

    #[test]
    fn float_probe_and_stats_use_values() {
        let vals = [[0.5f32, 2.0, -0.25], [1.5, 0.0, 0.75]];
        let data: Vec<u8> = vals.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        let l = PixelLayout::interleaved_float(2, 1, ChannelLayout::Rgb, SampleType::Float, false, 24);
        let p = probe(&l, &data, 0, 0, 1, Look::default());
        assert_eq!(p.rgb, [0.5, 2.0, -0.25]);
        assert_eq!(p.values(ProbeValues::Shown, false), vec![0.5, 2.0, -0.25]);
        let s = stats(&l, &data, PxRect { x: 0, y: 0, w: 2, h: 1 }, 2);
        assert_eq!((s[1].min, s[1].max, s[1].mean, s[1].std), (0.0, 2.0, 1.0, 1.0));
        assert_eq!(s[2].min, -0.25);
    }

    #[test]
    fn linear_source_shows_through_the_view_transform() {
        // 18% grey at -1 EV... then +1 EV before the sRGB curve: shown as sRGB(0.18) ≈ 0.4614.
        let data: Vec<u8> = [0.09f32; 3].iter().flat_map(|v| v.to_le_bytes()).collect();
        let l = PixelLayout::interleaved_float(1, 1, ChannelLayout::Rgb, SampleType::Float, false, 12);
        let display = lantern_render::ViewTransform::Auto.resolve(lantern_core::Transfer::Linear, false);
        let p = probe(&l, &data, 0, 0, 1, Look { gain: 2.0, display, ..Look::default() });
        assert!(p.shown.iter().all(|v| (v - 0.4614).abs() < 1e-4), "{p:?}");
        assert!((p.rgb[0] - 0.09).abs() < 1e-7, "original values ignore the view");
    }

    fn code(x: u32, y: u32, c: u32, bits: u8) -> u32 {
        (x * 37 + y * 101 + c * 1013) % (1 << bits)
    }

    /// Brute-force reference over the generator itself (not through the reader).
    fn reference(r: PxRect, c: u32, bits: u8) -> ChannelStats {
        let vals: Vec<f64> = (r.y..r.y + r.h).flat_map(|y| (r.x..r.x + r.w).map(move |x| code(x, y, c, bits) as f64)).collect();
        let mean = vals.iter().sum::<f64>() / vals.len() as f64;
        let std = (vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / vals.len() as f64).sqrt();
        ChannelStats {
            min: vals.iter().cloned().fold(f64::MAX, f64::min),
            max: vals.iter().cloned().fold(0.0, f64::max),
            mean,
            std,
        }
    }

    #[test]
    fn stats_match_brute_force_for_every_layout() {
        let cases = [
            (ChannelLayout::Rgb, 10, Packing::FilledA),
            (ChannelLayout::Rgb, 12, Packing::Packed),
            (ChannelLayout::Rgba, 12, Packing::Packed),
            (ChannelLayout::Luma, 12, Packing::Packed),
            (ChannelLayout::Rgb, 12, Packing::FilledB),
            (ChannelLayout::Rgb, 16, Packing::FilledA),
            (ChannelLayout::Abgr, 16, Packing::FilledA),
            (ChannelLayout::Rgba, 8, Packing::Packed),
        ];
        for (ch, bits, packing) in cases {
            let (layout, img) = image(ch, bits, packing, 61, 23);
            for r in [PxRect { x: 0, y: 0, w: 61, h: 23 }, PxRect { x: 7, y: 3, w: 20, h: 11 }, PxRect { x: 60, y: 22, w: 1, h: 1 }] {
                for threads in [1, 4, 64] {
                    let s = stats(&layout, img.data(), r, threads);
                    for c in 0..ch.count() {
                        let want = reference(r, c, bits);
                        let got = s[c as usize];
                        assert_eq!((got.min, got.max), (want.min, want.max), "{ch:?} {bits} {r:?} ch{c}");
                        assert!((got.mean - want.mean).abs() < 1e-9 && (got.std - want.std).abs() < 1e-6, "{ch:?} {bits} {r:?} ch{c}: {got:?} vs {want:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn probe_area_is_clipped_at_the_border() {
        let (layout, img) = image(ChannelLayout::Rgb, 12, Packing::Packed, 20, 10);
        let one = probe(&layout, img.data(), 5, 5, 1, Look::default());
        assert_eq!(one.count, 1);
        for c in 0..3 {
            assert!((one.rgb[c as usize] - code(5, 5, c, 12) as f64 / 4095.0).abs() < 1e-6);
        }
        // 5x5 at the corner keeps only the 3x3 inside the image.
        let corner = probe(&layout, img.data(), 0, 0, 5, Look::default());
        assert_eq!(corner.count, 9);
        let want = reference(PxRect { x: 0, y: 0, w: 3, h: 3 }, 1, 12).mean;
        assert!((corner.rgb[1] - want / 4095.0).abs() < 1e-6);
        // 15 wide at the far corner.
        assert_eq!(probe(&layout, img.data(), 19, 9, 15, Look::default()).count, 8 * 8);
    }

    #[test]
    fn displayed_value_follows_lut_and_exposure() {
        let (layout, img) = image(ChannelLayout::Luma, 12, Packing::Packed, 4, 4);
        let v = code(1, 2, 0, 12) as f32 / 4095.0;
        // A 1D LUT that halves everything; exposure +1 EV doubles it back.
        let lut = Lut {
            title: String::new(),
            shaper: Some(lantern_lut::Lut1d { size: 2, data: vec![[0.0; 3], [0.5; 3]], domain_min: [0.0; 3], domain_max: [1.0; 3] }),
            cube: None,
        };
        let p = probe(&layout, img.data(), 1, 2, 1, Look { lut: Some(&lut), gain: 2.0, ..Look::default() });
        for c in 0..3 {
            assert!((p.shown[c] - v as f64).abs() < 1e-6, "{p:?}");
        }
        let p = probe(&layout, img.data(), 1, 2, 1, Look::default());
        assert!((p.shown[0] - v as f64).abs() < 1e-7 && p.shown[0] == p.shown[2], "mono shows as grey");
        assert_eq!(p.values(ProbeValues::Original, true).len(), 1);
    }
}
