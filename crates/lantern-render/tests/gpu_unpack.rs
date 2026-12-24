//! The GPU unpack shader must agree with the CPU reference (`PixelLayout::rgba`) for every
//! supported layout: all DPX variants, half/float, and planar Y'CbCr / GBR / grey as decoders
//! deliver them. Skipped (passes) if the machine has no usable GPU adapter.

use lantern_core::{Cfa, ColorMatrix, 
    ChannelLayout, ImageInfo, Metadata, Packing, PixelLayout, Planar, PlanarColor, Planes, Range, RawImage, SampleType, Timecode, Transfer,
    YuvMatrix, f16_to_f32, f32_to_f16,
};
use lantern_io::dpx;
use lantern_render::GpuUnpacker;
use lantern_render::egui_wgpu::wgpu;

/// One device per frame format the adapter supports: rgba16float always, rgba32float when the
/// viewer's wanted features are available. Both with the app's raised limits.
fn devices() -> Vec<(wgpu::Device, wgpu::Queue, u64)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
        return Vec::new();
    };
    let adapter_max = adapter.limits().max_storage_buffer_binding_size.min(adapter.limits().max_buffer_size);
    let mut sets = vec![wgpu::Features::empty()];
    if !lantern_render::wanted_features(&adapter).is_empty() {
        sets.push(lantern_render::wanted_features(&adapter));
    }
    sets.into_iter()
        .filter_map(|f| {
            let required_limits = lantern_render::wanted_limits(&adapter, wgpu::Limits::default());
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features: f, required_limits, ..Default::default() })).ok()
        })
        .map(|(d, q)| (d, q, adapter_max))
        .collect()
}

