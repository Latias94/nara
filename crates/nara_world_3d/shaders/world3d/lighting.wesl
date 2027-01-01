import package::pbr::view_lighting::{
    DirectionalCascades, cloud_shadow_visibility, directional_visibility, hemisphere_radiance,
    shadow_rotation,
};
import package::core::math::unit;
import package::pbr::fog_profile::{ViewFog, apply_fog_with};

// Positions, fog, cascade matrices and shadow bounds share the raster origin.
struct WorldView {
    view_proj: mat4x4f,
    eye: vec4f,
    forward: vec4f,
    sun_direction: vec4f,
    sun_radiance: vec4f,
    ambient: vec4f,
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    fog: ViewFog,
    csm: DirectionalCascades,
    caster_direction: vec4f,
    caster_radiance: vec4f,
    cloud_shadow_bounds: vec4f,
    cloud_shadow_direction: vec4f,
}

fn to_eye(view: WorldView, world: vec3f) -> vec3f {
    if view.eye.w == 0.0 {
        return -view.forward.xyz;
    }
    return unit(view.eye.xyz - world, -view.forward.xyz);
}

fn sky_radiance(view: WorldView, direction: vec3f) -> vec3f {
    return hemisphere_radiance(view.sky_horizon.rgb, view.sky_zenith.rgb, direction);
}

fn world_fog(view: WorldView, shaded: vec3f, world: vec3f) -> vec3f {
    return apply_fog_with(shaded, world, view.fog, view.eye, view.forward.xyz);
}

@group(1) @binding(0) var world_csm: texture_depth_2d_array;
@group(1) @binding(1) var world_csm_sampler: sampler_comparison;
@group(1) @binding(3) var world_cloud_shadow: texture_2d<f32>;
@group(1) @binding(4) var world_cloud_shadow_sampler: sampler;
@group(1) @binding(14) var screen_indirect_ao: texture_2d<f32>;
@group(1) @binding(25) var sscs_mask: texture_storage_2d<r32float, read>;

fn world_cloud_visibility(view: WorldView, world: vec3f, toward_light: vec3f) -> f32 {
    if any(abs(toward_light - view.cloud_shadow_direction.xyz) > vec3f(1e-5)) {
        return 1.0;
    }
    return cloud_shadow_visibility(
        world_cloud_shadow,
        world_cloud_shadow_sampler,
        view.cloud_shadow_bounds,
        world.xz,
    );
}

struct WorldVisibility {
    csm: f32,
    contact: f32,
    cloud: f32,
}

fn world_visibility_components_grad(
    view: WorldView,
    world: vec3f,
    normal: vec3f,
    pixel: vec2f,
    dx: vec3f,
    dy: vec3f,
) -> WorldVisibility {
    let cloud = world_cloud_visibility(view, world, view.caster_direction.xyz);
    if view.caster_direction.w == 0.0 {
        return WorldVisibility(1.0, 1.0, cloud);
    }
    let max_pixel = textureDimensions(sscs_mask) - vec2u(1u);
    let contact = textureLoad(sscs_mask, vec2i(min(vec2u(pixel), max_pixel))).r;
    let csm = directional_visibility(world_csm, world_csm_sampler, view.csm, world, normal,
        view.caster_direction.xyz, shadow_rotation(pixel), dx, dy, 16u);
    return WorldVisibility(csm, contact, cloud);
}

fn world_visibility_components(view: WorldView, world: vec3f, normal: vec3f, pixel: vec2f) -> WorldVisibility {
    return world_visibility_components_grad(view, world, normal, pixel, dpdx(world), dpdy(world));
}

fn world_visibility(view: WorldView, world: vec3f, normal: vec3f, pixel: vec2f) -> f32 {
    let visibility = world_visibility_components(view, world, normal, pixel);
    return visibility.contact * visibility.cloud * visibility.csm;
}

fn unshadowed_sun(view: WorldView) -> vec3f {
    if view.caster_direction.w == 2.0 {
        return vec3f(0.0);
    }
    return view.sun_radiance.rgb;
}

fn world_screen_indirect(pixel: vec2f) -> vec4f {
    let max_pixel = textureDimensions(screen_indirect_ao) - vec2u(1u);
    return textureLoad(screen_indirect_ao, vec2i(min(vec2u(pixel), max_pixel)), 0);
}
