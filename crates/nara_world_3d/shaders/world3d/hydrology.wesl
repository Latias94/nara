@group(0) @binding(0) var<storage, read> samples: array<vec4f>;
@group(0) @binding(1) var hydrology: texture_storage_2d<rgba16float, write>;

@compute @workgroup_size(8, 8) fn cs_main(@builtin(global_invocation_id) id: vec3u) {
    let extent = textureDimensions(hydrology);
    if all(id.xy < extent) {
        textureStore(hydrology, vec2i(id.xy), clamp(samples[id.y * extent.x + id.x], vec4f(-65504.0), vec4f(65504.0)));
    }
}
