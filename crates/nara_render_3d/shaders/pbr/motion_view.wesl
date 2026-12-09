struct nara_motion_view_data {
    current_clip: mat4x4f,
    previous_clip: mat4x4f,
    sky_from_clip: mat4x4f,
    previous_origin: vec4f,
    previous_wind: vec4f,
    previous_wind_motion: vec4f,
    previous_wind_uv: vec4f,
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
