// LUT application, shared by display.wgsl and the GPU test (prepended to both).
// Mirrors lantern_lut::Lut::apply term for term: change one, change the other.
// The 1D stage (shaper) is interpolated linearly, the 3D stage tetrahedrally.

struct LutParams {
    shaper_min: vec4<f32>,
    shaper_max: vec4<f32>,
    cube_min: vec4<f32>,
    cube_max: vec4<f32>,
    shaper_size: u32,  // 0: no 1D stage
    cube_size: u32,    // 0: no 3D stage
    cube_offset: u32,  // index of the first 3D entry in lut_data (1D entries come first)
    enabled: u32,
}

@group(0) @binding(3) var<uniform> lut: LutParams;
@group(0) @binding(4) var<storage, read> lut_data: array<vec4<f32>>;

// Position of x in a table of n entries over lo..hi, clamped to 0..n-1.
fn lut_pos(x: f32, lo: f32, hi: f32, n: u32) -> f32 {
    let t = clamp((x - lo) / (hi - lo), 0.0, 1.0);
    return t * f32(n - 1u);
}

// Lower index of the cell containing p (at most n - 2).
fn lut_cell(p: f32, n: u32) -> u32 {
    return min(u32(floor(p)), n - 2u);
}

fn apply_shaper(v: vec3<f32>) -> vec3<f32> {
    let n = lut.shaper_size;
    var out = vec3<f32>(0.0);
    for (var c = 0u; c < 3u; c++) {
        let p = lut_pos(v[c], lut.shaper_min[c], lut.shaper_max[c], n);
        let i = lut_cell(p, n);
        let f = p - f32(i);
        let a = lut_data[i][c];
        let b = lut_data[i + 1u][c];
        out[c] = a + (b - a) * f;
    }
    return out;
}

fn cube_at(r: u32, g: u32, b: u32) -> vec3<f32> {
    let n = lut.cube_size;
    return lut_data[lut.cube_offset + r + g * n + b * n * n].rgb;
}

fn apply_cube(v: vec3<f32>) -> vec3<f32> {
    let n = lut.cube_size;
    let pr = lut_pos(v.r, lut.cube_min.r, lut.cube_max.r, n);
    let pg = lut_pos(v.g, lut.cube_min.g, lut.cube_max.g, n);
    let pb = lut_pos(v.b, lut.cube_min.b, lut.cube_max.b, n);
    let r = lut_cell(pr, n);
    let g = lut_cell(pg, n);
    let b = lut_cell(pb, n);
    let fr = pr - f32(r);
    let fg = pg - f32(g);
    let fb = pb - f32(b);

    let c000 = cube_at(r, g, b);
    let c111 = cube_at(r + 1u, g + 1u, b + 1u);
    // Walk c000 -> ca -> cb -> c111 through the tetrahedron the fractions fall in.
    var w1: f32;
    var w2: f32;
    var w3: f32;
    var ca: vec3<f32>;
    var cb: vec3<f32>;
    if (fr > fg) {
        if (fg > fb) {
            w1 = fr; ca = cube_at(r + 1u, g, b); w2 = fg; cb = cube_at(r + 1u, g + 1u, b); w3 = fb;
        } else if (fr > fb) {
            w1 = fr; ca = cube_at(r + 1u, g, b); w2 = fb; cb = cube_at(r + 1u, g, b + 1u); w3 = fg;
        } else {
            w1 = fb; ca = cube_at(r, g, b + 1u); w2 = fr; cb = cube_at(r + 1u, g, b + 1u); w3 = fg;
        }
    } else if (fb > fg) {
        w1 = fb; ca = cube_at(r, g, b + 1u); w2 = fg; cb = cube_at(r, g + 1u, b + 1u); w3 = fr;
    } else if (fb > fr) {
        w1 = fg; ca = cube_at(r, g + 1u, b); w2 = fb; cb = cube_at(r, g + 1u, b + 1u); w3 = fr;
    } else {
        w1 = fg; ca = cube_at(r, g + 1u, b); w2 = fr; cb = cube_at(r + 1u, g + 1u, b); w3 = fb;
    }
    return c000 + w1 * (ca - c000) + w2 * (cb - ca) + w3 * (c111 - cb);
}

fn apply_lut(v: vec3<f32>) -> vec3<f32> {
    var out = v;
    if (lut.shaper_size > 0u) {
        out = apply_shaper(out);
    }
    if (lut.cube_size > 0u) {
        out = apply_cube(out);
    }
    return out;
}
