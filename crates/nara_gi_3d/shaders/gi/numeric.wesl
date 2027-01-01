// Classify before floating-point comparisons or min/max, which can hide NaNs.
fn finite(value: f32) -> bool {
    return (bitcast<u32>(value) & 0x7fffffffu) < 0x7f800000u;
}

fn finite_channels(value: vec4f) -> vec4<bool> {
    return (bitcast<vec4u>(value) & vec4u(0x7fffffffu)) < vec4u(0x7f800000u);
}

fn radiance_rgb(value: vec3f) -> vec3f {
    let clean = select(vec3f(0.0), value, finite_channels(vec4f(value, 0.0)).xyz);
    return clamp(clean, vec3f(0.0), vec3f(65504.0));
}

// Guard distant secondary views and external world-space TLAS rays against f32 self-intersection.
fn ray_min_distance(origin: vec3f, bias: f32) -> f32 {
    let mag = max(abs(origin.x), max(abs(origin.y), abs(origin.z)));
    return max(bias, mag * 1e-5);
}
