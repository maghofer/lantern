//! GPU viewer.
//!
//! Raw file bytes are uploaded as they are. A compute shader (`unpack.wgsl`) expands them into a
//! float texture ([`frame_format`]), and a display shader (`display.wgsl`) draws that through an optional LUT
//! (`lut.wgsl`), with exposure and channel isolation. Channel, exposure and LUT on/off are uniform
//! changes: they cost nothing and need no re-decode. A new LUT is uploaded once.
//!
//! The viewer plugs into egui through an `egui_wgpu` paint callback, so it renders in egui's
//! own render pass.

use std::sync::{Arc, OnceLock};

use egui_wgpu::wgpu;
use lantern_core::{PixelLayout, PlanarColor, Planes, RawImage, SampleType};
use lantern_lut::Lut;

pub use egui_wgpu;
pub use lut::{GpuLutData, LUT_WGSL, LutParams};

pub mod compare;
pub mod scopes;
mod deinterlace;
mod lut;
mod view;

pub use compare::{BPlace, CompareMode, CompareUniform};
pub use deinterlace::Deinterlace;
pub use view::{Curve, Display, ViewTransform, display_rgb};

/// What the viewer shows of the image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Channel {
    #[default]
    Rgb,
    Red,
    Green,
    Blue,
    Alpha,
    Luma,
}

impl Channel {
    /// Value of `View::channel` in `display.wgsl`.
    pub fn id(self) -> u32 {
        match self {
            Self::Rgb => 0,
            Self::Red => 1,
            Self::Green => 2,
            Self::Blue => 3,
            Self::Alpha => 4,
            Self::Luma => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Rgb => "RGB",
            Self::Red => "R",
            Self::Green => "G",
            Self::Blue => "B",
            Self::Alpha => "A",
            Self::Luma => "Y",
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct UnpackParams {
    width: u32,
    height: u32,
    stride: u32,
    nch: u32,
    bits: u32,
    packing: u32,
    big_endian: u32,
    layout: u32,
    sample_type: u32,
    planar: u32,
    chroma_shift_x: u32,
    chroma_shift_y: u32,
    chroma_interleaved: u32,
    cfa: u32,
    _pad: [u32; 2],
    offsets: [u32; 4],
    strides: [u32; 4],
    norm: [f32; 4],
    mat: [f32; 4],
    /// Bayer: the colour matrix, one row per vec4.
    cam: [[f32; 4]; 3],
}

impl UnpackParams {
    /// Matches `Params` in `unpack.wgsl`.
    fn new(l: &PixelLayout) -> Self {
        let k = l.yuv_coeffs();
        let (planar, p) = match l.planes {
            Planes::Interleaved => (0, None),
            Planes::Planar(p) => (match p.color { PlanarColor::Yuv(_) => 1, PlanarColor::Gbr => 2, PlanarColor::Xyz => 3, PlanarColor::Bayer(..) => 4 }, Some(p)),
        };
        UnpackParams {
            width: l.width,
            height: l.height,
            stride: l.line_stride,
            nch: l.channels.count(),
            bits: l.bit_depth as u32,
            packing: l.packing.shader_id(),
            big_endian: l.big_endian as u32,
            layout: l.channels.shader_id(),
            sample_type: l.sample.shader_id(),
            planar,
            chroma_shift_x: p.map_or(0, |p| p.chroma_shift.0 as u32),
            chroma_shift_y: p.map_or(0, |p| p.chroma_shift.1 as u32),
            chroma_interleaved: p.is_some_and(|p| p.chroma_interleaved) as u32,
            cfa: p.map_or(0, |p| if let PlanarColor::Bayer(c, _) = p.color { c.shader_id() } else { 0 }),
            _pad: [0; 2],
            offsets: p.map_or([0; 4], |p| p.offsets),
            strides: p.map_or([0; 4], |p| p.strides),
            norm: [k.y_off, k.y_mul, k.c_off, k.c_mul],
            mat: [k.r_cr, k.g_cb, k.g_cr, k.b_cb],
            cam: {
                let m = match p.map(|p| p.color) {
                    Some(PlanarColor::Bayer(_, m)) => m,
                    _ => lantern_core::ColorMatrix::IDENTITY,
                }
                .rows();
                [[m[0], m[1], m[2], 0.0], [m[3], m[4], m[5], 0.0], [m[6], m[7], m[8], 0.0]]
            },
        }
    }
}

/// Matches `View` in `display.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ViewUniform {
    /// Image quad in NDC: top-left corner and size.
    pub origin: [f32; 2],
    pub size: [f32; 2],
    pub channel: u32,
    /// 2^exposure.
    pub gain: f32,
    pub mono: u32,
    /// `Curve::id` of the view transform (0: none).
    pub curve: u32,
    /// 1: exposure before the LUT/curve (linear sources).
    pub exposure_first: u32,
    /// 1: show `1 - value` (`Display::invert`).
    pub invert: u32,
    pub _pad: [u32; 2],
}

/// Device features the viewer uses when the adapter has them. Request these when creating the device.
pub fn wanted_features(adapter: &wgpu::Adapter) -> wgpu::Features {
    adapter.features() & wgpu::Features::FLOAT32_FILTERABLE
}

/// `base` with the buffer and texture size limits raised to what the adapter allows. wgpu's
/// defaults (128 MB storage binding, 8192 px textures) are too small for float 4K RGBA (~200 MB)
/// and for 6K/8K scans. Request these when creating the device.
pub fn wanted_limits(adapter: &wgpu::Adapter, base: wgpu::Limits) -> wgpu::Limits {
    let a = adapter.limits();
    wgpu::Limits {
        max_storage_buffer_binding_size: base.max_storage_buffer_binding_size.max(a.max_storage_buffer_binding_size),
        max_buffer_size: base.max_buffer_size.max(a.max_buffer_size),
        max_texture_dimension_2d: base.max_texture_dimension_2d.max(a.max_texture_dimension_2d),
        ..base
    }
}

/// Format of unpacked frames on this device: `rgba32float` where it can be filtered (exact for
/// every bit depth), else `rgba16float` (11 bits of precision: 12- and 16-bit codes above half
/// scale are rounded on screen; the pixel probe reads the file bytes and stays exact).
/// Measured on an RTX 4090 at 4K: no difference in draw time.
pub fn frame_format(device: &wgpu::Device) -> wgpu::TextureFormat {
    if device.features().contains(wgpu::Features::FLOAT32_FILTERABLE) {
        wgpu::TextureFormat::Rgba32Float
    } else {
        wgpu::TextureFormat::Rgba16Float
    }
}

/// Turns a [`RawImage`] into a float texture ([`frame_format`]) on the GPU. Usable without a window.
pub struct GpuUnpacker {
    format: wgpu::TextureFormat,
    /// One pipeline per entry point of `unpack.wgsl` (see [`ENTRY_POINTS`]). The integer one is
    /// built in `new`; the others on a background thread, or on first use if that is sooner.
    pipelines: Arc<[OnceLock<wgpu::ComputePipeline>; 3]>,
    source: Arc<str>,
    params: wgpu::Buffer,
    src: Option<wgpu::Buffer>,
    dst: Option<(wgpu::Texture, wgpu::TextureView, u32, u32)>,
    /// Deinterlacing: its pipeline (built on first use, shared with siblings), its parameters,
    /// and the texture the frame is unpacked into before it (allocated on first use).
    deint: Arc<OnceLock<wgpu::ComputePipeline>>,
    deint_params: wgpu::Buffer,
    work: Option<(wgpu::TextureView, u32, u32)>,
    /// Bumped whenever the output texture is reallocated (bind groups must be rebuilt).
    generation: u64,
}

/// Entry points of `unpack.wgsl`: interleaved integers, interleaved half/float, planar.
const ENTRY_POINTS: [&str; 3] = ["main_int", "main_float", "main_planar"];

/// For benchmarks (`examples/unpack_bench.rs`): the unpack shader's inputs, to build pipelines
/// outside [`GpuUnpacker`].
#[doc(hidden)]
pub mod bench {
    use super::*;

    /// The uniform block `unpack.wgsl` reads for `l`.
    pub fn params(l: &PixelLayout) -> Vec<u8> {
        bytemuck::bytes_of(&UnpackParams::new(l)).to_vec()
    }

    /// The entry point that unpacks `l`.
    pub fn entry_point(l: &PixelLayout) -> &'static str {
        ENTRY_POINTS[super::entry_point(l)]
    }
}

fn entry_point(l: &PixelLayout) -> usize {
    match (l.planes, l.sample) {
        (Planes::Planar(_), _) => 2,
        (_, SampleType::UInt) => 0,
        _ => 1,
    }
}

/// The texture format in a storage declaration of the compute shaders, for `format`.
fn storage_source(source: &str, format: wgpu::TextureFormat) -> String {
    const FROM: &str = "texture_storage_2d<rgba16float, write>";
    assert!(source.contains(FROM), "shader output declaration changed");
    match format {
        wgpu::TextureFormat::Rgba32Float => source.replace(FROM, "texture_storage_2d<rgba32float, write>"),
        _ => source.to_string(),
    }
}

fn deinterlace_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("lantern-deinterlace"),
        source: wgpu::ShaderSource::Wgsl(storage_source(include_str!("deinterlace.wgsl"), format).into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("lantern-deinterlace"),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    })
}

