// Reverse-Z occlusion needs the farthest depth (`reduce`), including uncovered MSAA samples.
// Hierarchical reverse-Z ray tracing needs the nearest depth (`reduce_nearest`).
@group(0) @binding(0) var depth: texture_depth_2d;
@group(0) @binding(1) var depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(2) var source: texture_2d<f32>;
@group(0) @binding(3) var mip_out: texture_storage_2d<r32float, write>;
@group(0) @binding(4) var<uniform> viewport_origin: vec2u;

@group(0) @binding(5) var<uniform> active_size: vec2u;

@compute @workgroup_size(8, 8)
fn seed(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= active_size) { return; }
    let pixel = vec2i(id.xy + viewport_origin);
    textureStore(mip_out, vec2i(id.xy), vec4f(textureLoad(depth, pixel, 0)));
}

@compute @workgroup_size(8, 8)
fn seed_msaa(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= active_size) { return; }
    let pixel = vec2i(id.xy + viewport_origin);
    var farthest = 1.0;
    for (var sample = 0; sample < i32(textureNumSamples(depth_msaa)); sample++) {
        farthest = min(farthest, textureLoad(depth_msaa, pixel, sample));
    }
    textureStore(mip_out, vec2i(id.xy), vec4f(farthest));
}

@compute @workgroup_size(8, 8)
fn reduce(@builtin(global_invocation_id) id: vec3u) {
    let size = max(active_size / 2u, vec2u(1u));
    if any(id.xy >= size) { return; }
    let input_size = active_size;
    let start = id.xy * 2u;
    // Native mip dimensions round down. Fold the odd edge into the last texel
    // along each axis, including the odd-odd corner and one-texel axes.
    let end = select(min(start + vec2u(2u), input_size), input_size, id.xy == size - vec2u(1u));
    var farthest = 1.0;
    for (var y = start.y; y < end.y; y++) {
        for (var x = start.x; x < end.x; x++) {
            farthest = min(farthest, textureLoad(source, vec2i(i32(x), i32(y)), 0).r);
        }
    }
    textureStore(mip_out, vec2i(id.xy), vec4f(farthest));
}

@compute @workgroup_size(8, 8)
fn reduce_nearest(@builtin(global_invocation_id) id: vec3u) {
    let size = max(active_size / 2u, vec2u(1u));
    if any(id.xy >= size) { return; }
    let input_size = active_size;
    let start = id.xy * 2u;
    // Native mip dimensions round down. Fold the odd edge into the last texel
    // along each axis, including the odd-odd corner and one-texel axes.
    let end = select(min(start + vec2u(2u), input_size), input_size, id.xy == size - vec2u(1u));
    var nearest = 0.0;
    for (var y = start.y; y < end.y; y++) {
        for (var x = start.x; x < end.x; x++) {
            nearest = max(nearest, textureLoad(source, vec2i(i32(x), i32(y)), 0).r);
        }
    }
    textureStore(mip_out, vec2i(id.xy), vec4f(nearest));
}
