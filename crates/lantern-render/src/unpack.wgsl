// Unpack raw pixel data into an rgba16float (or rgba32float) texture.
// Must match lantern_core::PixelLayout::sample / rgba operation for operation.

struct Params {
    width: u32,
    height: u32,
    stride: u32,     // bytes per line (interleaved)
    nch: u32,        // samples per pixel (interleaved)
    bits: u32,       // 8, 10, 12, 16 (integers), 16 (half), 32 (float)
    packing: u32,    // 0 packed, 1 filled A (pad LSB / value in high bits), 2 filled B (pad MSB / low bits)
    big_endian: u32,
    chlayout: u32,   // 0 luma, 1 rgb, 2 rgba, 3 abgr, 4 alpha, 5 luma + alpha
    sample_type: u32, // 0 uint, 1 half, 2 float
    planar: u32,     // 0 interleaved, 1 Y'CbCr planes, 2 GBR (or grey) planes, 3 DCI X'Y'Z' planes, 4 Bayer plane
    chroma_shift_x: u32,
    chroma_shift_y: u32,
    chroma_interleaved: u32, // Cb/Cr alternate in plane 1 (NV12, P010)
    cfa: u32,        // Bayer: x of the red pixel in the 2 x 2 cell, plus 2 * its y
    _pad1: u32,
    _pad2: u32,
    offsets: vec4<u32>, // byte offset of each plane
    strides: vec4<u32>, // bytes per line of each plane
    norm: vec4<f32>,    // y_off, y_mul, c_off, c_mul
    mat: vec4<f32>,     // r_cr, g_cb, g_cr, b_cb
    cam0: vec4<f32>,    // Bayer colour matrix, rows (xyz)
    cam1: vec4<f32>,
    cam2: vec4<f32>,
}

@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<uniform> p: Params;
@group(0) @binding(2) var dst: texture_storage_2d<rgba16float, write>;

fn bswap32(v: u32) -> u32 {
    return ((v & 0xffu) << 24u) | ((v & 0xff00u) << 8u) | ((v >> 8u) & 0xff00u) | (v >> 24u);
}

fn byte_at(i: u32) -> u32 {
    return (src[i >> 2u] >> ((i & 3u) * 8u)) & 0xffu;
}

fn u16_at(i: u32) -> u32 {
    let a = byte_at(i);
    let b = byte_at(i + 1u);
    if (p.big_endian != 0u) {
        return (a << 8u) | b;
    }
    return a | (b << 8u);
}

fn word_at(byte_offset: u32) -> u32 {
    let v = src[byte_offset >> 2u];
    if (p.big_endian != 0u) {
        return bswap32(v);
    }
    return v;
}

// IEEE half to float, exact (subnormals included; no reliance on driver conversions).
fn half_to_f32(h: u32) -> f32 {
    let sign = (h & 0x8000u) << 16u;
    let e = (h >> 10u) & 0x1fu;
    let m = h & 0x3ffu;
    if (e == 0u) {
        let v = f32(m) * bitcast<f32>(0x33800000u); // 2^-24
        if (sign != 0u) {
            return -v;
        }
        return v;
    }
    if (e == 31u) {
        return bitcast<f32>(sign | 0x7f800000u | (m << 13u));
    }
    return bitcast<f32>(sign | ((e + 112u) << 23u) | (m << 13u));
}

// Interleaved integer sample `s` (index within the line) of the line starting at byte `line`,
// normalized to 0..1.
fn sample_int(line: u32, s: u32) -> f32 {
    switch p.bits {
        case 8u: {
            return f32(byte_at(line + s)) / 255.0;
        }
        case 10u: {
            let w = word_at(line + (s / 3u) * 4u);
            let idx = s % 3u;
            var shift = 22u - 10u * idx;
            if (p.packing == 2u) {
                shift = 20u - 10u * idx;
            }
            return f32((w >> shift) & 0x3ffu) / 1023.0;
        }
        case 12u: {
            if (p.packing == 0u) {
                // Packed: LSB-first bit stream in 32-bit words; a sample may span two words.
                let bit = s * 12u;
                let word = line + (bit >> 5u) * 4u;
                let shift = bit & 31u;
                var pv = word_at(word) >> shift;
                if (shift > 20u) {
                    pv = pv | (word_at(word + 4u) << (32u - shift));
                }
                return f32(pv & 0xfffu) / 4095.0;
            }
            let v = u16_at(line + s * 2u);
            if (p.packing == 2u) {
                return f32(v & 0xfffu) / 4095.0;
            }
            return f32(v >> 4u) / 4095.0;
        }
        default: {
            return f32(u16_at(line + s * 2u)) / 65535.0;
        }
    }
}

