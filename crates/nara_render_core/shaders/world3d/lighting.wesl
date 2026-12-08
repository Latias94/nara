import package::core::math::unit;
import package::pbr::fog_profile::{ViewFog, apply_fog_with};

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
}

fn to_eye(view: WorldView, world: vec3f) -> vec3f {
    if view.eye.w == 0.0 {
        return -view.forward.xyz;
    }
    return unit(view.eye.xyz - world, -view.forward.xyz);
}

fn sky_radiance(view: WorldView, direction: vec3f) -> vec3f {
    return mix(view.sky_horizon.rgb, view.sky_zenith.rgb, clamp(direction.y, 0.0, 1.0));
}

fn world_fog(view: WorldView, shaded: vec3f, world: vec3f) -> vec3f {
    return apply_fog_with(shaded, world, view.fog, view.eye, view.forward.xyz);
}
