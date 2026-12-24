//! View transform for linear sources, and the CPU reference of the display shader's colour math.
//!
//! Linear (scene-referred) images such as EXR or float TIFF look dark and flat when their values
//! go to the screen as they are. With no LUT on, the viewer applies a display curve: sRGB by
//! default, or BT.1886 (gamma 2.4) for a Rec.709 grading monitor. A LUT, when on, replaces the
//! curve. Exposure moves in front of the LUT/curve for linear sources (scene exposure in stops);
//! for log and video sources it stays after the LUT, as before.

use lantern_core::Transfer;
use lantern_lut::Lut;

/// The user's choice in the View menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewTransform {
    /// sRGB for linear sources; other sources as they are.
    #[default]
    Auto,
    /// sRGB curve for every source.
    Srgb,
    /// BT.1886 (gamma 2.4) for every source.
    Rec709,
    /// Never a curve: values to the screen as they are.
    Raw,
}

impl ViewTransform {
    pub const ALL: [ViewTransform; 4] = [Self::Auto, Self::Srgb, Self::Rec709, Self::Raw];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Srgb => "sRGB",
            Self::Rec709 => "Rec.709 2.4",
            Self::Raw => "Raw",
        }
    }

    /// Name in `state.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Srgb => "srgb",
            Self::Rec709 => "rec709",
            Self::Raw => "raw",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.name() == s)
    }

    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|v| *v == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// The curve this choice asks for on a source with this transfer (before a LUT overrides it).
    pub fn curve(self, transfer: Transfer) -> Curve {
        match self {
            Self::Auto if transfer == Transfer::Linear => Curve::Srgb,
            Self::Auto | Self::Raw => Curve::None,
            Self::Srgb => Curve::Srgb,
            Self::Rec709 => Curve::Bt1886,
        }
    }

    /// The display math for a frame: this choice, the source's transfer, and whether a LUT is on.
    pub fn resolve(self, transfer: Transfer, lut_on: bool) -> Display {
        Display { curve: if lut_on { Curve::None } else { self.curve(transfer) }, exposure_first: transfer == Transfer::Linear, invert: false }
    }
}

/// A display curve (linear light to screen code values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Curve {
    #[default]
    None,
    /// IEC 61966-2-1 sRGB encoding (linear segment near black, then 1/2.4 power).
    Srgb,
    /// Inverse of the BT.1886 EOTF with a zero black level: a pure 1/2.4 power.
    Bt1886,
}

impl Curve {
    /// Value of `View::curve` in `display.wgsl`.
    pub fn id(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Srgb => 1,
            Self::Bt1886 => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Srgb => "sRGB",
            Self::Bt1886 => "Rec.709 2.4",
        }
    }

    /// One value through the curve. Negative values come out negative or zero (clamped later).
    pub fn apply(self, v: f32) -> f32 {
        match self {
            Self::None => v,
            Self::Srgb if v <= 0.003_130_8 => v * 12.92,
            Self::Srgb => 1.055 * v.powf(1.0 / 2.4) - 0.055,
            Self::Bt1886 => v.max(0.0).powf(1.0 / 2.4),
        }
    }
}

/// The colour math for one frame, as resolved from the view choice, transfer and LUT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Display {
    pub curve: Curve,
    /// Exposure before the LUT/curve (linear sources) rather than after.
    pub exposure_first: bool,
    /// Show `1 - value` (negatives as positives, roughly), after the LUT or curve and exposure.
    pub invert: bool,
}

/// What the display shader shows for one pixel before the channel view and the clamp to 0..1:
/// mono expanded to grey, exposure (linear sources), then the LUT or the curve, then exposure
/// (other sources), then the inversion. Mirrors `fs_main` in `display.wgsl`.
pub fn display_rgb(rgba: [f32; 4], mono: bool, lut: Option<&Lut>, gain: f32, d: Display) -> [f32; 3] {
    let mut rgb = if mono { [rgba[0]; 3] } else { [rgba[0], rgba[1], rgba[2]] };
    if d.exposure_first {
        rgb = rgb.map(|v| v * gain);
    }
    rgb = match lut {
        Some(l) => l.apply(rgb),
        None => rgb.map(|v| d.curve.apply(v)),
    };
    if !d.exposure_first {
        rgb = rgb.map(|v| v * gain);
    }
    if d.invert {
        rgb = rgb.map(|v| 1.0 - v);
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curves_hit_known_values() {
        // sRGB: 18% grey -> ~0.4614; 1 -> 1; the linear toe.
        assert!((Curve::Srgb.apply(0.18) - 0.4614).abs() < 1e-4);
        assert!((Curve::Srgb.apply(1.0) - 1.0).abs() < 1e-6);
        assert!((Curve::Srgb.apply(0.002) - 0.02584).abs() < 1e-6);
        assert!((Curve::Bt1886.apply(0.18) - 0.18f32.powf(1.0 / 2.4)).abs() < 1e-6);
        assert_eq!(Curve::Bt1886.apply(-0.5), 0.0);
        assert_eq!(Curve::None.apply(0.3), 0.3);
    }

    #[test]
    fn auto_only_touches_linear_sources_and_a_lut_wins() {
        let a = ViewTransform::Auto;
        assert_eq!(a.resolve(Transfer::Linear, false), Display { curve: Curve::Srgb, exposure_first: true, invert: false });
        assert_eq!(a.resolve(Transfer::Log, false), Display { curve: Curve::None, exposure_first: false, invert: false });
        assert_eq!(a.resolve(Transfer::Linear, true), Display { curve: Curve::None, exposure_first: true, invert: false });
        assert_eq!(ViewTransform::Rec709.resolve(Transfer::Video, false).curve, Curve::Bt1886);
        assert_eq!(ViewTransform::Raw.resolve(Transfer::Linear, false).curve, Curve::None);
    }

    #[test]
    fn exposure_order() {
        // Linear source: +1 EV doubles the light before the curve; others: after.
        let lin = ViewTransform::Auto.resolve(Transfer::Linear, false);
        let v = display_rgb([0.09, 0.09, 0.09, 1.0], false, None, 2.0, lin);
        assert!((v[0] - Curve::Srgb.apply(0.18)).abs() < 1e-6);
        let log = ViewTransform::Auto.resolve(Transfer::Log, false);
        assert_eq!(display_rgb([0.25, 0.5, 0.75, 1.0], false, None, 2.0, log), [0.5, 1.0, 1.5]);
        // Inverted after exposure: 0.25 * 2 = 0.5 -> 0.5, 0.125 * 2 -> 0.75; overs go negative.
        let inv = Display { invert: true, ..log };
        assert_eq!(display_rgb([0.25, 0.125, 0.75, 1.0], false, None, 2.0, inv), [0.5, 0.75, -0.5]);
    }

    #[test]
    fn names_round_trip_and_cycle() {
        for v in ViewTransform::ALL {
            assert_eq!(ViewTransform::from_name(v.name()), Some(v));
        }
        assert_eq!(ViewTransform::Raw.next(), ViewTransform::Auto);
    }
}
