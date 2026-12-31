import package::core::scattering::henyey_greenstein;
import package::pbr::bindings::{DIRECTIONAL, lights, view, cluster_words};
import package::pbr::clusters::clustered_light_index;
import package::pbr::cluster_grid::cluster_cell;
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::fragment::toward_light_relative;
import package::pbr::gi::lightmap_array;
import package::pbr::reflections::ibl_sampler;
import package::pbr::shadows::{directional_shadow_single, local_shadow_single};
import package::pbr::view_lighting::{cloud_shadow_visibility, hemisphere_radiance};
import package::post::fullscreen::fullscreen_position;
import package::world3d::froxel_grid::{
    FogParameters, HALF_FLOAT_MAX, fog_ray, froxel_from_atlas, froxel_position, froxel_uv, slice_depth,
};

@group(1) @binding(0) var<uniform> fog: FogParameters;
@group(1) @binding(1) var medium: texture_3d<f32>;
@group(1) @binding(2) var cloud_map: texture_2d<f32>;
@group(1) @binding(3) var cloud_sampler: sampler;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let cell = froxel_from_atlas(fog, vec2u(position.xy));
    if cell.z >= fog.grid.z {
        return vec4f(0.0);
    }
    let medium_sample = textureLoad(medium, cell, 0);
    let emission_phase = textureLoad(medium, cell + vec3u(0u, 0u, fog.grid.z), 0);
    if all(medium_sample.rgb == vec3f(0.0)) {
        return vec4f(emission_phase.rgb, medium_sample.a);
    }

    let uv = froxel_uv(fog, cell.xy);
    let ray = fog_ray(fog, uv);
    let relative = froxel_position(fog, ray, cell.z);
    // Offsets within the 3D fog grid avoid derivatives across packed slice boundaries.
    let step = 1.0 / vec2f(fog.grid.xy);
    let next_x = fog_ray(fog, uv + vec2f(step.x, 0.0));
    let next_y = fog_ray(fog, uv + vec2f(0.0, step.y));
    let span = slice_depth(fog, f32(cell.z + 1u)) - slice_depth(fog, f32(cell.z));
    let footprint = mat3x3f(froxel_position(fog, next_x, cell.z) - relative,
        froxel_position(fog, next_y, cell.z) - relative, ray.per_metre * span);
    let direction = normalize(ray.per_metre);

    let pixel = fog.viewport.xy + uv * fog.viewport.zw;
    let sky = hemisphere_radiance(fog.sky_horizon.rgb, fog.sky_zenith.rgb, direction);
    var incoming = fog.ambient_sky.rgb + view.ambient.rgb + sky * fog.ambient_sky.w;
    var local_range = vec2u(0u);
    if view.counts.x != view.counts.w {
        var grid = view.cluster;
        grid.near = vec4f(grid.near.xyz - fog.origin_exposure.xyz, grid.near.w);
        let index = cluster_cell(pixel, relative, grid);
        local_range = vec2u(cluster_words[index], cluster_words[index + 1u]);
    }
    let count = view.counts.w + local_range.y - local_range.x;
    let cloud = cloud_shadow_visibility(cloud_map, cloud_sampler, fog.cloud_bounds, relative.xz);
    for (var visit = 0u; visit < count; visit += 1u) {
        let index = clustered_light_index(visit, local_range.x);
        let light = lights[index];
        let incident = toward_light_relative(light, relative);
        if incident.w <= 0.0 {
            continue;
        }
        var visibility = 1.0;
        if view.counts.z == index + 1u {
            visibility = directional_shadow_single(relative, incident.xyz, light.shadow_filter.xyz);
        } else if light.shadow_base != 0u {
            visibility = local_shadow_single(light, relative);
        }
        if light.kind == DIRECTIONAL && all(abs(light.direction_outer.xyz - fog.cloud_direction.xyz) <= vec3f(1.0e-5)) {
            visibility *= cloud;
        }
        let phase = henyey_greenstein(dot(incident.xyz, direction), emission_phase.w);
        let cookie = cookie_modulation(light, relative, footprint, lightmap_array, ibl_sampler);
        incoming += light.radiance * cookie * (incident.w * visibility * phase);
    }

    let radiance = medium_sample.rgb * incoming + emission_phase.rgb;
    return vec4f(clamp(radiance, vec3f(0.0), vec3f(HALF_FLOAT_MAX)), medium_sample.a);
}
