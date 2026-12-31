import package::pbr::bindings::{Light, LocalShadowTile, SPOT, ViewData};
import package::pbr::cluster_grid::cluster_cell;
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::fragment::toward_light_relative;
import package::pbr::shadows::point_shadow_face;
import package::pbr::view_lighting::{comparison_footprint_bias, receiver_plane_slope, shadow_rotation, shadow_sample_offset};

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
    grid.near = vec4f(grid.near.xyz - pbr_view.camera_world_origin.xyz, grid.near.w);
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
    let tile = tiles[index];
    if any(tile.atlas_rect.zw == vec2u(0u)) {
        return 1.0;
    }
    let matrix = tile.world_to_clip;
    let receiver = matrix * vec4f(relative, 1.0);
    if receiver.w <= 0.0 {
        return 1.0;
    }
    let clip_x = vec3f(matrix[0].x, matrix[1].x, matrix[2].x);
    let size = vec2f(tile.atlas_rect.zw);
    let scale = length(clip_x);
    if !(scale > 1e-12) { return 1.0; }
    let inset = min(vec2f(0.55), 0.5 * size);
    let world_texel = (receiver.w / size.x) * (2.0 / scale);
    let no_l = clamp(dot(geometric, toward_light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    var offset_normal = geometric;
    if light.kind == SPOT {
        let axis = light.direction_outer.xyz;
        offset_normal -= axis * dot(offset_normal, axis);
    }
    let settings = light.shadow_filter.xyz;
    let clip = receiver + matrix * vec4f(offset_normal * (0.3 * settings.y * world_texel * grazing), 0.0);
    if clip.w <= 1e-12 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) > vec2f(clip.w)) {
        return 1.0;
    }
    let ndc = clip.xyz / clip.w;
    let sample_center = (ndc.xy * vec2f(0.5, -0.5) + 0.5) * size;
    let clip_z = vec3f(matrix[0].z, matrix[1].z, matrix[2].z);
    let depth_per_texel = (ndc.z + length(clip_z)) * (world_texel / clip.w);
    let slope = receiver_plane_slope(matrix, clip.w, ndc, size, dx, dy, min(4.0 * depth_per_texel, 0.25));
    let bias = settings.x * (ndc.z * 0.0001 + 0.0000001) + comparison_footprint_bias(slope);
    let origin = vec2f(tile.atlas_rect.xy);
    let atlas_size = vec2f(textureDimensions(local_atlas));
    var visibility = 0.0;
    for (var tap = 0u; tap < 9u; tap += 1u) {
        let offset = shadow_sample_offset(tap, 9u, rotation, settings.z);
        let texel = clamp(sample_center + offset, inset, size - inset);
        let depth = clamp(ndc.z + bias + dot(texel - sample_center, slope), 0.0, 1.0);
        visibility += textureSampleCompareLevel(local_atlas, shadow_sampler, (origin + texel) / atlas_size, depth);
    }
    return visibility / 9.0;
}