// Interleaved half or float sample, as is.
fn sample_float(line: u32, s: u32) -> f32 {
    if (p.sample_type == 1u) {
        return half_to_f32(u16_at(line + s * 2u));
    }
    return bitcast<f32>(word_at(line + s * 4u));
}

// Integer code of element `elem` in line `row` of plane `plane`.
fn plane_code(plane: u32, row: u32, elem: u32) -> u32 {
    let at = p.offsets[plane] + row * p.strides[plane];
    if (p.bits <= 8u) {
        return byte_at(at + elem);
    }
    let v = u16_at(at + elem * 2u);
    if (p.bits < 16u && p.packing == 1u) {
        return v >> (16u - p.bits);
    }
    return v & ((1u << p.bits) - 1u);
}

// Code of component `c` (0 Y/G, 1 Cb/B, 2 Cr/R, 3 alpha) for pixel (x, y).
fn component(c: u32, x: u32, y: u32) -> u32 {
    if (c == 1u || c == 2u) {
        let cx = x >> p.chroma_shift_x;
        let cy = y >> p.chroma_shift_y;
        if (p.chroma_interleaved != 0u) {
            return plane_code(1u, cy, cx * 2u + c - 1u);
        }
        return plane_code(c, cy, cx);
    }
    return plane_code(c, y, x);
}

fn ynorm(v: f32) -> f32 {
    return (v - p.norm.x) * p.norm.y;
}

// DCI X'Y'Z' (0..1, gamma 2.6) to linear Rec.709 RGB, 1.0 = DCI white.
// CPU twin: lantern_core::xyz_to_linear_rgb (same constants).
fn xyz_rgb(xyz: vec3<f32>) -> vec3<f32> {
    let l = pow(max(xyz, vec3(0.0)), vec3(2.6)) * (52.37 / 48.0);
    return vec3<f32>(
        3.2404542 * l.x - 1.5371385 * l.y - 0.4985314 * l.z,
        -0.969266 * l.x + 1.8760108 * l.y + 0.041556 * l.z,
        0.0556434 * l.x - 0.2040259 * l.y + 1.0572252 * l.z,
    );
}

// Index `i` mirrored into 0..n about the first and last one (keeps the Bayer phase).
// CPU twin: lantern_core::pixel::mirror.
fn mirror(i: i32, n: i32) -> u32 {
    var m = i;
    if (i < 0) {
        m = -i;
    } else if (i >= n) {
        m = 2 * (n - 1) - i;
    }
    return u32(clamp(m, 0, n - 1));
}

fn cfa_at(x: u32, y: u32, dx: i32, dy: i32) -> f32 {
    let px = mirror(i32(x) + dx, i32(p.width));
    let py = mirror(i32(y) + dy, i32(p.height));
    return f32(plane_code(0u, py, px));
}

// Demosaiced codes of a Bayer plane (Malvar-He-Cutler).
// CPU twin: lantern_core::PixelLayout::bayer_rgb, operation for operation.
fn bayer_rgb(x: u32, y: u32) -> vec3<f32> {
    let ox = (x & 1u) ^ (p.cfa & 1u);
    let oy = (y & 1u) ^ (p.cfa >> 1u);
    let c = cfa_at(x, y, 0, 0);
    let h1 = cfa_at(x, y, -1, 0) + cfa_at(x, y, 1, 0);
    let h2 = cfa_at(x, y, -2, 0) + cfa_at(x, y, 2, 0);
    let v1 = cfa_at(x, y, 0, -1) + cfa_at(x, y, 0, 1);
    let v2 = cfa_at(x, y, 0, -2) + cfa_at(x, y, 0, 2);
    let diag = (cfa_at(x, y, -1, -1) + cfa_at(x, y, 1, -1)) + (cfa_at(x, y, -1, 1) + cfa_at(x, y, 1, 1));
    let g_at_rb = (4.0 * c + 2.0 * (h1 + v1) - (h2 + v2)) * 0.125;
    let rb_at_br = (6.0 * c + 2.0 * diag - 1.5 * (h2 + v2)) * 0.125;
    let from_row = (5.0 * c + 4.0 * h1 - h2 - diag + 0.5 * v2) * 0.125;
    let from_col = (5.0 * c + 4.0 * v1 - v2 - diag + 0.5 * h2) * 0.125;
    if (ox == 0u && oy == 0u) {
        return vec3<f32>(c, g_at_rb, rb_at_br);
    }
    if (ox == 1u && oy == 1u) {
        return vec3<f32>(rb_at_br, g_at_rb, c);
    }
    if (ox == 1u) {
        return vec3<f32>(from_row, c, from_col);
    }
    return vec3<f32>(from_col, c, from_row);
}

