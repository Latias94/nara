@group(3) @binding(4) var diagnostic_layers: texture_2d_array<f32>;
@group(3) @binding(5) var diagnostic_sampler: sampler;

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let count = i32(textureNumLayers(diagnostic_layers));
    let page = input.time_seconds * 0.65;
    let layer = i32(floor(page)) % count;
    let blend = smoothstep(0.63, 1.0, fract(page));
    let first = textureSampleLevel(diagnostic_layers, diagnostic_sampler, input.uv0, layer, 0.0).rgb;
    let next = textureSampleLevel(diagnostic_layers, diagnostic_sampler, input.uv0, (layer + 1) % count, 0.0).rgb;
    let signal = mix(first, next, blend);
    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,
        input.roughness, input.ao, signal * 1.65, input.alpha_cutoff);
}
