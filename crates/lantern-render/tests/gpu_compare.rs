//! The compare shader (A and B, each with its own LUT or curve, as B only, wipe or blend, B placed
//! anywhere in A) must agree with the CPU twin (`compare::compare_rgb` over `compare::shown_rgb`).
//! Draws through the real compare pipeline into an offscreen float target and checks every pixel.
//! Skipped (passes) if the machine has no usable GPU adapter.

use lantern_core::{ChannelLayout, Packing, PixelLayout};
use lantern_io::dpx;
use lantern_lut::{Lut, Lut3d};
use lantern_render::compare::{BPlace, CompareMode, CompareUniform, DIFF_COLOUR, DIFF_RAW, DIFF_THRESHOLD, Px, compare_rgb, wipe_normal};
use lantern_render::egui_wgpu::wgpu;
use lantern_render::{Channel, Curve, Display, GpuLutData, GpuUnpacker, LutParams, ViewUniform, compare_pipeline, lut_buffer};

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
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
        wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) } },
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

/// Synthetic image; `seed` makes A and B differ everywhere.
fn image(channels: ChannelLayout, w: u32, h: u32, seed: u32) -> lantern_core::RawImage {
    let layout = PixelLayout::interleaved(w, h, channels, 16, Packing::FilledA, true, PixelLayout::natural_stride(w, channels, 16, Packing::FilledA));
    let opts = dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
    let file = dpx::write(&opts, |x, y, c| ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ c.wrapping_mul(97_531) ^ seed.wrapping_mul(7_919)) >> 7) & 0xffff);
    dpx::decode(file).unwrap()
}

fn cube(n: usize) -> Lut {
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
    Lut { title: String::new(), shaper: None, cube: Some(Lut3d { size: n, data, domain_min: [0.0; 3], domain_max: [1.0; 3] }) }
}

struct Side {
    channels: ChannelLayout,
    size: (u32, u32),
    lut: Option<Lut>,
    display: Display,
}

struct Case {
    name: &'static str,
    a: Side,
    b: Side,
    mode: CompareMode,
    place: Option<BPlace>,
    wipe: ([f32; 2], f32, f32),
    blend: f32,
    /// Difference: gain, threshold, flags.
    diff: (f32, f32, u32),
    channel: Channel,
    gain: f32,
}

