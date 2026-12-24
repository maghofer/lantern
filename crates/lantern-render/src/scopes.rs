//! Scopes on the GPU (the histogram). A compute pass (`scopes.wgsl`) bins a frame
//! texture (the unpacked frame: raw values; or the displayed image) over a region into a storage
//! buffer, and a draw pass (`scope_draw.wgsl`) paints it straight from that buffer, so nothing waits
//! on the GPU. Only the clip counts are read back, a frame or two later, without blocking.
//! [`histogram_cpu`] is the CPU twin of the compute pass.

use egui_wgpu::wgpu;
use lantern_core::{PixelLayout, Planes, SampleType};

/// Bins per channel in the buffer (fewer are used for sources with fewer codes).
pub const BINS: u32 = 1024;
/// u32 words in the histogram buffer: R, G, B, luma bins, then low[4], high[4], total.
pub const HIST_WORDS: usize = 4 * BINS as usize + 9;
const LOW: usize = 4 * BINS as usize;

/// Matches `HistParams` in `scopes.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, bytemuck::Pod, bytemuck::Zeroable)]
pub struct HistParams {
    /// Region of the texture: x, y, width, height.
    pub x0: u32,
    pub y0: u32,
    pub w: u32,
    pub h: u32,
    /// Largest integer code of the source (0: float binning over 0..1).
    pub max_code: u32,
    /// Bins in use (see [`bins_for`]).
    pub bins: u32,
    pub _pad: [u32; 2],
}

impl HistParams {
    pub fn new(region: [u32; 4], max_code: u32) -> Self {
        HistParams { x0: region[0], y0: region[1], w: region[2], h: region[3], max_code, bins: bins_for(max_code), _pad: [0; 2] }
    }
}

/// Matches `Draw` in `scope_draw.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct DrawParams {
    pub bins: u32,
    pub luma: u32,
    pub log: u32,
    pub width: u32,
}

/// One bin per code up to 10-bit sources (8-bit: 256 bins); 1024 bins above that and for float.
pub fn bins_for(max_code: u32) -> u32 {
    if max_code == 0 { BINS } else { (max_code + 1).min(BINS) }
}

/// The integer code range the raw histogram bins by: the source's largest code for interleaved
/// integer samples (DPX, TIFF, PNG…), else 0 (half/float, and Y'CbCr, whose texture holds RGB).
pub fn max_code_for(layout: &PixelLayout) -> u32 {
    match (layout.planes, layout.sample) {
        (Planes::Interleaved, SampleType::UInt) => layout.max_code(),
        _ => 0,
    }
}

/// A histogram as the CPU computes it (the GPU buffer, unpacked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hist {
    /// R, G, B, luma; `bins` entries each.
    pub bins: [Vec<u32>; 4],
    pub low: [u32; 4],
    pub high: [u32; 4],
    pub total: u32,
}

impl Hist {
    /// From the GPU buffer's words.
    pub fn from_words(words: &[u32], bins: u32) -> Hist {
        let b = bins as usize;
        let ch = |c: usize| words[c * BINS as usize..c * BINS as usize + b].to_vec();
        let pick = |o: usize| [words[o], words[o + 1], words[o + 2], words[o + 3]];
        Hist { bins: [ch(0), ch(1), ch(2), ch(3)], low: pick(LOW), high: pick(LOW + 4), total: words[LOW + 8] }
    }
}

fn bin_float(v: f32, bins: u32) -> usize {
    ((v.max(0.0) * bins as f32) as u32).min(bins - 1) as usize
}

fn code(v: f32, max_code: u32) -> u32 {
    (v.clamp(0.0, 1.0) * max_code as f32).round() as u32
}

