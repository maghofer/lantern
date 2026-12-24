// Scopes: compute passes over a frame texture (the unpacked frame, or the displayed image).
// CPU twin: `histogram_cpu` in scopes.rs. Change one, change the other.
//
// Histogram buffer layout (u32): R, G, B, luma bins (BINS each), then low[4], high[4], total.
// Luma is Rec.709 of R'G'B' as stored (or displayed). Binning:
//  - integer sources (max_code > 0): bin = code * bins / (max_code + 1), code = round(v * max_code),
//    so with bins = codes (up to 10-bit) every code has its own bin; low/high = code 0 / max.
//  - float sources (max_code = 0) and luma: bin = floor(v * bins) clamped; low/high = v <= 0 / v >= 1.

const BINS: u32 = 1024u;
const LOW: u32 = 4096u;   // 4 * BINS
const HIGH: u32 = 4100u;
const TOTAL: u32 = 4104u;

struct HistParams {
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    max_code: u32,   // 0: float binning
    bins: u32,       // bins in use (<= BINS)
    _pad0: u32,
    _pad1: u32,
}

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: HistParams;
@group(0) @binding(2) var<storage, read_write> hist: array<atomic<u32>>;
@group(0) @binding(3) var<storage, read_write> maxes: array<atomic<u32>>;

// One histogram per workgroup (16 KB: the default workgroup memory limit), merged at the end.
var<workgroup> local: array<atomic<u32>, 4096>;
var<workgroup> peak: array<atomic<u32>, 4>;

fn bin_float(v: f32) -> u32 {
    return min(u32(max(v, 0.0) * f32(p.bins)), p.bins - 1u);
}

fn bin_of(v: f32) -> u32 {
    if (p.max_code == 0u) {
        return bin_float(v);
    }
    let code = u32(round(clamp(v, 0.0, 1.0) * f32(p.max_code)));
    return code * p.bins / (p.max_code + 1u);
}

fn is_low(v: f32) -> bool {
    if (p.max_code == 0u) {
        return v <= 0.0;
    }
    return round(clamp(v, 0.0, 1.0) * f32(p.max_code)) == 0.0;
}

fn is_high(v: f32) -> bool {
    if (p.max_code == 0u) {
        return v >= 1.0;
    }
    return u32(round(clamp(v, 0.0, 1.0) * f32(p.max_code))) == p.max_code;
}

@compute @workgroup_size(256)
fn histogram(@builtin(local_invocation_index) li: u32, @builtin(workgroup_id) wg: vec3<u32>, @builtin(num_workgroups) nwg: vec3<u32>) {
    for (var i = li; i < 4096u; i += 256u) {
        atomicStore(&local[i], 0u);
    }
    workgroupBarrier();
    var low = vec4<u32>(0u);
    var high = vec4<u32>(0u);
    let n = p.w * p.h;
    let stride = nwg.x * 256u;
    // Channels written out: indexing a vector with a loop variable makes FXC (DX12) unroll the
    // pixel loop, which it then refuses.
    for (var i = wg.x * 256u + li; i < n; i += stride) {
        let c = textureLoad(src, vec2<u32>(p.x0 + i % p.w, p.y0 + i / p.w), 0);
        let y = dot(c.rgb, vec3(0.2126, 0.7152, 0.0722));
        atomicAdd(&local[bin_of(c.r)], 1u);
        atomicAdd(&local[BINS + bin_of(c.g)], 1u);
        atomicAdd(&local[2u * BINS + bin_of(c.b)], 1u);
        atomicAdd(&local[3u * BINS + bin_float(y)], 1u);
        low += vec4<u32>(u32(is_low(c.r)), u32(is_low(c.g)), u32(is_low(c.b)), u32(y <= 0.0));
        high += vec4<u32>(u32(is_high(c.r)), u32(is_high(c.g)), u32(is_high(c.b)), u32(y >= 1.0));
    }
    workgroupBarrier();
    for (var i = li; i < 4096u; i += 256u) {
        let v = atomicLoad(&local[i]);
        if (v > 0u) {
            atomicAdd(&hist[i], v);
        }
    }
    workgroupBarrier();
    // Reuse the local memory for the clip counts: one atomic per thread and counter, then one
    // global add per counter.
    if (li < 8u) {
        atomicStore(&local[li], 0u);
    }
    workgroupBarrier();
    atomicAdd(&local[0], low.x);
    atomicAdd(&local[1], low.y);
    atomicAdd(&local[2], low.z);
    atomicAdd(&local[3], low.w);
    atomicAdd(&local[4], high.x);
    atomicAdd(&local[5], high.y);
    atomicAdd(&local[6], high.z);
    atomicAdd(&local[7], high.w);
    workgroupBarrier();
    if (li < 8u) {
        atomicAdd(&hist[LOW + li], atomicLoad(&local[li]));
    }
    if (li == 0u && wg.x == 0u) {
        atomicStore(&hist[TOTAL], n);
    }
}

// The largest count per channel, ignoring the end bins (a black border or clipped highlights would
// flatten everything else), for scaling the drawing. One workgroup.
@compute @workgroup_size(256)
fn peaks(@builtin(local_invocation_index) li: u32) {
    if (li < 4u) {
        atomicStore(&peak[li], 0u);
    }
    workgroupBarrier();
    for (var ch = 0u; ch < 4u; ch++) {
        var m = 0u;
        for (var b = 1u + li; b + 1u < p.bins; b += 256u) {
            m = max(m, atomicLoad(&hist[ch * BINS + b]));
        }
        atomicMax(&peak[ch], m);
    }
    workgroupBarrier();
    if (li < 4u) {
        atomicStore(&maxes[li], max(atomicLoad(&peak[li]), 1u));
    }
}
