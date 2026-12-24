//! Raw (undecoded) pixel layouts.
//!
//! Readers do not convert pixels on the CPU. They describe the bytes as they are (in the file,
//! or as a decoder left them) with a [`PixelLayout`], and the GPU unpacks them.
//! [`PixelLayout::sample`] and [`PixelLayout::rgba`] are the CPU reference for that unpack. They
//! are used by tests, the pixel probe and any CPU fallback, and must stay in step with
//! `lantern-render`'s `unpack.wgsl` (the GPU test checks this).
//!
//! Two kinds of layout:
//! - **Interleaved**: all samples of a pixel together, one line after another (DPX, TIFF, PNG,
//!   decoded EXR). Integer samples use DPX semantics ([`Packing`]); half and float samples are
//!   stored as they are.
//! - **Planar**: one plane per component with its own offset and line stride, FFmpeg style
//!   (`yuv422p10le`, `nv12`, `p010le`, `gbrp12le`, `gray10le`, ...). Samples wider than 8 bits sit
//!   in 16-bit containers. Y'CbCr is converted to RGB with the stream's matrix and range.
//!   A single plane can also be a Bayer mosaic (raw scanner and camera files), demosaiced to RGB
//!   (see [`PlanarColor::Bayer`]).

use crate::{Metadata, Timecode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChannelLayout {
    Luma,
    Alpha,
    /// Grey plus alpha (PNG, TIFF).
    LumaAlpha,
    Rgb,
    Rgba,
    Abgr,
}

impl ChannelLayout {
    pub fn count(self) -> u32 {
        match self {
            Self::Luma | Self::Alpha => 1,
            Self::LumaAlpha => 2,
            Self::Rgb => 3,
            Self::Rgba | Self::Abgr => 4,
        }
    }

    pub fn has_alpha(self) -> bool {
        matches!(self, Self::Alpha | Self::LumaAlpha | Self::Rgba | Self::Abgr)
    }

    /// A single image channel shown as grey (alpha aside).
    pub fn is_mono(self) -> bool {
        matches!(self, Self::Luma | Self::Alpha | Self::LumaAlpha)
    }

    /// Stable id shared with the GPU unpack shader.
    pub fn shader_id(self) -> u32 {
        match self {
            Self::Luma => 0,
            Self::Rgb => 1,
            Self::Rgba => 2,
            Self::Abgr => 3,
            Self::Alpha => 4,
            Self::LumaAlpha => 5,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Luma => "Y",
            Self::Alpha => "A",
            Self::LumaAlpha => "YA",
            Self::Rgb => "RGB",
            Self::Rgba => "RGBA",
            Self::Abgr => "ABGR",
        }
    }
}

/// How integer samples narrower than their container are stored.
///
/// Interleaved layouts follow DPX. Planar layouts (and interleaved 12-bit) use 16-bit containers,
/// where `FilledA` means the value sits in the high bits (P010) and `FilledB` in the low bits
/// (FFmpeg's `yuv422p10le` and friends).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Packing {
    /// Tightly packed bit stream (DPX packing 0). For 12-bit, samples fill each 32-bit word
    /// (in file byte order) from the least significant bit up and may span two words; eight
    /// samples per three words. Verified against ARRISCAN and DIAMANT scans and FFmpeg.
    /// Also the value for 8-bit and for half/float samples (nothing to pad).
    Packed,
    /// Padding in the least significant bits (DPX "method A", packing 1).
    FilledA,
    /// Padding in the most significant bits (DPX "method B", packing 2).
    FilledB,
}

impl Packing {
    pub fn shader_id(self) -> u32 {
        match self {
            Self::Packed => 0,
            Self::FilledA => 1,
            Self::FilledB => 2,
        }
    }
}

/// What one sample is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleType {
    /// Unsigned integer code of `bit_depth` bits (shown as code / max code).
    UInt,
    /// IEEE half float (16 bits), shown as is.
    Half,
    /// IEEE float (32 bits), shown as is.
    Float,
}

impl SampleType {
    pub fn shader_id(self) -> u32 {
        match self {
            Self::UInt => 0,
            Self::Half => 1,
            Self::Float => 2,
        }
    }
}

/// Y'CbCr to R'G'B' matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum YuvMatrix {
    Bt601,
    Bt709,
    /// BT.2020 non-constant luminance.
    Bt2020,
}

impl YuvMatrix {
    /// (Kr, Kb).
    pub fn kr_kb(self) -> (f32, f32) {
        match self {
            Self::Bt601 => (0.299, 0.114),
            Self::Bt709 => (0.2126, 0.0722),
            Self::Bt2020 => (0.2627, 0.0593),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bt601 => "BT.601",
            Self::Bt709 => "BT.709",
            Self::Bt2020 => "BT.2020",
        }
    }
}

/// Code range of planar video samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Range {
    /// "TV" range: 8-bit Y 16-235, Cb/Cr 16-240 (scaled for higher bit depths).
    Limited,
    /// "PC" range: all codes.
    Full,
}

/// What the planes of a planar layout hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlanarColor {
    /// Planes Y', Cb, Cr (and alpha); converted with this matrix.
    Yuv(YuvMatrix),
    /// Planes G, B, R (and alpha), FFmpeg's `gbrp` order; or a single grey plane.
    Gbr,
    /// Planes X', Y', Z' (full range): DCI digital cinema (DCP) picture. Shown as linear Rec.709
    /// RGB, see [`xyz_to_linear_rgb`].
    Xyz,
    /// One plane holding a colour filter array mosaic (Cintel raw): each pixel is one colour,
    /// the other two are interpolated (Malvar-He-Cutler, see [`PixelLayout::bayer_rgb`]), then
    /// the matrix turns sensor RGB into the RGB shown.
    Bayer(Cfa, ColorMatrix),
}

/// A 3 x 3 matrix applied to RGB, row by row (`r' = m[0] r + m[1] g + m[2] b`, ...). Kept as the
/// bits of its `f32`s, so layouts stay `Eq` and `Hash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColorMatrix([u32; 9]);

impl ColorMatrix {
    pub const IDENTITY: Self = Self([0x3f80_0000, 0, 0, 0, 0x3f80_0000, 0, 0, 0, 0x3f80_0000]);

