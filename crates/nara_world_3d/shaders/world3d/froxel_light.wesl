import package::core::scattering::henyey_greenstein;
import package::pbr::bindings::{DIRECTIONAL, lights, view};
import package::pbr::ibl::diffuse_environment;
import package::core::math::PI;
import package::pbr::clusters::{cluster_lights, clustered_light_index};
import package::pbr::cookie_projection::cookie_modulation;
import package::pbr::fragment::toward_light_relative;
import package::pbr::gi::lightmap_array;
import package::pbr::reflections::ibl_sampler;
import package::pbr::shadows::{directional_shadow_single, local_shadow_single};
import package::pbr::view_lighting::{cloud_shadow_visibility, hemisphere_radiance};
import package::post::fullscreen::fullscreen_position;
import package::world3d::froxel_grid::{
    FogParameters, HALF_FLOAT_MAX, fog_ray, froxel_from_atlas, froxel_position, froxel_uv,
    is_underwater_cell, slice_depth, submersion_mode, water_source_texel,
};

struct FroxelCausticsBasis {
    // Linear row 0 of water_local_from_rel in .xyz, inv_tile_size_m in .w.
    local_x_inv_tile: vec4f,
    // Linear row 1 of water_local_from_rel in .xyz, world_meters_per_local_y in .w.
    local_y_scale: vec4f,
    // Linear row 2 of water_local_from_rel in .xyz, origin_in_local.y in .w.
    local_z_origin_y: vec4f,
    // Orthonormal world-space Snell-refracted light direction in .xyz, inv_neg_cos_t in .w.
    refracted_world_inv_cos: vec4f,
    // f64-reduced periodic tile phase in .xy, active basis flag in .z.
    tile_phase_active: vec4f,
}

@group(1) @binding(0) var<uniform> fog: FogParameters;
@group(1) @binding(1) var medium: texture_3d<f32>;
@group(1) @binding(2) var cloud_map: texture_2d<f32>;
@group(1) @binding(3) var cloud_sampler: sampler;
// Water-2A (P1-2): Optional WorldFieldShared::WATER_CAUSTICS (8/16 sampled tex, Native-6 clean).
@group(1) @binding(4) var water_caustics: texture_2d<f32>;
@group(1) @binding(5) var caustics_sampler: sampler;
@group(1) @binding(6) var<uniform> caustics_basis: FroxelCausticsBasis;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn sample_water_caustic_focus(entry_rel: vec3f, depth_below: f32) -> f32 {
    let inv_tile = caustics_basis.local_x_inv_tile.w;
    if inv_tile <= 0.0 || fog.waterline_flags.y <= 0.0 || caustics_basis.tile_phase_active.z <= 0.5 {
        return 1.0;
    }
    let entry_local_delta_xz = vec2f(
        dot(caustics_basis.local_x_inv_tile.xyz, entry_rel),
        dot(caustics_basis.local_z_origin_y.xyz, entry_rel),
    );
    let uv = entry_local_delta_xz * inv_tile + caustics_basis.tile_phase_active.xy;
    let slices = textureSampleLevel(water_caustics, caustics_sampler, uv, 0.0);
    let d0 = fog.caustics_slices.x;
    let d1 = fog.caustics_slices.y;
    let d2 = fog.caustics_slices.z;
    let d3 = fog.caustics_slices.w;
    var focus = 1.0;
    if depth_below <= d0 {
        focus = mix(1.0, slices.x, smoothstep(0.0, d0, depth_below));
    } else if depth_below <= d1 {
        let t = log(depth_below / d0) / max(log(d1 / d0), 1e-5);
        focus = mix(slices.x, slices.y, clamp(t, 0.0, 1.0));
    } else if depth_below <= d2 {
        let t = log(depth_below / d1) / max(log(d2 / d1), 1e-5);
        focus = mix(slices.y, slices.z, clamp(t, 0.0, 1.0));
    } else {
        let t = log(min(depth_below, d3) / d2) / max(log(d3 / d2), 1e-5);
        focus = mix(slices.z, slices.w, clamp(t, 0.0, 1.0));
    }
    return mix(1.0, focus, fog.waterline_flags.y);
}