/// The histogram of `p`'s region, `pixel(x, y)` giving the texture's value there (as
/// `PixelLayout::rgba` does: normalized codes, mono expanded). Mirrors `histogram` in scopes.wgsl.
pub fn histogram_cpu(pixel: impl Fn(u32, u32) -> [f32; 4], p: &HistParams) -> Hist {
    let b = p.bins as usize;
    let mut h = Hist { bins: [vec![0; b], vec![0; b], vec![0; b], vec![0; b]], low: [0; 4], high: [0; 4], total: p.w * p.h };
    for y in p.y0..p.y0 + p.h {
        for x in p.x0..p.x0 + p.w {
            let c = pixel(x, y);
            for (ch, &v) in c.iter().take(3).enumerate() {
                let (bin, low, high) = if p.max_code == 0 {
                    (bin_float(v, p.bins), v <= 0.0, v >= 1.0)
                } else {
                    let k = code(v, p.max_code);
                    ((k as u64 * p.bins as u64 / (p.max_code as u64 + 1)) as usize, k == 0, k == p.max_code)
                };
                h.bins[ch][bin] += 1;
                h.low[ch] += low as u32;
                h.high[ch] += high as u32;
            }
            let y_ = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
            h.bins[3][bin_float(y_, p.bins)] += 1;
            h.low[3] += (y_ <= 0.0) as u32;
            h.high[3] += (y_ >= 1.0) as u32;
        }
    }
    h
}

/// The histogram's GPU side: its pipelines and buffers.
pub struct Histogram {
    hist_pipeline: wgpu::ComputePipeline,
    peak_pipeline: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    hist: wgpu::Buffer,
    maxes: wgpu::Buffer,
}

impl Histogram {
    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("lantern-scopes"), source: wgpu::ShaderSource::Wgsl(include_str!("scopes.wgsl").into()) });
        let pipeline = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: None,
                module: &module,
                entry_point: Some(entry),
                // Both entry points clear their workgroup memory themselves. Left on, the automatic
                // zeroing of the 4096-entry array is unrolled by FXC (DX12): 83 s to build instead
                // of 150 ms.
                compilation_options: wgpu::PipelineCompilationOptions { zero_initialize_workgroup_memory: false, ..Default::default() },
                cache: None,
            })
        };
        let buffer = |label, size: usize, usage| device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size: size as u64, usage, mapped_at_creation: false });
        let storage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC;
        Histogram {
            hist_pipeline: pipeline("histogram"),
            peak_pipeline: pipeline("peaks"),
            params: buffer("lantern-hist-params", size_of::<HistParams>(), wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST),
            hist: buffer("lantern-hist", HIST_WORDS * 4, storage),
            maxes: buffer("lantern-hist-maxes", 16, storage),
        }
    }

    /// Record the histogram of `src` (a frame texture) over `p`'s region into `encoder`.
    pub fn run(&self, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, src: &wgpu::TextureView, p: &HistParams) {
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(p));
        encoder.clear_buffer(&self.hist, 0, None);
        let n = p.w as u64 * p.h as u64;
        if n == 0 {
            return;
        }
        let bind = |pipeline: &wgpu::ComputePipeline, with_src: bool| {
            let layout = pipeline.get_bind_group_layout(0);
            let mut entries = vec![
                wgpu::BindGroupEntry { binding: 1, resource: self.params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: self.hist.as_entire_binding() },
            ];
            if with_src {
                entries.push(wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(src) });
            } else {
                entries.push(wgpu::BindGroupEntry { binding: 3, resource: self.maxes.as_entire_binding() });
            }
            device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("lantern-hist"), layout: &layout, entries: &entries })
        };
        let (hist_bind, peak_bind) = (bind(&self.hist_pipeline, true), bind(&self.peak_pipeline, false));
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("lantern-histogram"), timestamp_writes: None });
        pass.set_pipeline(&self.hist_pipeline);
        pass.set_bind_group(0, &hist_bind, &[]);
        // Enough workgroups to fill the GPU, few enough that merging their histograms is cheap.
        pass.dispatch_workgroups(n.div_ceil(256).min(256) as u32, 1, 1);
        pass.set_pipeline(&self.peak_pipeline);
        pass.set_bind_group(0, &peak_bind, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }

    /// The histogram words ([`HIST_WORDS`]) and the four peak counts (for drawing).
    pub fn buffers(&self) -> (&wgpu::Buffer, &wgpu::Buffer) {
        (&self.hist, &self.maxes)
    }
}