fn readback(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture, w: u32, h: u32) -> Vec<[f32; 4]> {
    let half = tex.format() == wgpu::TextureFormat::Rgba16Float;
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

/// Deterministic pseudo-random number for test data.
fn hash(x: u32, y: u32, c: u32) -> u32 {
    let mut v = x.wrapping_mul(0x9e37_79b1) ^ y.wrapping_mul(0x85eb_ca77) ^ c.wrapping_mul(0xc2b2_ae3d);
    v ^= v >> 15;
    v = v.wrapping_mul(0x2c1b_3c6d);
    v ^ (v >> 12)
}

fn info(layout: PixelLayout) -> ImageInfo {
    ImageInfo { layout, timecode: None, frame_rate: None, pixel_aspect: 1.0, transfer: Transfer::Unknown, metadata: Metadata::default() }
}

/// Unpack `img` on the GPU and compare every pixel with the CPU reference. `tol(cpu)` is the
/// allowed difference for the f32 frame format; half frames allow one f16 rounding on top.
fn check(device: &wgpu::Device, queue: &wgpu::Queue, unpacker: &mut GpuUnpacker, img: &RawImage, what: &str, tol: impl Fn(f32) -> f32) {
    let l = img.info.layout;
    assert!(l.is_supported(), "{what}: layout not supported");
    let mut enc = device.create_command_encoder(&Default::default());
    assert!(unpacker.unpack(device, queue, &mut enc, img), "{what}: unpack refused");
    queue.submit([enc.finish()]);
    let half = unpacker.format() == wgpu::TextureFormat::Rgba16Float;
    let gpu = readback(device, queue, unpacker.texture().unwrap(), l.width, l.height);
    for y in 0..l.height {
        for x in 0..l.width {
            let cpu = l.rgba(img.data(), x, y);
            let g = gpu[(y * l.width + x) as usize];
            for i in 0..4 {
                // f16 has 11 bits of mantissa: ~1e-3 relative (and subnormal steps near 0).
                let t = if half { 1e-3 * cpu[i].abs().max(1e-3) + 1e-4 } else { tol(cpu[i]) };
                assert!((cpu[i] - g[i]).abs() <= t, "{what} ({x},{y}) ch{i}: cpu {} gpu {}", cpu[i], g[i]);
            }
        }
    }
}

/// The deinterlace pass must agree with `Deinterlace::taps` on every line, edges and an odd
/// height included, and leave the frame as unpacked when off (also after being on).
#[test]
fn deinterlace_matches_cpu_reference() {
    use lantern_render::Deinterlace;
    for (device, queue, _) in devices() {
        let mut unpacker = GpuUnpacker::new(&device);
        for (w, h) in [(37, 9), (16, 8), (5, 1)] {
            let layout = PixelLayout::interleaved(w, h, ChannelLayout::Rgb, 16, Packing::Packed, false, w * 6);
            let data: Vec<u8> = (0..h).flat_map(|y| (0..w * 3).flat_map(move |i| (hash(i, y, 7) as u16).to_le_bytes())).collect();
            let img = RawImage::decoded(info(layout), data);
            for d in [Deinterlace::Top, Deinterlace::Bottom, Deinterlace::Blend, Deinterlace::Off] {
                let mut enc = device.create_command_encoder(&Default::default());
                assert!(unpacker.unpack_with(&device, &queue, &mut enc, &img, d));
                queue.submit([enc.finish()]);
                let half = unpacker.format() == wgpu::TextureFormat::Rgba16Float;
                let gpu = readback(&device, &queue, unpacker.texture().unwrap(), w, h);
                for y in 0..h {
                    for x in 0..w {
                        let mut cpu = [0.0f32; 4];
                        for (ty, wt) in d.taps(y, h) {
                            let s = layout.rgba(img.data(), x, ty);
                            for (c, v) in cpu.iter_mut().zip(s) {
                                *c += wt * v;
                            }
                        }
                        let g = gpu[(y * w + x) as usize];
                        let t = if half { 2e-3 } else { 1e-6 };
                        for i in 0..4 {
                            assert!((cpu[i] - g[i]).abs() <= t, "{d:?} {w}x{h} ({x},{y}) ch{i}: cpu {} gpu {}", cpu[i], g[i]);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn gpu_matches_cpu_reference() {
    let devices = devices();
    if devices.is_empty() {
        eprintln!("no GPU adapter; skipping");
    }
    for (device, queue, adapter_max) in devices {
        eprintln!("frame format {:?}", lantern_render::frame_format(&device));
        // The app's limits are in effect: frames up to what the adapter allows (float 4K RGBA is
        // ~200 MB, more than wgpu's 128 MB default).
        assert_eq!(GpuUnpacker::max_frame_bytes(&device), adapter_max);
        let mut unpacker = GpuUnpacker::new(&device);
        dpx_variants(&device, &queue, &mut unpacker);
        float_variants(&device, &queue, &mut unpacker);
        integer_variants(&device, &queue, &mut unpacker);
        planar_variants(&device, &queue, &mut unpacker);
    }
}

fn dpx_variants(device: &wgpu::Device, queue: &wgpu::Queue, unpacker: &mut GpuUnpacker) {
    use ChannelLayout::*;
    use Packing::*;
    let cases = [
        (Rgb, 10, FilledA),
        (Rgb, 10, FilledB),
        (Rgba, 10, FilledA),
        (Luma, 10, FilledA),
        (Rgb, 12, FilledA),
        (Rgb, 12, FilledB),
        (Luma, 12, FilledA),
        (Rgba, 12, FilledA),
        (Rgb, 12, Packed),
        (Rgba, 12, Packed),
        (Luma, 12, Packed),
        (Rgb, 16, FilledA),
        (Abgr, 16, FilledA),
        (Rgba, 8, Packed),
        (Luma, 8, Packed),
    ];
    for (ch, bits, packing) in cases {
        for be in [true, false] {
            let (w, h) = (37, 5);
            let layout = PixelLayout::interleaved(w, h, ch, bits, packing, be, PixelLayout::natural_stride(w, ch, bits, packing));
            let opts = dpx::WriteOptions { layout, timecode: Some(Timecode::new(1, 0, 0, 0)), frame_rate: Some(24.0), keycode: None, creator: "test" };
            let file = dpx::write(&opts, |x, y, c| x * 977 + y * 131 + c * 4099);
            let img = dpx::decode(file).unwrap();
            // f32 is exact for every bit depth.
            check(device, queue, unpacker, &img, &format!("DPX {ch:?} {bits} {packing:?} be={be}"), |_| 1e-7);
        }
    }
}

/// Half and float samples, including negatives, values above 1 and (for half) subnormals.
fn float_variants(device: &wgpu::Device, queue: &wgpu::Queue, unpacker: &mut GpuUnpacker) {
    let (w, h) = (37, 5);
    let value = |x: u32, y: u32, c: u32| -> f32 {
        match hash(x, y, c) % 8 {
            0 => -0.25 - (x as f32) / 64.0,
            1 => 12.5 + y as f32,
            2 => 3.0e-6 * (c + 1) as f32, // a subnormal in half
            _ => (hash(x, y, c) % 10_000) as f32 / 4096.0,
        }
    };
    for ch in [ChannelLayout::Rgb, ChannelLayout::Rgba, ChannelLayout::Luma, ChannelLayout::LumaAlpha] {
        for sample in [SampleType::Half, SampleType::Float] {
            for be in [false, true] {
                let n = ch.count();
                let size = if sample == SampleType::Half { 2 } else { 4 };
                // A padded stride, as a decoder's line alignment would leave.
                let stride = (w * n * size).next_multiple_of(16) + 16;
                let mut data = vec![0u8; (stride * h) as usize];
                for y in 0..h {
                    for x in 0..w {
                        for c in 0..n {
                            let at = (y * stride + (x * n + c) * size) as usize;
                            let v = value(x, y, c);
                            let bytes = if sample == SampleType::Half {
                                let b = f32_to_f16(v);
                                if be { b.to_be_bytes().to_vec() } else { b.to_le_bytes().to_vec() }
                            } else if be {
                                v.to_be_bytes().to_vec()
                            } else {
                                v.to_le_bytes().to_vec()
                            };
                            data[at..at + size as usize].copy_from_slice(&bytes);
                        }
                    }
                }
                let layout = PixelLayout::interleaved_float(w, h, ch, sample, be, stride);
                let img = RawImage::decoded(info(layout), data);
                check(device, queue, unpacker, &img, &format!("{sample:?} {ch:?} be={be}"), |v| 1e-7 * v.abs().max(1e-30));
            }
        }
    }
}

/// Integer layouts DPX can't express: grey + alpha, and 8-bit lines that aren't word aligned.
fn integer_variants(device: &wgpu::Device, queue: &wgpu::Queue, unpacker: &mut GpuUnpacker) {
    let (w, h) = (37, 5);
    for (ch, bits) in [(ChannelLayout::LumaAlpha, 8), (ChannelLayout::LumaAlpha, 16), (ChannelLayout::Rgb, 8), (ChannelLayout::Rgb, 16)] {
        for be in [false, true] {
            let n = ch.count();
            let size = bits as u32 / 8;
            let stride = w * n * size; // 37 * 3 = 111 bytes for 8-bit RGB
            let mut data = vec![0u8; (stride * h) as usize];
            for y in 0..h {
                for x in 0..w {
                    for c in 0..n {
                        let at = (y * stride + (x * n + c) * size) as usize;
                        let v = hash(x, y, c);
                        if bits == 8 {
                            data[at] = v as u8;
                        } else {
                            let b = if be { (v as u16).to_be_bytes() } else { (v as u16).to_le_bytes() };
                            data[at..at + 2].copy_from_slice(&b);
                        }
                    }
                }
            }
            let layout = PixelLayout::interleaved(w, h, ch, bits, Packing::Packed, be, stride);
            let img = RawImage::decoded(info(layout), data);
            check(device, queue, unpacker, &img, &format!("{ch:?} {bits} be={be} stride {stride}"), |_| 1e-7);
        }
    }
}

/// Fill a planar layout's planes with codes in range (the high-bit alignment of P010 included).
fn planar_image(layout: PixelLayout) -> RawImage {
    let Planes::Planar(p) = layout.planes else { unreachable!() };
    let mut data = vec![0u8; layout.data_len()];
    let max = layout.max_code();
    let wide = layout.bit_depth > 8;
    let ch = layout.height.div_ceil(1 << p.chroma_shift.1);
    let cw = layout.width.div_ceil(1 << p.chroma_shift.0);
    let (rows, elems) = (
        [layout.height, ch, ch, layout.height],
        [layout.width, if p.chroma_interleaved { cw * 2 } else { cw }, cw, layout.width],
    );
    for plane in 0..4 {
        if p.strides[plane] == 0 {
            continue;
        }
        for row in 0..rows[plane] {
            for e in 0..elems[plane] {
                let v = hash(e, row, plane as u32) % (max + 1);
                let at = p.offsets[plane] as usize + row as usize * p.strides[plane] as usize;
                if wide {
                    let stored = if layout.packing == Packing::FilledA { v << (16 - layout.bit_depth) } else { v } as u16;
                    let b = if layout.big_endian { stored.to_be_bytes() } else { stored.to_le_bytes() };
                    data[at + e as usize * 2..at + e as usize * 2 + 2].copy_from_slice(&b);
                } else {
                    data[at + e as usize] = v as u8;
                }
            }
        }
    }
    RawImage::decoded(info(layout), data)
}

/// Like `PixelLayout::planar_tight`, but every line padded by `pad` bytes and planes spaced apart,
/// as FFmpeg's aligned line sizes leave them.
fn padded(mut l: PixelLayout, pad: u32) -> PixelLayout {
    let Planes::Planar(mut p) = l.planes else { unreachable!() };
    let ch = l.height.div_ceil(1 << p.chroma_shift.1);
    let heights = [l.height, ch, ch, l.height];
    let mut at = 64;
    for ((stride, offset), rows) in p.strides.iter_mut().zip(&mut p.offsets).zip(heights) {
        if *stride != 0 {
            *stride += pad;
            *offset = at;
            at += *stride * rows + 64;
        }
    }
    l.planes = Planes::Planar(Planar { ..p });
    l.line_stride = p.strides[0];
    l
}

fn planar_variants(device: &wgpu::Device, queue: &wgpu::Queue, unpacker: &mut GpuUnpacker) {
    use ChannelLayout::*;
    use YuvMatrix::*;
    let (w, h) = (37, 5); // odd sizes: chroma planes round up
    let yuv = |m| PlanarColor::Yuv(m);
    // (channels, bits, color, range, chroma shift, chroma interleaved, values in the high bits)
    let cases = [
        (Rgb, 8, yuv(Bt709), Range::Limited, (1, 1), false, false),   // yuv420p (H.264, HEVC)
        (Rgb, 10, yuv(Bt709), Range::Limited, (1, 0), false, false),  // yuv422p10le (ProRes, DNxHD)
        (Rgb, 8, yuv(Bt601), Range::Limited, (1, 0), false, false),   // yuv422p (IMX50, PAL ProRes)
        (Rgb, 12, yuv(Bt2020), Range::Full, (0, 0), false, false),    // yuv444p12le (DNxHR 444)
        (Rgba, 12, yuv(Bt709), Range::Limited, (0, 0), false, false), // yuva444p12le (ProRes 4444)
        (Rgb, 10, yuv(Bt2020), Range::Limited, (1, 1), false, false), // yuv420p10le (HEVC Main 10)
        (Rgb, 8, yuv(Bt601), Range::Full, (2, 0), false, false),      // yuv411p (DV NTSC)
        (Rgb, 8, yuv(Bt709), Range::Limited, (1, 1), true, false),    // nv12 (hardware decode)
        (Rgb, 10, yuv(Bt709), Range::Limited, (1, 1), true, true),    // p010le (hardware decode)
        (Rgb, 16, yuv(Bt709), Range::Full, (0, 0), false, false),     // yuv444p16le
        (Rgba, 12, PlanarColor::Gbr, Range::Full, (0, 0), false, false), // gbrap12le
        (Rgb, 10, PlanarColor::Gbr, Range::Limited, (0, 0), false, false), // gbrp10le, TV range
        (Luma, 10, PlanarColor::Gbr, Range::Full, (0, 0), false, false), // gray10le
        (Rgb, 12, PlanarColor::Xyz, Range::Full, (0, 0), false, false), // xyz12le (DCP), deinterleaved
    ];
    for (ch, bits, color, range, shift, inter, high) in cases {
        let mut l = match (inter, color) {
            (true, PlanarColor::Yuv(m)) => PixelLayout::semi_planar_tight(w, h, ch, bits, m, range, shift),
            _ => PixelLayout::planar_tight(w, h, ch, bits, color, range, shift),
        };
        if high {
            l.packing = Packing::FilledA;
        }
        for (pad, be) in [(0, false), (24, false), (24, true)] {
            if be && bits == 8 {
                continue;
            }
            let mut l = if pad > 0 { padded(l, pad) } else { l };
            l.big_endian = be;
            let img = planar_image(l);
            // The same f32 operations on both sides; allow for fused multiply-adds on the GPU.
            // X'Y'Z' goes through pow(), which GPUs compute as exp2(log2()): relative tolerance.
            let xyz = color == PlanarColor::Xyz;
            check(device, queue, unpacker, &img, &format!("{} pad {pad} be={be}", l.describe()), move |v| if xyz { 1e-4 * v.abs().max(1.0) } else { 1e-6 });
        }
    }
    // Bayer mosaics (Cintel raw): every pattern, edges mirrored; odd and tiny sizes too.
    let cintel = ColorMatrix::new([0.84375, 0.27338, -0.11719, -0.16406, 1.31256, -0.14838, 0.02338, -0.4375, 1.41406]);
    for (cfa, m) in [(Cfa::Rggb, ColorMatrix::IDENTITY), (Cfa::Grbg, cintel), (Cfa::Gbrg, ColorMatrix::IDENTITY), (Cfa::Bggr, cintel)] {
        for (bw, bh, bits) in [(37, 9, 12), (16, 6, 16), (8, 8, 8), (2, 2, 12)] {
            for (pad, be) in [(0, false), (24, true)] {
                let mut l = PixelLayout::bayer(bw, bh, bits, cfa, m);
                if pad > 0 {
                    l = padded(l, pad);
                }
                l.big_endian = be && bits > 8;
                let img = planar_image(l);
                assert!(l.is_supported());
                // Sums of up to 13 codes: the order is the same on both sides, but GPUs may fuse.
                check(device, queue, unpacker, &img, &format!("{} {bw}x{bh} pad {pad}", l.describe()), |v| 2e-6 * v.abs().max(1.0));
            }
        }
    }
}
