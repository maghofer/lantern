// Vectorscope: every pixel of the region adds one to the grid cell of its (Cb, Cr), derived from
// the R'G'B' as stored with the matrix's Kr/Kb, times the zoom; Cb across (right +), Cr up.
// At zoom 1 the grid spans Cb, Cr in -0.55..0.55; cells outside it are not counted.
// Buffer layout (u32): row * size + col. CPU twin: `vectorscope_cpu` in scopes.rs.
//
// Real frames put most pixels into a few cells (desaturated scans, a faded print's colour cast),
// and thousands of global atomics on one address serialize: 6.3 ms for a nearly grey 4K frame.
// So each workgroup takes a 64 x 64 tile, whose pixels are alike, and gathers its counts in a small
// hash table in workgroup memory; only the table's entries reach the grid. A pixel finding the
// table full goes to the grid directly. Workgroup memory is cleared here (no automatic zeroing).

const SLOTS: u32 = 1024u;
const TILE: u32 = 64u;

struct VecParams {
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    size: u32,   // grid cells per side
    zoom: f32,   // 1: the grid spans Cb, Cr in -0.55..0.55
    kr: f32,
    kb: f32,
}

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: VecParams;
@group(0) @binding(2) var<storage, read_write> grid: array<atomic<u32>>;

// Cell + 1 (0: empty slot), and its count in this tile.
var<workgroup> keys: array<atomic<u32>, 1024>;
var<workgroup> counts: array<atomic<u32>, 1024>;

// The grid cell of a pixel, or -1 (outside the zoomed range).
fn cell_of(c: vec4<f32>) -> i32 {
    let y = p.kr * c.r + (1.0 - p.kr - p.kb) * c.g + p.kb * c.b;
    let cb = (c.b - y) / (2.0 * (1.0 - p.kb));
    let cr = (c.r - y) / (2.0 * (1.0 - p.kr));
    // Shifted half a cell, so zero chroma (neutral grey, very common) lies in the middle of a cell
    // rather than on the corner of four.
    let fx = (cb * p.zoom / 1.1 + 0.5) * f32(p.size) + 0.5;
    let fy = (0.5 - cr * p.zoom / 1.1) * f32(p.size) + 0.5;
    if (fx < 0.0 || fy < 0.0 || fx >= f32(p.size) || fy >= f32(p.size)) {
        return -1;
    }
    return i32(u32(fy) * p.size + u32(fx));
}

// Count `cell` in the tile's table (linear probing from its hash), or in the grid if the table is
// crowded.
fn add(cell: u32) {
    let key = cell + 1u;
    var slot = (cell * 2654435761u) >> 22u;
    var probes = 0u;
    loop {
        let r = atomicCompareExchangeWeak(&keys[slot], 0u, key);
        if (r.exchanged || r.old_value == key) {
            atomicAdd(&counts[slot], 1u);
            return;
        }
        if (r.old_value != 0u) {
            // Taken by another cell: try the next slot, a few times.
            probes += 1u;
            if (probes == 8u) {
                atomicAdd(&grid[cell], 1u);
                return;
            }
            slot = (slot + 1u) & (SLOTS - 1u);
        }
        // A weak exchange may fail spuriously on an empty slot: then the same slot is tried again.
    }
}

@compute @workgroup_size(256)
fn vectorscope(@builtin(local_invocation_index) li: u32, @builtin(workgroup_id) wg: vec3<u32>) {
    for (var i = li; i < SLOTS; i += 256u) {
        atomicStore(&keys[i], 0u);
        atomicStore(&counts[i], 0u);
    }
    workgroupBarrier();
    let tx = wg.x * TILE;
    let ty = wg.y * TILE;
    for (var i = li; i < TILE * TILE; i += 256u) {
        let x = tx + i % TILE;
        let y = ty + i / TILE;
        if (x < p.w && y < p.h) {
            let cell = cell_of(textureLoad(src, vec2<u32>(p.x0 + x, p.y0 + y), 0));
            if (cell >= 0) {
                add(u32(cell));
            }
        }
    }
    workgroupBarrier();
    for (var i = li; i < SLOTS; i += 256u) {
        let key = atomicLoad(&keys[i]);
        if (key != 0u) {
            atomicAdd(&grid[key - 1u], atomicLoad(&counts[i]));
        }
    }
}