    pub fn new(rows: [f32; 9]) -> Self {
        Self(rows.map(f32::to_bits))
    }

    pub fn rows(self) -> [f32; 9] {
        self.0.map(f32::from_bits)
    }

    pub fn is_identity(self) -> bool {
        self == Self::IDENTITY
    }

    /// `m * rgb`. Mirrors `unpack.wgsl` (each row as `a * r + b * g + c * b`).
    pub fn apply(self, [r, g, b]: [f32; 3]) -> [f32; 3] {
        let m = self.rows();
        [m[0] * r + m[1] * g + m[2] * b, m[3] * r + m[4] * g + m[5] * b, m[6] * r + m[7] * g + m[8] * b]
    }
}

/// Bayer colour filter array pattern: the colours of the top-left 2 x 2 pixels, by rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cfa {
    Rggb,
    Grbg,
    Gbrg,
    Bggr,
}

impl Cfa {
    /// Position of the red pixel in the 2 x 2 cell (blue is diagonally opposite).
    pub fn red_at(self) -> (u32, u32) {
        match self {
            Self::Rggb => (0, 0),
            Self::Grbg => (1, 0),
            Self::Gbrg => (0, 1),
            Self::Bggr => (1, 1),
        }
    }

    fn from_red_at(x: u32, y: u32) -> Self {
        match (x & 1, y & 1) {
            (0, 0) => Self::Rggb,
            (1, 0) => Self::Grbg,
            (0, _) => Self::Gbrg,
            _ => Self::Bggr,
        }
    }

    /// The pattern after mirroring an image of `width` x `height` pixels (odd sizes keep it).
    pub fn flipped(self, h: bool, v: bool, width: u32, height: u32) -> Self {
        let (mut x, mut y) = self.red_at();
        if h && width.is_multiple_of(2) {
            x ^= 1;
        }
        if v && height.is_multiple_of(2) {
            y ^= 1;
        }
        Self::from_red_at(x, y)
    }

    /// Stable id shared with the GPU unpack shader: red's x plus 2 * red's y.
    pub fn shader_id(self) -> u32 {
        let (x, y) = self.red_at();
        x | (y << 1)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rggb => "RGGB",
            Self::Grbg => "GRBG",
            Self::Gbrg => "GBRG",
            Self::Bggr => "BGGR",
        }
    }
}

/// DCI X'Y'Z' (each 0..1, gamma 2.6) to linear Rec.709 RGB, where 1.0 is DCI white
/// (48 cd/m², ×52.37/48 from the coding range). No chromatic adaptation, as in FFmpeg's own
/// conversion: material mastered from D65 video comes back as it was. Mirrors `xyz_rgb` in
/// `unpack.wgsl`, operation for operation.
pub fn xyz_to_linear_rgb(xyz: [f32; 3]) -> [f32; 3] {
    let [x, y, z] = xyz.map(|v| v.max(0.0).powf(2.6) * XYZ_SCALE);
    let m = XYZ_TO_709;
    [m[0] * x + m[1] * y + m[2] * z, m[3] * x + m[4] * y + m[5] * z, m[6] * x + m[7] * y + m[8] * z]
}

/// 52.37 / 48 (SMPTE 428-1 coding constant over DCI white luminance).
pub const XYZ_SCALE: f32 = 52.37 / 48.0;

/// CIE XYZ to linear Rec.709 / sRGB primaries (D65), row by row.
pub const XYZ_TO_709: [f32; 9] = [3.240_454_2, -1.537_138_5, -0.498_531_4, -0.969_266, 1.876_010_8, 0.041_556, 0.055_643_4, -0.204_025_9, 1.057_225_2];

