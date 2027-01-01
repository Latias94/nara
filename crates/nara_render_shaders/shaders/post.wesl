public struct PostProcessView {
    inv_view_proj: mat4x4f,
    projection_params: vec4f,
    camera_position: vec3f,
    time_seconds: f32,
    sun_direction: vec3f,
    viewport_rect: vec4u,
};

public fn post_pixel(position: vec4f) -> vec2i {
    return vec2i(position.xy);
}

public fn post_viewport_uv(view: PostProcessView, position: vec4f) -> vec2f {
    return (position.xy - vec2f(view.viewport_rect.xy)) / vec2f(max(view.viewport_rect.zw, vec2u(1u)));
}

public fn post_view_z(view: PostProcessView, depth: f32) -> f32 {
    let projection = view.projection_params;
    let bound = 3.402823e38f;
    let infinity = 0x7f800000u;
    if (bitcast<u32>(depth) & 0x7fffffffu) >= infinity ||
        any((bitcast<vec4u>(projection) & vec4u(0x7fffffffu)) >= vec4u(infinity)) {
        return -bound;
    }
    let denominator = depth * projection.z - projection.x;
    let numerator = projection.y - depth * projection.w;
    // Reverse-Z has no finite far plane. Classify both intermediates before division.
    let magnitude = bitcast<vec2u>(vec2f(numerator, denominator)) & vec2u(0x7fffffffu);
    if denominator == 0.0 || any(magnitude >= vec2u(infinity)) { return -bound; }
    // Larger divisors cannot overflow the quotient. Avoid overflowing the guard itself.
    if abs(denominator) <= 1.0 && abs(numerator) >= abs(denominator) * bound {
        return select(bound, -bound, (numerator < 0.0) != (denominator < 0.0));
    }
    return numerator / denominator;
}
