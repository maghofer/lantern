//! The histogram compute pass must agree with its CPU twin (`scopes::histogram_cpu`): exactly for
//! R, G, B and the clip counts, and (luma, a weighted sum the GPU may fuse differently) to within a
//! few pixels per bin. With an exact (`rgba32float`) frame texture the GPU's input is
//! `PixelLayout::rgba` itself, so integer sources match the file's codes exactly. Skipped (passes)
//! if the machine has no usable GPU adapter.

use lantern_core::{ChannelLayout, Packing, PixelLayout};
use lantern_io::dpx;
use lantern_render::GpuUnpacker;
use lantern_render::egui_wgpu::wgpu;
use lantern_render::scopes::{HIST_WORDS, Hist, HistParams, Histogram, VecParams, Vectorscope, WAVE_B, WAVE_G, WAVE_LUMA, WAVE_R, WaveParams, Waveform, chroma, histogram_cpu, max_code_for, vec_cell, vectorscope_cpu, waveform_cpu};

fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
    let required_features = lantern_render::wanted_features(&adapter);
    let required_limits = lantern_render::wanted_limits(&adapter, wgpu::Limits::default());
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features, required_limits, ..Default::default() })).ok()
}

fn read_buffer(device: &wgpu::Device, queue: &wgpu::Queue, src: &wgpu::Buffer, words: usize) -> Vec<u32> {
    let buf = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: words as u64 * 4, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_buffer_to_buffer(src, 0, &buf, 0, words as u64 * 4);
    queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let data = buf.slice(..).get_mapped_range().unwrap();
    bytemuck::cast_slice(&data).to_vec()
}

/// A DPX image with codes spread over the whole range, plus exact black and white pixels.
fn image(channels: ChannelLayout, bits: u8, packing: Packing, w: u32, h: u32) -> lantern_core::RawImage {
    let layout = PixelLayout::interleaved(w, h, channels, bits, packing, true, PixelLayout::natural_stride(w, channels, bits, packing));
    let opts = dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
    let max = (1u32 << bits) - 1;
    let file = dpx::write(&opts, |x, y, c| match (x, y) {
        (0, 0) => 0,
        (1, 0) => max,
        _ => ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ c.wrapping_mul(97_531)) >> 5) & max,
    });
    dpx::decode(file).unwrap()
}

/// A 32-bit float RGB image from -0.25 to 1.5 (out-of-range values at both ends, as in EXR).
fn float_image(w: u32, h: u32) -> lantern_core::RawImage {
    let layout = PixelLayout::interleaved_float(w, h, ChannelLayout::Rgb, lantern_core::SampleType::Float, false, w * 12);
    let mut px = Vec::with_capacity((w * h * 12) as usize);
    for y in 0..h {
        for x in 0..w {
            for c in 0..3u32 {
                let t = ((x * 7 + y * 13 + c * 29) % 1000) as f32 / 999.0;
                px.extend_from_slice(&(t * 1.75 - 0.25).to_le_bytes());
            }
        }
    }
    let info = lantern_core::ImageInfo {
        layout,
        timecode: None,
        frame_rate: None,
        pixel_aspect: 1.0,
        transfer: lantern_core::Transfer::Linear,
        metadata: Default::default(),
    };
    lantern_core::RawImage::decoded(info, px)
}