/// Plane geometry of a planar layout. Plane 0 is Y' (or G or grey), 1 Cb (or B), 2 Cr (or R),
/// 3 alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Planar {
    pub color: PlanarColor,
    pub range: Range,
    /// log2 of the chroma subsampling, horizontal and vertical: (0, 0) 4:4:4, (1, 0) 4:2:2,
    /// (1, 1) 4:2:0, (2, 0) 4:1:1. Chroma is taken from the nearest sample (x >> shift).
    pub chroma_shift: (u8, u8),
    /// Cb and Cr alternate in plane 1 (NV12, P010); plane 2 is unused.
    pub chroma_interleaved: bool,
    /// Byte offset of each plane from the start of the pixel data.
    pub offsets: [u32; 4],
    /// Bytes from one line of each plane to the next.
    pub strides: [u32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Planes {
    Interleaved,
    Planar(Planar),
}

/// Constants for turning planar codes into 0..1 values (identical on CPU and GPU):
/// `y = (code - y_off) * y_mul`, `c = (code - c_off) * c_mul`, then
/// `R = y + r_cr*Cr`, `G = y + g_cb*Cb + g_cr*Cr`, `B = y + b_cb*Cb`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct YuvCoeffs {
    pub y_off: f32,
    pub y_mul: f32,
    pub c_off: f32,
    pub c_mul: f32,
    pub r_cr: f32,
    pub g_cb: f32,
    pub g_cr: f32,
    pub b_cb: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelLayout {
    pub width: u32,
    pub height: u32,
    /// Interleaved: the channels in storage order. Planar: what the planes make: `Luma` (one
    /// plane), `Rgb` (three), `Rgba` (three plus alpha).
    pub channels: ChannelLayout,
    /// Bits per sample: 8..16 for integers, 16 for half, 32 for float.
    pub bit_depth: u8,
    pub packing: Packing,
    pub big_endian: bool,
    /// Bytes from the start of one line to the next (interleaved; for planar, plane 0's).
    pub line_stride: u32,
    pub sample: SampleType,
    pub planes: Planes,
}

impl PixelLayout {
    /// An interleaved integer layout (DPX, TIFF, PNG, ...).
    pub fn interleaved(width: u32, height: u32, channels: ChannelLayout, bit_depth: u8, packing: Packing, big_endian: bool, line_stride: u32) -> Self {
        Self { width, height, channels, bit_depth, packing, big_endian, line_stride, sample: SampleType::UInt, planes: Planes::Interleaved }
    }

    /// An interleaved half or float layout (decoded EXR, float TIFF).
    pub fn interleaved_float(width: u32, height: u32, channels: ChannelLayout, sample: SampleType, big_endian: bool, line_stride: u32) -> Self {
        let bit_depth = if sample == SampleType::Half { 16 } else { 32 };
        Self { width, height, channels, bit_depth, packing: Packing::Packed, big_endian, line_stride, sample, planes: Planes::Interleaved }
    }

    /// A planar integer layout; samples above 8 bits are little-endian, in the low bits of 16-bit
    /// containers (FFmpeg's `...le` formats; set `packing`/`big_endian` afterwards for others).
    pub fn planar(width: u32, height: u32, channels: ChannelLayout, bit_depth: u8, planar: Planar) -> Self {
        let packing = if bit_depth > 8 { Packing::FilledB } else { Packing::Packed };
        Self { width, height, channels, bit_depth, packing, big_endian: false, line_stride: planar.strides[0], sample: SampleType::UInt, planes: Planes::Planar(planar) }
    }

    /// Planes stored one after another without line padding (tests, simple decoders).
    pub fn planar_tight(width: u32, height: u32, channels: ChannelLayout, bit_depth: u8, color: PlanarColor, range: Range, chroma_shift: (u8, u8)) -> Self {
        Self::tight(width, height, channels, bit_depth, color, range, (chroma_shift, false))
    }

    /// Y' plane then one plane of alternating Cb/Cr (NV12, P010), without line padding. For P010
    /// (values in the high bits) set `packing` to `FilledA` afterwards.
    pub fn semi_planar_tight(width: u32, height: u32, channels: ChannelLayout, bit_depth: u8, matrix: YuvMatrix, range: Range, chroma_shift: (u8, u8)) -> Self {
        Self::tight(width, height, channels, bit_depth, PlanarColor::Yuv(matrix), range, (chroma_shift, true))
    }

    fn tight(width: u32, height: u32, channels: ChannelLayout, bit_depth: u8, color: PlanarColor, range: Range, chroma: ((u8, u8), bool)) -> Self {
        let (chroma_shift, chroma_interleaved) = chroma;
        let bps = if bit_depth > 8 { 2 } else { 1 };
        let (cw, ch) = (width.div_ceil(1 << chroma_shift.0), height.div_ceil(1 << chroma_shift.1));
        let mut strides = [width * bps, cw * bps, cw * bps, width * bps];
        let heights = [height, ch, ch, height];
        if chroma_interleaved {
            strides[1] *= 2;
            strides[2] = 0;
        }
        let planes = match channels {
            ChannelLayout::Luma => 1,
            ChannelLayout::Rgba => 4,
            _ => 3,
        };
        let mut offsets = [0u32; 4];
        let mut at = 0;
        for i in 0..4 {
            let used = i < planes && !(chroma_interleaved && i == 2);
            if used {
                offsets[i] = at;
                at += strides[i] * heights[i];
            } else {
                strides[i] = 0;
            }
        }
        Self::planar(width, height, channels, bit_depth, Planar { color, range, chroma_shift, chroma_interleaved, offsets, strides })
    }

    /// A Bayer mosaic in one plane without line padding: 16-bit little-endian containers with
    /// the value in the low bits (8-bit: one byte per pixel). `matrix` turns the demosaiced
    /// sensor RGB into the RGB shown ([`ColorMatrix::IDENTITY`]: as it is).
    pub fn bayer(width: u32, height: u32, bit_depth: u8, cfa: Cfa, matrix: ColorMatrix) -> Self {
        let bps = if bit_depth > 8 { 2 } else { 1 };
        let planar = Planar { color: PlanarColor::Bayer(cfa, matrix), range: Range::Full, chroma_shift: (0, 0), chroma_interleaved: false, offsets: [0; 4], strides: [width * bps, 0, 0, 0] };
        Self::planar(width, height, ChannelLayout::Rgb, bit_depth, planar)
    }

    /// Line stride for DPX-style storage (lines padded to 32-bit words), excluding extra EOL padding.
    pub fn natural_stride(width: u32, channels: ChannelLayout, bit_depth: u8, packing: Packing) -> u32 {
        let samples = width as u64 * channels.count() as u64;
        let words = match (bit_depth, packing) {
            (8, _) => samples.div_ceil(4),
            (10 | 12, Packing::Packed) => (samples * bit_depth as u64).div_ceil(32),
            (10, _) => samples.div_ceil(3),
            (32, _) => samples,
            _ => (samples * 2).div_ceil(4),
        };
        (words * 4) as u32
    }

    /// Can the CPU reference / GPU shader unpack this layout?
    ///
    /// Packed 10-bit stays unsupported until a real file confirms its bit order.
    pub fn is_supported(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        match (self.planes, self.sample) {
            (Planes::Interleaved, SampleType::UInt) => match self.bit_depth {
                8 => true,
                10 => self.packing != Packing::Packed && self.line_stride.is_multiple_of(4),
                12 if self.packing == Packing::Packed => self.line_stride.is_multiple_of(4),
                12 | 16 => self.line_stride.is_multiple_of(2),
                _ => false,
            },
            (Planes::Interleaved, SampleType::Half) => self.bit_depth == 16 && self.line_stride.is_multiple_of(2),
            (Planes::Interleaved, SampleType::Float) => self.bit_depth == 32 && self.line_stride.is_multiple_of(4),
            (Planes::Planar(p), SampleType::UInt) => {
                let wide = self.bit_depth > 8;
                let shapes_ok = match (self.channels, p.color) {
                    (ChannelLayout::Luma, PlanarColor::Gbr) => !p.chroma_interleaved,
                    (ChannelLayout::Rgb | ChannelLayout::Rgba, PlanarColor::Gbr) => p.chroma_shift == (0, 0) && !p.chroma_interleaved,
                    (ChannelLayout::Rgb | ChannelLayout::Rgba, PlanarColor::Yuv(_)) => p.chroma_shift.0 <= 2 && p.chroma_shift.1 <= 1,
                    (ChannelLayout::Rgb, PlanarColor::Xyz) => p.chroma_shift == (0, 0) && !p.chroma_interleaved,
                    (ChannelLayout::Rgb, PlanarColor::Bayer(..)) => p.chroma_shift == (0, 0) && !p.chroma_interleaved,
                    _ => false,
                };
                let aligned = !wide || p.offsets.iter().chain(&p.strides).all(|v| v.is_multiple_of(2));
                (8..=16).contains(&self.bit_depth) && (wide || self.packing == Packing::Packed) && shapes_ok && aligned
            }
            (Planes::Planar(_), _) => false,
        }
    }

    /// Bytes of pixel data needed for the whole image.
    pub fn data_len(&self) -> usize {
        match self.planes {
            Planes::Interleaved => self.line_stride as usize * self.height as usize,
            Planes::Planar(p) => {
                let ch = self.height.div_ceil(1 << p.chroma_shift.1) as usize;
                let heights = [self.height as usize, ch, ch, self.height as usize];
                (0..4).filter(|&i| p.strides[i] != 0).map(|i| p.offsets[i] as usize + p.strides[i] as usize * heights[i]).max().unwrap_or(0)
            }
        }
    }

    /// Largest code value (integers); 1 for half and float.
    pub fn max_code(&self) -> u32 {
        match self.sample {
            SampleType::UInt => ((1u64 << self.bit_depth) - 1) as u32,
            _ => 1,
        }
    }

    /// Is this Y'CbCr (shown values are converted, not the samples themselves)?
    pub fn is_yuv(&self) -> bool {
        matches!(self.planes, Planes::Planar(Planar { color: PlanarColor::Yuv(_), .. })) && !self.channels.is_mono()
    }

    /// Is a sample's value a float as is (rather than an integer code)?
    pub fn is_float(&self) -> bool {
        self.sample != SampleType::UInt
    }

    /// Component names in storage order (the order of `sample`'s `c`).
    pub fn component_names(&self) -> &'static [&'static str] {
        match (self.planes, self.channels) {
            (Planes::Planar(p), ch) => match (p.color, ch) {
                (_, ChannelLayout::Luma) => &["Y"],
                (PlanarColor::Yuv(_), ChannelLayout::Rgba) => &["Y", "Cb", "Cr", "A"],
                (PlanarColor::Yuv(_), _) => &["Y", "Cb", "Cr"],
                (PlanarColor::Gbr, ChannelLayout::Rgba) => &["G", "B", "R", "A"],
                (PlanarColor::Gbr, _) => &["G", "B", "R"],
                (PlanarColor::Xyz, _) => &["X", "Y", "Z"],
                (PlanarColor::Bayer(..), _) => &["R", "G", "B"],
            },
            (Planes::Interleaved, ch) => match ch {
                ChannelLayout::Luma => &["Y"],
                ChannelLayout::Alpha => &["A"],
                ChannelLayout::LumaAlpha => &["Y", "A"],
                ChannelLayout::Rgb => &["R", "G", "B"],
                ChannelLayout::Rgba => &["R", "G", "B", "A"],
                ChannelLayout::Abgr => &["A", "B", "G", "R"],
            },
        }
    }

    /// Short description, e.g. `10-bit Y'CbCr 4:2:2, BT.709 limited` or `half RGBA`.
    pub fn describe(&self) -> String {
        let depth = match self.sample {
            SampleType::UInt => format!("{}-bit", self.bit_depth),
            SampleType::Half => "half".into(),
            SampleType::Float => "float".into(),
        };
        match self.planes {
            Planes::Interleaved => format!("{depth} {}", self.channels.name()),
            Planes::Planar(p) => {
                let range = match p.range {
                    Range::Limited => "limited",
                    Range::Full => "full",
                };
                let alpha = if self.channels == ChannelLayout::Rgba { "A" } else { "" };
                match (p.color, self.channels) {
                    (_, ChannelLayout::Luma) => format!("{depth} Y planar, {range}"),
                    (PlanarColor::Gbr, _) => format!("{depth} GBR{alpha} planar, {range}"),
                    (PlanarColor::Xyz, _) => format!("{depth} X'Y'Z' (DCI) planar"),
                    (PlanarColor::Bayer(cfa, m), _) => format!("{depth} Bayer {}{}", cfa.name(), if m.is_identity() { "" } else { ", colour matrix" }),
                    (PlanarColor::Yuv(m), _) => {
                        let sub = match p.chroma_shift {
                            (0, 0) => "4:4:4",
                            (1, 0) => "4:2:2",
                            (1, 1) => "4:2:0",
                            (2, 0) => "4:1:1",
                            _ => "4:?:?",
                        };
                        let semi = if p.chroma_interleaved { " semi-planar" } else { "" };
                        format!("{depth} Y'CbCr{alpha} {sub}{semi}, {} {range}", m.name())
                    }
                }
            }
        }
    }

    /// Conversion constants for planar layouts (see [`YuvCoeffs`]). The Y constants also serve
    /// GBR and grey planes; alpha always uses the full range.
    pub fn yuv_coeffs(&self) -> YuvCoeffs {
        let (range, matrix) = match self.planes {
            Planes::Planar(p) => (p.range, if let PlanarColor::Yuv(m) = p.color { Some(m) } else { None }),
            Planes::Interleaved => (Range::Full, None),
        };
        let bits = self.bit_depth.clamp(8, 16) as i32;
        let max = ((1u32 << bits) - 1) as f32;
        let scale = (1u32 << (bits - 8)) as f32;
        let (y_off, y_mul, c_off, c_mul) = match range {
            Range::Limited => (16.0 * scale, 1.0 / (219.0 * scale), 128.0 * scale, 1.0 / (224.0 * scale)),
            Range::Full => (0.0, 1.0 / max, (1u32 << (bits - 1)) as f32, 1.0 / max),
        };
        let (kr, kb) = matrix.unwrap_or(YuvMatrix::Bt709).kr_kb();
        let kg = 1.0 - kr - kb;
        YuvCoeffs {
            y_off,
            y_mul,
            c_off,
            c_mul,
            r_cr: 2.0 * (1.0 - kr),
            g_cb: -2.0 * kb * (1.0 - kb) / kg,
            g_cr: -2.0 * kr * (1.0 - kr) / kg,
            b_cb: 2.0 * (1.0 - kb),
        }
    }

    fn u16_at(&self, data: &[u8], i: usize) -> u32 {
        let b = [data[i], data[i + 1]];
        (if self.big_endian { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) }) as u32
    }

    fn u32_at(&self, data: &[u8], i: usize) -> u32 {
        let b = [data[i], data[i + 1], data[i + 2], data[i + 3]];
        if self.big_endian { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
    }

    /// Raw value of component `c` of pixel (`x`, `y`): the integer code, or the bits of a half
    /// (low 16 bits) or float sample. For planar chroma, the sample that covers the pixel. For a
    /// Bayer mosaic, the code of the colour shown: demosaiced, through the colour matrix,
    /// rounded and clamped to the code range.
    pub fn sample(&self, data: &[u8], x: u32, y: u32, c: u32) -> u32 {
        match self.planes {
            Planes::Interleaved => self.sample_interleaved(data, x, y, c),
            Planes::Planar(p @ Planar { color: PlanarColor::Bayer(cfa, m), .. }) => {
                let v = m.apply(self.bayer_rgb(&p, cfa, data, x, y))[c.min(2) as usize];
                v.round().clamp(0.0, self.max_code() as f32) as u32
            }
            Planes::Planar(p) => self.sample_planar(&p, data, x, y, c),
        }
    }

    /// Demosaiced codes `[r, g, b]` of pixel (`x`, `y`) of a Bayer plane: the gradient-corrected
    /// linear interpolation of Malvar, He and Cutler (5 x 5 kernels; may over- or undershoot the
    /// code range a little at sharp edges). Lines and columns beyond the edges mirror the ones
    /// inside, which keeps the pattern. Mirrors `bayer_rgb` in `unpack.wgsl`, operation for
    /// operation.
    pub fn bayer_rgb(&self, p: &Planar, cfa: Cfa, data: &[u8], x: u32, y: u32) -> [f32; 3] {
        let (w, h) = (self.width as i32, self.height as i32);
        let at = |dx: i32, dy: i32| -> f32 {
            let (px, py) = (mirror(x as i32 + dx, w), mirror(y as i32 + dy, h));
            self.sample_planar(p, data, px, py, 0) as f32
        };
        let (rx, ry) = cfa.red_at();
        let (ox, oy) = ((x & 1) ^ rx, (y & 1) ^ ry); // (0, 0) on red, (1, 1) on blue
        let c = at(0, 0);
        let h1 = at(-1, 0) + at(1, 0);
        let h2 = at(-2, 0) + at(2, 0);
        let v1 = at(0, -1) + at(0, 1);
        let v2 = at(0, -2) + at(0, 2);
        let diag = (at(-1, -1) + at(1, -1)) + (at(-1, 1) + at(1, 1));
        // Green at red or blue; red at blue (or blue at red); at green, the colour of the left
        // and right neighbours, and that of the upper and lower ones.
        let g_at_rb = (4.0 * c + 2.0 * (h1 + v1) - (h2 + v2)) * 0.125;
        let rb_at_br = (6.0 * c + 2.0 * diag - 1.5 * (h2 + v2)) * 0.125;
        let from_row = (5.0 * c + 4.0 * h1 - h2 - diag + 0.5 * v2) * 0.125;
        let from_col = (5.0 * c + 4.0 * v1 - v2 - diag + 0.5 * h2) * 0.125;
        match (ox, oy) {
            (0, 0) => [c, g_at_rb, rb_at_br],
            (1, 1) => [rb_at_br, g_at_rb, c],
            // Green in a red line: red left and right, blue above and below.
            (1, 0) => [from_row, c, from_col],
            _ => [from_col, c, from_row],
        }
    }

    fn sample_interleaved(&self, data: &[u8], x: u32, y: u32, c: u32) -> u32 {
        let line = y as usize * self.line_stride as usize;
        let s = x as usize * self.channels.count() as usize + c as usize;
        match self.sample {
            SampleType::Half => return self.u16_at(data, line + s * 2),
            SampleType::Float => return self.u32_at(data, line + s * 4),
            SampleType::UInt => {}
        }
        match self.bit_depth {
            8 => data[line + s] as u32,
            10 => {
                let w = self.u32_at(data, line + (s / 3) * 4);
                let idx = (s % 3) as u32;
                let shift = match self.packing {
                    Packing::FilledB => 20 - 10 * idx,
                    _ => 22 - 10 * idx,
                };
                (w >> shift) & 0x3ff
            }
            12 if self.packing == Packing::Packed => {
                let bit = s * 12;
                let word = line + (bit / 32) * 4;
                let shift = (bit % 32) as u32;
                let mut v = self.u32_at(data, word) >> shift;
                if shift > 20 {
                    v |= self.u32_at(data, word + 4) << (32 - shift);
                }
                v & 0xfff
            }
            12 => {
                let v = self.u16_at(data, line + s * 2);
                match self.packing {
                    Packing::FilledB => v & 0xfff,
                    _ => v >> 4,
                }
            }
            _ => self.u16_at(data, line + s * 2),
        }
    }

    fn sample_planar(&self, p: &Planar, data: &[u8], x: u32, y: u32, c: u32) -> u32 {
        let (plane, row, elem) = match c {
            1 | 2 => {
                let (cx, cy) = (x >> p.chroma_shift.0, y >> p.chroma_shift.1);
                if p.chroma_interleaved { (1, cy, cx * 2 + c - 1) } else { (c as usize, cy, cx) }
            }
            _ => (c as usize, y, x),
        };
        let at = p.offsets[plane] as usize + row as usize * p.strides[plane] as usize;
        if self.bit_depth <= 8 {
            return data[at + elem as usize] as u32;
        }
        let v = self.u16_at(data, at + elem as usize * 2);
        if self.bit_depth < 16 && self.packing == Packing::FilledA {
            v >> (16 - self.bit_depth)
        } else {
            v & self.max_code()
        }
    }

    /// Component `c` of pixel (`x`, `y`) as a number: the code for integers, the value for half
    /// and float.
    pub fn value(&self, data: &[u8], x: u32, y: u32, c: u32) -> f32 {
        let v = self.sample(data, x, y, c);
        match self.sample {
            SampleType::UInt => v as f32,
            SampleType::Half => f16_to_f32(v as u16),
            SampleType::Float => f32::from_bits(v),
        }
    }

    /// Pixel (`x`, `y`) as `[r, g, b, a]`: integer codes normalized to 0..1, half and float as is,
    /// Y'CbCr converted to R'G'B' (limited range may go a little outside 0..1), X'Y'Z' to linear
    /// RGB. Mono shows as grey.
    pub fn rgba(&self, data: &[u8], x: u32, y: u32) -> [f32; 4] {
        if let Planes::Planar(p) = self.planes {
            return self.rgba_planar(&p, data, x, y);
        }
        let s = |c| match self.sample {
            SampleType::UInt => self.sample(data, x, y, c) as f32 / self.max_code() as f32,
            _ => self.value(data, x, y, c),
        };
        match self.channels {
            ChannelLayout::Luma => {
                let v = s(0);
                [v, v, v, 1.0]
            }
            ChannelLayout::Alpha => {
                let v = s(0);
                [v, v, v, v]
            }
            ChannelLayout::LumaAlpha => {
                let v = s(0);
                [v, v, v, s(1)]
            }
            ChannelLayout::Rgb => [s(0), s(1), s(2), 1.0],
            ChannelLayout::Rgba => [s(0), s(1), s(2), s(3)],
            ChannelLayout::Abgr => [s(3), s(2), s(1), s(0)],
        }
    }

    /// Mirrors the planar branch of `unpack.wgsl`, operation for operation.
    fn rgba_planar(&self, p: &Planar, data: &[u8], x: u32, y: u32) -> [f32; 4] {
        let k = self.yuv_coeffs();
        if let PlanarColor::Bayer(cfa, m) = p.color {
            let [r, g, b] = m.apply(self.bayer_rgb(p, cfa, data, x, y).map(|v| v * k.y_mul));
            return [r, g, b, 1.0];
        }
        let code = |c| self.sample(data, x, y, c) as f32;
        let ynorm = |v: f32| (v - k.y_off) * k.y_mul;
        if self.channels == ChannelLayout::Luma {
            let v = ynorm(code(0));
            return [v, v, v, 1.0];
        }
        let (c0, c1, c2) = (code(0), code(1), code(2));
        let alpha = if self.channels == ChannelLayout::Rgba { code(3) / self.max_code() as f32 } else { 1.0 };
        match p.color {
            PlanarColor::Gbr | PlanarColor::Bayer(..) => [ynorm(c2), ynorm(c0), ynorm(c1), alpha],
            PlanarColor::Xyz => {
                let [r, g, b] = xyz_to_linear_rgb([ynorm(c0), ynorm(c1), ynorm(c2)]);
                [r, g, b, alpha]
            }
            PlanarColor::Yuv(_) => {
                let yn = ynorm(c0);
                let cb = (c1 - k.c_off) * k.c_mul;
                let cr = (c2 - k.c_off) * k.c_mul;
                [yn + k.r_cr * cr, yn + k.g_cb * cb + k.g_cr * cr, yn + k.b_cb * cb, alpha]
            }
        }
    }
}

