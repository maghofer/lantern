//! Deinterlacing for a look at interlaced video as it would be deinterlaced.
//!
//! Spatial filters on one frame (no motion detection, no neighbouring frames), run on the GPU
//! after the unpack (`deinterlace.wgsl`), so the viewer, compare, scopes and stills all see the
//! same picture. Off by default: an interlaced source should show its combing.
//!
//! Each output line is a weighted sum of at most three lines of the frame ([`Deinterlace::taps`]);
//! the shader does the same sums.

/// How the frame's two fields are combined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Deinterlace {
    #[default]
    Off,
    /// The top field (lines 0, 2, 4, … from the top), the other field's lines interpolated
    /// from the lines above and below.
    Top,
    /// The bottom field (lines 1, 3, 5, …), the other lines interpolated.
    Bottom,
    /// Both fields blended: each line ¼ the line above, ½ itself, ¼ the line below. Full
    /// vertical detail where nothing moves, a double image where something does.
    Blend,
}

impl Deinterlace {
    pub const ALL: [Deinterlace; 4] = [Self::Off, Self::Top, Self::Bottom, Self::Blend];

    /// Value of `mode` in `deinterlace.wgsl`.
    pub fn id(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Top => 1,
            Self::Bottom => 2,
            Self::Blend => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Top => "Top field",
            Self::Bottom => "Bottom field",
            Self::Blend => "Blend fields",
        }
    }

    /// Short form for status texts ("deinterlaced: top field").
    pub fn short(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Top => "top field",
            Self::Bottom => "bottom field",
            Self::Blend => "blend",
        }
    }

    pub fn is_on(self) -> bool {
        self != Self::Off
    }

    /// The lines output line `y` of a frame `h` lines high is made of, with their weights
    /// (summing to 1; unused taps have weight 0). Lines past the edges are mirrored back inside
    /// so a field's line is never interpolated from the other field. Shader twin: `fs` in
    /// `deinterlace.wgsl`.
    pub fn taps(self, y: u32, h: u32) -> [(u32, f32); 3] {
        let above = if y > 0 { y - 1 } else { (h > 1) as u32 };
        let below = if y + 1 < h { y + 1 } else { y.saturating_sub(1) };
        let keep = |field: u32| y % 2 == field || h < 2;
        match self {
            Self::Off => [(y, 1.0), (y, 0.0), (y, 0.0)],
            Self::Top if keep(0) => [(y, 1.0), (y, 0.0), (y, 0.0)],
            Self::Bottom if keep(1) => [(y, 1.0), (y, 0.0), (y, 0.0)],
            Self::Top | Self::Bottom => [(above, 0.5), (below, 0.5), (y, 0.0)],
            Self::Blend => [(above, 0.25), (y, 0.5), (below, 0.25)],
        }
    }
}

/// The deinterlace pass's uniform block (`Params` in `deinterlace.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct DeinterlaceParams {
    pub mode: u32,
    pub _pad: [u32; 3],
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(d: Deinterlace, y: u32, h: u32) -> Vec<(u32, f32)> {
        d.taps(y, h).into_iter().filter(|t| t.1 != 0.0).collect()
    }

    #[test]
    fn off_and_kept_lines_are_untouched() {
        for y in 0..6 {
            assert_eq!(rows(Deinterlace::Off, y, 6), [(y, 1.0)]);
        }
        assert_eq!(rows(Deinterlace::Top, 2, 6), [(2, 1.0)]);
        assert_eq!(rows(Deinterlace::Bottom, 3, 6), [(3, 1.0)]);
    }

    #[test]
    fn other_field_is_interpolated_from_the_kept_one() {
        assert_eq!(rows(Deinterlace::Top, 3, 6), [(2, 0.5), (4, 0.5)]);
        assert_eq!(rows(Deinterlace::Bottom, 2, 6), [(1, 0.5), (3, 0.5)]);
        // Edges: mirrored, so the taps stay in the kept field.
        assert_eq!(rows(Deinterlace::Top, 5, 6), [(4, 0.5), (4, 0.5)]);
        assert_eq!(rows(Deinterlace::Bottom, 0, 6), [(1, 0.5), (1, 0.5)]);
        // Odd height: the last line is a top-field line.
        assert_eq!(rows(Deinterlace::Bottom, 4, 5), [(3, 0.5), (3, 0.5)]);
    }

    #[test]
    fn blend_is_1_2_1() {
        assert_eq!(rows(Deinterlace::Blend, 2, 6), [(1, 0.25), (2, 0.5), (3, 0.25)]);
        assert_eq!(rows(Deinterlace::Blend, 0, 6), [(1, 0.25), (0, 0.5), (1, 0.25)]);
        assert_eq!(rows(Deinterlace::Blend, 5, 6), [(4, 0.25), (5, 0.5), (4, 0.25)]);
    }

    #[test]
    fn tiny_frames_stay_in_range() {
        for d in Deinterlace::ALL {
            for h in 1..4 {
                for y in 0..h {
                    let t = d.taps(y, h);
                    assert!(t.iter().all(|t| t.0 < h), "{d:?} y {y} h {h}: {t:?}");
                    assert!((t.iter().map(|t| t.1).sum::<f32>() - 1.0).abs() < 1e-6);
                }
            }
        }
    }
}
