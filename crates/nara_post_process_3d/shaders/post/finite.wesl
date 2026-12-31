// Classify texture data before arithmetic. Comparisons and clamp alone cannot
// reliably reject NaNs on all backends.
fn finite_scalar(value: f32) -> bool {
    return (bitcast<u32>(value) & 0x7fffffffu) < 0x7f800000u;
}

fn finite_pair(value: vec2f) -> bool {
    return all((bitcast<vec2u>(value) & vec2u(0x7fffffffu)) < vec2u(0x7f800000u));
}

fn finite_vector(value: vec4f) -> bool {
    return all((bitcast<vec4u>(value) & vec4u(0x7fffffffu)) < vec4u(0x7f800000u));
}

fn unit_interval(value: f32) -> f32 {
    return saturate(select(0.0, value, finite_scalar(value)));
}