/// Waveform size: scope columns (at most; fewer when the region is narrower) and levels.
pub const WAVE_COLS: u32 = 512;
pub const WAVE_ROWS: u32 = 1024;
/// u32 words in the waveform buffer: R, G, B, luma planes of `WAVE_ROWS` x `WAVE_COLS`.
pub const WAVE_WORDS: usize = 4 * (WAVE_ROWS * WAVE_COLS) as usize;
/// `WaveParams::channels` bits.
pub const WAVE_R: u32 = 1;
pub const WAVE_G: u32 = 2;
pub const WAVE_B: u32 = 4;
pub const WAVE_LUMA: u32 = 8;

/// Matches `WaveParams` in `waveform.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, bytemuck::Pod, bytemuck::Zeroable)]
pub struct WaveParams {
    pub x0: u32,
    pub y0: u32,
    pub w: u32,
    pub h: u32,
    /// Scope columns in use (`WAVE_COLS`, or the region's width if narrower).
    pub cols: u32,
    pub rows: u32,
    /// Channels to accumulate (`WAVE_*` bits).
    pub channels: u32,
    /// Horizontal low-pass: each pixel counts as the mean of the pixels up to this many to its
    /// left and right on its line (clipped to the region), as a video scope's low-pass filter
    /// shows the signal without fine detail and grain. 0: off.
    pub lowpass: u32,
}

impl WaveParams {
    pub fn new(region: [u32; 4], channels: u32) -> Self {
        WaveParams { x0: region[0], y0: region[1], w: region[2], h: region[3], cols: region[2].clamp(1, WAVE_COLS), rows: WAVE_ROWS, channels, lowpass: 0 }
    }

    /// With the low-pass filter on (`on`): a half-width that scales with the frame's width
    /// (`frame_w`), so it removes about the same picture detail at any resolution: 4 px at 2K,
    /// 8 at 4K.
    pub fn with_lowpass(self, on: bool, frame_w: u32) -> Self {
        WaveParams { lowpass: if on { (frame_w / 512).clamp(1, 16) } else { 0 }, ..self }
    }

    /// The count per (column, level) cell if each column's pixels were spread evenly over all
    /// levels: the drawing's brightness scale.
    pub fn expected(&self) -> f32 {
        (self.w as f32 / self.cols as f32) * self.h as f32 / self.rows as f32
    }
}

/// Matches `WaveDraw` in `wave_draw.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct WaveDraw {
    pub cols: u32,
    pub rows: u32,
    /// 0 luma, 1 R G B overlaid, 2 parade.
    pub mode: u32,
    pub height: u32,
    pub expected: f32,
    pub brightness: f32,
    pub _pad: [u32; 2],
}

/// The waveform as the CPU computes it: `wave[ch][row * cols + col]` for R, G, B, luma (empty
/// for channels not asked for). Mirrors `waveform` in waveform.wgsl.
pub fn waveform_cpu(pixel: impl Fn(u32, u32) -> [f32; 4], p: &WaveParams) -> [Vec<u32>; 4] {
    let n = (p.rows * p.cols) as usize;
    let mut wave = [0, 1, 2, 3].map(|ch| if p.channels & (1 << ch) != 0 { vec![0u32; n] } else { Vec::new() });
    let row = |v: f32| ((v.clamp(0.0, 1.0) * p.rows as f32) as u32).min(p.rows - 1);
    for y in 0..p.h {
        for x in 0..p.w {
            let c = if p.lowpass == 0 {
                pixel(p.x0 + x, p.y0 + y)
            } else {
                let (a, b) = (x.saturating_sub(p.lowpass), (x + p.lowpass).min(p.w - 1));
                let mut sum = [0f32; 4];
                for k in a..=b {
                    let v = pixel(p.x0 + k, p.y0 + y);
                    for i in 0..4 {
                        sum[i] += v[i];
                    }
                }
                sum.map(|s| s / (b - a + 1) as f32)
            };
            let col = x * p.cols / p.w;
            let luma = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
            for (ch, v) in [c[0], c[1], c[2], luma].into_iter().enumerate() {
                if !wave[ch].is_empty() {
                    wave[ch][(row(v) * p.cols + col) as usize] += 1;
                }
            }
        }
    }
    wave
}

/// The waveform's GPU side: its pipeline and buffer.
pub struct Waveform {
    pipeline: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    wave: wgpu::Buffer,
}

