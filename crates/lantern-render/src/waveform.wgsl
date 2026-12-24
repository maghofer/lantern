// Waveform: every pixel of the region adds one to (channel, level row, scope column), where the
// scope column is the image column's slice of the region and the row its level (0..1, clamped).
// Buffer layout (u32): channel * rows * cols + row * cols + col; channels R, G, B, luma.
// CPU twin: `waveform_cpu` in scopes.rs.
//
// One workgroup per scope column: it owns the image columns that map to it, counts their levels in
// workgroup memory, and writes its column out with plain stores (no global atomics: nobody else
// writes that column). Workgroup memory is cleared here, so the pipeline is built without
// wgpu's zeroing (FXC unrolls it; see scopes.rs).

const ROWS_MAX: u32 = 1024u;

struct WaveParams {
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    cols: u32,      // scope columns in use (<= region width)
    rows: u32,      // levels (<= ROWS_MAX)
    channels: u32,  // bit mask: 1 R, 2 G, 4 B, 8 luma
    lowpass: u32,   // low-pass half-width in pixels: each pixel is the mean of x - lowpass ..= x + lowpass on its line (clipped to the region); 0 off
}

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: WaveParams;
@group(0) @binding(2) var<storage, read_write> wave: array<u32>;

var<workgroup> levels: array<atomic<u32>, 4096>;  // 4 channels x ROWS_MAX

fn row_of(v: f32) -> u32 {
    return min(u32(clamp(v, 0.0, 1.0) * f32(p.rows)), p.rows - 1u);
}

@compute @workgroup_size(256)
fn waveform(@builtin(local_invocation_index) li: u32, @builtin(workgroup_id) wg: vec3<u32>) {
    let col = wg.x;
    for (var i = li; i < 4096u; i += 256u) {
        atomicStore(&levels[i], 0u);
    }
    workgroupBarrier();
    // Image columns x with floor(x * cols / w) == col: from ceil(col * w / cols) to before
    // ceil((col + 1) * w / cols).
    let x_start = (col * p.w + p.cols - 1u) / p.cols;
    let x_end = ((col + 1u) * p.w + p.cols - 1u) / p.cols;
    let strip = x_end - x_start;
    let n = strip * p.h;
    for (var i = li; i < n; i += 256u) {
        let x = x_start + i % strip;
        let y = p.y0 + i / strip;
        var c = textureLoad(src, vec2<u32>(p.x0 + x, y), 0);
        if (p.lowpass > 0u) {
            let a = select(0u, x - p.lowpass, x > p.lowpass);
            let b = min(x + p.lowpass, p.w - 1u);
            var sum = vec4<f32>(0.0);
            for (var k = a; k <= b; k++) {
                sum += textureLoad(src, vec2<u32>(p.x0 + k, y), 0);
            }
            c = sum / f32(b - a + 1u);
        }
        if ((p.channels & 1u) != 0u) {
            atomicAdd(&levels[row_of(c.r)], 1u);
        }
        if ((p.channels & 2u) != 0u) {
            atomicAdd(&levels[ROWS_MAX + row_of(c.g)], 1u);
        }
        if ((p.channels & 4u) != 0u) {
            atomicAdd(&levels[2u * ROWS_MAX + row_of(c.b)], 1u);
        }
        if ((p.channels & 8u) != 0u) {
            let y = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
            atomicAdd(&levels[3u * ROWS_MAX + row_of(y)], 1u);
        }
    }
    workgroupBarrier();
    let plane = p.rows * p.cols;
    for (var i = li; i < 4u * p.rows; i += 256u) {
        let ch = i / p.rows;
        let row = i % p.rows;
        wave[ch * plane + row * p.cols + col] = atomicLoad(&levels[ch * ROWS_MAX + row]);
    }
}
