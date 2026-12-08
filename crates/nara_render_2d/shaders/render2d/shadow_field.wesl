import package::render2d::lighting_data::lighting;

@group(0) @binding(0) var<storage, read> rasterized: array<vec4<f32>>;
@group(0) @binding(3) var destination: texture_storage_2d<rgba32float, write>;
@group(0) @binding(4) var previous: texture_2d<f32>;
@group(0) @binding(5) var<uniform> jump: u32;
@group(0) @binding(6) var sdf: texture_storage_2d<r32float, write>;

@compute @workgroup_size(8, 8)
fn seed(@builtin(global_invocation_id) invocation: vec3<u32>) {
    let extent = lighting.field_extent;
    if any(invocation.xy >= extent) {
        return;
    }
    let index = invocation.y * extent.x + invocation.x;
    textureStore(destination, vec2<i32>(invocation.xy), rasterized[index]);
}

@compute @workgroup_size(8, 8)
fn flood(@builtin(global_invocation_id) invocation: vec3<u32>) {
    let extent = vec2<i32>(lighting.field_extent);
    let pixel = vec2<i32>(invocation.xy);
    if any(pixel >= extent) {
        return;
    }
    var best = textureLoad(previous, pixel, 0);
    let inside = best.w;
    let p = vec2<f32>(pixel) + 0.5;
    let texel = lighting.field.zw;
    let initial = (best.xy - p) * texel;
    var distance = select(3.402823e38, dot(initial, initial), best.z > 0.0);
    for (var y = -1; y <= 1; y += 1) {
        for (var x = -1; x <= 1; x += 1) {
            let neighbor = pixel + vec2(x, y) * i32(jump);
            if any(neighbor < vec2(0)) || any(neighbor >= extent) {
                continue;
            }
            let candidate = textureLoad(previous, neighbor, 0);
            let delta = (candidate.xy - p) * texel;
            let squared = dot(delta, delta);
            if candidate.z > 0.0 && squared < distance {
                best = candidate;
                distance = squared;
            }
        }
    }
    textureStore(destination, pixel, vec4(best.xyz, inside));
}

@compute @workgroup_size(8, 8)
fn evaluate(@builtin(global_invocation_id) invocation: vec3<u32>) {
    let extent = lighting.field_extent;
    if any(invocation.xy >= extent) {
        return;
    }
    let pixel = vec2<i32>(invocation.xy);
    let seed = textureLoad(previous, pixel, 0);
    let texel = lighting.field.zw;
    var distance = length(vec2<f32>(extent) * texel);
    if seed.z > 0.0 {
        distance = length((seed.xy - vec2<f32>(pixel) - 0.5) * texel);
    }
    let signed_distance = select(distance, -distance, seed.w > 0.0);
    textureStore(sdf, pixel, vec4(signed_distance, 0.0, 0.0, 0.0));
}
