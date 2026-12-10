import package::pbr::bindings::{Light, ViewData};
import package::pbr::cookie_projection::cookie_modulation;
import package::world3d::lighting::{WorldView, unshadowed_sun, world_cloud_shadow_sampler};

@group(1) @binding(5) var world_cookie_atlas: texture_2d_array<f32>;
@group(1) @binding(6) var<uniform> world_cookie_view: ViewData;
@group(1) @binding(7) var<storage, read> world_cookie_lights: array<Light>;

struct DirectionalRadiance {
    sun: vec3f,
    caster: vec3f,
}

fn world_directional_radiance(view: WorldView, relative: vec3f, dx: vec3f, dy: vec3f) -> DirectionalRadiance {
    let footprint = mat3x3f(dx, dy, vec3f(0.0));
    var sun = unshadowed_sun(view);
    if view.caster_direction.w != 2.0 && world_cookie_view.counts.w > 0u {
        sun *= cookie_modulation(world_cookie_lights[0], relative, footprint,
            world_cookie_atlas, world_cloud_shadow_sampler);
    }
    var caster = view.caster_radiance.rgb;
    if view.caster_direction.w != 0.0 && world_cookie_view.counts.z > 0u {
        caster *= cookie_modulation(world_cookie_lights[world_cookie_view.counts.z - 1u],
            relative, footprint, world_cookie_atlas, world_cloud_shadow_sampler);
    }
    return DirectionalRadiance(sun, caster);
}
