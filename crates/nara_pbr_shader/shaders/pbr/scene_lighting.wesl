import package::pbr::bindings::{Light, LocalShadowTile, SPOT, ViewData};
import package::pbr::cluster_grid::cluster_cell;
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::fragment::toward_light_relative;
import package::pbr::shadows::{point_shadow_face, sample_local_shadow};
import package::pbr::view_lighting::shadow_rotation;

// Stock lean PBR view resources. Extension pipelines reserve group 3 for scene lighting.
@group(3) @binding(0) var<uniform> pbr_view: ViewData;
@group(3) @binding(1) var<storage, read> lights: array<Light>;
@group(3) @binding(5) var shadow_sampler: sampler_comparison;
@group(3) @binding(7) var local_atlas: texture_depth_2d;
@group(3) @binding(8) var<storage, read> tiles: array<LocalShadowTile>;
@group(3) @binding(12) var ibl_sampler: sampler;
@group(3) @binding(13) var<storage, read> cluster_words: array<u32>;
@group(3) @binding(15) var lightmap_array: texture_2d_array<f32>;

struct SceneLightingSurface {
    relative: vec3f,
    geometric_normal: vec3f,
    dx: vec3f,
    dy: vec3f,
    rotation: f32,
}

struct SceneLightIncident {
    direction: vec3f,
    radiance: vec3f,
}

fn scene_lighting_surface(pixel: vec2f, relative: vec3f, geometric_normal: vec3f) -> SceneLightingSurface {
    return SceneLightingSurface(relative, geometric_normal, dpdx(relative), dpdy(relative), shadow_rotation(pixel));
}

fn scene_cluster_cell(pixel: vec2f, relative: vec3f) -> u32 {
    var grid = pbr_view.cluster;
    grid.near = vec4f(pbr_view.fog.near_center.xyz, grid.near.w);
    return cluster_cell(pixel, relative, grid);
}

fn scene_local_range(pixel: vec2f, relative: vec3f) -> vec2u {
    if pbr_view.counts.x <= pbr_view.counts.w {
        return vec2u(0u);
    }
    let cell = scene_cluster_cell(pixel, relative);
    return vec2u(cluster_words[cell], cluster_words[cell + 1u]);
}

fn scene_local_light(word: u32, surface: SceneLightingSurface) -> SceneLightIncident {
    let light = lights[cluster_words[word]];
    let incident = toward_light_relative(light, surface.relative);
    if incident.w <= 0.0 {
        return SceneLightIncident(incident.xyz, vec3f(0.0));
    }
    var visibility = incident.w;
    if light.shadow_base != 0u {
        visibility *= scene_local_visibility(light, surface.relative, surface.geometric_normal,
            incident.xyz, surface.rotation, surface.dx, surface.dy);
    }
    let footprint = mat3x3f(surface.dx, surface.dy, vec3f(0.0));
    let cookie = cookie_modulation(light, surface.relative, footprint, lightmap_array, ibl_sampler);
    return SceneLightIncident(incident.xyz, light.radiance * cookie * visibility);
}

fn scene_local_visibility(light: Light, relative: vec3f, geometric: vec3f, toward_light: vec3f,
        rotation: f32, dx: vec3f, dy: vec3f) -> f32 {
    var index = light.shadow_base - 1u;
    if light.kind != SPOT {
        index += point_shadow_face(relative - light.position_range.xyz);
    }
    if index >= arrayLength(&tiles) {
        return 1.0;
    }
    return sample_local_shadow(local_atlas, shadow_sampler, tiles[index], light, relative, geometric,
        toward_light, rotation, dx, dy, false);
}
