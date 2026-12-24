// Draw the unpacked image as a quad, with exposure, LUT or view transform, and channel isolation.
// lut.wgsl is prepended to this file (bindings 3 and 4, apply_lut).

struct View {
    // Image quad in NDC of the callback viewport: top-left corner and size.
    origin: vec2<f32>,
    size: vec2<f32>,
    channel: u32,   // 0 RGB, 1 R, 2 G, 3 B, 4 A, 5 luma
    gain: f32,      // 2^exposure
    mono: u32,      // source has a single channel
    curve: u32,     // view transform when no LUT: 0 none, 1 sRGB, 2 BT.1886 (gamma 2.4)
    exposure_first: u32, // 1: exposure before the LUT/curve (linear sources)
    invert: u32,    // 1: show 1 - value
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var img: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> v: View;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
        vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
    );
    let uv = corners[i];
    var out: VsOut;
    out.pos = vec4<f32>(v.origin.x + uv.x * v.size.x, v.origin.y - uv.y * v.size.y, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// View transform (CPU twin: `Curve::apply` in view.rs).
fn curve(x: f32) -> f32 {
    switch v.curve {
        case 1u: {
            if (x <= 0.0031308) { return x * 12.92; }
            return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
        }
        case 2u: { return pow(max(x, 0.0), 1.0 / 2.4); }
        default: { return x; }
    }
}

// Order: source (mono expanded to grey) -> exposure (linear sources) -> LUT, or else the view
// curve -> exposure (other sources) -> invert -> channel view -> clamp. CPU twin: `display_rgb`.
// Alpha is shown raw (never through the LUT).
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(img, samp, in.uv);
    var rgb = c.rgb;
    if (v.mono != 0u) {
        rgb = vec3(c.r);
    }
    if (v.exposure_first != 0u) {
        rgb = rgb * v.gain;
    }
    if (lut.enabled != 0u) {
        rgb = apply_lut(rgb);
    } else {
        rgb = vec3(curve(rgb.r), curve(rgb.g), curve(rgb.b));
    }
    if (v.exposure_first == 0u) {
        rgb = rgb * v.gain;
    }
    if (v.invert != 0u) {
        rgb = vec3(1.0) - rgb;
    }
    switch v.channel {
        case 1u: { rgb = vec3(rgb.r); }
        case 2u: { rgb = vec3(rgb.g); }
        case 3u: { rgb = vec3(rgb.b); }
        case 4u: { rgb = vec3(c.a * v.gain); }
        case 5u: { rgb = vec3(dot(rgb, vec3(0.2126, 0.7152, 0.0722))); }
        default: {}
    }
    return vec4<f32>(clamp(rgb, vec3(0.0), vec3(1.0)), 1.0);
}
