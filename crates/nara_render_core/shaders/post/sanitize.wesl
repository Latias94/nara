const POST_HALF_FLOAT_MAX = 65504.0;

fn sanitize_post_color(color: vec4f, rgb_min: f32) -> vec4f {
    let lower = vec4f(vec3f(rgb_min), 0.0);
    let upper = vec4f(vec3f(POST_HALF_FLOAT_MAX), 1.0);

    // Classify before floating-point operations. NaN becomes zero and infinities saturate
    // to their signed endpoints regardless of the backend's floating-point min/max rules.
    let bits = bitcast<vec4u>(color);
    let magnitude = bits & vec4u(0x7fffffffu);
    let infinity = vec4u(0x7f800000u);
    let endpoint = select(upper, lower, (bits & vec4u(0x80000000u)) != vec4u(0u));
    let replacement = select(vec4f(0.0), endpoint, magnitude == infinity);
    return clamp(select(replacement, color, magnitude < infinity), lower, upper);
}
