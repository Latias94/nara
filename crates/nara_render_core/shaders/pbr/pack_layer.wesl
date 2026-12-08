@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var atlas: texture_storage_2d_array<r32float, write>;
struct PackParameters {
    // First texel of this level, source mip, source channel, logical width.
    address: vec4u,
    // Use the logical height so compressed block padding never enters the atlas.
    height: vec4u,
}
@group(0) @binding(2) var<uniform> parameters: PackParameters;

@compute @workgroup_size(8, 8)
fn pack(@builtin(global_invocation_id) id: vec3u) {
    let size = vec2u(parameters.address.w, parameters.height.x);
    if any(id.xy >= size) {
        return;
    }
    let extent = textureDimensions(atlas);
    let linear = parameters.address.x + id.y * size.x + id.x;
    let row = linear / extent.x;
    let scalar = textureLoad(source, vec2i(id.xy), i32(parameters.address.y))[parameters.address.z];
    textureStore(atlas, vec2i(i32(linear % extent.x), i32(row % extent.y)), i32(row / extent.y), vec4f(scalar));
}