fn frame_texture(device: &wgpu::Device, label: &str, format: wgpu::TextureFormat, (width, height): (u32, u32)) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

fn unpack_pipeline(device: &wgpu::Device, source: &str, entry: usize) -> wgpu::ComputePipeline {
    let t = std::time::Instant::now();
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("lantern-unpack"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(ENTRY_POINTS[entry]),
        layout: None,
        module: &module,
        entry_point: Some(ENTRY_POINTS[entry]),
        compilation_options: Default::default(),
        cache: None,
    });
    if std::env::var_os("LANTERN_TRACE").is_some() {
        eprintln!("[lantern] unpack pipeline {} built in {:.1} ms", ENTRY_POINTS[entry], t.elapsed().as_secs_f64() * 1000.0);
    }
    pipeline
}

impl GpuUnpacker {
    pub fn new(device: &wgpu::Device) -> Self {
        let format = frame_format(device);
        let source: Arc<str> = storage_source(include_str!("unpack.wgsl"), format).into();
        let pipelines: Arc<[OnceLock<wgpu::ComputePipeline>; 3]> = Arc::new(Default::default());
        let _ = pipelines[0].set(unpack_pipeline(device, &source, 0));
        let (d, s, p) = (device.clone(), source.clone(), pipelines.clone());
        std::thread::Builder::new()
            .name("lantern-shaders".into())
            .spawn(move || {
                for entry in 1..ENTRY_POINTS.len() {
                    p[entry].get_or_init(|| unpack_pipeline(&d, &s, entry));
                }
            })
            .expect("spawn shader thread");
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lantern-unpack-params"),
            size: std::mem::size_of::<UnpackParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let deint_params = uniform_buffer(device, "lantern-deinterlace-params", std::mem::size_of::<deinterlace::DeinterlaceParams>());
        Self { format, pipelines, source, params, src: None, dst: None, deint: Default::default(), deint_params, work: None, generation: 0 }
    }

    /// A second unpacker with its own buffers and output texture, sharing this one's pipelines
    /// (no shader builds): for B in compare mode.
    pub fn sibling(&self, device: &wgpu::Device) -> Self {
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lantern-unpack-params"),
            size: std::mem::size_of::<UnpackParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let deint_params = uniform_buffer(device, "lantern-deinterlace-params", std::mem::size_of::<deinterlace::DeinterlaceParams>());
        Self {
            format: self.format,
            pipelines: self.pipelines.clone(),
            source: self.source.clone(),
            params,
            src: None,
            dst: None,
            deint: self.deint.clone(),
            deint_params,
            work: None,
            generation: 0,
        }
    }

    /// Format of the output texture.
    pub fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// Largest raw frame (bytes) this device can unpack in one go.
    pub fn max_frame_bytes(device: &wgpu::Device) -> u64 {
        let l = device.limits();
        l.max_storage_buffer_binding_size.min(l.max_buffer_size)
    }

