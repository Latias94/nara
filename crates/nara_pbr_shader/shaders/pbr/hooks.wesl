import package::pbr::bindings::view;

struct VertexDisplaceInput {
    local_position: vec3f,
    local_normal: vec3f,
    local_tangent: vec4f,
    world_position: vec3f,
    world_normal: vec3f,
    world_tangent: vec4f,
    uv0: vec2f,
    uv1: vec2f,
    color: vec4f,
    vertex_index: u32,
    // Draw index shared by the camera and shadow passes.
    instance_index: u32,
    instance_custom: vec4f,
    time_seconds: f32,
    wind_direction_speed: vec4f,
    wind_motion: vec4f,
    // World-space periodic wind coordinates, including advection, evaluated without
    // adding a small local vertex offset to a large absolute world position.
    wind_uv: vec2f,
};

struct VertexDisplacement {
    // World-axis offset in meters, added to the rebased vertex before projection.
    world_offset: vec3f,
    world_normal: vec3f,
    world_tangent: vec4f,
};

struct SurfaceOverrideInput {
    world_position: vec3f,
    world_normal: vec3f,
    geometric_normal: vec3f,
    uv0: vec2f,
    uv1: vec2f,
    vertex_color: vec4f,
    base_color: vec4f,
    metallic: f32,
    roughness: f32,
    ao: f32,
    emissive: vec3f,
    alpha_cutoff: f32,
    front_facing: bool,
    time_seconds: f32,
    instance_custom: vec4f,
};

struct SurfaceOverrideOutput {
    base_color: vec4f,
    world_normal: vec3f,
    metallic: f32,
    roughness: f32,
    ao: f32,
    emissive: vec3f,
    alpha_cutoff: f32,
};

struct LightingCustomInput {
    world_position: vec3f,
    world_normal: vec3f,
    view_direction: vec3f,
    uv0: vec2f,
    uv1: vec2f,
    base_color: vec3f,
    alpha: f32,
    shaded_color: vec3f,
    roughness: f32,
    metallic: f32,
    ao: f32,
    emissive: vec3f,
    screen_uv: vec2f,
    time_seconds: f32,
    instance_custom: vec4f,
    screen_lighting: vec4f,
};

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(vec3f(0.0), input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,
        input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color;
}

fn clamp_scene_color_uv(uv: vec2f) -> vec2f {
    return clamp(uv, view.scene_color_bounds.xy, view.scene_color_bounds.zw);
}
