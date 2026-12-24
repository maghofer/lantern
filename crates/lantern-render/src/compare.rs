//! A/B compare on the GPU: two frames, each through its own LUT or view curve, combined as
//! toggle, wipe or blend. The shader is `compare.wgsl`; it gets its own pipeline, built only once a
//! second source is open, so the single-source display pipeline (and start-up) is unchanged.
//!
//! Everything is placed in **A's pixel space**: B is drawn where [`BPlace`] puts it (fitted into a
//! rectangle of A, e.g. the marquee around the content area of an overscan scan), and the wipe line
//! is a point and a normal in A's pixels. [`compare_rgb`] is the CPU twin of `fs_compare`.

use lantern_lut::Lut;

use crate::{Channel, Display, display_rgb};

/// How A and B are combined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompareMode {
    /// A only (as without B, but drawn by the compare pipeline).
    #[default]
    A,
    /// B only, placed in A's space; outside B the background shows.
    B,
    /// A on one side of a line, B on the other.
    Wipe,
    /// B over A at an opacity.
    Blend,
    /// |A − B| (displayed or raw values), scaled by a gain, or the pixels above a threshold.
    Difference,
}

impl CompareMode {
    /// Value of `Compare::mode` in `compare.wgsl`.
    pub fn id(self) -> u32 {
        match self {
            Self::A => 0,
            Self::B => 1,
            Self::Wipe => 2,
            Self::Blend => 3,
            Self::Difference => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::Wipe => "Wipe",
            Self::Blend => "Blend",
            Self::Difference => "Difference",
        }
    }

    /// Name in `state.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::Wipe => "wipe",
            Self::Blend => "blend",
            Self::Difference => "difference",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        [Self::A, Self::B, Self::Wipe, Self::Blend, Self::Difference].into_iter().find(|m| m.name() == s)
    }
}

/// Grey shown where B has no pixels (mode B), linear 0..1 like the viewer's background.
pub const BACKGROUND: f32 = 0.07;
/// Colour of the wipe line.
pub const WIPE_LINE: [f32; 3] = [0.94, 0.67, 0.31];
/// Difference with a threshold: pixels above it, and how much the rest of A is dimmed (also
/// outside B in difference mode).
pub const ABOVE_THRESHOLD: [f32; 3] = [1.0, 0.2, 0.8];
pub const DIM: f32 = 0.35;

/// `CompareUniform::diff_flags`: show the difference per channel in colour (else the largest
/// channel in grey); compare raw values (else displayed ones); paint pixels above the threshold.
pub const DIFF_COLOUR: u32 = 1;
pub const DIFF_RAW: u32 = 2;
pub const DIFF_THRESHOLD: u32 = 4;

/// Matches `Compare` in `compare.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CompareUniform {
    /// A's size in pixels.
    pub a_size: [f32; 2],
    /// B's top-left corner and size, in A's pixels.
    pub b_origin: [f32; 2],
    pub b_size: [f32; 2],
    /// A point on the wipe line and its unit normal, in A's pixels. B is shown where
    /// `dot(p - point, normal) >= 0`.
    pub wipe_point: [f32; 2],
    pub wipe_normal: [f32; 2],
    pub mode: u32,
    /// Blend: B's opacity 0..1.
    pub blend: f32,
    /// Wipe: half the line's width in A's pixels (0: no line).
    pub line_half: f32,
    /// Difference: gain on |A − B|, the threshold (on the largest channel, before the gain), and
    /// `DIFF_*` flags.
    pub diff_gain: f32,
    pub threshold: f32,
    pub diff_flags: u32,
}

/// Where B is drawn, in A's pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BPlace {
    pub origin: [f32; 2],
    pub size: [f32; 2],
}

/// An image's size in pixels and its pixel aspect ratio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub par: f64,
}