    /// Why a frame of this layout and size (bytes) cannot be shown on this device; `None` if it can.
    pub fn refusal(limits: &wgpu::Limits, l: &PixelLayout, bytes: usize) -> Option<String> {
        let dims = limits.max_texture_dimension_2d;
        let len = (l.data_len().next_multiple_of(4)).min(bytes) as u64;
        let max = limits.max_storage_buffer_binding_size.min(limits.max_buffer_size);
        if len == 0 {
            Some("it has no picture data".into())
        } else if l.width > dims || l.height > dims {
            Some(format!("{} x {} is larger than the {dims} x {dims} the graphics card takes", l.width, l.height))
        } else if len > max {
            Some(format!("{} MB in one frame is more than the {} MB the graphics card takes", len / 1_000_000, max / 1_000_000))
        } else if !l.is_supported() {
            Some(format!("Lantern cannot show this pixel format ({})", l.describe()))
        } else {
            None
        }
    }

    /// Record the upload and unpack of `img` into `encoder`. Returns false if the frame cannot be
    /// unpacked on this device (unsupported layout or too large).
    pub fn unpack(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, img: &RawImage) -> bool {
        self.unpack_with(device, queue, encoder, img, Deinterlace::Off)
    }

    /// [`Self::unpack`], deinterlaced by `deinterlace` (an extra pass; none when off).
    pub fn unpack_with(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, img: &RawImage, deinterlace: Deinterlace) -> bool {
        let l = &img.info.layout;
        let len = (l.data_len().next_multiple_of(4)).min(img.data().len()) as u64;
        if Self::refusal(&device.limits(), l, img.data().len()).is_some() {
            return false;
        }

        if self.src.as_ref().is_none_or(|b| b.size() < len) {
            self.src = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("lantern-raw-frame"),
                size: len,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if self.dst.as_ref().is_none_or(|d| d.2 != l.width || d.3 != l.height) {
            let tex = frame_texture(device, "lantern-frame", self.format, (l.width, l.height));
            let view = tex.create_view(&Default::default());
            self.dst = Some((tex, view, l.width, l.height));
            self.generation += 1;
        }
        // Deinterlaced: unpack into the work texture, then deinterlace that into the frame.
        if deinterlace.is_on() && self.work.as_ref().is_none_or(|w| w.1 != l.width || w.2 != l.height) {
            let tex = frame_texture(device, "lantern-frame-interlaced", self.format, (l.width, l.height));
            self.work = Some((tex.create_view(&Default::default()), l.width, l.height));
        }
        let src = self.src.as_ref().expect("allocated");
        let (_, frame_view, _, _) = self.dst.as_ref().expect("allocated");
        let dst_view = match (&self.work, deinterlace.is_on()) {
            (Some((work, _, _)), true) => work,
            _ => frame_view,
        };

        queue.write_buffer(src, 0, &img.data()[..len as usize]);
        queue.write_buffer(&self.params, 0, bytemuck::bytes_of(&UnpackParams::new(l)));

        let entry = entry_point(l);
        let pipeline = self.pipelines[entry].get_or_init(|| unpack_pipeline(device, &self.source, entry));
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lantern-unpack"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding { buffer: src, offset: 0, size: wgpu::BufferSize::new(len) }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: self.params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(dst_view) },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("lantern-unpack"), timestamp_writes: None });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(l.width.div_ceil(16), l.height.div_ceil(16), 1);
        drop(pass);

        if let (Some((work, _, _)), true) = (&self.work, deinterlace.is_on()) {
            let format = self.format;
            let pipeline = self.deint.get_or_init(|| deinterlace_pipeline(device, format));
            let params = deinterlace::DeinterlaceParams { mode: deinterlace.id(), _pad: [0; 3] };
            queue.write_buffer(&self.deint_params, 0, bytemuck::bytes_of(&params));
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("lantern-deinterlace"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(work) },
                    wgpu::BindGroupEntry { binding: 1, resource: self.deint_params.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(frame_view) },
                ],
            });
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("lantern-deinterlace"), timestamp_writes: None });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(l.width.div_ceil(16), l.height.div_ceil(16), 1);
        }
        true
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn texture(&self) -> Option<&wgpu::Texture> {
        self.dst.as_ref().map(|d| &d.0)
    }

    pub fn view(&self) -> Option<&wgpu::TextureView> {
        self.dst.as_ref().map(|d| &d.1)
    }
}

/// A LUT on the GPU: its entries, its parameters, and which LUT they hold.
struct LutSlot {
    params_buf: wgpu::Buffer,
    buf: wgpu::Buffer,
    /// Params of the uploaded LUT (`enabled` is set per frame).
    params: LutParams,
    id: Option<u64>,
    /// Bumped when `buf` is replaced (bind groups must be rebuilt).
    generation: u64,
}

impl LutSlot {
    fn new(device: &wgpu::Device) -> Self {
        LutSlot {
            params_buf: uniform_buffer(device, "lantern-lut-params", std::mem::size_of::<LutParams>()),
            buf: lut_buffer(device, &GpuLutData::off()),
            params: LutParams::default(),
            id: None,
            generation: 0,
        }
    }

    /// Upload `lut` if it is new, and set whether it applies this frame. `None`: off (the last
    /// LUT stays on the GPU, so turning it back on costs nothing).
    fn update(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, lut: &Option<(u64, Arc<Lut>)>) {
        if let Some((id, lut)) = lut
            && self.id != Some(*id)
        {
            let data = GpuLutData::new(lut);
            self.buf = lut_buffer(device, &data);
            self.params = data.params;
            self.id = Some(*id);
            self.generation += 1;
        }
        let params = LutParams { enabled: (lut.is_some() && self.params.enabled != 0) as u32, ..self.params };
        queue.write_buffer(&self.params_buf, 0, bytemuck::bytes_of(&params));
    }
}

