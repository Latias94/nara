import package::core::region::ImageRegionUniform;

// For reduction active_rect.zw is the source size. The destination starts at zero.
@group(0) @binding(0) var depth: texture_depth_2d;
@group(0) @binding(1) var depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(2) var source: texture_2d<f32>;
@group(0) @binding(3) var destination: texture_storage_2d<r32float, write>;
@group(0) @binding(4) var<uniform> region: ImageRegionUniform;

@compute @workgroup_size(8, 8)
fn seed(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= region.active_rect.zw) { return; }
    let pixel = id.xy + region.active_rect.xy;
    textureStore(destination, id.xy, vec4f(textureLoad(depth, pixel, 0)));
}

@compute @workgroup_size(8, 8)
fn seed_msaa(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= region.active_rect.zw) { return; }
    let pixel = id.xy + region.active_rect.xy;
    var farthest = 1.0;
    for (var sample = 0u; sample < textureNumSamples(depth_msaa); sample++) {
        farthest = min(farthest, textureLoad(depth_msaa, pixel, sample));
    }
    textureStore(destination, id.xy, vec4f(farthest));
}

@compute @workgroup_size(8, 8)
fn reduce(@builtin(global_invocation_id) id: vec3u) {
    let src_size = region.active_rect.zw;
    let size = max(src_size / 2u, vec2u(1u));
    if any(id.xy >= size) { return; }
    // Native mips floor-halve. Include the odd bottom/right edge in the last cell.
    let lo = id.xy * 2u;
    let hi = select(lo + 2u, src_size, id.xy + 1u == size);
    var farthest = 1.0;
    for (var y = lo.y; y < hi.y; y++) {
        for (var x = lo.x; x < hi.x; x++) {
            farthest = min(farthest, textureLoad(source, vec2u(x, y), 0).r);
        }
    }
    textureStore(destination, id.xy, vec4f(farthest));
}
