// Draws the vectorscope grid `vectorscope.wgsl` accumulated, in the scope panel's (square) rect:
// each cell glows with its own hue.

struct VecDraw {
    size: u32,        // grid cells per side
    pixels: u32,      // drawing size in pixels (square)
    zoom: f32,
    expected: f32,    // count per cell if the region's pixels were spread over the whole grid
    brightness: f32,
    kr: f32,
    kb: f32,
    _pad: u32,
}

@group(0) @binding(0) var<storage, read> grid: array<u32>;
@group(0) @binding(1) var<uniform> d: VecDraw;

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

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    // The cells under this pixel (the drawing is usually smaller than the grid).
    let per_px = f32(d.size) / f32(max(d.pixels, 1u));
    let n = max(u32(ceil(per_px)), 1u);
    let x0 = min(u32(in.uv.x * f32(d.size)), d.size - 1u);
    let y0 = min(u32(in.uv.y * f32(d.size)), d.size - 1u);
    var c = 0u;
    for (var dy = 0u; dy < n; dy++) {
        for (var dx = 0u; dx < n; dx++) {
            let x = min(x0 + dx, d.size - 1u);
            let y = min(y0 + dy, d.size - 1u);
            c += grid[y * d.size + x];
        }
    }
    let glow = 1.0 - exp(-d.brightness * f32(c) / (d.expected * f32(n * n) * 64.0));
    // The hue of this point: Cb, Cr back to R'G'B' at a mid luma, lightened so dim hues show.
    let cb = (in.uv.x - 0.5) * 1.1 / d.zoom;
    let cr = (0.5 - in.uv.y) * 1.1 / d.zoom;
    let y = 0.55;
    let r = y + 2.0 * (1.0 - d.kr) * cr;
    let b = y + 2.0 * (1.0 - d.kb) * cb;
    let g = (y - d.kr * r - d.kb * b) / (1.0 - d.kr - d.kb);
    let hue = mix(vec3(0.85), clamp(vec3(r, g, b), vec3(0.0), vec3(1.0)), 0.75);
    return vec4<f32>(vec3(0.03) + hue * glow, 1.0);
}
