// Deinterlace the unpacked frame into the frame texture. CPU twin: `Deinterlace::taps`.

struct Params {
    mode: u32, // 1 top field, 2 bottom field, 3 blend (0, off, never runs)
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: Params;
@group(0) @binding(2) var dst: texture_storage_2d<rgba16float, write>;

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(src);
    if (id.x >= size.x || id.y >= size.y) {
        return;
    }
    let x = i32(id.x);
    let y = id.y;
    let h = size.y;
    // Lines past the edges mirror back inside (stays in the same field).
    var above = 0u;
    if (y > 0u) { above = y - 1u; } else if (h > 1u) { above = 1u; }
    var below = 0u;
    if (y + 1u < h) { below = y + 1u; } else if (y > 0u) { below = y - 1u; }

    let c = textureLoad(src, vec2<i32>(x, i32(y)), 0);
    var out = c;
    let keep_field = p.mode - 1u; // top 0, bottom 1
    if (p.mode == 3u) {
        let a = textureLoad(src, vec2<i32>(x, i32(above)), 0);
        let b = textureLoad(src, vec2<i32>(x, i32(below)), 0);
        out = 0.25 * a + 0.5 * c + 0.25 * b;
    } else if (h >= 2u && (y & 1u) != keep_field) {
        let a = textureLoad(src, vec2<i32>(x, i32(above)), 0);
        let b = textureLoad(src, vec2<i32>(x, i32(below)), 0);
        out = 0.5 * (a + b);
    }
    textureStore(dst, vec2<i32>(x, i32(y)), out);
}