/// Index `i` mirrored into `0..n` about the first and last one (-1 -> 1, n -> n - 2), which keeps
/// a Bayer pattern's phase; clamped where `n` is too small to mirror.
fn mirror(i: i32, n: i32) -> u32 {
    let m = if i < 0 {
        -i
    } else if i >= n {
        2 * (n - 1) - i
    } else {
        i
    };
    m.clamp(0, n - 1) as u32
}

/// IEEE half to float (exact; every half is a float).
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1f) as u32;
    let mant = (h & 0x3ff) as u32;
    match exp {
        0 => {
            let v = mant as f32 * f32::from_bits(0x3380_0000); // 2^-24
            if sign != 0 { -v } else { v }
        }
        31 => f32::from_bits(sign | 0x7f80_0000 | (mant << 13)),
        e => f32::from_bits(sign | ((e + 112) << 23) | (mant << 13)),
    }
}

/// Float to IEEE half, rounding to nearest even (test data, encoders).
pub fn f32_to_f16(v: f32) -> u16 {
    let b = v.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xff) as i32;
    let mant = b & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if mant != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = mant | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = 1 << (shift - 1);
        let rem = m & ((1 << shift) - 1);
        let mut r = m >> shift;
        if rem > half || (rem == half && r & 1 == 1) {
            r += 1;
        }
        return sign | r as u16;
    }
    let rem = mant & 0x1fff;
    let mut r = ((e as u32) << 10) | (mant >> 13);
    if rem > 0x1000 || (rem == 0x1000 && r & 1 == 1) {
        r += 1;
    }
    sign | r as u16
}

