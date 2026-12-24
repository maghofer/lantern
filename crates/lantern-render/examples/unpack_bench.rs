//! GPU cost of unpacking one frame (upload excluded), and how long each pipeline takes to build.
//!
//! `cargo run --release -p lantern-render --example unpack_bench -- [frame.dpx] [--shader other_unpack.wgsl] [--entry main]`
//!
//! Without a frame, synthetic 4K frames are used: 12-bit packed RGB (DPX), half RGBA (EXR) and
//! 10-bit 4:2:2 planar Y'CbCr (ProRes). `--shader` / `--entry` time another version of the shader
//! (e.g. an older one from git) against the same frames.

use std::time::Instant;

use lantern_core::{ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, PlanarColor, Range, RawImage, SampleType, Transfer, YuvMatrix};
use lantern_render::egui_wgpu::wgpu;

fn arg<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn synthetic(layout: PixelLayout) -> RawImage {
    let n = layout.data_len();
    let data = (0..n).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let info = ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Unknown, metadata: Metadata::default() };
    RawImage::decoded(info, data)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("adapter");
    let required_features = lantern_render::wanted_features(&adapter);
    let required_limits = lantern_render::wanted_limits(&adapter, wgpu::Limits::default());
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features, required_limits, ..Default::default() })).expect("device");
    let format = lantern_render::frame_format(&device);
    println!("{} ({:?}), frame format {format:?}", adapter.get_info().name, adapter.get_info().backend);

    let mut source = match arg(&args, "--shader") {
        Some(p) => std::fs::read_to_string(p).expect("shader file"),
        None => include_str!("../src/unpack.wgsl").to_string(),
    };
    if format == wgpu::TextureFormat::Rgba32Float {
        source = source.replace("texture_storage_2d<rgba16float, write>", "texture_storage_2d<rgba32float, write>");
    }
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: None, source: wgpu::ShaderSource::Wgsl(source.into()) });

    let frames: Vec<(String, RawImage)> = match args.first().filter(|a| !a.starts_with("--")) {
        Some(p) => vec![(p.clone(), lantern_io::read_image(std::path::Path::new(p)).expect("read frame"))],
        None => {
            let (w, h) = (4096, 3112);
            let dpx = PixelLayout::interleaved(w, h, ChannelLayout::Rgb, 12, Packing::Packed, true, PixelLayout::natural_stride(w, ChannelLayout::Rgb, 12, Packing::Packed));
            let half = PixelLayout::interleaved_float(w, h, ChannelLayout::Rgba, SampleType::Half, false, w * 8);
            let yuv = PixelLayout::planar_tight(3840, 2160, ChannelLayout::Rgb, 10, PlanarColor::Yuv(YuvMatrix::Bt709), Range::Limited, (1, 0));
            vec![
                ("4096x3112 12-bit packed RGB".into(), synthetic(dpx)),
                ("4096x3112 half RGBA".into(), synthetic(half)),
                ("3840x2160 10-bit 4:2:2".into(), synthetic(yuv)),
            ]
        }
    };

    for (name, img) in frames {
        let l = img.info.layout;
        let entry = arg(&args, "--entry").unwrap_or(lantern_render::bench::entry_point(&l));
        let t = Instant::now();
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        });
        let build = t.elapsed();

        let len = l.data_len().next_multiple_of(4) as u64;
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
        let src = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: len, usage, mapped_at_creation: false });
        queue.write_buffer(&src, 0, &img.data()[..len as usize]);
        let params = lantern_render::bench::params(&l);
        let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: params.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&ubuf, 0, &params);
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: l.width, height: l.height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: src.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: ubuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&view) },
            ],
        });
        let run = |n: u32| {
            let mut enc = device.create_command_encoder(&Default::default());
            for _ in 0..n {
                let mut pass = enc.begin_compute_pass(&Default::default());
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups(l.width.div_ceil(16), l.height.div_ceil(16), 1);
            }
            let t = Instant::now();
            queue.submit([enc.finish()]);
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            t.elapsed()
        };
        run(5); // warm up (and the upload)
        let n = 200;
        let per = run(n).as_secs_f64() * 1000.0 / n as f64;
        println!("{name}: {entry} built in {:.1} ms, unpack {per:.3} ms per frame", build.as_secs_f64() * 1000.0);
    }
}