impl Waveform {
    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("lantern-waveform"), source: wgpu::ShaderSource::Wgsl(include_str!("waveform.wgsl").into()) });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("waveform"),
            layout: None,
            module: &module,
            entry_point: Some("waveform"),
            // Clears its workgroup memory itself (FXC would unroll the automatic zeroing).
            compilation_options: wgpu::PipelineCompilationOptions { zero_initialize_workgroup_memory: false, ..Default::default() },
            cache: None,
        });
        let buffer = |label, size: usize, usage| device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size: size as u64, usage, mapped_at_creation: false });
        Waveform {
            pipeline,
            params: buffer("lantern-wave-params", size_of::<WaveParams>(), wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST),
            wave: buffer("lantern-wave", WAVE_WORDS * 4, wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC),
        }
    }

    /// Record the waveform of `src` over `p`'s region into `encoder`.
    pub fn run(&self, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, src: &wgpu::TextureView, p: &WaveParams) {
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(p));
        encoder.clear_buffer(&self.wave, 0, None);
        if p.w == 0 || p.h == 0 || p.channels == 0 {
            return;
        }
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lantern-wave"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(src) },
                wgpu::BindGroupEntry { binding: 1, resource: self.params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: self.wave.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("lantern-waveform"), timestamp_writes: None });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind, &[]);
        // One workgroup per scope column.
        pass.dispatch_workgroups(p.cols, 1, 1);
    }

    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.wave
    }
}

/// Vectorscope grid cells per side.
pub const VEC_SIZE: u32 = 512;
pub const VEC_WORDS: usize = (VEC_SIZE * VEC_SIZE) as usize;

/// Matches `VecParams` in `vectorscope.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct VecParams {
    pub x0: u32,
    pub y0: u32,
    pub w: u32,
    pub h: u32,
    pub size: u32,
    /// 1: the grid spans Cb, Cr in -0.5..0.5; 2, 4, 8 magnify low saturation.
    pub zoom: f32,
    /// The matrix's Kr and Kb (`YuvMatrix::kr_kb`).
    pub kr: f32,
    pub kb: f32,
}

impl VecParams {
    pub fn new(region: [u32; 4], zoom: f32, (kr, kb): (f32, f32)) -> Self {
        VecParams { x0: region[0], y0: region[1], w: region[2], h: region[3], size: VEC_SIZE, zoom, kr, kb }
    }

    /// Count per cell if the region's pixels were spread over the whole grid (the drawing's scale).
    pub fn expected(&self) -> f32 {
        self.w as f32 * self.h as f32 / (self.size * self.size) as f32
    }
}

/// Matches `VecDraw` in `vec_draw.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct VecDraw {
    pub size: u32,
    pub pixels: u32,
    pub zoom: f32,
    pub expected: f32,
    pub brightness: f32,
    pub kr: f32,
    pub kb: f32,
    pub _pad: u32,
}

/// (Cb, Cr) of R'G'B' with the matrix's Kr, Kb, each in -0.5..0.5 for colours inside 0..1.
pub fn chroma(rgb: [f32; 3], kr: f32, kb: f32) -> (f32, f32) {
    let y = kr * rgb[0] + (1.0 - kr - kb) * rgb[1] + kb * rgb[2];
    ((rgb[2] - y) / (2.0 * (1.0 - kb)), (rgb[0] - y) / (2.0 * (1.0 - kr)))
}

/// At zoom 1 the vectorscope spans Cb and Cr in ±VEC_SPAN / 2, a little beyond ±0.5, so that 100 %
/// colours stay inside. (The shaders use the same 1.1.)
pub const VEC_SPAN: f32 = 1.1;

/// Where (Cb, Cr) lies in the vectorscope at `zoom`: x, y in 0..1 (Cb right, Cr up), possibly
/// outside 0..1 when too saturated for the zoom.
pub fn vec_pos(cb: f32, cr: f32, zoom: f32) -> (f32, f32) {
    // Half a cell to the right and down, as the grid is shifted (see `vec_cell`).
    let half = 0.5 / VEC_SIZE as f32;
    (cb * zoom / VEC_SPAN + 0.5 + half, 0.5 - cr * zoom / VEC_SPAN + half)
}

