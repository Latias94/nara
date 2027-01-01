import package::core::region::ImageRegionUniform;
import package::pbr::froxel_lut::{nara_surface_depth_slice, nara_surface_slice_depth};

import package::pbr::atmosphere::{AtmosphereParams, Scattering, atmosphere_diffuse};
import package::pbr::view_lighting::hemisphere_radiance;

struct AerialMedium {
    extinction: vec4f, // Rayleigh RGB and Mie per metre.
    horizon: vec4f, // Angular thresholds, strength and axial froxel limit.
}

struct FogParameters {
    clip_to_relative: mat4x4f,
    relative_to_prev_clip: mat4x4f,
    region: ImageRegionUniform,
    grid: vec4u, // Dimensions and local volume count.
    view_depth_axis: vec4f,
    prev_depth_axis: vec4f,
    origin_exposure: vec4f, // Reserved xyz, linear exposure in w.
    distance: vec4f, // Near, far, slice exponent, log(far / near).
    density: vec4f, // Base density, height falloff, relative base height, extinction scale.
    albedo_phase: vec4f,
    ambient_sky: vec4f,
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    emissive: vec4f,
    temporal: vec4f, // Current and previous jitter, history weight, atlas columns.
    cloud_bounds: vec4f,
    cloud_direction: vec4f,
    atmosphere: AtmosphereParams,
    aerial: AerialMedium,
    sky_flags: vec4f, // Atmospheric background, aerial enabled, sky intensity, reserved.

}

const HALF_FLOAT_MAX: f32 = 65504.0;

// The blend target only has scalar opacity. Use photopic extinction throughout.
fn aerial_transmission(medium: AerialMedium, direction: vec3f, ds: f32) -> f32 {
    let sigma = dot(medium.extinction.rgb, vec3f(0.2126, 0.7152, 0.0722)) + medium.extinction.w;
    if sigma <= 0.0 || ds <= 0.0 { return 1.0; }
    let h = medium.horizon;
    let haze = h.z * (1.0 - smoothstep(h.x, h.y, abs(direction.y)));
    return exp(-sigma * ds * (1.0 + haze));
}

fn aerial_sky(fog: FogParameters, direction: vec3f) -> vec3f {
    let intensity = min(max(fog.sky_flags.z, 0.0), HALF_FLOAT_MAX);
    if fog.sky_flags.x == 0.0 {
        return min(hemisphere_radiance(fog.sky_horizon.rgb, fog.sky_zenith.rgb, direction) * intensity, vec3f(HALF_FLOAT_MAX));
    }
    let sky = fog.atmosphere;
    let scatter = Scattering(sky.rayleigh_mie.xyz,
        sky.rayleigh_mie.w * sky.ground_turbidity.w * (1.0 + sky.appearance.y),
        sky.ozone_anisotropy.xyz, sky.ozone_anisotropy.w);
    let moon_fraction = 0.5 * (1.0 - cos(6.28318530718 * sky.appearance.x));
    return min(atmosphere_diffuse(direction, sky, scatter, moon_fraction) * exp2(sky.appearance.w) * intensity, vec3f(HALF_FLOAT_MAX));
}

struct FogRay {
    base: vec3f,
    per_metre: vec3f,
}

fn ndc_from_uv(uv: vec2f) -> vec2f {
    return uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
}

fn uv_from_ndc(ndc: vec2f) -> vec2f {
    return ndc * vec2f(0.5, -0.5) + 0.5;
}

fn froxel_uv(fog: FogParameters, xy: vec2u) -> vec2f {
    return (vec2f(xy) + 0.5) / vec2f(fog.grid.xy);
}

fn fog_ray(fog: FogParameters, uv: vec2f) -> FogRay {
    let ndc = ndc_from_uv(uv);
    let near = fog.clip_to_relative * vec4f(ndc, 1.0, 1.0);
    // A nonzero reverse-Z sample is finite even with an infinite perspective far plane.
    let second = fog.clip_to_relative * vec4f(ndc, 0.5, 1.0);
    let start = near.xyz / near.w;
    let delta = second.xyz / second.w - start;
    let axis = fog.view_depth_axis.xyz;
    let per_metre = delta / dot(delta, axis);
    return FogRay(start - dot(start, axis) * per_metre, per_metre);
}

fn slice_depth(fog: FogParameters, slice: f32) -> f32 {
    return nara_surface_slice_depth(fog.distance, f32(fog.grid.z), slice);
}

fn depth_slice(fog: FogParameters, depth: f32) -> f32 {
    return nara_surface_depth_slice(fog.distance, f32(fog.grid.z), depth);
}

fn froxel_position(fog: FogParameters, ray: FogRay, slice: u32) -> vec3f {
    return ray.base + ray.per_metre * slice_depth(fog, f32(slice) + fog.temporal.x);
}

fn atlas_from_froxel(fog: FogParameters, cell: vec3u) -> vec2u {
    let columns = u32(fog.temporal.w);
    return cell.xy + fog.grid.xy * vec2u(cell.z % columns, cell.z / columns);
}

fn froxel_from_atlas(fog: FogParameters, texel: vec2u) -> vec3u {
    let tile = texel / fog.grid.xy;
    return vec3u(texel % fog.grid.xy, tile.x + tile.y * u32(fog.temporal.w));
}
