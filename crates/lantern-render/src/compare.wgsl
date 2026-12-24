// A/B compare: appended to lut.wgsl (A's LUT), B's renamed LUT copy and display.wgsl, which
// provide the View struct, A's bindings (group 0) and the vertex stage (A's image quad).
// CPU twin: `compare_rgb` and `shown_rgb` in compare.rs. Change one, change the other.

struct Compare {
    a_size: vec2<f32>,      // A in pixels
    b_origin: vec2<f32>,    // B's top-left corner, in A's pixels
    b_size: vec2<f32>,      // B's size, in A's pixels
    wipe_point: vec2<f32>,  // a point on the wipe line, in A's pixels
    wipe_normal: vec2<f32>, // unit normal; B where dot(p - point, normal) >= 0
    mode: u32,              // 0 A, 1 B, 2 wipe, 3 blend, 4 difference
    blend: f32,             // B's opacity in blend mode
    line_half: f32,         // half width of the wipe line in A's pixels (0: none)
    diff_gain: f32,         // difference: gain on |A - B|
    threshold: f32,         // difference: threshold on the largest channel, before the gain
    diff_flags: u32,        // 1 colour (else grey), 2 raw values (else displayed), 4 threshold
}

@group(1) @binding(0) var img_b: texture_2d<f32>;
@group(1) @binding(1) var<uniform> vb: View;
@group(1) @binding(4) var<uniform> cmp: Compare;

const BACKGROUND: f32 = 0.07;
const WIPE_LINE: vec3<f32> = vec3<f32>(0.94, 0.67, 0.31);
const ABOVE_THRESHOLD: vec3<f32> = vec3<f32>(1.0, 0.2, 0.8);
const DIM: f32 = 0.35;

// Raw values as unpacked, mono expanded to grey.
fn raw_of(c: vec4<f32>, s: View) -> vec4<f32> {
    if (s.mono != 0u) {
        return vec4(c.r, c.r, c.r, c.a);
    }
    return c;
}

// |A - B| as difference mode measures it: displayed colours, or raw values through the channel
// view (no exposure). CPU twin: `diff`.
fn diff_of(a: vec3<f32>, b: vec3<f32>, ra: vec4<f32>, rb: vec4<f32>) -> vec3<f32> {
    if ((cmp.diff_flags & 2u) == 0u) {
        return abs(a - b);
    }
    let d = abs(ra - rb);
    switch v.channel {
        case 1u: { return vec3(d.r); }
        case 2u: { return vec3(d.g); }
        case 3u: { return vec3(d.b); }
        case 4u: { return vec3(d.a); }
        case 5u: { return vec3(dot(d.rgb, vec3(0.2126, 0.7152, 0.0722))); }
        default: { return d.rgb; }
    }
}

fn curve_of(x: f32, id: u32) -> f32 {
    switch id {
        case 1u: {
            if (x <= 0.0031308) { return x * 12.92; }
            return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
        }
        case 2u: { return pow(max(x, 0.0), 1.0 / 2.4); }
        default: { return x; }
    }
}

// One side's displayed colour: the same steps as fs_main in display.wgsl, with that side's LUT.
fn shade(c: vec4<f32>, s: View, lut_on: bool, side: u32) -> vec3<f32> {
    var rgb = c.rgb;
    if (s.mono != 0u) {
        rgb = vec3(c.r);
    }
    if (s.exposure_first != 0u) {
        rgb = rgb * s.gain;
    }
    if (lut_on) {
        if (side == 0u) {
            rgb = apply_lut(rgb);
        } else {
            rgb = apply_lut_b(rgb);
        }
    } else {
        rgb = vec3(curve_of(rgb.r, s.curve), curve_of(rgb.g, s.curve), curve_of(rgb.b, s.curve));
    }
    if (s.exposure_first == 0u) {
        rgb = rgb * s.gain;
    }
    if (s.invert != 0u) {
        rgb = vec3(1.0) - rgb;
    }
    switch s.channel {
        case 1u: { rgb = vec3(rgb.r); }
        case 2u: { rgb = vec3(rgb.g); }
        case 3u: { rgb = vec3(rgb.b); }
        case 4u: { rgb = vec3(c.a * s.gain); }
        case 5u: { rgb = vec3(dot(rgb, vec3(0.2126, 0.7152, 0.0722))); }
        default: {}
    }
    return clamp(rgb, vec3(0.0), vec3(1.0));
}

@fragment
fn fs_compare(in: VsOut) -> @location(0) vec4<f32> {
    let ca = textureSample(img, samp, in.uv);
    let a = shade(ca, v, lut.enabled != 0u, 0u);
    let p = in.uv * cmp.a_size;
    let uvb = (p - cmp.b_origin) / cmp.b_size;
    let inside = all(uvb >= vec2(0.0)) && all(uvb < vec2(1.0));
    // Explicit level: sampled in every invocation, used only where B is.
    let cb = textureSampleLevel(img_b, samp, clamp(uvb, vec2(0.0), vec2(1.0)), 0.0);
    let b = shade(cb, vb, lut_b.enabled != 0u, 1u);
    var out = a;
    switch cmp.mode {
        case 1u: {
            out = select(vec3(BACKGROUND), b, inside);
        }
        case 2u: {
            let d = dot(p - cmp.wipe_point, cmp.wipe_normal);
            if (abs(d) < cmp.line_half) {
                out = WIPE_LINE;
            } else if (d >= 0.0 && inside) {
                out = b;
            }
        }
        case 3u: {
            if (inside) {
                out = mix(a, b, cmp.blend);
            }
        }
        case 4u: {
            out = a * DIM;
            if (inside) {
                let d = diff_of(a, b, raw_of(ca, v), raw_of(cb, vb));
                let m = max(d.r, max(d.g, d.b));
                if ((cmp.diff_flags & 4u) != 0u) {
                    if (m > cmp.threshold) {
                        out = ABOVE_THRESHOLD;
                    }
                } else if ((cmp.diff_flags & 1u) != 0u) {
                    out = clamp(d * cmp.diff_gain, vec3(0.0), vec3(1.0));
                } else {
                    out = vec3(clamp(m * cmp.diff_gain, 0.0, 1.0));
                }
            }
        }
        default: {}
    }
    return vec4<f32>(out, 1.0);
}
