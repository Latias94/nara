import package::core::math::{PI, unit};
import package::pbr::ibl::{SKY_HDR, SKY_PROCEDURAL, ibl_sky, procedural_environment, environment_direction};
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

fn atmosphere_color(input: SkyVertex) -> vec4f {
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

@group(0) @binding(2) var background_image: texture_2d<f32>;
@group(0) @binding(3) var background_sampler: sampler;
@group(0) @binding(17) var<uniform> clear_color: vec4f;

// The background module uses the custom binding set, where the stock sky textures are absent.
fn sky_radiance(direction: vec3f, image: texture_2d<f32>, filtering: sampler) -> vec4f {
    if view.counts.y == SKY_HDR {
        return vec4(ibl_sky(direction), 1.0);
    }
    if view.counts.y == SKY_PROCEDURAL {
        let sky = procedural_environment(direction);
        return vec4(sky.rgb * view.environment.x, sky.a);
    }
    let map_direction = environment_direction(direction);
    var u = 0.5;
    if any(map_direction.xz != vec2(0.0)) {
        u += atan2(map_direction.z, map_direction.x) / (2.0 * PI);
    }
    let v = acos(clamp(map_direction.y, -1.0, 1.0)) / PI;
    return vec4(textureSampleLevel(image, filtering, vec2(u, v), 0.0).rgb * view.environment.x, 1.0);
}

fn skybox_color(input: SkyVertex) -> vec4f {
    if view.counts.y == 0u {
        return vec4f(view.sky_color.rgb * (view.environment.x * view.sky_color.a * view.fog.near_center.w), view.sky_color.a);
    }
    let near = view.clip_to_world * vec4f(input.clip, 1.0, 1.0);
    let far = view.clip_to_world * vec4f(input.clip, 0.0, 1.0);
    let ray = unit(far.xyz - near.xyz * (far.w / near.w), view.forward.xyz);
    let color = sky_radiance(ray, background_image, background_sampler);
    return vec4f(color.rgb * (color.a * view.fog.near_center.w), color.a);
}

struct BackgroundPair {
    @location(0) color: vec4f,
    @location(1) surface: vec4f,
};
struct BackgroundTriple {
    @location(0) color: vec4f,
    @location(1) normal: vec4f,
    @location(2) velocity: vec4f,
};

@fragment fn fs_sky(input: SkyVertex) -> @location(0) vec4f {
    return atmosphere_color(input);
}

@fragment fn fs_sky_pair(input: SkyVertex) -> BackgroundPair {
    return BackgroundPair(atmosphere_color(input), vec4f(0.0));
}
@fragment fn fs_sky_triple(input: SkyVertex) -> BackgroundTriple {
    return BackgroundTriple(atmosphere_color(input), vec4f(0.0), vec4f(0.0));
}
@fragment fn fs_box_pair(input: SkyVertex) -> BackgroundPair {
    return BackgroundPair(skybox_color(input), vec4f(0.0));
}
@fragment fn fs_box_triple(input: SkyVertex) -> BackgroundTriple {
    return BackgroundTriple(skybox_color(input), vec4f(0.0), vec4f(0.0));
}
@fragment fn fs_clear_pair() -> BackgroundPair {
    return BackgroundPair(clear_color, vec4f(0.0));
}
@fragment fn fs_clear_triple() -> BackgroundTriple {
    return BackgroundTriple(clear_color, vec4f(0.0), vec4f(0.0));
}