#[test]
fn histogram_matches_cpu_reference() {
    let Some((device, queue)) = device() else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let mut unpacker = GpuUnpacker::new(&device);
    let exact = unpacker.format() == wgpu::TextureFormat::Rgba32Float;
    let hist = Histogram::new(&device);
    let (w, h) = (301, 157);
    let cases = [
        ("8-bit RGB", image(ChannelLayout::Rgb, 8, Packing::FilledA, w, h)),
        ("10-bit RGB", image(ChannelLayout::Rgb, 10, Packing::FilledA, w, h)),
        ("12-bit RGB packed", image(ChannelLayout::Rgb, 12, Packing::Packed, w, h)),
        ("16-bit RGBA", image(ChannelLayout::Rgba, 16, Packing::FilledA, w, h)),
        ("12-bit mono packed", image(ChannelLayout::Luma, 12, Packing::Packed, w, h)),
        ("float RGB", float_image(w, h)),
    ];
    for (name, img) in &cases {
        let mut enc = device.create_command_encoder(&Default::default());
        assert!(unpacker.unpack(&device, &queue, &mut enc, img));
        queue.submit([enc.finish()]);
        let layout = &img.info.layout;
        for region in [[0, 0, w, h], [17, 9, 120, 61]] {
            let p = HistParams::new(region, max_code_for(layout));
            let mut enc = device.create_command_encoder(&Default::default());
            hist.run(&device, &queue, &mut enc, unpacker.view().unwrap(), &p);
            queue.submit([enc.finish()]);
            let gpu = Hist::from_words(&read_buffer(&device, &queue, hist.buffers().0, HIST_WORDS), p.bins);
            let cpu = histogram_cpu(|x, y| layout.rgba(img.data(), x, y), &p);
            if !exact {
                // rgba16float rounds codes above 11 bits: only the totals must agree.
                assert_eq!(gpu.total, cpu.total, "{name}");
                continue;
            }
            for ch in 0..3 {
                assert_eq!(gpu.bins[ch], cpu.bins[ch], "{name} {region:?}: channel {ch}");
            }
            assert_eq!((gpu.low, gpu.high, gpu.total), (cpu.low, cpu.high, cpu.total), "{name} {region:?}: clips");
            let luma_off: u32 = gpu.bins[3].iter().zip(&cpu.bins[3]).map(|(a, b)| a.abs_diff(*b)).sum();
            assert!(luma_off <= 8, "{name} {region:?}: luma off by {luma_off} pixels");
            assert_eq!(gpu.bins[3].iter().sum::<u32>(), cpu.total, "{name}: every pixel in a luma bin");
            assert!(cpu.low[0] >= 1 && cpu.high[0] >= 1 || region[0] > 0, "{name}: the black and white (or out-of-range) pixels are counted");
            eprintln!("{name:<20} {region:?}: {} bins, R/G/B exact, luma off by {luma_off} px", p.bins);
        }
    }
}

/// Colour bars over the top third, ramps (R across, G down, B diagonal) below: a waveform with
/// flat lines and slopes.
fn bars_and_ramps(w: u32, h: u32) -> lantern_core::RawImage {
    let layout = PixelLayout::interleaved(w, h, ChannelLayout::Rgb, 10, Packing::FilledA, true, PixelLayout::natural_stride(w, ChannelLayout::Rgb, 10, Packing::FilledA));
    let opts = dpx::WriteOptions { layout, timecode: None, frame_rate: None, keycode: None, creator: "test" };
    let bars = [[0.75, 0.75, 0.75], [0.75, 0.75, 0.0], [0.0, 0.75, 0.75], [0.0, 0.75, 0.0], [0.75, 0.0, 0.75], [0.75, 0.0, 0.0], [0.0, 0.0, 0.75]];
    let file = dpx::write(&opts, |x, y, c| {
        let v: f32 = if y < h / 3 {
            bars[(x * 7 / w) as usize][c as usize]
        } else {
            let (fx, fy) = (x as f32 / (w - 1) as f32, (y - h / 3) as f32 / (h - h / 3 - 1) as f32);
            [fx, fy, (fx + fy) / 2.0][c as usize]
        };
        (v * 1023.0).round() as u32
    });
    dpx::decode(file).unwrap()
}