fn uniform_buffer(device: &wgpu::Device, label: &str, size: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: size as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// B's frame on the GPU (compare mode): its texture and LUT.
struct SideB {
    unpacker: GpuUnpacker,
    lut: LutSlot,
    shown_id: Option<(u64, Deinterlace)>,
    failed_id: Option<(u64, Deinterlace)>,
}

/// Compare-mode GPU state. Nothing of it exists until a second source is opened.
#[derive(Default)]
struct CompareGpu {
    /// The compare pipeline, built on a background thread by [`warm_compare`].
    pipeline: Arc<OnceLock<wgpu::RenderPipeline>>,
    started: bool,
    b: Option<SideB>,
}

/// Number of viewports drawn in one frame (side by side: A and B).
pub const SLOTS: usize = 2;

/// What one viewport needs of its own: the uniforms written for its draw (two draws in one frame
/// must not share a uniform buffer, or the last write wins for both) and the bind groups using them.
struct Slot {
    view_buf: wgpu::Buffer,
    /// Display pipeline: (linear, nearest) bind groups, and the (A texture, A LUT) generations.
    bind: Option<(wgpu::BindGroup, wgpu::BindGroup)>,
    bind_generation: (u64, u64),
    /// Compare pipeline: B's view and the compare uniform, group 0 (linear, nearest) and group 1,
    /// and the (A texture, A LUT, B texture, B LUT) generations they were made for.
    view_b: wgpu::Buffer,
    cmp_buf: wgpu::Buffer,
    cmp_bind: Option<((wgpu::BindGroup, wgpu::BindGroup), wgpu::BindGroup)>,
    cmp_generation: (u64, u64, u64, u64),
    /// The compare bind groups match this frame's textures (set in `prepare`, read in `paint`).
    cmp_ready: bool,
}

impl Slot {
    fn new(device: &wgpu::Device) -> Self {
        Slot {
            view_buf: uniform_buffer(device, "lantern-view", std::mem::size_of::<ViewUniform>()),
            bind: None,
            bind_generation: (0, 0),
            view_b: uniform_buffer(device, "lantern-view-b", std::mem::size_of::<ViewUniform>()),
            cmp_buf: uniform_buffer(device, "lantern-compare", std::mem::size_of::<CompareUniform>()),
            cmp_bind: None,
            cmp_generation: (0, 0, 0, 0),
            cmp_ready: false,
        }
    }
}

/// GPU state of the viewer, stored in egui-wgpu's callback resources.
struct ViewerResources {
    unpacker: GpuUnpacker,
    pipeline: wgpu::RenderPipeline,
    target_format: wgpu::TextureFormat,
    linear: wgpu::Sampler,
    nearest: wgpu::Sampler,
    lut: LutSlot,
    /// The frame on the GPU and how it was deinterlaced.
    shown_id: Option<(u64, Deinterlace)>,
    /// The last upload attempt failed (frame not displayable on this GPU).
    failed_id: Option<(u64, Deinterlace)>,
    /// This frame's deinterlacing (A and B alike), set at the start of `prepare`.
    deinterlace: Deinterlace,
    compare: CompareGpu,
    slots: [Slot; SLOTS],
    scopes: ScopeGpu,
}

/// Storage buffer holding a LUT's entries.
pub fn lut_buffer(device: &wgpu::Device, data: &GpuLutData) -> wgpu::Buffer {
    use wgpu::util::DeviceExt;
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("lantern-lut"),
        contents: bytemuck::cast_slice(&data.entries),
        usage: wgpu::BufferUsages::STORAGE,
    })
}

/// Install the viewer's GPU resources. Call once at startup.
pub fn register(rs: &egui_wgpu::RenderState) {
    let device = &rs.device;
    let pipeline = display_pipeline(device, rs.target_format);
    let sampler = |filter| {
        device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lantern-sampler"),
            mag_filter: filter,
            min_filter: filter,
            ..Default::default()
        })
    };
    let res = ViewerResources {
        unpacker: GpuUnpacker::new(device),
        pipeline,
        target_format: rs.target_format,
        linear: sampler(wgpu::FilterMode::Linear),
        nearest: sampler(wgpu::FilterMode::Nearest),
        lut: LutSlot::new(device),
        shown_id: None,
        failed_id: None,
        deinterlace: Deinterlace::Off,
        compare: CompareGpu::default(),
        slots: [Slot::new(device), Slot::new(device)],
        scopes: ScopeGpu::default(),
    };
    rs.renderer.write().callback_resources.insert(res);
}

/// Start building the compare pipeline on a background thread (once); `ready` runs when it is
/// built (e.g. to repaint). Call when a second source opens: until the pipeline exists the viewer
/// draws A alone, and the single-source pipeline never pays for compare.
pub fn warm_compare(rs: &egui_wgpu::RenderState, ready: impl FnOnce() + Send + 'static) {
    let mut renderer = rs.renderer.write();
    let Some(res) = renderer.callback_resources.get_mut::<ViewerResources>() else { return };
    if std::mem::replace(&mut res.compare.started, true) {
        return;
    }
    let (device, format, slot) = (rs.device.clone(), res.target_format, res.compare.pipeline.clone());
    std::thread::Builder::new()
        .name("lantern-compare-shader".into())
        .spawn(move || {
            let t = std::time::Instant::now();
            slot.get_or_init(|| compare_pipeline(&device, format));
            if std::env::var_os("LANTERN_TRACE").is_some() {
                eprintln!("[lantern] compare pipeline built in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
            }
            ready();
        })
        .expect("spawn shader thread");
}

fn render_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat, label: &str, source: String, fragment: &str) -> wgpu::RenderPipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(source.into()) });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: None,
        vertex: wgpu::VertexState { module: &module, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[] },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some(fragment),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// The display pipeline (`lut.wgsl` + `display.wgsl`) drawing into `format`. Bind group 0:
/// 0 image texture, 1 sampler, 2 [`ViewUniform`], 3 [`LutParams`], 4 LUT entries.
pub fn display_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let source = concat!(include_str!("lut.wgsl"), "\n", include_str!("display.wgsl")).to_string();
    render_pipeline(device, format, "lantern-display", source, "fs_main")
}

/// The compare pipeline ([`compare::compare_wgsl`]) drawing into `format`. Bind group 0 as for
/// [`display_pipeline`] (A); group 1: 0 B's texture, 1 B's [`ViewUniform`], 2 B's [`LutParams`],
/// 3 B's LUT entries, 4 [`CompareUniform`]. The vertex stage draws A's quad.
pub fn compare_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    render_pipeline(device, format, "lantern-compare", compare::compare_wgsl(), "fs_compare")
}

