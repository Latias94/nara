@group(0) @binding(0) var prior_color: texture_2d<f32>;
@group(0) @binding(1) var multisampled_depth: texture_depth_multisampled_2d;
@group(0) @binding(2) var<uniform> clear_color_uniform: vec4f;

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
    return max(
        max(textureLoad(multisampled_depth, texel, 0), textureLoad(multisampled_depth, texel, 1)),
        max(textureLoad(multisampled_depth, texel, 2), textureLoad(multisampled_depth, texel, 3)),
    );
}