#[test]
fn waveform_matches_cpu_reference() {
    let Some((device, queue)) = device() else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let mut unpacker = GpuUnpacker::new(&device);
    if unpacker.format() != wgpu::TextureFormat::Rgba32Float {
        eprintln!("no exact frame texture on this GPU; skipping");
        return;
    }
    let wave = Waveform::new(&device);
    let (w, h) = (701, 233);
    for (name, img) in [("bars and ramps", bars_and_ramps(w, h)), ("noise 12-bit", image(ChannelLayout::Rgb, 12, Packing::Packed, w, h))] {
        let mut enc = device.create_command_encoder(&Default::default());
        assert!(unpacker.unpack(&device, &queue, &mut enc, &img));
        queue.submit([enc.finish()]);
        let layout = &img.info.layout;
        // Whole frame (512 scope columns over 701 image columns); a narrow region (one column each);
        // luma only.
        // The last two low-pass filtered (4 px half-width; a window clipped at the region's edges).
        for (region, channels, lowpass) in [
            ([0, 0, w, h], WAVE_R | WAVE_G | WAVE_B | WAVE_LUMA, 0),
            ([33, 40, 200, 150], WAVE_R | WAVE_G | WAVE_B | WAVE_LUMA, 0),
            ([0, 0, w, h], WAVE_LUMA, 0),
            ([0, 0, w, h], WAVE_R | WAVE_G | WAVE_B, 4),
            ([33, 40, 200, 150], WAVE_R | WAVE_G | WAVE_B, 4),
        ] {
            let p = WaveParams { lowpass, ..WaveParams::new(region, channels) };
            let mut enc = device.create_command_encoder(&Default::default());
            wave.run(&device, &queue, &mut enc, unpacker.view().unwrap(), &p);
            queue.submit([enc.finish()]);
            let plane = (p.rows * p.cols) as usize;
            let words = read_buffer(&device, &queue, wave.buffer(), 4 * plane);
            let cpu = waveform_cpu(|x, y| layout.rgba(img.data(), x, y), &p);
            // Luma is a weighted sum the GPU may fuse differently: a pixel whose luma falls exactly on
            // a level boundary (colour bars do) may land one level lower. Those may move, no others.
            let mut on_boundary = 0;
            for y in p.y0..p.y0 + p.h {
                for x in p.x0..p.x0 + p.w {
                    let c = layout.rgba(img.data(), x, y);
                    let l = (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]) * p.rows as f32;
                    if (l - l.round()).abs() < 1e-3 {
                        on_boundary += 1;
                    }
                }
            }
            let mut luma_moved = 0;
            for (ch, want) in cpu.iter().enumerate() {
                let gpu = &words[ch * plane..(ch + 1) * plane];
                if want.is_empty() {
                    assert!(gpu.iter().all(|c| *c == 0), "{name}: channel {ch} not asked for");
                    continue;
                }
                assert_eq!(gpu.iter().sum::<u32>(), p.w * p.h, "{name}: every pixel counted once");
                if ch < 3 && lowpass == 0 {
                    assert!(gpu == &want[..], "{name} {region:?}: channel {ch} differs");
                } else if ch < 3 {
                    // A filtered mean is summed in f32 in another order on the GPU: one that falls on
                    // a level boundary may land one level off. Same count per column, a few moved.
                    for col in 0..p.cols as usize {
                        let sum = |v: &[u32]| (0..p.rows as usize).map(|r| v[r * p.cols as usize + col]).sum::<u32>();
                        assert_eq!(sum(gpu), sum(want), "{name}: channel {ch} column {col}");
                    }
                    let moved = gpu.iter().zip(want).map(|(a, b)| a.abs_diff(*b)).sum::<u32>() / 2;
                    assert!(moved * 1000 <= p.w * p.h, "{name} {region:?}: low-pass channel {ch} moved {moved} pixels");
                    eprintln!("{name:<16} {region:?} low-pass {lowpass}: channel {ch} {moved} pixels one level off");
                } else {
                    // Same count per scope column; moved pixels within the boundary cases.
                    for col in 0..p.cols as usize {
                        let sum = |v: &[u32]| (0..p.rows as usize).map(|r| v[r * p.cols as usize + col]).sum::<u32>();
                        assert_eq!(sum(gpu), sum(want), "{name}: luma column {col}");
                    }
                    luma_moved = gpu.iter().zip(want).map(|(a, b)| a.abs_diff(*b)).sum::<u32>() / 2;
                    assert!(luma_moved <= on_boundary, "{name} {region:?}: luma moved {luma_moved} pixels, only {on_boundary} on a level boundary");
                }
            }
            eprintln!("{name:<16} {region:?} cols {} channels {channels:#b}: R G B exact, luma {luma_moved} of {on_boundary} boundary pixels one level off", p.cols);
        }
    }
}