/// B for one frame of the viewer (compare mode).
pub struct CompareFrame {
    /// B's frame, with an id that changes whenever the image changes. `None`: not loaded yet
    /// (A is drawn alone).
    pub frame: Option<(u64, Arc<RawImage>)>,
    /// B's LUT (`None`: off) and display math. Channel and exposure are A's.
    pub lut: Option<(u64, Arc<Lut>)>,
    pub display: Display,
    /// Mode, B's placement and the wipe line, in A's pixels. `a_size` is filled in from A's frame.
    pub uniform: CompareUniform,
}

/// One frame of the viewer: which image to show and how.
pub struct ViewerCallback {
    /// Frame to show, with an id that changes whenever the image changes.
    pub frame: Option<(u64, Arc<RawImage>)>,
    /// Image rectangle in normalized device coordinates of the paint rect: top-left and size.
    pub ndc_origin: [f32; 2],
    pub ndc_size: [f32; 2],
    /// LUT to apply, with an id that changes whenever the LUT changes. `None`: no LUT (the last
    /// one stays on the GPU, so turning it back on costs nothing).
    pub lut: Option<(u64, Arc<Lut>)>,
    pub channel: Channel,
    pub exposure: f32,
    /// View transform and exposure order (see [`ViewTransform::resolve`]).
    pub display: Display,
    /// Nearest-neighbour sampling (pixel-accurate when zoomed in).
    pub nearest: bool,
    /// A second source to combine with `frame` (`None`: A alone, through the display pipeline).
    pub compare: Option<CompareFrame>,
    /// Which viewport this is (0..[`SLOTS`]): viewports drawn in the same frame need different
    /// slots (side by side: A in 0, B in 1).
    pub slot: usize,
    /// Scopes to compute on this frame (the main viewport only).
    pub scopes: Option<ScopeRequest>,
    /// Deinterlacing of A and B (and so of what the scopes measure).
    pub deinterlace: Deinterlace,
}

impl ViewerCallback {
    pub fn into_paint_callback(self, rect: egui::Rect) -> egui::PaintCallback {
        egui_wgpu::Callback::new_paint_callback(rect, self)
    }
}

/// A frame id and how the frame was deinterlaced.
type Shown = Option<(u64, Deinterlace)>;

/// Upload `img` (id `id`) through `unpacker`, deinterlaced by `d`, unless it is already shown so
/// or failed before.
fn upload(
    unpacker: &mut GpuUnpacker,
    (shown_id, failed_id): (&mut Shown, &mut Shown),
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
    (id, img): (u64, &RawImage),
    d: Deinterlace,
) {
    if *shown_id == Some((id, d)) || *failed_id == Some((id, d)) {
        return;
    }
    if unpacker.unpack_with(device, queue, encoder, img, d) {
        *shown_id = Some((id, d));
    } else {
        *failed_id = Some((id, d));
    }
}

/// Group 0 (A's texture, a sampler, a view uniform, A's LUT) for `layout`, with the linear and
/// the nearest sampler.
fn group0(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, view: &wgpu::TextureView, view_buf: &wgpu::Buffer, res: &ViewerResources) -> (wgpu::BindGroup, wgpu::BindGroup) {
    group0_with(device, layout, view, view_buf, &res.lut, (&res.linear, &res.nearest))
}

/// [`group0`] with any texture and LUT (the scopes measure B's through the display pipeline).
fn group0_with(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    view_buf: &wgpu::Buffer,
    lut: &LutSlot,
    (linear, nearest): (&wgpu::Sampler, &wgpu::Sampler),
) -> (wgpu::BindGroup, wgpu::BindGroup) {
    let make = |s: &wgpu::Sampler| {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lantern-display"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(s) },
                wgpu::BindGroupEntry { binding: 2, resource: view_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: lut.params_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: lut.buf.as_entire_binding() },
            ],
        })
    };
    (make(linear), make(nearest))
}

impl egui_wgpu::CallbackTrait for ViewerCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(res) = resources.get_mut::<ViewerResources>() else { return Vec::new() };
        let slot = self.slot.min(SLOTS - 1);
        let mono = self.frame.as_ref().is_some_and(|(_, f)| f.info.layout.channels.is_mono());
        res.deinterlace = self.deinterlace;
        if let Some((id, img)) = &self.frame {
            upload(&mut res.unpacker, (&mut res.shown_id, &mut res.failed_id), device, queue, encoder, (*id, img), self.deinterlace);
        }
        res.lut.update(device, queue, &self.lut);

        // Texture reallocated (size change) or new LUT buffer: rebuild this slot's bind groups.
        let generation = (res.unpacker.generation(), res.lut.generation);
        if let Some(view) = res.unpacker.view()
            && (res.slots[slot].bind.is_none() || res.slots[slot].bind_generation != generation)
        {
            let bind = group0(device, &res.pipeline.get_bind_group_layout(0), view, &res.slots[slot].view_buf, res);
            res.slots[slot].bind = Some(bind);
            res.slots[slot].bind_generation = generation;
        }
        let u = ViewUniform {
            origin: self.ndc_origin,
            size: self.ndc_size,
            channel: self.channel.id(),
            gain: 2f32.powf(self.exposure),
            mono: mono as u32,
            curve: self.display.curve.id(),
            exposure_first: self.display.exposure_first as u32,
            invert: self.display.invert as u32,
            _pad: [0; 2],
        };
        queue.write_buffer(&res.slots[slot].view_buf, 0, bytemuck::bytes_of(&u));
        if let Some(req) = &self.scopes {
            run_scopes(res, device, queue, encoder, req, u);
        }

        // Compare: B's frame, LUT and uniforms, once the compare pipeline is built.
        res.slots[slot].cmp_ready = false;
        let (Some(cf), Some(pipeline), Some((_, a_img))) = (&self.compare, res.compare.pipeline.get().cloned(), &self.frame) else {
            return Vec::new();
        };
        let Some((b_id, b_img)) = &cf.frame else { return Vec::new() };
        let unpacker = &res.unpacker;
        let b = res.compare.b.get_or_insert_with(|| SideB { unpacker: unpacker.sibling(device), lut: LutSlot::new(device), shown_id: None, failed_id: None });
        upload(&mut b.unpacker, (&mut b.shown_id, &mut b.failed_id), device, queue, encoder, (*b_id, b_img), self.deinterlace);
        b.lut.update(device, queue, &cf.lut);
        let vb = ViewUniform {
            mono: b_img.info.layout.channels.is_mono() as u32,
            curve: cf.display.curve.id(),
            exposure_first: cf.display.exposure_first as u32,
            invert: cf.display.invert as u32,
            ..u
        };
        let s = &res.slots[slot];
        queue.write_buffer(&s.view_b, 0, bytemuck::bytes_of(&vb));
        let l = &a_img.info.layout;
        let cmp = CompareUniform { a_size: [l.width as f32, l.height as f32], ..cf.uniform };
        queue.write_buffer(&s.cmp_buf, 0, bytemuck::bytes_of(&cmp));

        let b = res.compare.b.as_ref().expect("created above");
        let (Some(a_view), Some(b_view)) = (res.unpacker.view(), b.unpacker.view()) else { return Vec::new() };
        let generation = (res.unpacker.generation(), res.lut.generation, b.unpacker.generation(), b.lut.generation);
        if s.cmp_bind.is_none() || s.cmp_generation != generation {
            let a = group0(device, &pipeline.get_bind_group_layout(0), a_view, &s.view_buf, res);
            let group1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("lantern-compare-b"),
                layout: &pipeline.get_bind_group_layout(1),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(b_view) },
                    wgpu::BindGroupEntry { binding: 1, resource: s.view_b.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: b.lut.params_buf.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: b.lut.buf.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 4, resource: s.cmp_buf.as_entire_binding() },
                ],
            });
            res.slots[slot].cmp_bind = Some((a, group1));
            res.slots[slot].cmp_generation = generation;
        }
        res.slots[slot].cmp_ready = true;
        Vec::new()
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, pass: &mut wgpu::RenderPass<'static>, resources: &egui_wgpu::CallbackResources) {
        let Some(res) = resources.get::<ViewerResources>() else { return };
        if self.frame.is_none() {
            return;
        }
        let s = &res.slots[self.slot.min(SLOTS - 1)];
        if self.compare.is_some()
            && s.cmp_ready
            && let (Some(pipeline), Some(((linear, nearest), group1))) = (res.compare.pipeline.get(), &s.cmp_bind)
        {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, if self.nearest { nearest } else { linear }, &[]);
            pass.set_bind_group(1, group1, &[]);
            pass.draw(0..6, 0..1);
            return;
        }
        let Some((linear, nearest)) = &s.bind else { return };
        pass.set_pipeline(&res.pipeline);
        pass.set_bind_group(0, if self.nearest { nearest } else { linear }, &[]);
        pass.draw(0..6, 0..1);
    }
}

