fn vfx_depth_coverage(
    scene_depth: f32,
    fragment: vec3<f32>,
    relative: vec3<f32>,
    softness: f32,
    viewport: vec4<f32>,
    clip_to_relative: mat4x4<f32>,
    depth_axis: vec3<f32>,
) -> f32 {
    // Clear depth is zero. Under reverse Z, greater depth is closer to the viewer.
    if scene_depth <= 0.0 {
        return 1.0;
    }
    if scene_depth > fragment.z {
        return 0.0;
    }
    if softness <= 0.0 {
        return 1.0;
    }
    let viewport_uv = (fragment.xy - viewport.xy) / viewport.zw;
    let ndc = viewport_uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0);
    let surface = clip_to_relative * vec4<f32>(ndc, scene_depth, 1.0);
    if surface.w == 0.0 {
        return 1.0;
    }
    let separation = dot(surface.xyz / surface.w - relative, depth_axis);
    return clamp(separation / softness, 0.0, 1.0);
}
