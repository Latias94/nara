@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var atlas: texture_storage_2d_array<r32uint, write>;
struct PackParameters {
    // First atlas word, source mip, logical width and height (excluding BC padding).
    address: vec4u,
    // Words per row, packed source channel indices, packing flags, padding.
    packing: vec4u,
}
@group(0) @binding(2) var<uniform> parameters: PackParameters;

@compute @workgroup_size(8, 8)
fn pack(@builtin(global_invocation_id) id: vec3u) {
    let size = vec2u(parameters.packing.x, parameters.address.w);
    if any(id.xy >= size) {
        return;
    }
    let extent = textureDimensions(atlas);
    let linear = parameters.address.x + id.y * size.x + id.x;
    let row = linear / extent.x;
    let flags = parameters.packing.z;
    let wide = (flags & 64u) != 0u;
    let lanes = select(4u, 2u, wide);
    let pixels = (flags >> 7u) & 7u;
    let words = flags >> 10u;
    let components = lanes / pixels;
    var values = vec4f(0.0);
    for (var lane = 0u; lane < lanes; lane++) {
        let x = id.x / words * pixels + lane / components;
        if x < parameters.address.z {
            let component = (id.x % words) * lanes + lane % components;
            let channel = (parameters.packing.y >> (2u * component)) & 3u;
            values[lane] = textureLoad(source, vec2i(i32(x), i32(id.y)), i32(parameters.address.y))[channel];
        }
    }
    let bits = select(8u, 16u, wide);
    let scale = f32((1u << bits) - 1u);
    var packed = 0u;
    for (var lane = 0u; lane < lanes; lane++) {
        packed |= u32(round(clamp(values[lane], 0.0, 1.0) * scale)) << (lane * bits);
    }
    textureStore(atlas, vec2i(i32(linear % extent.x), i32(row % extent.y)), i32(row / extent.y), vec4u(packed));
}