/// What the scopes measure this frame (on the main viewport's callback; they run in its `prepare`,
/// after the frame is uploaded, and only when `key` changes).
#[derive(Clone)]
pub struct ScopeRequest {
    /// Changes whenever the result would: the source and its frame, the region, the input, the
    /// scopes shown, and for displayed values everything that changes them (LUT, view, exposure,
    /// channel).
    pub key: u64,
    /// Measure the displayed image (the source's LUT or view transform, exposure, channel view)
    /// instead of the raw frame.
    pub displayed: bool,
    /// Measure B's frame instead of A's (the region is then in B's pixels).
    pub b: Option<ScopeB>,
    /// The scopes to compute (both over the same region).
    pub hist: Option<scopes::HistParams>,
    pub wave: Option<scopes::WaveParams>,
    pub vec: Option<scopes::VecParams>,
}

/// B as the scopes' source: its frame on screen and its look (channel view and exposure are A's,
/// as in the compare views).
#[derive(Clone)]
pub struct ScopeB {
    pub frame: (u64, Arc<RawImage>),
    pub lut: Option<(u64, Arc<Lut>)>,
    pub display: Display,
}

/// The clip counts of the last histogram, read back from the GPU a frame or two later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScopeReadback {
    pub key: u64,
    /// Pixels at the low and the high end, per channel (R, G, B, luma), and pixels measured.
    pub low: [u32; 4],
    pub high: [u32; 4],
    pub total: u32,
}

/// The scopes' pipelines, built on a background thread by [`warm_scopes`].
struct ScopePipelines {
    hist: scopes::Histogram,
    wave: scopes::Waveform,
    vec: scopes::Vectorscope,
    hist_draw: wgpu::RenderPipeline,
    wave_draw: wgpu::RenderPipeline,
    vec_draw: wgpu::RenderPipeline,
    /// The display pipeline drawing into an `rgba16float` texture (the displayed input).
    displayed: wgpu::RenderPipeline,
}

/// The displayed image at image size, for scopes on displayed values.
struct DisplayedTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    view_buf: wgpu::Buffer,
    /// Bind group (nearest sampling) and the (source is B, texture, LUT) generations it was made for.
    bind: Option<(wgpu::BindGroup, (bool, u64, u64))>,
}

enum ReadState {
    Idle,
    /// The clip counts of histogram `key` were copied in a frame not yet submitted.
    Copied(u64),
    /// Mapping was requested (after that frame was submitted).
    Mapping(u64),
}