// Evaluate once at the point directly above the camera. Baked SH already
// includes cosine convolution / PI. Match water_diffuse(up) for procedural skies.
fn water_equilibrium() -> vec3f {
    let up = vec3f(0.0, 1.0, 0.0);
    let surface = up * max(fog.water_optics.x, 0.0);
    var sky = fog.sky_zenith.rgb * 0.35;
    if view.counts.y != 0u {
        sky = diffuse_environment(up) * select(1.0, 0.35, view.counts.y == 2u);
    }
    var incident = view.ambient.rgb + sky;
    for (var i = 0u; i < view.counts.w; i++) {
        let light = lights[i];
        let toward = -light.direction_outer.xyz;
        var visibility = 1.0;
        if view.counts.z == i + 1u {
            visibility = directional_shadow_single(surface, toward, light.shadow_filter.xyz);
        }
        if all(abs(light.direction_outer.xyz - fog.cloud_direction.xyz) <= vec3f(1e-5)) {
            visibility *= cloud_shadow_visibility(cloud_map, cloud_sampler, fog.cloud_bounds, surface.xz);
        }
        let cookie = cookie_modulation(light, surface, mat3x3f(), lightmap_array, ibl_sampler);
        incident += light.radiance * cookie * (visibility * max(toward.y, 0.0) / PI);
    }
    return clamp(fog.medium.water.rgb * incident, vec3f(0.0), vec3f(HALF_FLOAT_MAX));
}

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let mode = submersion_mode(fog);
    if mode != 0u && all(vec2u(position.xy) == water_source_texel(fog)) {
        return vec4f(water_equilibrium(), 1.0);
    }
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
    let below_water = is_underwater_cell(fog, uv, relative.y);
    let local_y = dot(caustics_basis.local_y_scale.xyz, relative) + caustics_basis.local_z_origin_y.w;
    let depth_below = select(
        max(fog.water_optics.x - relative.y, 0.0),
        max(-local_y * caustics_basis.local_y_scale.w, 0.0),
        caustics_basis.tile_phase_active.z > 0.5,
    );

    // Offsets within the 3D fog grid avoid derivatives across packed slice boundaries.
    let step = 1.0 / vec2f(fog.grid.xy);
    let next_x = fog_ray(fog, uv + vec2f(step.x, 0.0));
    let next_y = fog_ray(fog, uv + vec2f(0.0, step.y));
    let span = slice_depth(fog, f32(cell.z + 1u)) - slice_depth(fog, f32(cell.z));
    let footprint = mat3x3f(froxel_position(fog, next_x, cell.z) - relative,
        froxel_position(fog, next_y, cell.z) - relative, ray.per_metre * span);
    let direction = normalize(ray.per_metre);

    let pixel = vec2f(fog.region.active_rect.xy) + uv * vec2f(fog.region.active_rect.zw);
    let sky = hemisphere_radiance(fog.sky_horizon.rgb, fog.sky_zenith.rgb, direction);
    var incoming = fog.ambient_sky.rgb + view.ambient.rgb + sky * fog.ambient_sky.w;
    if below_water {
        // Match water_equilibrium()'s diffuse sky weighting without injecting air-fog's
        // synthetic ambient_inscatter floor so unlit night water decays to true zero and
        // never retains daytime history via temporal reprojection.
        var water_sky = fog.sky_zenith.rgb * 0.35;
        if view.counts.y != 0u {
            water_sky = diffuse_environment(vec3f(0.0, 1.0, 0.0))
                * select(1.0, 0.35, view.counts.y == 2u);
        }
        incoming = (view.ambient.rgb + water_sky * fog.ambient_sky.w)
            * exp(-fog.origin_exposure.xyz * depth_below);
    }
    let local_range = cluster_lights(pixel, relative);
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
        var phase = henyey_greenstein(dot(incident.xyz, direction), emission_phase.w);
        if below_water && light.kind == DIRECTIONAL {
            // Petzold-inspired two-lobe aquatic phase: strong Mie forward lobe + gentle
            // isotropic scatter so volumetric caustic shafts read across view angles.
            phase = 0.82 * phase + 0.18 * (0.25 / PI);
        }
        let cookie = cookie_modulation(light, relative, footprint, lightmap_array, ibl_sampler);
        var medium_mod = vec3f(1.0);
        if below_water && light.kind == DIRECTIONAL {
            let is_caustics_source = fog.caustics_light_dir.w > 0.5
                && all(abs(light.direction_outer.xyz - fog.caustics_light_dir.xyz) <= vec3f(1e-3));
            let cos_i = clamp(-normalize(light.direction_outer.xyz).y, 0.0, 1.0);
            let default_inv_cos = 1.0 / max(sqrt(max(1.0 - 0.5625 * (1.0 - cos_i * cos_i), 0.04)), 0.20);
            let inv_cos = select(
                default_inv_cos,
                caustics_basis.refracted_world_inv_cos.w,
                is_caustics_source && caustics_basis.tile_phase_active.z > 0.5,
            );
            let path_len = depth_below * inv_cos;
            let downward_trans = exp(-fog.origin_exposure.xyz * path_len);
            var caustic_focus = 1.0;
            // P2-5: Apply WATER_CAUSTICS strictly to its source directional light.
            if is_caustics_source {
                let entry_rel = relative - caustics_basis.refracted_world_inv_cos.xyz * path_len;
                caustic_focus = sample_water_caustic_focus(entry_rel, depth_below);
            }
            medium_mod = downward_trans * caustic_focus;
        }
        incoming += light.radiance * cookie * medium_mod * (incident.w * visibility * phase);
    }

    let radiance = medium_sample.rgb * incoming + emission_phase.rgb;
    return vec4f(clamp(radiance, vec3f(0.0), vec3f(HALF_FLOAT_MAX)), medium_sample.a);
}
