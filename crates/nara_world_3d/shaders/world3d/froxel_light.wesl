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

@group(1) @binding(0) var<uniform> fog: FogParameters;
@group(1) @binding(1) var medium: texture_3d<f32>;
@group(1) @binding(2) var cloud_map: texture_2d<f32>;
@group(1) @binding(3) var cloud_sampler: sampler;
// Water-2A (P1-2): Optional WorldFieldShared::WATER_CAUSTICS (8/16 sampled tex, Native-6 clean).
@group(1) @binding(4) var water_caustics: texture_2d<f32>;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn sample_water_caustic_focus(surface_xz: vec2f, depth_below: f32) -> f32 {
    if fog.caustics_bounds.z <= 0.0 || fog.waterline_flags.y <= 0.0 {
        return 1.0;
    }
    let uv = fract((surface_xz - fog.caustics_bounds.xy) * fog.caustics_bounds.zw);
    let slices = textureSampleLevel(water_caustics, cloud_sampler, uv, 0.0);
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
    let depth_below = max(fog.water_optics.x - relative.y, 0.0);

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
        // Match water_equilibrium()'s diffuse sky weighting (0.35) and attenuate
        // ambient underwater scatter with depth below the surface so CSM shadows carve
        // crisp volumetric godray contrast.
        let water_sky = fog.sky_zenith.rgb * 0.35;
        incoming = (fog.ambient_sky.rgb + view.ambient.rgb + water_sky * fog.ambient_sky.w)
            * exp(-fog.origin_exposure.xyz * depth_below);
    }
    let local_range = cluster_lights(pixel, relative);
    let count = view.counts.w + local_range.y - local_range.x;
    let cloud = cloud_shadow_visibility(cloud_map, cloud_sampler, fog.cloud_bounds, relative.xz);
    let refr_xz = fog.sky_flags.zw;
    let refr_y = -sqrt(max(1.0 - dot(refr_xz, refr_xz), 0.04));
    let refr_inv_y = 1.0 / max(-refr_y, 0.20);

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
            let downward_trans = exp(-fog.origin_exposure.xyz * (depth_below * refr_inv_y));
            var caustic_focus = 1.0;
            // P2-5: Apply WATER_CAUSTICS strictly to its source directional light.
            if fog.caustics_light_dir.w > 0.5
                && all(abs(light.direction_outer.xyz - fog.caustics_light_dir.xyz) <= vec3f(1e-3))
            {
                let surface_xz = relative.xz - refr_xz * (depth_below * refr_inv_y);
                caustic_focus = sample_water_caustic_focus(surface_xz, depth_below);
            }
            medium_mod = downward_trans * caustic_focus;
        }
        incoming += light.radiance * cookie * medium_mod * (incident.w * visibility * phase);
    }

    let radiance = medium_sample.rgb * incoming + emission_phase.rgb;
    return vec4f(clamp(radiance, vec3f(0.0), vec3f(HALF_FLOAT_MAX)), medium_sample.a);
}