struct Readback {
    buf: wgpu::Buffer,
    state: ReadState,
    mapped: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
struct ScopeGpu {
    started: bool,
    built: Arc<OnceLock<ScopePipelines>>,
    /// Draw parameters and bind groups, per scope (made once the pipelines exist).
    hist_draw: Option<(wgpu::Buffer, wgpu::BindGroup)>,
    wave_draw: Option<(wgpu::Buffer, wgpu::BindGroup)>,
    vec_draw: Option<(wgpu::Buffer, wgpu::BindGroup)>,
    /// Key of the last request run, and what the buffers hold.
    last_key: Option<u64>,
    hist_bins: Option<u32>,
    wave_params: Option<scopes::WaveParams>,
    vec_params: Option<scopes::VecParams>,
    displayed: Option<DisplayedTarget>,
    readback: Option<Readback>,
    latest: Option<ScopeReadback>,
}

/// Start building the scope pipelines on a background thread (once); `ready` runs when they are
/// built. Call when the scope panel opens: until then nothing of the scopes exists or runs.
pub fn warm_scopes(rs: &egui_wgpu::RenderState, ready: impl FnOnce() + Send + 'static) {
    let mut renderer = rs.renderer.write();
    let Some(res) = renderer.callback_resources.get_mut::<ViewerResources>() else { return };
    if std::mem::replace(&mut res.scopes.started, true) {
        return;
    }
    let (device, format, slot) = (rs.device.clone(), res.target_format, res.scopes.built.clone());
    std::thread::Builder::new()
        .name("lantern-scope-shaders".into())
        .spawn(move || {
            let t = std::time::Instant::now();
            slot.get_or_init(|| ScopePipelines {
                hist: scopes::Histogram::new(&device),
                wave: scopes::Waveform::new(&device),
                vec: scopes::Vectorscope::new(&device),
                hist_draw: render_pipeline(&device, format, "lantern-scope-draw", include_str!("scope_draw.wgsl").to_string(), "fs_main"),
                wave_draw: render_pipeline(&device, format, "lantern-wave-draw", include_str!("wave_draw.wgsl").to_string(), "fs_main"),
                vec_draw: render_pipeline(&device, format, "lantern-vec-draw", include_str!("vec_draw.wgsl").to_string(), "fs_main"),
                displayed: display_pipeline(&device, wgpu::TextureFormat::Rgba16Float),
            });
            if std::env::var_os("LANTERN_TRACE").is_some() {
                eprintln!("[lantern] scope pipelines built in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
            }
            ready();
        })
        .expect("spawn shader thread");
}

/// The clip counts of the last histogram (compare its `key` with the request's: until they match,
/// a newer one is on its way).
pub fn scope_readback(rs: &egui_wgpu::RenderState) -> Option<ScopeReadback> {
    rs.renderer.read().callback_resources.get::<ViewerResources>()?.scopes.latest
}

/// Advance the clip-count read-back: map what was copied last frame (now submitted), and take
/// what has been mapped. Never waits.
fn step_readback(sg: &mut ScopeGpu, device: &wgpu::Device) {
    use std::sync::atomic::Ordering;
    let _ = device.poll(wgpu::PollType::Poll);
    let Some(rb) = &mut sg.readback else { return };
    match rb.state {
        ReadState::Copied(k) => {
            let flag = rb.mapped.clone();
            flag.store(false, Ordering::Release);
            rb.buf.slice(..).map_async(wgpu::MapMode::Read, move |r| flag.store(r.is_ok(), Ordering::Release));
            rb.state = ReadState::Mapping(k);
        }
        ReadState::Mapping(k) if rb.mapped.load(Ordering::Acquire) => {
            if let Ok(data) = rb.buf.slice(..).get_mapped_range() {
                let w: &[u32] = bytemuck::cast_slice(&data);
                sg.latest = Some(ScopeReadback { key: k, low: [w[0], w[1], w[2], w[3]], high: [w[4], w[5], w[6], w[7]], total: w[8] });
            }
            rb.buf.unmap();
            rb.state = ReadState::Idle;
        }
        _ => {}
    }
}

/// Run the scopes in `req` (if the pipelines exist and the key changed), on the raw frame or on the
/// displayed image, of A or of B (`u`: A's view uniform this frame).
fn run_scopes(res: &mut ViewerResources, device: &wgpu::Device, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, req: &ScopeRequest, u: ViewUniform) {
    let built = res.scopes.built.clone();
    let Some(pl) = built.get() else { return };
    step_readback(&mut res.scopes, device);
    if res.scopes.last_key == Some(req.key) {
        return;
    }
    // B's frame may not be on the GPU yet (only A on screen): upload it here, into the slot the
    // compare views use.
    if let Some(b) = &req.b {
        let unpacker = &res.unpacker;
        let side = res.compare.b.get_or_insert_with(|| SideB { unpacker: unpacker.sibling(device), lut: LutSlot::new(device), shown_id: None, failed_id: None });
        upload(&mut side.unpacker, (&mut side.shown_id, &mut side.failed_id), device, queue, encoder, (b.frame.0, &b.frame.1), res.deinterlace);
        side.lut.update(device, queue, &b.lut);
        if side.shown_id != Some((b.frame.0, res.deinterlace)) {
            return;
        }
    }
    let (unpacker, lut, u) = match (&req.b, &res.compare.b) {
        (Some(b), Some(side)) => {
            let ub = ViewUniform { mono: b.frame.1.info.layout.channels.is_mono() as u32, curve: b.display.curve.id(), exposure_first: b.display.exposure_first as u32, invert: b.display.invert as u32, ..u };
            (&side.unpacker, &side.lut, ub)
        }
        _ => (&res.unpacker, &res.lut, u),
    };
    let Some(texture) = unpacker.texture() else { return };
    let (w, h) = (texture.width(), texture.height());
    let region = req.hist.map(|p| [p.x0, p.y0, p.w, p.h]).or(req.wave.map(|p| [p.x0, p.y0, p.w, p.h])).or(req.vec.map(|p| [p.x0, p.y0, p.w, p.h]));
    let Some([x0, y0, rw, rh]) = region else { return };
    if rw == 0 || rh == 0 || x0 + rw > w || y0 + rh > h {
        return;
    }
    if req.displayed {
        // The displayed image at image size (reallocated when the size changes).
        let fits = res.scopes.displayed.as_ref().is_some_and(|d| d.texture.width() == w && d.texture.height() == h);
        if !fits {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("lantern-scope-displayed"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            let view_buf = uniform_buffer(device, "lantern-scope-view", std::mem::size_of::<ViewUniform>());
            res.scopes.displayed = Some(DisplayedTarget { texture, view, view_buf, bind: None });
        }
        let generation = (req.b.is_some(), unpacker.generation(), lut.generation);
        let d = res.scopes.displayed.as_ref().expect("made above");
        if d.bind.as_ref().is_none_or(|b| b.1 != generation) {
            let (_, nearest) = group0_with(device, &pl.displayed.get_bind_group_layout(0), unpacker.view().expect("texture"), &d.view_buf, lut, (&res.linear, &res.nearest));
            res.scopes.displayed.as_mut().expect("made above").bind = Some((nearest, generation));
        }
        let d = res.scopes.displayed.as_ref().expect("made above");
        queue.write_buffer(&d.view_buf, 0, bytemuck::bytes_of(&ViewUniform { origin: [-1.0, 1.0], size: [2.0, 2.0], ..u }));
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("lantern-scope-displayed"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &d.view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&pl.displayed);
        pass.set_bind_group(0, &d.bind.as_ref().expect("made above").0, &[]);
        pass.draw(0..6, 0..1);
    }
    let src = match &res.scopes.displayed {
        Some(d) if req.displayed => &d.view,
        _ => unpacker.view().expect("texture"),
    };
    if let Some(p) = &req.hist {
        pl.hist.run(device, queue, encoder, src, p);
    }
    if let Some(p) = &req.vec {
        pl.vec.run(device, queue, encoder, src, p);
    }
    if let Some(p) = &req.wave {
        pl.wave.run(device, queue, encoder, src, p);
    }
    res.scopes.last_key = Some(req.key);
    res.scopes.hist_bins = req.hist.map(|p| p.bins);
    res.scopes.wave_params = req.wave;
    res.scopes.vec_params = req.vec;
    if req.hist.is_none() {
        return;
    }
    // Read the clip counts back (one at a time; a newer histogram waits for the next round).
    let rb = res.scopes.readback.get_or_insert_with(|| Readback {
        buf: device.create_buffer(&wgpu::BufferDescriptor { label: Some("lantern-scope-readback"), size: scopes::CLIP_BYTES, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false }),
        state: ReadState::Idle,
        mapped: Arc::default(),
    });
    if matches!(rb.state, ReadState::Idle) {
        encoder.copy_buffer_to_buffer(pl.hist.buffers().0, scopes::CLIP_OFFSET, &rb.buf, 0, scopes::CLIP_BYTES);
        rb.state = ReadState::Copied(req.key);
    }
}

/// Which scope a [`ScopeCallback`] draws, and how.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScopeKind {
    /// Luma only (else R, G, B overlaid), and a log count axis.
    Histogram { luma: bool, log: bool },
    /// 0 luma, 1 R G B overlaid, 2 parade; brightness scales the glow (1: default).
    Waveform { mode: u32, brightness: f32 },
    /// Brightness scales the glow (1: default).
    Vectorscope { brightness: f32 },
}

/// Draws a scope the main viewport's callback computed, in the scope panel's rect.
pub struct ScopeCallback {
    pub kind: ScopeKind,
    /// Size of the drawing in physical pixels.
    pub width: u32,
    pub height: u32,
}

impl ScopeCallback {
    pub fn into_paint_callback(self, rect: egui::Rect) -> egui::PaintCallback {
        egui_wgpu::Callback::new_paint_callback(rect, self)
    }
}

impl egui_wgpu::CallbackTrait for ScopeCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(res) = resources.get_mut::<ViewerResources>() else { return Vec::new() };
        let built = res.scopes.built.clone();
        let Some(pl) = built.get() else { return Vec::new() };
        let make = |pipeline: &wgpu::RenderPipeline, label, size: usize, buffers: &[&wgpu::Buffer]| {
            let params = uniform_buffer(device, label, size);
            let mut entries: Vec<wgpu::BindGroupEntry> = buffers.iter().enumerate().map(|(i, b)| wgpu::BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() }).collect();
            entries.push(wgpu::BindGroupEntry { binding: buffers.len() as u32, resource: params.as_entire_binding() });
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some(label), layout: &pipeline.get_bind_group_layout(0), entries: &entries });
            (params, bind)
        };
        match self.kind {
            ScopeKind::Histogram { luma, log } => {
                let (hist, maxes) = pl.hist.buffers();
                let draw = res.scopes.hist_draw.get_or_insert_with(|| make(&pl.hist_draw, "lantern-scope-draw", std::mem::size_of::<scopes::DrawParams>(), &[hist, maxes]));
                let bins = res.scopes.hist_bins.unwrap_or(scopes::BINS);
                let d = scopes::DrawParams { bins, luma: luma as u32, log: log as u32, width: self.width };
                queue.write_buffer(&draw.0, 0, bytemuck::bytes_of(&d));
            }
            ScopeKind::Waveform { mode, brightness } => {
                let draw = res.scopes.wave_draw.get_or_insert_with(|| make(&pl.wave_draw, "lantern-wave-draw", std::mem::size_of::<scopes::WaveDraw>(), &[pl.wave.buffer()]));
                let p = res.scopes.wave_params.unwrap_or(scopes::WaveParams::new([0, 0, 1, 1], 0));
                let d = scopes::WaveDraw { cols: p.cols, rows: p.rows, mode, height: self.height, expected: p.expected().max(1e-6), brightness, _pad: [0; 2] };
                queue.write_buffer(&draw.0, 0, bytemuck::bytes_of(&d));
            }
            ScopeKind::Vectorscope { brightness } => {
                let draw = res.scopes.vec_draw.get_or_insert_with(|| make(&pl.vec_draw, "lantern-vec-draw", std::mem::size_of::<scopes::VecDraw>(), &[pl.vec.buffer()]));
                let p = res.scopes.vec_params.unwrap_or(scopes::VecParams::new([0, 0, 1, 1], 1.0, (0.2126, 0.0722)));
                let d = scopes::VecDraw { size: p.size, pixels: self.width.min(self.height), zoom: p.zoom, expected: p.expected().max(1e-6), brightness, kr: p.kr, kb: p.kb, _pad: 0 };
                queue.write_buffer(&draw.0, 0, bytemuck::bytes_of(&d));
            }
        }
        Vec::new()
    }

    fn paint(&self, _info: egui::PaintCallbackInfo, pass: &mut wgpu::RenderPass<'static>, resources: &egui_wgpu::CallbackResources) {
        let Some(res) = resources.get::<ViewerResources>() else { return };
        let Some(pl) = res.scopes.built.get() else { return };
        let (pipeline, draw, ready) = match self.kind {
            ScopeKind::Histogram { .. } => (&pl.hist_draw, &res.scopes.hist_draw, res.scopes.hist_bins.is_some()),
            ScopeKind::Waveform { .. } => (&pl.wave_draw, &res.scopes.wave_draw, res.scopes.wave_params.is_some()),
            ScopeKind::Vectorscope { .. } => (&pl.vec_draw, &res.scopes.vec_draw, res.scopes.vec_params.is_some()),
        };
        let (Some((_, bind)), true) = (draw, ready) else { return };
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bind, &[]);
        pass.draw(0..6, 0..1);
    }
}
