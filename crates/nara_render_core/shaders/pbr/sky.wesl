import package::core::math::unit;
import package::pbr::atmosphere::{AtmosphereParams, MAX_SKY_RADIANCE, atmospheric_sky, pixel_disk_filter};
import package::pbr::bindings::view;
import package::post::fullscreen::fullscreen_position;

@group(0) @binding(1) var<uniform> atmosphere: AtmosphereParams;

struct SkyVertex {
    @builtin(position) position: vec4f,
    @location(0) clip: vec2f,
};

@vertex
fn vs_sky(@builtin(vertex_index) vertex: u32) -> SkyVertex {
    let clip = fullscreen_position(vertex);
    return SkyVertex(vec4f(clip, 0.0, 1.0), clip);
}

@fragment
fn fs_sky(input: SkyVertex) -> @location(0) vec4f {
    let near = view.clip_to_world * vec4f(input.clip, 1.0, 1.0);
    let far = view.clip_to_world * vec4f(input.clip, 0.0, 1.0);
    let ray = unit(far.xyz - near.xyz * (far.w / near.w), view.forward.xyz);
    let dx = dpdx(ray);
    let dy = dpdy(ray);
    let texel_angle = max(length(dx), length(dy));
    let sun = pixel_disk_filter(ray, atmosphere.sun, dx, dy, texel_angle);
    let moon = pixel_disk_filter(ray, atmosphere.moon, dx, dy, texel_angle);
    let radiance = atmospheric_sky(ray, atmosphere, texel_angle, sun, moon);
    let lit = min(radiance * min(view.environment.x, MAX_SKY_RADIANCE), vec3f(MAX_SKY_RADIANCE));
    return vec4f(min(lit * view.fog.near_center.w, vec3f(MAX_SKY_RADIANCE)), 1.0);
}