/// How the image's values relate to light: decides the default view and is shown in
/// the metadata summary. A hint only; readers set what the file says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Transfer {
    #[default]
    Unknown,
    /// Film log / printing density (Cineon-style DPX).
    Log,
    /// Scene- or display-linear values (EXR, float TIFF).
    Linear,
    /// Video gamma (BT.709 / BT.601 / BT.1886).
    Video,
    /// sRGB (most 8-bit stills).
    Srgb,
}

impl Transfer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Log => "log",
            Self::Linear => "linear",
            Self::Video => "video",
            Self::Srgb => "sRGB",
        }
    }
}

/// Everything known about an image apart from its pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageInfo {
    pub layout: PixelLayout,
    pub timecode: Option<Timecode>,
    pub frame_rate: Option<f64>,
    pub pixel_aspect: f64,
    pub transfer: Transfer,
    pub metadata: Metadata,
}

/// A frame in memory: the pixel bytes plus a description of where the pixels are.
///
/// When the pixels are the file's own bytes (DPX, uncompressed TIFF), the whole file buffer is
/// kept, so reading costs no extra copy. A decoded frame (compressed formats, movies) holds only
/// the decoded pixels, and `file_bytes()` is empty. `data()` is guaranteed to be at least
/// `layout.data_len()` long and a multiple of 4 bytes (GPU upload alignment).
#[derive(Debug)]
pub struct RawImage {
    pub info: ImageInfo,
    /// Storage: the file's bytes are `bytes[file_start..file_start + file_len]`. They may start a
    /// little into the buffer (unbuffered reads need sector-aligned memory), and GPU padding may
    /// follow them.
    pub bytes: Vec<u8>,
    pub file_start: usize,
    pub file_len: usize,
    /// Index in `bytes` of the first pixel.
    pub data_offset: usize,
}

