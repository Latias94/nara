// ClusterGrid's homogeneous strip tests and logarithmic reverse-Z depth slices.
// One bit per local light in insertion order, transposed into 49 axis masks.
struct Input {
    near: vec4f,
    depth: vec4f,
    far: vec4f,
    limits: vec4f, // finite span (negative for infinite), directional count
    planes: array<vec4f, 27>,
    lights: array<vec4f>,
};
@group(0) @binding(0) var<storage, read> data: Input;
@group(0) @binding(1) var<storage, read_write> masks: array<atomic<u32>>;
@group(0) @binding(2) var<storage, read_write> words: array<u32>;
const CELLS = 3456u;
const SLACK = 2.0e-6;

fn inside(plane: vec4f, center: vec3f, radius: f32, sign: f32) -> bool {
    let xyz = plane.xyz * center;
    let slack = (abs(xyz.x) + abs(xyz.y) + abs(xyz.z) + abs(plane.w) + radius) * SLACK;
    return sign * (xyz.x + xyz.y + xyz.z + plane.w) >= -radius - slack;
}

fn strips(start: u32, count: u32, sphere: vec4f) -> vec2u {
    var first = count;
    var end = 0u;
    for (var i = 0u; i < count; i++) {
        if inside(data.planes[start+i+1u], sphere.xyz, sphere.w, -1.0) { first = min(first, i); }
        if inside(data.planes[start+i], sphere.xyz, sphere.w, 1.0) { end = i+1u; }
    }
    return vec2u(first, end);
}

fn slice_index(d: f32) -> u32 {
    return u32(min(23.0, log2(1.0 + max(0.0, d) / data.near.w) * data.depth.w));
}

fn mark(index: u32, start: u32, span: vec2u) {
    for (var i = span.x; i < span.y; i++) {
        atomicOr(&masks[49u * (index / 32u) + start + i], 1u << (index % 32u));
    }
}

@compute @workgroup_size(64)
fn project(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= arrayLength(&data.lights) { return; }
    let sphere = data.lights[id.x];
    let axis = data.depth.xyz;
    let d = dot(sphere.xyz - data.near.xyz, axis);
    let slack = (dot(abs(sphere.xyz) + abs(data.near.xyz), abs(axis)) + sphere.w) * SLACK;
    let r = sphere.w * length(axis) + slack;
    if d+r < 0.0 { return; }
    if data.limits.x > 0.0 && d-r > data.limits.x && !inside(data.far, sphere.xyz, sphere.w * length(data.far.xyz), 1.0) { return; }
    let x = strips(0u, 16u, sphere);
    let y = strips(17u, 9u, sphere);
    if x.x >= x.y || y.x >= y.y { return; }
    mark(id.x, 0u, x);
    mark(id.x, 16u, y);
    mark(id.x, 25u, vec2u(slice_index(d-r), slice_index(d+r)+1u));
}

fn hits(cell: u32, block: u32) -> u32 {
    let base = 49u * block;
    return atomicLoad(&masks[base + cell % 16u]) &
        atomicLoad(&masks[base + 16u + (cell / 16u) % 9u]) &
        atomicLoad(&masks[base + 25u + cell / 144u]);
}

@compute @workgroup_size(64)
fn count_cells(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= CELLS { return; }
    var count = 0u;
    for (var i = 0u; i < (arrayLength(&data.lights)+31u)/32u; i++) {
        count += countOneBits(hits(id.x, i));
    }
    words[id.x] = count;
}

// 128 lanes, each owning 27 consecutive counters. Only the 128 totals need a scan.
var<workgroup> totals: array<u32, 128>;
@compute @workgroup_size(128)
fn scan(@builtin(local_invocation_index) lane: u32) {
    let base = lane * 27u;
    var sum = 0u;
    for (var i = 0u; i < 27u; i++) { sum += words[base+i]; }
    totals[lane] = sum;
    workgroupBarrier();
    for (var step = 1u; step < 128u; step *= 2u) {
        var add = 0u;
        if lane >= step { add = totals[lane-step]; }
        workgroupBarrier();
        totals[lane] += add;
        workgroupBarrier();
    }
    var cursor = CELLS + 1u + totals[lane] - sum;
    for (var i = 0u; i < 27u; i++) {
        let count = words[base+i];
        words[base+i] = cursor;
        cursor += count;
    }
    if lane == 127u { words[CELLS] = cursor; }
}

@compute @workgroup_size(64)
fn scatter(@builtin(global_invocation_id) id: vec3u) {
    if id.x >= CELLS { return; }
    var cursor = words[id.x];
    for (var i = 0u; i < (arrayLength(&data.lights)+31u)/32u; i++) {
        var bits = hits(id.x, i);
        while bits != 0u {
            words[cursor] = u32(data.limits.y) + 32u*i + firstTrailingBit(bits);
            cursor++;
            bits &= bits - 1u;
        }
    }
}
