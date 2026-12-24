//! LUTs on the GPU: one storage buffer (1D entries, then 3D entries) plus a small uniform.
//! The shader code is `lut.wgsl`; it is prepended to the display shader.

use lantern_lut::Lut;

/// WGSL source of `apply_lut()` and its bindings (group 0, bindings 3 and 4).
pub const LUT_WGSL: &str = include_str!("lut.wgsl");

/// Matches `LutParams` in `lut.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct LutParams {
    pub shaper_min: [f32; 4],
    pub shaper_max: [f32; 4],
    pub cube_min: [f32; 4],
    pub cube_max: [f32; 4],
    pub shaper_size: u32,
    pub cube_size: u32,
    pub cube_offset: u32,
    pub enabled: u32,
}

/// A LUT laid out for the GPU.
pub struct GpuLutData {
    /// With `enabled` set.
    pub params: LutParams,
    /// Never empty (storage buffers can't be zero-sized).
    pub entries: Vec<[f32; 4]>,
}

impl GpuLutData {
    pub fn new(lut: &Lut) -> Self {
        let ext = |v: [f32; 3]| [v[0], v[1], v[2], 0.0];
        let mut p = LutParams { enabled: 1, shaper_max: [1.0; 4], cube_max: [1.0; 4], ..Default::default() };
        let mut entries = Vec::new();
        if let Some(s) = &lut.shaper {
            p.shaper_size = s.size as u32;
            p.shaper_min = ext(s.domain_min);
            p.shaper_max = ext(s.domain_max);
            entries.extend(s.data.iter().map(|&v| ext(v)));
        }
        if let Some(c) = &lut.cube {
            p.cube_size = c.size as u32;
            p.cube_offset = entries.len() as u32;
            p.cube_min = ext(c.domain_min);
            p.cube_max = ext(c.domain_max);
            entries.extend(c.data.iter().map(|&v| ext(v)));
        }
        if entries.is_empty() {
            entries.push([0.0; 4]);
        }
        Self { params: p, entries }
    }

    /// Nothing to apply: the shader skips the LUT.
    pub fn off() -> Self {
        Self { params: LutParams::default(), entries: vec![[0.0; 4]] }
    }
}
