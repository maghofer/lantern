//! Lantern core types shared by every other crate.
//!
//! This crate deliberately has no dependencies: it describes *what* an image or a
//! timecode is, never *how* it is read, cached or drawn.

pub mod buffers;
pub mod bytes;
pub mod dense;
pub mod gaps;
pub mod metadata;
pub mod pixel;
pub mod timecode;

pub use bytes::{ByteSource, FileBytes, MemBytes};
pub use dense::Dense;
pub use gaps::Gaps;
pub use metadata::{MetaEntry, Metadata};
pub use pixel::{
    Cfa, ChannelLayout, ColorMatrix, ImageInfo, Packing, PixelLayout, Planar, PlanarColor, Planes, Range, RawImage, SampleType, Transfer, YuvCoeffs, YuvMatrix,
    XYZ_SCALE, XYZ_TO_709, f16_to_f32, f32_to_f16, xyz_to_linear_rgb,
};
pub use timecode::Timecode;
