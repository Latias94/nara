@group(0) @binding(0) var prior_color: texture_2d<f32>;
@group(0) @binding(1) var multisampled_depth: texture_depth_multisampled_2d;
@group(0) @binding(2) var<uniform> clear_color_uniform: vec4f;
@group(0) @binding(3) var multisampled_mask: texture_multisampled_2d<f32>;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let position = vec2f(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4f(position * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_color(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureLoad(prior_color, vec2i(position.xy), 0);
}

@fragment
fn fs_clear_color() -> @location(0) vec4f {
    return clear_color_uniform;
}

@fragment
fn fs_clear_outline() -> @location(0) vec4f {
    return vec4f(0.0);
}

@fragment
fn fs_clear_depth() -> @builtin(frag_depth) f32 {
    return 0.0;
}

@fragment
fn fs_depth(@builtin(position) position: vec4f) -> @builtin(frag_depth) f32 {
    let texel = vec2i(position.xy);
    // Reverse Z: closest covered sample wins when testing a single-sampled overlay.
    var closest = 0.0;
    for (var sample = 0u; sample < textureNumSamples(multisampled_depth); sample += 1u) {
        closest = max(closest, textureLoad(multisampled_depth, texel, i32(sample)));
    }
    return closest;
}

@fragment
fn fs_resolve_min_mask(@builtin(position) position: vec4f) -> @location(0) f32 {
    let texel = vec2i(position.xy);
    var result = 1.0;
    for (var sample = 0u; sample < textureNumSamples(multisampled_mask); sample += 1u) {
        result = min(result, textureLoad(multisampled_mask, texel, i32(sample)).r);
    }
    return result;
}
