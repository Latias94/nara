import package::pbr::numeric::{finite_scalar, hdr_output};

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
    // Saturate positive FP16 overflow before division, including Inf / Inf.
    let weight = max(hdr_output(accum.aaa).x, 1.0 / 16777216.0);
    let rgb = hdr_output(hdr_output(accum.rgb) / weight);
    return vec4f(rgb, saturate(1.0 - finite_scalar(revealage, 1.0)));
}

@fragment
fn fs_reactive(@builtin(position) position: vec4f) -> @location(0) f32 {
    return saturate(1.0 - finite_scalar(textureLoad(reveal_tex, vec2i(position.xy), 0).r, 1.0));
}
