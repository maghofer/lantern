//! GPU cost of the display shader with and without a LUT, from a half-float and a float image.
//!
//! `cargo run --release -p lantern-render --example lut_shader_bench -- [lut file] [--size WxH] [--target WxH] [--compare]`
//!
//! Without a LUT file a synthetic 65³ LUT is used. Draws into a target the size of a 4K screen.

use std::path::PathBuf;
use std::time::Instant;

use lantern_lut::{Lut, Lut3d};
use lantern_render::egui_wgpu::wgpu;
use lantern_render::{Channel, CompareMode, CompareUniform, GpuLutData, LutParams, ViewUniform, compare_pipeline, display_pipeline, lut_buffer};

fn arg_size(args: &[String], flag: &str, default: (u32, u32)) -> (u32, u32) {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.split_once('x'))
        .map(|(w, h)| (w.parse().unwrap(), h.parse().unwrap()))
        .unwrap_or(default)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (iw, ih) = arg_size(&args, "--size", (3728, 2480));
    let (tw, th) = arg_size(&args, "--target", (3840, 2160));
    let compare = args.iter().any(|a| a == "--compare");
    let lut = match args.first().filter(|a| !a.starts_with("--")) {
        Some(p) => Lut::load(&PathBuf::from(p)).unwrap_or_else(|e| panic!("{e}")),
        None => {
            let n = 65;
            let data = (0..n * n * n)
                .map(|i| {
                    let (r, g, b) = ((i % n) as f32, ((i / n) % n) as f32, (i / (n * n)) as f32);
                    [(r / 64.0).powf(0.45), (g / 64.0).sqrt(), (b / 64.0) * 0.9]
                })
                .collect();
            Lut { title: "synthetic".into(), shaper: None, cube: Some(Lut3d { size: n, data, domain_min: [0.0; 3], domain_max: [1.0; 3] }) }
        }
    };

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("adapter");
    let f32_filter = adapter.features().contains(wgpu::Features::FLOAT32_FILTERABLE);
    let features = if f32_filter { wgpu::Features::FLOAT32_FILTERABLE } else { wgpu::Features::empty() };
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features: features, ..Default::default() })).expect("device");
    println!("{} ({:?}), float32 filterable: {f32_filter}", adapter.get_info().name, adapter.get_info().backend);
    println!("image {iw}x{ih} -> target {tw}x{th}, LUT '{}'", lut.title);

    let pipeline = display_pipeline(&device, wgpu::TextureFormat::Bgra8Unorm);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: tw, height: th, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let target_view = target.create_view(&Default::default());
    let uniform = |size: usize| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    };
    let view_buf = uniform(std::mem::size_of::<ViewUniform>());
    let params_buf = uniform(std::mem::size_of::<LutParams>());
    let lut_data = GpuLutData::new(&lut);
    let lut_buf = lut_buffer(&device, &lut_data);
    // Fit the image into the target, as the viewer does.
    let s = (tw as f32 / iw as f32).min(th as f32 / ih as f32);
    let size = [2.0 * iw as f32 * s / tw as f32, 2.0 * ih as f32 * s / th as f32];
    let view = ViewUniform { origin: [-size[0] / 2.0, size[1] / 2.0], size, channel: Channel::Rgb.id(), gain: 1.0, mono: 0, curve: 0, exposure_first: 0, invert: 0, _pad: [0; 2] };
    queue.write_buffer(&view_buf, 0, bytemuck::bytes_of(&view));

    // Noise so LUT lookups are spread over the whole table, as on real grain.
    let mut seed = 0x1234_5678u32;
    let noise: Vec<f32> = (0..iw * ih * 4)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / (1 << 24) as f32
        })
        .collect();

    let mut formats = vec![("rgba16float", wgpu::TextureFormat::Rgba16Float)];
    if f32_filter {
        formats.push(("rgba32float", wgpu::TextureFormat::Rgba32Float));
    }
    for (name, format) in formats {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: iw, height: ih, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let bytes: Vec<u8> = if format == wgpu::TextureFormat::Rgba16Float {
            noise.iter().flat_map(|&v| f32_to_f16(v).to_le_bytes()).collect()
        } else {
            bytemuck::cast_slice(&noise).to_vec()
        };
        let px = bytes.len() as u32 / (iw * ih);
        queue.write_texture(
            tex.as_image_copy(),
            &bytes,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(iw * px), rows_per_image: Some(ih) },
            wgpu::Extent3d { width: iw, height: ih, depth_or_array_layers: 1 },
        );
        let tex_view = tex.create_view(&Default::default());
        for (filter_name, filter) in [("linear", wgpu::FilterMode::Linear), ("nearest", wgpu::FilterMode::Nearest)] {
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor { mag_filter: filter, min_filter: filter, ..Default::default() });
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&tex_view) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
                    wgpu::BindGroupEntry { binding: 2, resource: view_buf.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: params_buf.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 4, resource: lut_buf.as_entire_binding() },
                ],
            });
            for lut_on in [false, true] {
                let params = LutParams { enabled: lut_on as u32, ..lut_data.params };
                queue.write_buffer(&params_buf, 0, bytemuck::bytes_of(&params));
                let run = |n: u32| {
                    let t = Instant::now();
                    let mut enc = device.create_command_encoder(&Default::default());
                    for _ in 0..n {
                        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: None,
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &target_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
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
                    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
                    t.elapsed().as_secs_f64() * 1000.0
                };
                run(20); // warm up
                let n = 500;
                let ms = run(n) / n as f64;
                println!("{name:<12} {filter_name:<8} LUT {:<4} {ms:.3} ms per draw", if lut_on { "on" } else { "off" });
            }
            if compare && filter == wgpu::FilterMode::Linear {
                compare_bench(&device, &queue, &target_view, (&tex_view, &sampler), (&view_buf, &lut_data), (iw, ih), name);
            }
        }
    }
}