/// The grid cell (col, row) of (Cb, Cr) at `zoom`, or `None` outside the grid. Mirrors the shader.
/// The grid is shifted half a cell so zero chroma (neutral grey) lies in the middle of cell
/// (size / 2, size / 2), not on the corner of four (where rounding would scatter it).
pub fn vec_cell(cb: f32, cr: f32, p: &VecParams) -> Option<(u32, u32)> {
    let fx = (cb * p.zoom / VEC_SPAN + 0.5) * p.size as f32 + 0.5;
    let fy = (0.5 - cr * p.zoom / VEC_SPAN) * p.size as f32 + 0.5;
    let n = p.size as f32;
    (fx >= 0.0 && fy >= 0.0 && fx < n && fy < n).then_some((fx as u32, fy as u32))
}

/// The vectorscope grid as the CPU computes it (`row * size + col`). Mirrors `vectorscope` in
/// vectorscope.wgsl.
pub fn vectorscope_cpu(pixel: impl Fn(u32, u32) -> [f32; 4], p: &VecParams) -> Vec<u32> {
    let mut grid = vec![0u32; (p.size * p.size) as usize];
    for y in p.y0..p.y0 + p.h {
        for x in p.x0..p.x0 + p.w {
            let c = pixel(x, y);
            let (cb, cr) = chroma([c[0], c[1], c[2]], p.kr, p.kb);
            if let Some((cx, cy)) = vec_cell(cb, cr, p) {
                grid[(cy * p.size + cx) as usize] += 1;
            }
        }
    }
    grid
}

/// The vectorscope's GPU side: its pipeline and grid buffer.
pub struct Vectorscope {
    pipeline: wgpu::ComputePipeline,
    params: wgpu::Buffer,
    grid: wgpu::Buffer,
}

impl Vectorscope {
    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("lantern-vectorscope"), source: wgpu::ShaderSource::Wgsl(include_str!("vectorscope.wgsl").into()) });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("vectorscope"),
            layout: None,
            module: &module,
            entry_point: Some("vectorscope"),
            // Clears its workgroup memory itself (FXC would unroll the automatic zeroing).
            compilation_options: wgpu::PipelineCompilationOptions { zero_initialize_workgroup_memory: false, ..Default::default() },
            cache: None,
        });
        let buffer = |label, size: usize, usage| device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size: size as u64, usage, mapped_at_creation: false });
        Vectorscope {
            pipeline,
            params: buffer("lantern-vec-params", size_of::<VecParams>(), wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST),
            grid: buffer("lantern-vec", VEC_WORDS * 4, wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC),
        }
    }

    /// Record the vectorscope of `src` over `p`'s region into `encoder`.
    pub fn run(&self, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, src: &wgpu::TextureView, p: &VecParams) {
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(p));
        encoder.clear_buffer(&self.grid, 0, None);
        if p.w == 0 || p.h == 0 {
            return;
        }
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lantern-vec"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(src) },
                wgpu::BindGroupEntry { binding: 1, resource: self.params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: self.grid.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("lantern-vectorscope"), timestamp_writes: None });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind, &[]);
        // One workgroup per 64 x 64 tile.
        pass.dispatch_workgroups(p.w.div_ceil(64), p.h.div_ceil(64), 1);
    }

    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.grid
    }
}

/// Where the clip counts (low[4], high[4], total) start in the histogram buffer, in bytes.
pub const CLIP_OFFSET: u64 = LOW as u64 * 4;
/// Their size in bytes.
pub const CLIP_BYTES: u64 = 9 * 4;

#[cfg(test)]
mod tests {
    use super::*;

    fn p(max_code: u32) -> HistParams {
        HistParams::new([0, 0, 4, 1], max_code)
    }

    #[test]
    fn bins_per_code_up_to_ten_bits() {
        assert_eq!((bins_for(255), bins_for(1023), bins_for(4095), bins_for(0)), (256, 1024, 1024, 1024));
    }

