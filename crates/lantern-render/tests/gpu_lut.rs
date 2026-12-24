//! The display shader (exposure, LUT or view transform, channel view) must agree with the CPU
//! reference (`lantern_render::display_rgb`, which uses `lantern_lut::Lut::apply`). Draws through
//! the real display pipeline into an offscreen float target and compares every pixel. Skipped
//! (passes) if the machine has no usable GPU adapter.
//!
//! Set `LANTERN_TEST_LUT=<file>` to also check a real LUT file.

use std::path::PathBuf;

use lantern_core::{ChannelLayout, Packing, PixelLayout};
use lantern_io::dpx;
use lantern_lut::{Lut, Lut1d, Lut3d};
use lantern_render::egui_wgpu::wgpu;
use lantern_render::{Channel, Curve, Display, GpuLutData, GpuUnpacker, LutParams, ViewUniform, display_pipeline, display_rgb, lut_buffer};

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
    // Same features as the app, so the frame texture has the app's format.
    let required_features = lantern_render::wanted_features(&adapter);
    let required_limits = lantern_render::wanted_limits(&adapter, wgpu::Limits::default());
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features, required_limits, ..Default::default() })).ok()
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((h >> 10) & 0x1f) as i32;
    let mant = (h & 0x3ff) as f32;
    sign * match exp {
        0 => mant * 2f32.powi(-24),
        31 => f32::INFINITY,
        e => (1.0 + mant / 1024.0) * 2f32.powi(e - 15),
    }
}

/// Read an RGBA texture back as f32 (`half`: the texture is rgba16float, else rgba32float).
fn readback(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture, half: bool) -> Vec<[f32; 4]> {
    let (w, h) = (tex.width(), tex.height());
    let px = if half { 8 } else { 16 };
    let row = (w * px).next_multiple_of(256);
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let data = buf.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let o = (y * row + x * px) as usize;
            let c = |i: usize| {
                if half {
                    f16_to_f32(u16::from_le_bytes([data[o + i * 2], data[o + i * 2 + 1]]))
                } else {
                    f32::from_le_bytes(data[o + i * 4..o + i * 4 + 4].try_into().unwrap())
                }
            };
            out.push([c(0), c(1), c(2), c(3)]);
        }
    }
    out
}

/// Synthetic image with codes spread over the whole range.
fn image(channels: ChannelLayout, bits: u8, w: u32, h: u32) -> lantern_core::RawImage {
    let layout = PixelLayout::interleaved(w, h, channels, bits, Packing::FilledA, true, PixelLayout::natural_stride(w, channels, bits, Packing::FilledA));
    let opts = dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
    // A hash-like pattern so neighbouring pixels land in different LUT cells and tetrahedra.
    let file = dpx::write(&opts, |x, y, c| (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ c.wrapping_mul(97_531)) >> 7 & ((1 << bits) - 1));
    dpx::decode(file).unwrap()
}

/// Smooth but strongly non-linear 3D LUT with channel crosstalk, size `n`, over `lo..hi`.
fn wild_cube(n: usize, lo: f32, hi: f32) -> Lut3d {
    let mut data = Vec::with_capacity(n * n * n);
    for b in 0..n {
        for g in 0..n {
            for r in 0..n {
                let s = |i: usize| i as f32 / (n - 1) as f32;
                let (r, g, b) = (s(r), s(g), s(b));
                data.push([(0.7 * r + 0.3 * g * b).powf(0.45), (g * g + 0.2 * r).sin(), 1.1 * b - 0.05 + 0.1 * (6.0 * r).cos()]);
            }
        }
    }
    Lut3d { size: n, data, domain_min: [lo; 3], domain_max: [hi; 3] }
}

fn shaper(n: usize, lo: f32, hi: f32) -> Lut1d {
    let data = (0..n)
        .map(|i| {
            let x = i as f32 / (n - 1) as f32;
            [x.powf(0.6), x * x, (x * 3.0).tanh()]
        })
        .collect();
    Lut1d { size: n, data, domain_min: [lo; 3], domain_max: [hi; 3] }
}