/// Where B goes in A: pixel for pixel when both have the same size and pixel aspect; otherwise B
/// fitted (keeping its displayed aspect, centred) into `target` (x, y, w, h in A's pixels; usually
/// A's marquee), or into the whole of A when there is no target.
pub fn fit_b(a: Frame, b: Frame, target: Option<[f64; 4]>) -> BPlace {
    if a.width == b.width && a.height == b.height && (a.par - b.par).abs() < 1e-9 {
        return BPlace { origin: [0.0, 0.0], size: [b.width as f32, b.height as f32] };
    }
    let [tx, ty, tw, th] = target.unwrap_or([0.0, 0.0, a.width as f64, a.height as f64]);
    // Work in display units (A pixels widened by A's pixel aspect), fit, then back to A pixels.
    let (target_w, target_h) = (tw * a.par, th);
    let (bw, bh) = (b.width as f64 * b.par, b.height as f64);
    let s = (target_w / bw).min(target_h / bh);
    let (w, h) = (bw * s / a.par, bh * s);
    BPlace { origin: [(tx + (tw - w) / 2.0) as f32, (ty + (th - h) / 2.0) as f32], size: [w as f32, h as f32] }
}

impl BPlace {
    /// Moved by `offset` (A pixels) and scaled by `scale` about its centre.
    pub fn adjusted(self, offset: [f32; 2], scale: f32) -> BPlace {
        let c = [self.origin[0] + self.size[0] / 2.0 + offset[0], self.origin[1] + self.size[1] / 2.0 + offset[1]];
        let size = [self.size[0] * scale, self.size[1] * scale];
        BPlace { origin: [c[0] - size[0] / 2.0, c[1] - size[1] / 2.0], size }
    }

    /// B's texture coordinates at A pixel position `p`, and whether `p` is on B.
    pub fn uv(self, p: [f32; 2]) -> ([f32; 2], bool) {
        let uv = [(p[0] - self.origin[0]) / self.size[0], (p[1] - self.origin[1]) / self.size[1]];
        (uv, uv.iter().all(|t| (0.0..1.0).contains(t)))
    }
}

/// A wipe line through `point` (A pixels) at `angle` radians: 0 is a vertical line with A on the
/// left and B on the right; π/2 is horizontal with A above and B below.
pub fn wipe_normal(angle: f32) -> [f32; 2] {
    [angle.cos(), angle.sin()]
}

/// One displayed pixel of a side: [`display_rgb`], then the channel view and the clamp to 0..1.
/// Mirrors `shade` in `compare.wgsl` (and `fs_main` in `display.wgsl`).
pub fn shown_rgb(rgba: [f32; 4], mono: bool, lut: Option<&Lut>, gain: f32, d: Display, channel: Channel) -> [f32; 3] {
    let rgb = display_rgb(rgba, mono, lut, gain, d);
    let v = match channel {
        Channel::Rgb => rgb,
        Channel::Red => [rgb[0]; 3],
        Channel::Green => [rgb[1]; 3],
        Channel::Blue => [rgb[2]; 3],
        Channel::Alpha => [rgba[3] * gain; 3],
        Channel::Luma => [0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]; 3],
    };
    v.map(|x| x.clamp(0.0, 1.0))
}

/// One pixel of a side as the compare shader sees it: the displayed colour ([`shown_rgb`]) and the
/// raw unpacked values (mono expanded to grey).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Px {
    pub shown: [f32; 3],
    pub raw: [f32; 4],
}

impl Px {
    pub fn new(rgba: [f32; 4], mono: bool, lut: Option<&Lut>, gain: f32, d: Display, channel: Channel) -> Px {
        let raw = if mono { [rgba[0], rgba[0], rgba[0], rgba[3]] } else { rgba };
        Px { shown: shown_rgb(rgba, mono, lut, gain, d, channel), raw }
    }
}