/// `--compare`: the compare shader (A and B, both through the LUT) in each mode, B the same size.
fn compare_bench(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &wgpu::TextureView,
    (tex, sampler): (&wgpu::TextureView, &wgpu::Sampler),
    (view_buf, lut_data): (&wgpu::Buffer, &GpuLutData),
    (iw, ih): (u32, u32),
    name: &str,
) {
    let t = Instant::now();
    let pipeline = compare_pipeline(device, wgpu::TextureFormat::Bgra8Unorm);
    println!("compare pipeline built in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    let uniform = |size: usize| {
        device.create_buffer(&wgpu::BufferDescriptor { label: None, size: size as u64, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false })
    };
    let (params_a, params_b, cmp_buf) = (uniform(size_of::<LutParams>()), uniform(size_of::<LutParams>()), uniform(size_of::<CompareUniform>()));
    queue.write_buffer(&params_a, 0, bytemuck::bytes_of(&lut_data.params));
    queue.write_buffer(&params_b, 0, bytemuck::bytes_of(&lut_data.params));
    let (lut_a, lut_b) = (lut_buffer(device, lut_data), lut_buffer(device, lut_data));
    let group0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(tex) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(sampler) },
            wgpu::BindGroupEntry { binding: 2, resource: view_buf.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 3, resource: params_a.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 4, resource: lut_a.as_entire_binding() },
        ],
    });
    let group1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(1),
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(tex) },
            wgpu::BindGroupEntry { binding: 1, resource: view_buf.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 2, resource: params_b.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 3, resource: lut_b.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 4, resource: cmp_buf.as_entire_binding() },
        ],
    });
    for mode in [CompareMode::A, CompareMode::B, CompareMode::Wipe, CompareMode::Blend, CompareMode::Difference] {
        let u = CompareUniform {
            a_size: [iw as f32, ih as f32],
            b_size: [iw as f32, ih as f32],
            wipe_point: [iw as f32 / 2.0, 0.0],
            wipe_normal: [1.0, 0.0],
            mode: mode.id(),
            blend: 0.5,
            line_half: 1.0,
            diff_gain: 4.0,
            diff_flags: lantern_render::compare::DIFF_COLOUR,
            ..Default::default()
        };
        queue.write_buffer(&cmp_buf, 0, bytemuck::bytes_of(&u));
        let run = |n: u32| {
            let t = Instant::now();
            let mut enc = device.create_command_encoder(&Default::default());
            for _ in 0..n {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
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
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            t.elapsed().as_secs_f64() * 1000.0
        };
        run(20);
        let n = 500;
        println!("{name:<12} compare {:<6} both LUTs on {:.3} ms per draw", mode.label(), run(n) / n as f64);
    }
}

fn f32_to_f16(v: f32) -> u16 {
    // Inputs are in 0..1: normal numbers or zero, no rounding subtleties needed for a benchmark.
    if v == 0.0 {
        return 0;
    }
    let b = v.to_bits();
    let exp = ((b >> 23) & 0xff) as i32 - 127 + 15;
    if exp <= 0 {
        return 0;
    }
    ((exp as u16) << 10) | ((b >> 13) & 0x3ff) as u16
}