/// What the display shader should output for one unpacked texel (mirror of `fs_main`).
fn expected(lut: Option<&Lut>, c: [f32; 4], mono: bool, channel: Channel, gain: f32, display: Display) -> [f32; 3] {
    let rgb = display_rgb(c, mono, lut, gain, display);
    let v = match channel {
        Channel::Rgb => rgb,
        Channel::Red => [rgb[0]; 3],
        Channel::Green => [rgb[1]; 3],
        Channel::Blue => [rgb[2]; 3],
        Channel::Alpha => [c[3] * gain; 3],
        Channel::Luma => [0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]; 3],
    };
    v.map(|x| x.clamp(0.0, 1.0))
}

struct Case {
    name: String,
    lut: Option<Lut>,
    channels: ChannelLayout,
    channel: Channel,
    gain: f32,
    display: Display,
}

#[test]
fn display_matches_cpu_reference() {
    let Some((device, queue)) = device() else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let lut = |shaper: Option<Lut1d>, cube: Option<Lut3d>| Some(Lut { title: String::new(), shaper, cube });
    let mut cases = vec![
        Case { name: "no LUT".into(), lut: None, channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 1.0, display: Display::default() },
        Case { name: "3D 33".into(), lut: lut(None, Some(wild_cube(33, 0.0, 1.0))), channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 1.0, display: Display::default() },
        Case { name: "3D 2".into(), lut: lut(None, Some(wild_cube(2, 0.0, 1.0))), channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 1.0, display: Display::default() },
        Case { name: "3D 65 domain".into(), lut: lut(None, Some(wild_cube(65, 0.1, 0.9))), channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 1.0, display: Display::default() },
        Case { name: "1D only".into(), lut: lut(Some(shaper(4096, 0.0, 1.0)), None), channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 1.0, display: Display::default() },
        Case {
            name: "shaper + 3D".into(),
            lut: lut(Some(shaper(1024, -0.1, 1.2)), Some(wild_cube(17, 0.0, 1.0))),
            channels: ChannelLayout::Rgb,
            channel: Channel::Rgb,
            gain: 1.0,
            display: Display::default(),
        },
        Case { name: "3D, exposure +1, R".into(), lut: lut(None, Some(wild_cube(17, 0.0, 1.0))), channels: ChannelLayout::Rgb, channel: Channel::Red, gain: 2.0, display: Display::default() },
        Case { name: "3D, luma".into(), lut: lut(None, Some(wild_cube(17, 0.0, 1.0))), channels: ChannelLayout::Rgb, channel: Channel::Luma, gain: 0.5, display: Display::default() },
        Case { name: "3D, alpha raw".into(), lut: lut(None, Some(wild_cube(17, 0.0, 1.0))), channels: ChannelLayout::Rgba, channel: Channel::Alpha, gain: 1.0, display: Display::default() },
        Case { name: "3D, mono".into(), lut: lut(None, Some(wild_cube(17, 0.0, 1.0))), channels: ChannelLayout::Luma, channel: Channel::Rgb, gain: 1.0, display: Display::default() },
    ];
    // View transforms (no LUT), and exposure before the curve or LUT for linear sources.
    let disp = |curve, exposure_first| Display { curve, exposure_first, invert: false };
    for (name, curve, first, gain, lut_on) in [
        ("sRGB", Curve::Srgb, false, 1.0, false),
        ("sRGB, exposure first", Curve::Srgb, true, 0.25, false),
        ("BT.1886", Curve::Bt1886, false, 1.0, false),
        ("BT.1886, exposure first, +1", Curve::Bt1886, true, 2.0, false),
        ("3D, exposure first", Curve::None, true, 0.5, true),
    ] {
        let l = if lut_on { lut(None, Some(wild_cube(17, 0.0, 1.0))) } else { None };
        cases.push(Case { name: name.into(), lut: l, channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain, display: disp(curve, first) });
    }
    cases.push(Case { name: "sRGB, mono, luma".into(), lut: None, channels: ChannelLayout::Luma, channel: Channel::Luma, gain: 1.0, display: disp(Curve::Srgb, true) });
    let inverted = |curve, first| Display { invert: true, ..disp(curve, first) };
    cases.push(Case { name: "sRGB, exposure first, inverted".into(), lut: None, channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 2.0, display: inverted(Curve::Srgb, true) });
    cases.push(Case { name: "3D, inverted, G".into(), lut: lut(None, Some(wild_cube(17, 0.0, 1.0))), channels: ChannelLayout::Rgb, channel: Channel::Green, gain: 1.0, display: inverted(Curve::None, false) });
    if let Ok(p) = std::env::var("LANTERN_TEST_LUT") {
        let path = PathBuf::from(p);
        let l = Lut::load(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        cases.push(Case { name: path.display().to_string(), lut: Some(l), channels: ChannelLayout::Rgb, channel: Channel::Rgb, gain: 1.0, display: Display::default() });
    }

    let (w, h) = (97, 41);
    let pipeline = display_pipeline(&device, wgpu::TextureFormat::Rgba32Float);
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default()); // nearest
    let mut unpacker = GpuUnpacker::new(&device);
    let uniform = |size: u64| {
        let usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage, mapped_at_creation: false })
    };
    let view_buf = uniform(std::mem::size_of::<ViewUniform>() as u64);
    let params_buf = uniform(std::mem::size_of::<LutParams>() as u64);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&Default::default());

    let mut worst = 0.0f32;
    for case in &cases {
        let img = image(case.channels, 16, w, h);
        let mut enc = device.create_command_encoder(&Default::default());
        assert!(unpacker.unpack(&device, &queue, &mut enc, &img));
        queue.submit([enc.finish()]);
        // The shader's input is the half-float texture, so the CPU starts from the same values.
        let input = readback(&device, &queue, unpacker.texture().unwrap(), unpacker.format() == wgpu::TextureFormat::Rgba16Float);

        let data = case.lut.as_ref().map_or_else(GpuLutData::off, GpuLutData::new);
        let lut_buf = lut_buffer(&device, &data);
        queue.write_buffer(&params_buf, 0, bytemuck::bytes_of(&data.params));
        let mono = case.channels.is_mono();
        let view = ViewUniform {
            origin: [-1.0, 1.0],
            size: [2.0, 2.0],
            channel: case.channel.id(),
            gain: case.gain,
            mono: mono as u32,
            curve: case.display.curve.id(),
            exposure_first: case.display.exposure_first as u32,
            invert: case.display.invert as u32,
            _pad: [0; 2],
        };
        queue.write_buffer(&view_buf, 0, bytemuck::bytes_of(&view));
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(unpacker.view().unwrap()) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: view_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: params_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: lut_buf.as_entire_binding() },
            ],
        });
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::RED), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..6, 0..1);
        }
        queue.submit([enc.finish()]);
        let gpu = readback(&device, &queue, &target, false);

        let mut case_worst = 0.0f32;
        for (i, (c, g)) in input.iter().zip(&gpu).enumerate() {
            let want = expected(case.lut.as_ref(), *c, mono, case.channel, case.gain, case.display);
            for k in 0..3 {
                let d = (want[k] - g[k]).abs();
                case_worst = case_worst.max(d);
                assert!(d <= 2e-5, "{}: pixel ({}, {}) ch{k}: input {c:?} cpu {} gpu {}", case.name, i as u32 % w, i as u32 / w, want[k], g[k]);
            }
        }
        eprintln!("{:<24} worst difference {case_worst:.2e}", case.name);
        worst = worst.max(case_worst);
    }
    eprintln!("worst difference over all cases: {worst:.2e}");
}
