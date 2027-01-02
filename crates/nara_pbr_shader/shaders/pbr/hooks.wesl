import package::pbr::bindings::view;
import package::pbr::relative_space::relative_eye;
@if(PBR_TRANSMISSION) import package::pbr::transmission::{active_size, scene_color_image};

struct VertexDisplaceInput {
    local_position: vec3f,
    local_normal: vec3f,
    local_tangent: vec4f,
    camera_relative: vec3f,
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
    instance_color: vec4f,
    time_seconds: f32,
    wind_direction_speed: vec4f,
    // Integrated gust phase in turns, noise tile size, virtual seconds, and turbulence.
    wind_motion: vec4f,
    // World-space periodic wind coordinates, including advection, evaluated without
    // adding a small local vertex offset to a large absolute world position.
    wind_uv: vec2f,
    aux_normal_thickness: vec4f,
    aux_motion_accumulation: vec4f,
    aux_cluster_flags: vec2u,
    // Undisplaced origin and direction columns from the frame being evaluated.
    instance_center_camera_relative: vec3f,
    world_from_local_x: vec3f,
    world_from_local_y: vec3f,
    world_from_local_z: vec3f,
    is_shadow_pass: bool,
    is_previous_frame: bool,
    // Eye relative to the instance origin (w=1), or direction to a distant eye (w=0).
    // Uses the current projection, including local and directional shadow passes.
    projection_eye: vec4f,
};

struct VertexDisplacement {
    // World-axis offset in meters, added to the rebased vertex before projection.
    world_offset: vec3f,
    world_normal: vec3f,
    world_tangent: vec4f,
};

struct SurfaceOverrideInput {
    // Displaced position relative to camera_world_origin, including in shadow passes.
    camera_relative: vec3f,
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
    instance_color: vec4f,
    // Unit vector toward the eye in instance space.
    local_view_direction: vec3f,
    world_from_local_x: vec3f,
    world_from_local_y: vec3f,
    world_from_local_z: vec3f,
};

@if(CUSTOM_SHADOW_COVERAGE)
struct ShadowCoverageInput {
    world_position: vec3f,
    camera_relative: vec3f,
    uv0: vec2f,
    uv1: vec2f,
    vertex_color: vec4f,
    base_color_alpha: f32,
    alpha_cutoff: f32,
    front_facing: bool,
    time_seconds: f32,
    instance_custom: vec4f,
    instance_color: vec4f,
    // Toward the eye for depth, toward the light for shadows.
    local_view_direction: vec3f,
    is_shadow_pass: bool,
};

@if(CUSTOM_SHADOW_COVERAGE)
fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    return input.base_color_alpha;
}

@if(MATERIAL_HOOKS && PBR_LIT)
struct ShadowReceiverInput {
    camera_relative: vec3f,
    world_normal: vec3f,
    local_view_direction: vec3f,
    light_direction: vec3f,
    uv0: vec2f,
    uv1: vec2f,
    uv0_dx: vec2f,
    uv0_dy: vec2f,
    world_from_local: mat3x3f,
};

// World-axis displacement in metres. Only the shadow lookup moves.
@if(MATERIAL_HOOKS && PBR_LIT)
fn shadow_receiver_offset(input: ShadowReceiverInput) -> vec3f {
    return vec3f(0.0);
}

struct SurfaceOverrideOutput {
    base_color: vec4f,
    world_normal: vec3f,
    metallic: f32,
    roughness: f32,
    ao: f32,
    emissive: vec3f,
    alpha_cutoff: f32,
};

struct DirectLightingInput {
    world_position: vec3f,
    world_normal: vec3f,
    geometric_normal: vec3f,
    view_direction: vec3f,
    light_direction: vec3f,
    light_radiance: vec3f,
    shadow_visibility: f32,
    light_kind: u32,
    base_color: vec3f,
    metallic: f32,
    roughness: f32,
    ao: f32,
    uv0: vec2f,
    uv1: vec2f,
    vertex_color: vec4f,
    time_seconds: f32,
    instance_custom: vec4f,
    instance_color: vec4f,
    stock_diffuse: vec3f,
    stock_specular: vec3f,
};

struct DirectLightingOutput {
    diffuse: vec3f,
    specular: vec3f,
};

struct IndirectLightingInput {
    diffuse_irradiance: vec3f,
    specular_radiance: vec3f,
    ao: f32,
    screen_lighting: vec4f,
    world_normal: vec3f,
    view_direction: vec3f,
    base_color: vec3f,
    metallic: f32,
    roughness: f32,
    instance_custom: vec4f,
    instance_color: vec4f,
    time_seconds: f32,
    stock_diffuse: vec3f,
    stock_specular: vec3f,
};

struct IndirectLightingOutput {
    diffuse: vec3f,
    specular: vec3f,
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
    instance_color: vec4f,
    screen_lighting: vec4f,
};

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(vec3f(0.0), input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,
        input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    return DirectLightingOutput(input.stock_diffuse, input.stock_specular);
}

fn indirect_light_custom(input: IndirectLightingInput) -> IndirectLightingOutput {
    return IndirectLightingOutput(input.stock_diffuse, input.stock_specular);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color;
}

fn clamp_scene_color_uv(uv: vec2f) -> vec2f {
    @if(PBR_TRANSMISSION) {
        // A transmission chain starts at the origin even when its capacity matches
        // the full attachment. Plain attachment snapshots retain the viewport offset.
        if textureNumLevels(scene_color_image) > 1u {
            let size = vec2f(textureDimensions(scene_color_image));
            return clamp(uv, 0.5 / size, (vec2f(active_size()) - 0.5) / size);
        }
    }
    return clamp(uv, view.scene_color_bounds.xy, max(view.scene_color_bounds.xy, view.scene_color_bounds.zw));
}
