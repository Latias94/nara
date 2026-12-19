@group(0) @binding(0) var accum_tex: texture_2d<f32>;
@group(0) @binding(1) var reveal_tex: texture_2d<f32>;
@group(0) @binding(2) var oit_sampler: sampler;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let clip = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0))[index];
    return vec4f(clip, 0.0, 1.0);
}

@fragment
fn fs_composite(@builtin(position) position: vec4f) -> @location(0) vec4f {
    // Both attachments span the destination, including split-screen viewport offsets.
    let uv = position.xy / vec2f(textureDimensions(reveal_tex));
    let revealage = textureSampleLevel(reveal_tex, oit_sampler, uv, 0.0).r;
    if revealage >= 0.9999 {
        discard;
    }
    let accum = textureSampleLevel(accum_tex, oit_sampler, uv, 0.0);
    // Match the weight scale in oit_accum, including for distant thin layers.
    let rgb = accum.rgb / max(accum.a, 1e-5 / 1024.0);
    return vec4f(clamp(rgb, vec3f(-65504.0), vec3f(65504.0)), 1.0 - revealage);
}
