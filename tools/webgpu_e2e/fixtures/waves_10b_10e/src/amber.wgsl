@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var scene_sampler: sampler;

@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let hdr = textureLoad(scene, vec2i(pixel.xy), 0);
    let amber = hdr.rgb * vec3f(1.40, 0.94, 0.51) + hdr.a * vec3f(0.075, 0.022, 0.0);
    return vec4f(amber, hdr.a);
}