#[test]
fn vectorscope_matches_cpu_reference() {
    let Some((device, queue)) = device() else {
        eprintln!("no GPU adapter; skipping");
        return;
    };
    let mut unpacker = GpuUnpacker::new(&device);
    if unpacker.format() != wgpu::TextureFormat::Rgba32Float {
        eprintln!("no exact frame texture on this GPU; skipping");
        return;
    }
    let vs = Vectorscope::new(&device);
    let (w, h) = (701, 233);
    let bt709 = (0.2126, 0.0722);
    for (name, img) in [("bars and ramps", bars_and_ramps(w, h)), ("noise 12-bit", image(ChannelLayout::Rgb, 12, Packing::Packed, w, h))] {
        let mut enc = device.create_command_encoder(&Default::default());
        assert!(unpacker.unpack(&device, &queue, &mut enc, &img));
        queue.submit([enc.finish()]);
        let layout = &img.info.layout;
        for (region, zoom, matrix) in [([0, 0, w, h], 1.0, bt709), ([33, 40, 200, 150], 4.0, bt709), ([0, 0, w, h], 1.0, (0.299, 0.114))] {
            let p = VecParams::new(region, zoom, matrix);
            let mut enc = device.create_command_encoder(&Default::default());
            vs.run(&device, &queue, &mut enc, unpacker.view().unwrap(), &p);
            queue.submit([enc.finish()]);
            let gpu = read_buffer(&device, &queue, vs.buffer(), (p.size * p.size) as usize);
            let cpu = vectorscope_cpu(|x, y| layout.rgba(img.data(), x, y), &p);
            // As for luma: Cb and Cr are weighted sums the GPU may fuse differently, so a pixel
            // exactly on a cell boundary (the bars' exact colours can be) may land next door.
            let mut on_boundary = 0;
            for y in p.y0..p.y0 + p.h {
                for x in p.x0..p.x0 + p.w {
                    let c = layout.rgba(img.data(), x, y);
                    let (cb, cr) = chroma([c[0], c[1], c[2]], p.kr, p.kb);
                    let (fx, fy) = ((cb * zoom / 1.1 + 0.5) * p.size as f32 + 0.5, (0.5 - cr * zoom / 1.1) * p.size as f32 + 0.5);
                    if (fx - fx.round()).abs() < 1e-3 || (fy - fy.round()).abs() < 1e-3 {
                        on_boundary += 1;
                    }
                }
            }
            let moved = gpu.iter().zip(&cpu).map(|(a, b)| a.abs_diff(*b)).sum::<u32>() / 2;
            assert_eq!(gpu.iter().sum::<u32>(), cpu.iter().sum::<u32>(), "{name} {region:?}: same number of pixels inside the grid");
            assert!(moved <= on_boundary, "{name} {region:?} zoom {zoom}: {moved} pixels in other cells, {on_boundary} on a boundary");
            eprintln!("{name:<16} {region:?} zoom {zoom} Kr {}: {} px in the grid, {moved} of {on_boundary} boundary pixels next door", p.kr, cpu.iter().sum::<u32>());
        }
        if name == "bars and ramps" {
            // Each 75 % bar's pixels land on (or next to) its target cell.
            let p = VecParams::new([0, 0, w, h / 3], 1.0, bt709);
            let mut enc = device.create_command_encoder(&Default::default());
            vs.run(&device, &queue, &mut enc, unpacker.view().unwrap(), &p);
            queue.submit([enc.finish()]);
            let gpu = read_buffer(&device, &queue, vs.buffer(), (p.size * p.size) as usize);
            for (bar, rgb) in [("yellow", [0.75, 0.75, 0.0]), ("cyan", [0.0, 0.75, 0.75]), ("green", [0.0, 0.75, 0.0]), ("magenta", [0.75, 0.0, 0.75]), ("red", [0.75, 0.0, 0.0]), ("blue", [0.0, 0.0, 0.75])] {
                let (cb, cr) = chroma(rgb, bt709.0, bt709.1);
                let (cx, cy) = vec_cell(cb, cr, &p).expect("inside");
                let around: u32 = (cy - 1..=cy + 1).flat_map(|y| (cx - 1..=cx + 1).map(move |x| (x, y))).map(|(x, y)| gpu[(y * p.size + x) as usize]).sum();
                let bar_px = (w / 7 - 1) * (h / 3);
                assert!(around >= bar_px, "{bar}: {around} pixels at its target, the bar has at least {bar_px}");
            }
            eprintln!("bars: each 75% bar on its target");
        }
    }
}
