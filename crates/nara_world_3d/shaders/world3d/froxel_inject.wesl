import package::world3d::froxel_grid::{
    FogParameters, HALF_FLOAT_MAX, fog_ray, froxel_position, froxel_uv,
};

struct LocalVolume {
    relative_to_unit: mat4x4f,
    albedo_density: vec4f,
    emissive_edge: vec4f,
    shape_blend_phase: vec4f,
}

@group(0) @binding(0) var<uniform> fog: FogParameters;
@group(0) @binding(1) var<storage, read> volumes: array<LocalVolume>;
// Scattering and extinction occupy the first block of slices. Emission and the phase
// parameter occupy the second block of the same Rgba16Float volume.
@group(0) @binding(2) var medium: texture_storage_3d<rgba16float, write>;

struct TileMask {
    lo: u32,
    hi: u32,
}

struct VolumeNoise {
    scale_strength: vec4f,
    phase_contrast: vec4f,
    channel_space: vec4u,
}

@group(0) @binding(3) var<storage, read> tile_masks: array<TileMask>;
@group(0) @binding(4) var<storage, read> noise_settings: array<VolumeNoise>;
@group(0) @binding(5) var noise_volume: texture_3d<f32>;
@group(0) @binding(6) var periodic: sampler;

struct Medium {
    scattering: vec3f,
    density: f32,
    emissive: vec3f,
    phase_moment: f32,
}

const LUMA: vec3f = vec3f(0.2126, 0.7152, 0.0722);

fn make_medium(density: f32, albedo: vec3f, emissive: vec3f, phase: f32) -> Medium {
    let scattering = clamp(albedo, vec3f(0.0), vec3f(1.0)) * density;
    return Medium(scattering, density, emissive * density, dot(scattering, LUMA) * phase);
}

fn local_weight(volume: LocalVolume, unit: vec3f) -> f32 {
    let local = abs(unit);
    var radius = max(max(local.x, local.y), local.z);
    if volume.shape_blend_phase.x == 1.0 {
        radius = length(local);
    }
    if radius >= 1.0 {
        return 0.0;
    }
    let edge = volume.emissive_edge.w;
    if edge == 0.0 {
        return 1.0;
    }
    return smoothstep(0.0, edge, 1.0 - radius);
}

@compute @workgroup_size(4, 4, 4)
fn cs_main(@builtin(global_invocation_id) cell: vec3u) {
    if any(cell >= fog.grid.xyz) {
        return;
    }
    let ray = fog_ray(fog, froxel_uv(fog, cell.xy));
    let relative = froxel_position(fog, ray, cell.z);
    let height = clamp(relative.y - fog.density.z, 0.0, 1.0e20);
    // The global air layer terminates at the water surface. Local volumes
    // remain available for underwater emitters and suspended particulates.
    let air_density = fog.density.x * exp(-height * fog.density.y);
    let density = select(air_density, 0.0, fog.medium.water.w > 0.0);
    var combined = make_medium(density, fog.albedo_phase.xyz, fog.emissive.xyz, fog.albedo_phase.w);

    // Extraction keeps the closest volumes. Evaluate the farthest first so a nearby
    // override takes precedence where they overlap.
    let tile = cell / vec3u(8u, 8u, 4u);
    let dims = (fog.grid.xy + 7u) / 8u;
    let tile_idx = tile.x + dims.x * (tile.y + dims.y * tile.z);
    let candidates = tile_masks[tile_idx];
    var word = candidates.hi;
    var base = 32u;
    loop {
        if word == 0u {
            if base == 0u { break; }
            word = candidates.lo;
            base = 0u;
            continue;
        }
        let bit = 31u - countLeadingZeros(word);
        word &= ~(1u << bit);
        let idx = bit + base;
        let volume = volumes[idx];
        let unit = (volume.relative_to_unit * vec4f(relative, 1.0)).xyz;
        let weight = local_weight(volume, unit);
        if weight <= 0.0 {
            continue;
        }
        let blend = volume.shape_blend_phase.y;
        var local_density = volume.albedo_density.w;
        let noise = noise_settings[idx];
        if noise.scale_strength.w > 0.0 {
            let point = select(relative, unit, noise.channel_space.y == 1u);
            let uvw = point * noise.scale_strength.xyz + noise.phase_contrast.xyz;
            let value = textureSampleLevel(noise_volume, periodic, uvw, 0.0)[noise.channel_space.x];
            let modulation = clamp(0.5 + (value - 0.5) * noise.phase_contrast.w, 0.0, 1.0);
            local_density *= mix(1.0, modulation, noise.scale_strength.w);
        }
        let local = make_medium(local_density, volume.albedo_density.xyz,
            volume.emissive_edge.xyz, volume.shape_blend_phase.z);
        if blend == 1.0 {
            combined = Medium(mix(combined.scattering, local.scattering, weight),
                mix(combined.density, local.density, weight), mix(combined.emissive, local.emissive, weight),
                mix(combined.phase_moment, local.phase_moment, weight));
        } else if blend == 2.0 {
            if local.density * weight > combined.density {
                combined = Medium(local.scattering * weight, local.density * weight,
                    local.emissive * weight, local.phase_moment * weight);
            }
        } else {
            combined.scattering += local.scattering * weight;
            combined.density += local.density * weight;
            combined.emissive += local.emissive * weight;
            combined.phase_moment += local.phase_moment * weight;
        }
    }

    // Store the scattering-weighted first angular moment of overlapping media.
    let phase = combined.phase_moment / max(dot(combined.scattering, LUMA), 1.0e-12);
    let scatter_extinction = min(vec4f(combined.scattering, combined.density) * fog.density.w,
        vec4f(HALF_FLOAT_MAX));
    textureStore(medium, cell, scatter_extinction);
    textureStore(medium, cell + vec3u(0u, 0u, fog.grid.z),
        vec4f(min(combined.emissive, vec3f(HALF_FLOAT_MAX)), clamp(phase, -0.9, 0.9)));
}
