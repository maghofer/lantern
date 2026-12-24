// Draws the waveform `waveform.wgsl` accumulated, in the scope panel's paint rect.

struct WaveDraw {
    cols: u32,
    rows: u32,
    mode: u32,        // 0 luma, 1 R G B overlaid, 2 R G B parade
    height: u32,      // drawing height in pixels
    expected: f32,    // count per cell if a column's pixels were spread evenly over all levels
    brightness: f32,
    _pad0: u32,
    _pad1: u32,
}

@group(0) @binding(0) var<storage, read> wave: array<u32>;
@group(0) @binding(1) var<uniform> d: WaveDraw;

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
    out.pos = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// Brightness 0..1 of channel `ch` at scope column `col` over the levels this pixel row covers:
// 1 - exp(-k * count), with k from the count an evenly spread column would have, so frames of any
// size and small marquees look alike.
fn glow(ch: u32, col: u32, r0: u32, r1: u32) -> f32 {
    var c = 0u;
    let plane = d.rows * d.cols;
    for (var r = r0; r <= r1; r++) {
        c += wave[ch * plane + r * d.cols + col];
    }
    let rows = f32(r1 - r0 + 1u);
    return 1.0 - exp(-d.brightness * f32(c) / (d.expected * rows * 8.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var x = in.uv.x;
    var section = 0u;
    if (d.mode == 2u) {
        section = min(u32(x * 3.0), 2u);
        x = x * 3.0 - f32(section);
    }
    let col = min(u32(x * f32(d.cols)), d.cols - 1u);
    // The levels under this pixel row (the drawing is usually lower than `rows`).
    let per_px = f32(d.rows) / f32(max(d.height, 1u));
    let level = (1.0 - in.uv.y) * f32(d.rows);
    let r0 = u32(clamp(level - per_px * 0.5, 0.0, f32(d.rows - 1u)));
    let r1 = max(r0, u32(clamp(level + per_px * 0.5, 0.0, f32(d.rows - 1u))));
    var col_rgb = vec3(0.03);
    switch d.mode {
        case 0u: {
            col_rgb += vec3(0.55, 1.0, 0.6) * glow(3u, col, r0, r1);
        }
        case 1u: {
            col_rgb += vec3(glow(0u, col, r0, r1), glow(1u, col, r0, r1), glow(2u, col, r0, r1));
        }
        default: {
            var tint = vec3(1.0, 0.25, 0.25);
            if (section == 1u) {
                tint = vec3(0.25, 1.0, 0.3);
            } else if (section == 2u) {
                tint = vec3(0.35, 0.5, 1.0);
            }
            col_rgb += tint * glow(section, col, r0, r1);
        }
    }
    return vec4<f32>(min(col_rgb, vec3(1.0)), 1.0);
}