fn planar_rgba(x: u32, y: u32) -> vec4<f32> {
    if (p.planar == 4u) {
        // CPU twin: ColorMatrix::apply, each row as a * r + b * g + c * b.
        let c = bayer_rgb(x, y) * p.norm.y;
        let r = p.cam0.x * c.x + p.cam0.y * c.y + p.cam0.z * c.z;
        let g = p.cam1.x * c.x + p.cam1.y * c.y + p.cam1.z * c.z;
        let b = p.cam2.x * c.x + p.cam2.y * c.y + p.cam2.z * c.z;
        return vec4<f32>(r, g, b, 1.0);
    }
    if (p.chlayout == 0u) {
        let v = ynorm(f32(component(0u, x, y)));
        return vec4<f32>(v, v, v, 1.0);
    }
    let c0 = f32(component(0u, x, y));
    let c1 = f32(component(1u, x, y));
    let c2 = f32(component(2u, x, y));
    var alpha = 1.0;
    if (p.chlayout == 2u) {
        alpha = f32(component(3u, x, y)) / f32((1u << p.bits) - 1u);
    }
    if (p.planar == 2u) {
        return vec4<f32>(ynorm(c2), ynorm(c0), ynorm(c1), alpha);
    }
    if (p.planar == 3u) {
        return vec4<f32>(xyz_rgb(vec3<f32>(ynorm(c0), ynorm(c1), ynorm(c2))), alpha);
    }
    let yn = ynorm(c0);
    let cb = (c1 - p.norm.z) * p.norm.w;
    let cr = (c2 - p.norm.z) * p.norm.w;
    return vec4<f32>(yn + p.mat.x * cr, yn + p.mat.y * cb + p.mat.z * cr, yn + p.mat.w * cb, alpha);
}


// Three entry points, one pipeline each, so each compiles only its own path (one shader with all
// of them took ~1 s longer to compile with DX12, which delayed the first frame at start-up).
// The integer one (DPX, TIFF, PNG) is compiled at start; the others in the background. Samples
// are read in a loop and then arranged, rather than once per channel layout: inlining every
// combination made the pipeline slow to compile.

// Arrange the samples of one interleaved pixel by channel layout.
fn arrange(v: array<f32, 4>) -> vec4<f32> {
    switch p.chlayout {
        case 0u: { return vec4<f32>(v[0], v[0], v[0], 1.0); }
        case 1u: { return vec4<f32>(v[0], v[1], v[2], 1.0); }
        case 2u: { return vec4<f32>(v[0], v[1], v[2], v[3]); }
        case 3u: { return vec4<f32>(v[3], v[2], v[1], v[0]); }
        case 5u: { return vec4<f32>(v[0], v[0], v[0], v[1]); }
        default: { return vec4<f32>(v[0], v[0], v[0], v[0]); }
    }
}

@compute @workgroup_size(16, 16)
fn main_int(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.width || id.y >= p.height) {
        return;
    }
    let line = id.y * p.stride;
    let s = id.x * p.nch;
    var v = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
    for (var i = 0u; i < p.nch; i++) {
        v[i] = sample_int(line, s + i);
    }
    textureStore(dst, vec2<i32>(i32(id.x), i32(id.y)), arrange(v));
}

@compute @workgroup_size(16, 16)
fn main_float(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.width || id.y >= p.height) {
        return;
    }
    let line = id.y * p.stride;
    let s = id.x * p.nch;
    var v = array<f32, 4>(0.0, 0.0, 0.0, 0.0);
    for (var i = 0u; i < p.nch; i++) {
        v[i] = sample_float(line, s + i);
    }
    textureStore(dst, vec2<i32>(i32(id.x), i32(id.y)), arrange(v));
}

@compute @workgroup_size(16, 16)
fn main_planar(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.width || id.y >= p.height) {
        return;
    }
    textureStore(dst, vec2<i32>(i32(id.x), i32(id.y)), planar_rgba(id.x, id.y));
}