/// |A − B| as difference mode measures it: of the displayed colours, or (`raw`) of the raw values
/// through the channel view (no exposure). Mirrors `diff_of` in `compare.wgsl`.
pub fn diff(a: Px, b: Px, raw: bool, channel: Channel) -> [f32; 3] {
    if !raw {
        return [0, 1, 2].map(|i| (a.shown[i] - b.shown[i]).abs());
    }
    let d = [0, 1, 2, 3].map(|i| (a.raw[i] - b.raw[i]).abs());
    match channel {
        Channel::Rgb => [d[0], d[1], d[2]],
        Channel::Red => [d[0]; 3],
        Channel::Green => [d[1]; 3],
        Channel::Blue => [d[2]; 3],
        Channel::Alpha => [d[3]; 3],
        Channel::Luma => [0.2126 * d[0] + 0.7152 * d[1] + 0.0722 * d[2]; 3],
    }
}

/// What `fs_compare` outputs at A pixel position `p` (a pixel centre), given A's pixel there and
/// B's pixel at a texture coordinate, with `channel` the channel view. Mirrors `fs_compare`.
pub fn compare_rgb(p: [f32; 2], a: Px, b_at: impl Fn([f32; 2]) -> Px, c: &CompareUniform, channel: Channel) -> [f32; 3] {
    let place = BPlace { origin: c.b_origin, size: c.b_size };
    let (uv, inside) = place.uv(p);
    let b = || b_at(uv.map(|t| t.clamp(0.0, 1.0))).shown;
    let a_px = a;
    let a = a.shown;
    match c.mode {
        4 => {
            let dim = a.map(|v| v * DIM);
            if !inside {
                return dim;
            }
            let d = diff(a_px, b_at(uv.map(|t| t.clamp(0.0, 1.0))), c.diff_flags & DIFF_RAW != 0, channel);
            let m = d[0].max(d[1]).max(d[2]);
            if c.diff_flags & DIFF_THRESHOLD != 0 {
                if m > c.threshold { ABOVE_THRESHOLD } else { dim }
            } else if c.diff_flags & DIFF_COLOUR != 0 {
                d.map(|v| (v * c.diff_gain).clamp(0.0, 1.0))
            } else {
                [(m * c.diff_gain).clamp(0.0, 1.0); 3]
            }
        }
        1 => {
            if inside {
                b()
            } else {
                [BACKGROUND; 3]
            }
        }
        2 => {
            let d = (p[0] - c.wipe_point[0]) * c.wipe_normal[0] + (p[1] - c.wipe_point[1]) * c.wipe_normal[1];
            if d.abs() < c.line_half {
                WIPE_LINE
            } else if d >= 0.0 && inside {
                b()
            } else {
                a
            }
        }
        3 if inside => {
            let b = b();
            [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * c.blend)
        }
        _ => a,
    }
}

/// WGSL of B's LUT: `lut.wgsl`'s bindings and functions again, renamed (`lut_b`, `lut_b_data`,
/// `apply_lut_b`, …) and bound in group 1 (bindings 2 and 3). WGSL cannot pass a storage buffer
/// to a function, so B needs its own copy of the code.
pub fn lut_b_wgsl() -> String {
    let src = crate::LUT_WGSL;
    const UNIFORM: &str = "@group(0) @binding(3) var<uniform> lut: LutParams;";
    const DATA: &str = "@group(0) @binding(4) var<storage, read> lut_data: array<vec4<f32>>;";
    let start = src.find(UNIFORM).expect("lut.wgsl: LUT uniform declaration changed");
    assert!(src.contains(DATA), "lut.wgsl: LUT data declaration changed");
    let mut s = src[start..]
        .replace(UNIFORM, "@group(1) @binding(2) var<uniform> lut_b: LutParams;")
        .replace(DATA, "@group(1) @binding(3) var<storage, read> lut_b_data: array<vec4<f32>>;")
        .replace("lut_data[", "lut_b_data[")
        .replace("lut.", "lut_b.");
    for f in ["lut_pos", "lut_cell", "apply_shaper", "cube_at", "apply_cube", "apply_lut"] {
        s = s.replace(&format!("{f}("), &format!("{f}_b("));
    }
    s
}