    #[test]
    fn integer_binning_and_clips() {
        // 12-bit: four codes per bin; 0 and 4095 are the clip codes.
        let px = |x: u32, _| {
            let c = [0.0, 3.0, 4.0, 4095.0][x as usize] / 4095.0;
            [c, c, c, 1.0]
        };
        let h = histogram_cpu(px, &p(4095));
        assert_eq!(h.bins[0][0], 2, "codes 0 and 3 share bin 0");
        assert_eq!((h.bins[0][1], h.bins[0][1023]), (1, 1));
        assert_eq!((h.low[0], h.high[0], h.total), (1, 1, 4));
        assert_eq!((h.low[3], h.high[3]), (1, 1), "luma of grey 0 and 1");
    }

    #[test]
    fn float_binning_counts_out_of_range_at_the_ends() {
        let px = |x: u32, _| {
            let v = [-0.5, 0.0, 0.5, 2.0][x as usize];
            [v, v, v, 1.0]
        };
        let h = histogram_cpu(px, &p(0));
        assert_eq!((h.bins[0][0], h.bins[0][512], h.bins[0][1023]), (2, 1, 1));
        assert_eq!((h.low[0], h.high[0]), (2, 1));
    }

    #[test]
    fn chroma_of_the_bars() {
        let near = |a: f32, b: f32| (a - b).abs() < 1e-5;
        let (kr, kb) = (0.2126, 0.0722); // BT.709
        // 100 % red and blue reach the edge of ±0.5 exactly; grey sits in the centre.
        let (cb, cr) = chroma([1.0, 0.0, 0.0], kr, kb);
        assert!(near(cr, 0.5) && near(cb, -0.2126 / (2.0 * 0.9278)), "{cb} {cr}");
        let (cb, cr) = chroma([0.0, 0.0, 1.0], kr, kb);
        assert!(near(cb, 0.5) && near(cr, -0.0722 / (2.0 * 0.7874)), "{cb} {cr}");
        assert_eq!(chroma([0.4, 0.4, 0.4], kr, kb), (0.0, 0.0));
        // 75 % bars are three quarters of the way out.
        let (c75, c100) = (chroma([0.75, 0.75, 0.0], kr, kb), chroma([1.0, 1.0, 0.0], kr, kb));
        assert!(near(c75.0, 0.75 * c100.0) && near(c75.1, 0.75 * c100.1));
        // Yellow's Cb is -0.5 under any matrix; its Cr is Kb / (2 (1 - Kr)): BT.601 puts it elsewhere.
        assert!(near(c100.0, -0.5) && near(chroma([1.0, 1.0, 0.0], 0.299, 0.114).0, -0.5));
        assert!(near(c100.1, 0.0722 / (2.0 * 0.7874)) && near(chroma([1.0, 1.0, 0.0], 0.299, 0.114).1, 0.114 / (2.0 * 0.701)));
    }

    #[test]
    fn vectorscope_grid_and_zoom() {
        let p = |zoom| VecParams::new([0, 0, 1, 1], zoom, (0.2126, 0.0722));
        // Grey: the centre cell; 100 % red and blue: inside at zoom 1, outside at zoom 2.
        assert_eq!(vec_cell(0.0, 0.0, &p(1.0)), Some((256, 256)));
        let (cb, cr) = chroma([1.0, 0.0, 0.0], 0.2126, 0.0722);
        assert!(vec_cell(cb, cr, &p(1.0)).is_some());
        assert_eq!(vec_cell(cb, cr, &p(2.0)), None);
        // A faded colour (Cb 0.02) moves 8 times as far from the centre at zoom 8.
        let (x1, _) = vec_pos(0.02, 0.0, 1.0);
        let (x8, _) = vec_pos(0.02, 0.0, 8.0);
        let (c, _) = vec_pos(0.0, 0.0, 1.0);
        assert!(((x8 - c) / (x1 - c) - 8.0).abs() < 1e-4);
        let px = |_, _| [1.0, 0.0, 0.0, 1.0];
        let g = vectorscope_cpu(px, &VecParams::new([0, 0, 3, 2], 1.0, (0.2126, 0.0722)));
        let (cx, cy) = vec_cell(cb, cr, &p(1.0)).unwrap();
        assert_eq!(g[(cy * VEC_SIZE + cx) as usize], 6);
    }
}
