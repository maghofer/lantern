// Draws a scope from the buffers `scopes.wgsl` filled, in the scope panel's paint rect.

const BINS: u32 = 1024u;

struct Draw {
    bins: u32,      // bins in use
    luma: u32,      // 1: luma only (grey), 0: R, G, B overlaid
    log: u32,       // 1: log count
    width: u32,     // drawing width in pixels
}

@group(0) @binding(0) var<storage, read> hist: array<u32>;
@group(0) @binding(1) var<storage, read> maxes: array<u32>;
@group(0) @binding(2) var<uniform> d: Draw;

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

// Height 0..1 of channel `ch` over the bins under this pixel column (their largest count).
fn level(ch: u32, b0: u32, b1: u32) -> f32 {
    var c = 0u;
    for (var b = b0; b <= b1; b++) {
        c = max(c, hist[ch * BINS + b]);
    }
    let m = f32(maxes[ch]);
    if (d.log != 0u) {
        return log2(1.0 + f32(c)) / log2(1.0 + m);
    }
    return f32(c) / m;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let per_px = f32(d.bins) / f32(max(d.width, 1u));
    let b0 = min(u32(in.uv.x * f32(d.bins)), d.bins - 1u);
    let b1 = min(u32(in.uv.x * f32(d.bins) + max(per_px - 1.0, 0.0)), d.bins - 1u);
    let h = 1.0 - in.uv.y;
    var col = vec3(0.045);
    if (d.luma != 0u) {
        if (h <= level(3u, b0, b1)) {
            col = vec3(0.78);
        }
    } else {
        let on = vec3<f32>(
            select(0.0, 1.0, h <= level(0u, b0, b1)),
            select(0.0, 1.0, h <= level(1u, b0, b1)),
            select(0.0, 1.0, h <= level(2u, b0, b1)),
        );
        // Overlaid channels add up: where all three are, the column is white.
        col = max(col, on * vec3(0.95, 0.85, 1.0) * 0.85);
    }
    return vec4<f32>(col, 1.0);
}