#[test]
fn compare_matches_cpu_reference() {
    let Some((device, queue)) = device() else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let (w, h) = (97u32, 41u32);
    let rgb = |size, lut: Option<Lut>, display| Side { channels: ChannelLayout::Rgb, size, lut, display };
    let plain = Display::default();
    let srgb = Display { curve: Curve::Srgb, exposure_first: true, invert: false };
    let base = |name, mode| Case {
        name,
        a: rgb((w, h), Some(cube(17)), plain),
        b: rgb((w, h), None, plain),
        mode,
        place: None,
        wipe: ([40.0, 0.0], 0.0, 0.0),
        blend: 0.5,
        diff: (4.0, 0.0, 0),
        channel: Channel::Rgb,
        gain: 1.0,
    };
    let cases = vec![
        base("A only (A with LUT)", CompareMode::A),
        base("B only (B no LUT)", CompareMode::B),
        Case { b: rgb((w, h), Some(cube(9)), srgb), ..base("B only, B own LUT", CompareMode::B) },
        Case { b: rgb((w, h), None, srgb), ..base("B only, B sRGB curve", CompareMode::B) },
        base("wipe vertical", CompareMode::Wipe),
        Case { wipe: ([40.0, 0.0], 0.0, 1.0), ..base("wipe with line", CompareMode::Wipe) },
        Case { wipe: ([0.0, 17.0], std::f32::consts::FRAC_PI_2, 0.0), ..base("wipe horizontal", CompareMode::Wipe) },
        Case { wipe: ([48.0, 20.0], 0.6, 1.5), ..base("wipe angled", CompareMode::Wipe) },
        Case { blend: 0.3, ..base("blend 30%", CompareMode::Blend) },
        Case { b: rgb((w, h), None, Display { invert: true, ..srgb }), ..base("wipe, B inverted", CompareMode::Wipe) },
        // B smaller and elsewhere: placed at integer offsets, 1:1 and 2x.
        Case { b: rgb((40, 20), None, plain), place: Some(BPlace { origin: [30.0, 9.0], size: [40.0, 20.0] }), ..base("B placed 1:1, B only", CompareMode::B) },
        Case { b: rgb((40, 20), None, plain), place: Some(BPlace { origin: [30.0, 9.0], size: [40.0, 20.0] }), ..base("B placed 1:1, wipe", CompareMode::Wipe) },
        Case { b: rgb((24, 10), None, plain), place: Some(BPlace { origin: [10.0, 4.0], size: [48.0, 20.0] }), blend: 0.7, ..base("B placed 2x, blend", CompareMode::Blend) },
        Case { b: Side { channels: ChannelLayout::Luma, ..rgb((w, h), None, plain) }, ..base("mono B, wipe", CompareMode::Wipe) },
        Case { channel: Channel::Green, gain: 2.0, ..base("green, exposure +1, wipe", CompareMode::Wipe) },
        Case { channel: Channel::Luma, gain: 0.5, ..base("luma, blend", CompareMode::Blend) },
        Case { b: Side { channels: ChannelLayout::Rgba, ..rgb((w, h), None, plain) }, channel: Channel::Alpha, ..base("alpha, B only", CompareMode::B) },
        // Difference: displayed (A through a LUT, B not) and raw, grey and colour, gain, threshold.
        Case { diff: (4.0, 0.0, 0), ..base("difference grey x4", CompareMode::Difference) },
        Case { diff: (2.0, 0.0, DIFF_COLOUR), ..base("difference colour x2", CompareMode::Difference) },
        Case { diff: (16.0, 0.0, DIFF_COLOUR | DIFF_RAW), ..base("difference raw colour x16", CompareMode::Difference) },
        Case { diff: (1.0, 0.3, DIFF_THRESHOLD), ..base("difference threshold 0.3", CompareMode::Difference) },
        Case { diff: (1.0, 0.5, DIFF_RAW | DIFF_THRESHOLD), ..base("difference raw threshold 0.5", CompareMode::Difference) },
        Case {
            b: rgb((40, 20), None, plain),
            place: Some(BPlace { origin: [30.0, 9.0], size: [40.0, 20.0] }),
            diff: (3.0, 0.0, DIFF_COLOUR),
            ..base("difference, B placed", CompareMode::Difference)
        },
        Case { channel: Channel::Red, diff: (8.0, 0.0, DIFF_RAW), ..base("difference raw, red view", CompareMode::Difference) },
        Case {
            a: Side { channels: ChannelLayout::Rgba, ..rgb((w, h), None, plain) },
            b: Side { channels: ChannelLayout::Rgba, ..rgb((w, h), None, plain) },
            channel: Channel::Alpha,
            diff: (2.0, 0.0, DIFF_RAW),
            ..base("difference raw, alpha view", CompareMode::Difference)
        },
        Case { b: Side { channels: ChannelLayout::Luma, ..rgb((w, h), None, plain) }, diff: (2.0, 0.0, DIFF_COLOUR | DIFF_RAW), ..base("difference raw, mono B", CompareMode::Difference) },
    ];

    let pipeline = compare_pipeline(&device, wgpu::TextureFormat::Rgba32Float);
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default()); // nearest
    let mut ua = GpuUnpacker::new(&device);
    let mut ub = ua.sibling(&device);
    let half = ua.format() == wgpu::TextureFormat::Rgba16Float;
    let uniform = |size: usize| {
        let usage = wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST;
        device.create_buffer(&wgpu::BufferDescriptor { label: None, size: size as u64, usage, mapped_at_creation: false })
    };
    let (view_a, view_b) = (uniform(size_of::<ViewUniform>()), uniform(size_of::<ViewUniform>()));
    let (params_a, params_b) = (uniform(size_of::<LutParams>()), uniform(size_of::<LutParams>()));
    let cmp_buf = uniform(size_of::<CompareUniform>());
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
    for (k, case) in cases.iter().enumerate() {
        let img_a = image(case.a.channels, case.a.size.0, case.a.size.1, 1);
        let img_b = image(case.b.channels, case.b.size.0, case.b.size.1, 1000 + k as u32);
        let mut enc = device.create_command_encoder(&Default::default());
        assert!(ua.unpack(&device, &queue, &mut enc, &img_a));
        assert!(ub.unpack(&device, &queue, &mut enc, &img_b));
        queue.submit([enc.finish()]);
        let in_a = readback(&device, &queue, ua.texture().unwrap(), half);
        let in_b = readback(&device, &queue, ub.texture().unwrap(), half);

        let lut_data = |l: &Option<Lut>| l.as_ref().map_or_else(GpuLutData::off, GpuLutData::new);
        let (da, db) = (lut_data(&case.a.lut), lut_data(&case.b.lut));
        let (lut_a, lut_b) = (lut_buffer(&device, &da), lut_buffer(&device, &db));
        queue.write_buffer(&params_a, 0, bytemuck::bytes_of(&da.params));
        queue.write_buffer(&params_b, 0, bytemuck::bytes_of(&db.params));
        let view = |side: &Side| ViewUniform {
            origin: [-1.0, 1.0],
            size: [2.0, 2.0],
            channel: case.channel.id(),
            gain: case.gain,
            mono: side.channels.is_mono() as u32,
            curve: side.display.curve.id(),
            exposure_first: side.display.exposure_first as u32,
            invert: side.display.invert as u32,
            _pad: [0; 2],
        };
        queue.write_buffer(&view_a, 0, bytemuck::bytes_of(&view(&case.a)));
        queue.write_buffer(&view_b, 0, bytemuck::bytes_of(&view(&case.b)));
        let place = case.place.unwrap_or(BPlace { origin: [0.0, 0.0], size: [w as f32, h as f32] });
        let cmp = CompareUniform {
            a_size: [w as f32, h as f32],
            b_origin: place.origin,
            b_size: place.size,
            wipe_point: case.wipe.0,
            wipe_normal: wipe_normal(case.wipe.1),
            mode: case.mode.id(),
            blend: case.blend,
            line_half: case.wipe.2,
            diff_gain: case.diff.0,
            threshold: case.diff.1,
            diff_flags: case.diff.2,
        };
        queue.write_buffer(&cmp_buf, 0, bytemuck::bytes_of(&cmp));

        let group0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(ua.view().unwrap()) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: view_a.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: params_a.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: lut_a.as_entire_binding() },
            ],
        });
        let group1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(1),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(ub.view().unwrap()) },
                wgpu::BindGroupEntry { binding: 1, resource: view_b.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: params_b.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: lut_b.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: cmp_buf.as_entire_binding() },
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
            pass.set_bind_group(0, &group0, &[]);
            pass.set_bind_group(1, &group1, &[]);
            pass.draw(0..6, 0..1);
        }
        queue.submit([enc.finish()]);
        let gpu = readback(&device, &queue, &target, false);

        let (bw, bh) = case.b.size;
        let shown = |side: &Side, c: [f32; 4]| Px::new(c, side.channels.is_mono(), side.lut.as_ref(), case.gain, side.display, case.channel);
        let mut case_worst = 0.0f32;
        let mut b_pixels = 0;
        for y in 0..h {
            for x in 0..w {
                let p = [x as f32 + 0.5, y as f32 + 0.5];
                let a = shown(&case.a, in_a[(y * w + x) as usize]);
                // Nearest sampling: the texel the coordinate falls in.
                let b_at = |uv: [f32; 2]| {
                    let (bx, by) = (((uv[0] * bw as f32) as u32).min(bw - 1), ((uv[1] * bh as f32) as u32).min(bh - 1));
                    shown(&case.b, in_b[(by * bw + bx) as usize])
                };
                let want = compare_rgb(p, a, b_at, &cmp, case.channel);
                if want != a.shown {
                    b_pixels += 1;
                }
                let g = gpu[(y * w + x) as usize];
                for c in 0..3 {
                    let d = (want[c] - g[c]).abs();
                    case_worst = case_worst.max(d);
                    assert!(d <= 2e-5, "{}: pixel ({x}, {y}) ch{c}: cpu {} gpu {}", case.name, want[c], g[c]);
                }
            }
        }
        if case.mode != CompareMode::A {
            assert!(b_pixels > 0, "{}: B shows nowhere", case.name);
        }
        eprintln!("{:<28} worst difference {case_worst:.2e}, {b_pixels} pixels differ from A", case.name);
        worst = worst.max(case_worst);
    }
    eprintln!("worst difference over all cases: {worst:.2e}");
}