/// A dropped frame gives its buffer back for the next read or decode ([`crate::buffers`]).
impl Drop for RawImage {
    fn drop(&mut self) {
        crate::buffers::give(std::mem::take(&mut self.bytes));
    }
}

/// The file's bytes as read, e.g. to copy the file to a disk cache without another read.
impl AsRef<[u8]> for RawImage {
    fn as_ref(&self) -> &[u8] {
        self.file_bytes()
    }
}

impl RawImage {
    /// A decoded frame: `pixels` laid out as `info.layout` says, from the first byte. Padded here
    /// for the GPU.
    pub fn decoded(info: ImageInfo, mut pixels: Vec<u8>) -> RawImage {
        let len = pixels.len().max(info.layout.data_len()).next_multiple_of(4);
        pixels.resize(len, 0);
        RawImage { info, bytes: pixels, file_start: 0, file_len: 0, data_offset: 0 }
    }

    /// The file as read (empty for decoded frames).
    pub fn file_bytes(&self) -> &[u8] {
        &self.bytes[self.file_start..self.file_start + self.file_len]
    }

    pub fn data(&self) -> &[u8] {
        &self.bytes[self.data_offset..]
    }

    /// Memory used by this frame (what the cache budget counts).
    pub fn byte_size(&self) -> usize {
        self.bytes.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xyz_white_and_black() {
        // D65 white at DCI white luminance, encoded as X'Y'Z', comes back as RGB 1, 1, 1.
        let enc = |v: f32| (v / XYZ_SCALE).powf(1.0 / 2.6);
        let rgb = xyz_to_linear_rgb([enc(0.950_47), enc(1.0), enc(1.088_83)]);
        for c in rgb {
            assert!((c - 1.0).abs() < 1e-3, "{rgb:?}");
        }
        assert_eq!(xyz_to_linear_rgb([0.0; 3]), [0.0; 3]);
        // Code 4095 Y' alone is a bit above white (52.37 / 48 and the matrix).
        let l = PixelLayout::planar_tight(1, 1, ChannelLayout::Rgb, 12, PlanarColor::Xyz, Range::Full, (0, 0));
        assert!(l.is_supported());
        assert_eq!(l.component_names(), &["X", "Y", "Z"]);
        let mut data = vec![0u8; 6];
        data[2..4].copy_from_slice(&4095u16.to_le_bytes());
        let px = l.rgba(&data, 0, 0);
        let want = xyz_to_linear_rgb([0.0, 1.0, 0.0]);
        assert_eq!([px[0], px[1], px[2]], want);
        assert!(want[1] > 1.0 && want[0] < 0.0);
    }

    fn dpx_layout(width: u32, ch: ChannelLayout, bits: u8, packing: Packing, be: bool, stride: u32) -> PixelLayout {
        PixelLayout::interleaved(width, 1, ch, bits, packing, be, stride)
    }

    #[test]
    fn strides() {
        // 4096 RGB 10-bit: one 32-bit word per pixel.
        use ChannelLayout::*;
        use Packing::*;
        assert_eq!(PixelLayout::natural_stride(4096, Rgb, 10, FilledA), 4096 * 4);
        // Mono 10-bit: three samples per word, padded line.
        assert_eq!(PixelLayout::natural_stride(4, Luma, 10, FilledA), 8);
        assert_eq!(PixelLayout::natural_stride(3, Rgb, 8, Packed), 12);
        assert_eq!(PixelLayout::natural_stride(3, Rgb, 12, FilledA), 20);
        // Packed 12-bit: 1.5 bytes per sample, lines padded to 32 bits.
        assert_eq!(PixelLayout::natural_stride(3728, Rgb, 12, Packed), 3728 * 3 * 3 / 2);
        assert_eq!(PixelLayout::natural_stride(3, Luma, 12, Packed), 8);
        assert_eq!(PixelLayout::natural_stride(3, Rgb, 32, Packed), 36);
    }

    #[test]
    fn twelve_bit_packed_spans_words() {
        // Samples 0..8 = 0x123, 0x456, ... packed LSB first into three words.
        let vals: Vec<u32> = (0..8).map(|i| (0x123 + i * 0x333) & 0xfff).collect();
        let mut acc: u128 = 0;
        for (i, &v) in vals.iter().enumerate() {
            acc |= (v as u128) << (12 * i);
        }
        for be in [true, false] {
            let data: Vec<u8> = (0..3)
                .flat_map(|w| {
                    let word = (acc >> (32 * w)) as u32;
                    if be { word.to_be_bytes() } else { word.to_le_bytes() }
                })
                .collect();
            let layout = PixelLayout::interleaved(8, 1, ChannelLayout::Luma, 12, Packing::Packed, be, 12);
            for (x, &v) in vals.iter().enumerate() {
                assert_eq!(layout.sample(&data, x as u32, 0, 0), v, "be={be} x={x}");
            }
        }
    }

    #[test]
    fn ten_bit_method_a_big_endian() {
        let layout = dpx_layout(1, ChannelLayout::Rgb, 10, Packing::FilledA, true, 4);
        let word: u32 = (1023 << 22) | (512 << 12) | (1 << 2);
        let data = word.to_be_bytes();
        assert_eq!(layout.sample(&data, 0, 0, 0), 1023);
        assert_eq!(layout.sample(&data, 0, 0, 1), 512);
        assert_eq!(layout.sample(&data, 0, 0, 2), 1);
    }

    #[test]
    fn half_round_trip() {
        for h in 0..=u16::MAX {
            let f = f16_to_f32(h);
            if f.is_nan() {
                assert!(f16_to_f32(f32_to_f16(f)).is_nan());
            } else {
                assert_eq!(f32_to_f16(f), h, "{h:#06x} -> {f}");
            }
        }
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0xc000), -2.0);
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f16_to_f32(0x7bff), 65504.0);
        assert_eq!(f32_to_f16(1.0 + 1.0 / 4096.0), 0x3c00, "ties to even");
    }

    #[test]
    fn float_and_half_interleaved() {
        let vals = [0.25f32, -1.5, 3.75, 0.0];
        let mut f = Vec::new();
        let mut h = Vec::new();
        for v in vals {
            f.extend_from_slice(&v.to_be_bytes());
            h.extend_from_slice(&f32_to_f16(v).to_le_bytes());
        }
        let lf = PixelLayout::interleaved_float(1, 1, ChannelLayout::Rgba, SampleType::Float, true, 16);
        let lh = PixelLayout::interleaved_float(1, 1, ChannelLayout::Rgba, SampleType::Half, false, 8);
        assert!(lf.is_supported() && lh.is_supported());
        assert_eq!(lf.rgba(&f, 0, 0), vals);
        assert_eq!(lh.rgba(&h, 0, 0), vals);
        assert_eq!(lh.value(&h, 0, 0, 1), -1.5);
        assert_eq!(lf.max_code(), 1);
    }

    /// 2x2 4:2:0 10-bit limited: known codes give known RGB.
    #[test]
    fn yuv_limited_range_known_values() {
        let l = PixelLayout::planar_tight(2, 2, ChannelLayout::Rgb, 10, PlanarColor::Yuv(YuvMatrix::Bt709), Range::Limited, (1, 1));
        assert!(l.is_supported());
        assert_eq!(l.data_len(), 2 * 2 * 2 + 2 + 2);
        let mut data = Vec::new();
        for y in [64u16, 940, 502, 64] {
            data.extend_from_slice(&y.to_le_bytes());
        }
        data.extend_from_slice(&512u16.to_le_bytes()); // Cb neutral
        data.extend_from_slice(&512u16.to_le_bytes()); // Cr neutral
        let close = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6);
        assert!(close(l.rgba(&data, 0, 0), [0.0, 0.0, 0.0, 1.0]));
        assert!(close(l.rgba(&data, 1, 0), [1.0, 1.0, 1.0, 1.0]));
        assert_eq!(l.sample(&data, 1, 1, 1), 512, "chroma shared by the 2x2 block");
        // Pure red in BT.709 limited 8-bit is Y 63, Cb 102, Cr 240.
        let r = PixelLayout::planar_tight(1, 1, ChannelLayout::Rgb, 8, PlanarColor::Yuv(YuvMatrix::Bt709), Range::Limited, (0, 0));
        let px = r.rgba(&[63, 102, 240, 0], 0, 0);
        assert!((px[0] - 1.0).abs() < 0.01 && px[1].abs() < 0.01 && px[2].abs() < 0.01, "{px:?}");
        // Full range: 8-bit 255/128/128 is white.
        let f = PixelLayout::planar_tight(1, 1, ChannelLayout::Rgb, 8, PlanarColor::Yuv(YuvMatrix::Bt601), Range::Full, (0, 0));
        assert!(close(f.rgba(&[255, 128, 128, 0], 0, 0), [1.0, 1.0, 1.0, 1.0]));
    }

    #[test]
    fn p010_and_nv12_interleave_chroma() {
        // P010: 10-bit in the high bits of 16-bit words, CbCr pairs in plane 1.
        let mut l = PixelLayout::semi_planar_tight(2, 2, ChannelLayout::Rgb, 10, YuvMatrix::Bt709, Range::Limited, (1, 1));
        l.packing = Packing::FilledA;
        let mut data = Vec::new();
        for y in [100u16, 200, 300, 400] {
            data.extend_from_slice(&(y << 6).to_le_bytes());
        }
        data.extend_from_slice(&(600u16 << 6).to_le_bytes());
        data.extend_from_slice(&(700u16 << 6).to_le_bytes());
        assert_eq!(l.data_len(), 12);
        assert_eq!([0, 1, 2].map(|c| l.sample(&data, 1, 1, c)), [400, 600, 700]);
        let n = PixelLayout::semi_planar_tight(2, 2, ChannelLayout::Rgb, 8, YuvMatrix::Bt709, Range::Limited, (1, 1));
        assert_eq!([0, 1, 2].map(|c| n.sample(&[1, 2, 3, 4, 50, 60], 0, 1, c)), [3, 50, 60]);
    }

    #[test]
    fn gbr_and_grey_planes() {
        let l = PixelLayout::planar_tight(1, 1, ChannelLayout::Rgba, 12, PlanarColor::Gbr, Range::Full, (0, 0));
        let data: Vec<u8> = [4095u16, 0, 2048, 4095].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(l.component_names(), ["G", "B", "R", "A"]);
        let px = l.rgba(&data, 0, 0);
        assert!((px[0] - 2048.0 / 4095.0).abs() < 1e-6 && px[1] == 1.0 && px[2] == 0.0 && px[3] == 1.0, "{px:?}");
        let g = PixelLayout::planar_tight(1, 1, ChannelLayout::Luma, 10, PlanarColor::Gbr, Range::Full, (0, 0));
        assert_eq!(g.rgba(&1023u16.to_le_bytes(), 0, 0), [1.0, 1.0, 1.0, 1.0]);
        // A GBR layout with subsampled chroma makes no sense.
        let bad = PixelLayout::planar_tight(2, 2, ChannelLayout::Rgb, 8, PlanarColor::Gbr, Range::Full, (1, 0));
        assert!(!bad.is_supported());
    }

    #[test]
    fn descriptions() {
        let l = PixelLayout::planar_tight(1920, 1080, ChannelLayout::Rgb, 10, PlanarColor::Yuv(YuvMatrix::Bt709), Range::Limited, (1, 0));
        assert_eq!(l.describe(), "10-bit Y'CbCr 4:2:2, BT.709 limited");
        assert_eq!(PixelLayout::interleaved_float(1, 1, ChannelLayout::Rgba, SampleType::Half, false, 8).describe(), "half RGBA");
        assert_eq!(dpx_layout(1, ChannelLayout::Rgb, 10, Packing::FilledA, true, 4).describe(), "10-bit RGB");
    }

    #[test]
    fn decoded_frames_have_no_file_bytes() {
        let layout = PixelLayout::interleaved(3, 1, ChannelLayout::Rgb, 8, Packing::Packed, false, 9);
        let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Srgb, metadata: Metadata::default() };
        let img = RawImage::decoded(info, vec![1; 9]);
        assert!(img.file_bytes().is_empty());
        assert_eq!(img.data().len(), 12);
    }
}
