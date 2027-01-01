import package::core::global_shader_params::GlobalShaderParams;

struct nara_motion_view_data {
    current_clip: mat4x4f,
    previous_clip: mat4x4f,
    sky_from_clip: mat4x4f,
    surface_from_clip: mat4x4f,
    clip_to_relative: mat4x4f,
    previous_material_origin: vec4f,
    previous_globals: GlobalShaderParams,
    previous_clip_to_view_depth: vec4f,
    jitter: vec4f,
    first_instance_and_reset: vec4u,
};

@group(0) @binding(18) var<uniform> nara_motion_view: nara_motion_view_data;

fn nara_motion_delta(current_ndc: vec2f, previous_clip: vec4f) -> vec2f {
    // A point now visible can have been behind the previous camera.
    if previous_clip.w <= 0.0 {
        return vec2f(0.0);
    }
    let delta = (current_ndc - previous_clip.xy / previous_clip.w) * vec2f(0.5, -0.5);
    return clamp(delta, vec2f(-65504.0), vec2f(65504.0));
}

fn nara_motion_surface_delta(current_ndc: vec2f, previous_clip: vec4f) -> vec4f {
    let depth = select(previous_clip.w, dot(previous_clip, nara_motion_view.previous_clip_to_view_depth),
        nara_motion_view.first_instance_and_reset.z != 0u);
    if !(depth > 0.0 && previous_clip.w > 0.0) || nara_motion_view.first_instance_and_reset.y != 0u {
        return vec4f(0.0);
    }
    return vec4f(nara_motion_delta(current_ndc, previous_clip), log2(depth), 1.0);
}
