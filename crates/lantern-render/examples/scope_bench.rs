//! GPU cost of the scopes on a frame texture (no upload, no drawing).
//!
//! `cargo run --release -p lantern-render --example scope_bench -- [--size WxH] [--max-code N]`
//!
//! Default 4096 x 3112 (a 4K full-aperture scan) with 12-bit binning; also runs the float binning.

use std::time::Instant;

use lantern_render::egui_wgpu::wgpu;
use lantern_render::scopes::{HistParams, Histogram, VecParams, Vectorscope, WAVE_B, WAVE_G, WAVE_LUMA, WAVE_R, WaveParams, Waveform};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
    let (w, h) = arg("--size").and_then(|s| s.split_once('x').map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))).unwrap_or((4096u32, 3112u32));
    let max_code: u32 = arg("--max-code").map_or(4095, |s| s.parse().unwrap());

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, ..Default::default() })).expect("adapter");
    let required_features = lantern_render::wanted_features(&adapter);
    let required_limits = lantern_render::wanted_limits(&adapter, wgpu::Limits::default());
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features, required_limits, ..Default::default() })).expect("device");
    let format = lantern_render::frame_format(&device);
    println!("{} ({:?}), frame texture {format:?}, {w} x {h}", adapter.get_info().name, adapter.get_info().backend);

    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // Grain-like noise over the whole range, so the bins are spread as on real scans.
    let mut seed = 0x1234_5678u32;
    let noise: Vec<f32> = (0..w * h * 4)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / (1 << 24) as f32
        })
        .collect();
    queue.write_texture(tex.as_image_copy(), bytemuck::cast_slice(&noise), wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 16), rows_per_image: Some(h) }, wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 });
    let view = tex.create_view(&Default::default());
    let t = Instant::now();
    let hist = Histogram::new(&device);
    println!("histogram pipelines built in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);

    for (name, p) in [
        (format!("{max_code}-code binning, whole frame"), HistParams::new([0, 0, w, h], max_code)),
        ("float binning, whole frame".to_string(), HistParams::new([0, 0, w, h], 0)),
        (format!("{max_code}-code binning, 80% marquee"), HistParams::new([w / 10, h / 10, w * 8 / 10, h * 8 / 10], max_code)),
    ] {
        let run = |n: u32| {
            let t = Instant::now();
            let mut enc = device.create_command_encoder(&Default::default());
            for _ in 0..n {
                hist.run(&device, &queue, &mut enc, &view, &p);
            }
            queue.submit([enc.finish()]);
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        };
        run(10);
        println!("histogram, {name:<34} {:.3} ms", run(200));
    }

    let t = Instant::now();
    let wave = Waveform::new(&device);
    println!("waveform pipeline built in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    for (name, p) in [
        ("R G B + luma, whole frame", WaveParams::new([0, 0, w, h], WAVE_R | WAVE_G | WAVE_B | WAVE_LUMA)),
        ("R G B, whole frame", WaveParams::new([0, 0, w, h], WAVE_R | WAVE_G | WAVE_B)),
        ("R G B, whole frame, low pass", WaveParams::new([0, 0, w, h], WAVE_R | WAVE_G | WAVE_B).with_lowpass(true, w)),
        ("luma, whole frame", WaveParams::new([0, 0, w, h], WAVE_LUMA)),
        ("R G B, 80% marquee", WaveParams::new([w / 10, h / 10, w * 8 / 10, h * 8 / 10], WAVE_R | WAVE_G | WAVE_B)),
    ] {
        let run = |n: u32| {
            let t = Instant::now();
            let mut enc = device.create_command_encoder(&Default::default());
            for _ in 0..n {
                wave.run(&device, &queue, &mut enc, &view, &p);
            }
            queue.submit([enc.finish()]);
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        };
        run(10);
        println!("waveform,  {name:<34} {:.3} ms", run(200));
    }
    // The vectorscope uses global atomics: its worst case is a nearly grey frame (every pixel in a
    // few cells), so it is also run on one.
    let grey: Vec<f32> = noise.chunks(4).flat_map(|c| { let v = 0.45 + c[0] * 0.02; [v, v + (c[1] - 0.5) * 0.004, v, 1.0] }).collect();
    let grey_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(grey_tex.as_image_copy(), bytemuck::cast_slice(&grey), wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 16), rows_per_image: Some(h) }, wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 });
    let grey_view = grey_tex.create_view(&Default::default());
    let t = Instant::now();
    let vs = Vectorscope::new(&device);
    println!("vectorscope pipeline built in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    let bt709 = (0.2126, 0.0722);
    for (name, src, p) in [
        ("colourful noise, whole frame", &view, VecParams::new([0, 0, w, h], 1.0, bt709)),
        ("nearly grey, whole frame", &grey_view, VecParams::new([0, 0, w, h], 1.0, bt709)),
        ("nearly grey, zoom 8", &grey_view, VecParams::new([0, 0, w, h], 8.0, bt709)),
        ("nearly grey, 80% marquee", &grey_view, VecParams::new([w / 10, h / 10, w * 8 / 10, h * 8 / 10], 1.0, bt709)),
    ] {
        let run = |n: u32| {
            let t = Instant::now();
            let mut enc = device.create_command_encoder(&Default::default());
            for _ in 0..n {
                vs.run(&device, &queue, &mut enc, src, &p);
            }
            queue.submit([enc.finish()]);
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        };
        run(10);
        println!("vectorscope, {name:<32} {:.3} ms", run(200));
    }
}
