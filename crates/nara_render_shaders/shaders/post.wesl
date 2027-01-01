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
    let denominator = depth * projection.z - projection.x;
    // At the infinite reverse-Z far plane there is no finite point to reconstruct.
    if denominator == 0.0 { return -3.402823e38; }
    return (projection.y - depth * projection.w) / denominator;
}