/// The whole compare shader module: A's LUT, B's LUT, the display shader (bindings, vertex
/// stage, curves) and `compare.wgsl`.
pub fn compare_wgsl() -> String {
    [crate::LUT_WGSL, &lut_b_wgsl(), include_str!("display.wgsl"), include_str!("compare.wgsl")].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, par: f64) -> Frame {
        Frame { width, height, par }
    }

    #[test]
    fn same_size_is_pixel_for_pixel() {
        let p = fit_b(frame(3728, 2480, 1.0), frame(3728, 2480, 1.0), Some([100.0, 100.0, 50.0, 50.0]));
        assert_eq!(p, BPlace { origin: [0.0, 0.0], size: [3728.0, 2480.0] });
    }

    #[test]
    fn copy_fits_into_the_marquee() {
        // 1920 x 1080 copy into a 1.78 content area of a 4096 x 3112 overscan scan.
        let p = fit_b(frame(4096, 3112, 1.0), frame(1920, 1080, 1.0), Some([200.0, 400.0, 3600.0, 2025.0]));
        assert!((p.size[0] - 3600.0).abs() < 0.01 && (p.size[1] - 2025.0).abs() < 0.01, "{p:?}");
        assert_eq!(p.origin, [200.0, 400.0]);
        // Narrower target: fitted by width, centred vertically.
        let p = fit_b(frame(4096, 3112, 1.0), frame(1920, 1080, 1.0), Some([0.0, 0.0, 1920.0, 2000.0]));
        assert_eq!(p.size, [1920.0, 1080.0]);
        assert_eq!(p.origin, [0.0, 460.0]);
    }

    #[test]
    fn no_marquee_fits_into_the_whole_frame() {
        let p = fit_b(frame(4096, 3112, 1.0), frame(2048, 1556, 1.0), None);
        assert_eq!(p, BPlace { origin: [0.0, 0.0], size: [4096.0, 3112.0] });
    }

    #[test]
    fn pixel_aspect_is_respected() {
        // Anamorphic B (PAR 2) shown in a square-pixel A: twice as wide as its pixels say.
        // 500 x 500 at PAR 2 displays as 2:1, so in a 3:1 A it is 2000 x 1000, centred.
        let p = fit_b(frame(3000, 1000, 1.0), frame(500, 500, 2.0), None);
        assert_eq!(p.size, [2000.0, 1000.0]);
        assert_eq!(p.origin, [500.0, 0.0]);
        // Square-pixel B in an anamorphic A (PAR 2): half as many A pixels wide.
        let p = fit_b(frame(1000, 1000, 2.0), frame(1000, 1000, 1.0), None);
        assert_eq!(p.size, [500.0, 1000.0]);
    }

    #[test]
    fn adjust_moves_and_scales_about_the_centre() {
        let p = BPlace { origin: [100.0, 100.0], size: [200.0, 100.0] }.adjusted([10.0, -5.0], 2.0);
        assert_eq!(p, BPlace { origin: [10.0, 45.0], size: [400.0, 200.0] });
    }

    #[test]
    fn wipe_sides_and_line() {
        let mut c = CompareUniform {
            a_size: [100.0, 50.0],
            b_size: [100.0, 50.0],
            wipe_point: [40.0, 0.0],
            wipe_normal: wipe_normal(0.0),
            mode: CompareMode::Wipe.id(),
            ..Default::default()
        };
        let (a, b) = (px(0.1), px(0.9));
        let rgb = Channel::Rgb;
        assert_eq!(compare_rgb([39.5, 10.5], a, |_| b, &c, rgb), a.shown);
        assert_eq!(compare_rgb([40.5, 10.5], a, |_| b, &c, rgb), b.shown);
        c.line_half = 1.0;
        assert_eq!(compare_rgb([40.5, 10.5], a, |_| b, &c, rgb), WIPE_LINE);
        // Horizontal: A above, B below.
        c.wipe_normal = wipe_normal(std::f32::consts::FRAC_PI_2);
        c.wipe_point = [0.0, 20.0];
        assert_eq!(compare_rgb([70.5, 10.5], a, |_| b, &c, rgb), a.shown);
        assert_eq!(compare_rgb([70.5, 30.5], a, |_| b, &c, rgb), b.shown);
    }

    /// A pixel with the same displayed and raw value in every channel.
    fn px(v: f32) -> Px {
        Px { shown: [v; 3], raw: [v, v, v, 1.0] }
    }

    #[test]
    fn outside_b_shows_a_or_background() {
        let rgb = Channel::Rgb;
        let c = CompareUniform { a_size: [100.0, 100.0], b_origin: [50.0, 0.0], b_size: [50.0, 100.0], mode: CompareMode::B.id(), ..Default::default() };
        assert_eq!(compare_rgb([10.5, 10.5], px(0.5), |_| px(0.9), &c, rgb), [BACKGROUND; 3]);
        let c = CompareUniform { mode: CompareMode::Blend.id(), blend: 0.25, ..c };
        assert_eq!(compare_rgb([10.5, 10.5], px(0.5), |_| px(0.9), &c, rgb), [0.5; 3]);
        let mixed = compare_rgb([60.5, 10.5], px(0.5), |_| px(0.9), &c, rgb);
        assert!(mixed.iter().all(|v| (v - 0.6).abs() < 1e-6), "{mixed:?}");
        // Difference: A dimmed where B has no pixels.
        let c = CompareUniform { mode: CompareMode::Difference.id(), diff_gain: 4.0, ..c };
        assert_eq!(compare_rgb([10.5, 10.5], px(0.5), |_| px(0.9), &c, rgb), [0.5 * DIM; 3]);
    }

    #[test]
    fn difference_gain_colour_threshold_and_raw() {
        let rgb = Channel::Rgb;
        let a = Px { shown: [0.5, 0.5, 0.5], raw: [0.2, 0.3, 0.4, 1.0] };
        let b = Px { shown: [0.55, 0.5, 0.25], raw: [0.2, 0.3, 0.45, 0.5] };
        let mut c = CompareUniform { a_size: [10.0, 10.0], b_size: [10.0, 10.0], mode: CompareMode::Difference.id(), diff_gain: 2.0, ..Default::default() };
        let near = |x: [f32; 3], y: [f32; 3]| x.iter().zip(&y).all(|(p, q)| (p - q).abs() < 1e-6);
        // Grey: the largest channel (blue, 0.25) times the gain.
        assert!(near(compare_rgb([1.5, 1.5], a, |_| b, &c, rgb), [0.5; 3]));
        c.diff_flags = DIFF_COLOUR;
        assert!(near(compare_rgb([1.5, 1.5], a, |_| b, &c, rgb), [0.1, 0.0, 0.5]));
        c.diff_gain = 8.0;
        assert!(near(compare_rgb([1.5, 1.5], a, |_| b, &c, rgb), [0.4, 0.0, 1.0]), "clamped");
        // Raw: only blue differs by 0.05; alpha by 0.5 shows in the alpha view only.
        c.diff_flags = DIFF_COLOUR | DIFF_RAW;
        assert!(near(compare_rgb([1.5, 1.5], a, |_| b, &c, rgb), [0.0, 0.0, 0.4]));
        assert!(near(compare_rgb([1.5, 1.5], a, |_| b, &c, Channel::Alpha), [1.0; 3]));
        // Threshold on the largest channel, before the gain.
        c.diff_flags = DIFF_RAW | DIFF_THRESHOLD;
        c.threshold = 0.04;
        assert_eq!(compare_rgb([1.5, 1.5], a, |_| b, &c, rgb), ABOVE_THRESHOLD);
        c.threshold = 0.06;
        assert_eq!(compare_rgb([1.5, 1.5], a, |_| b, &c, rgb), [0.5 * DIM; 3]);
    }

    #[test]
    fn b_lut_code_is_renamed_and_rebound() {
        let s = lut_b_wgsl();
        assert!(s.contains("@group(1) @binding(2) var<uniform> lut_b"));
        assert!(s.contains("fn apply_lut_b("));
        assert!(!s.contains("@group(0)"), "B's LUT must not bind into A's group");
        assert!(!s.contains("lut.") && !s.contains("lut_data["), "every use renamed");
        assert!(!s.contains("struct LutParams"), "the struct comes from A's copy");
    }
}
