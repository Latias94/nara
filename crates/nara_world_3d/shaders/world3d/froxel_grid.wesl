import package::core::region::ImageRegionUniform;
import package::pbr::froxel_lut::{nara_surface_Atmosphere, nara_surface_depth_slice, nara_surface_slice_depth};

import package::pbr::atmosphere::{AtmosphereParams, Scattering, atmosphere_diffuse};
import package::pbr::view_lighting::hemisphere_radiance;

// Clouds store one coverage value. Average transmission after evaluating
// Beer-Lambert independently in each channel.
struct AerialMedium {
    extinction: vec4f,
    horizon: vec4f,
}

fn path_scale(h: vec4f, direction: vec3f) -> f32 {
    return 1.0 + h.z * (1.0 - smoothstep(h.x, max(h.y, h.x + 1e-6), abs(direction.y)));
}

fn aerial_transmission(medium: AerialMedium, direction: vec3f, ds: f32) -> f32 {
    let sigma = medium.extinction.rgb + medium.extinction.w;
    let transmission = exp(-sigma * (max(ds, 0.0) * path_scale(medium.horizon, direction)));
    return dot(transmission, vec3f(1.0 / 3.0));
}

struct FogParameters {
    clip_to_relative: mat4x4f,
    relative_to_prev_clip: mat4x4f,
    region: ImageRegionUniform,
    grid: vec4u, // Dimensions and local volume count.
    view_depth_axis: vec4f,
    prev_depth_axis: vec4f,
    origin_exposure: vec4f, // Water Beer-Lambert sigma_abs in xyz, linear exposure in w.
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
    medium: nara_surface_Atmosphere,
    sky_flags: vec4f, // Atmospheric background, sky intensity, refracted sun xz.
    // Water-2A (offsets 608..944 B)
    water_optics: vec4f, // water_y_rel, sigma_s_water, g_water (0.72), camera_depth
    caustics_bounds: vec4f, // rel_min_x, rel_min_z, inv_size_x, inv_size_z
    caustics_slices: vec4f, // [0.75, 2.25, 6.75, 20.25] m
    waterline_flags: vec4f, // submersion_mode (0/1/2), caustic_shaft_strength, bleed_guard_uv, air_aerial_enabled
    caustics_light_dir: vec4f, // source directional light travel direction (xyz), active flag (w)
    waterline_phi: array<vec4f, 16>,
}

const HALF_FLOAT_MAX: f32 = 65504.0;

fn submersion_mode(fog: FogParameters) -> u32 {
    return u32(round(fog.waterline_flags.x));
}

// Fritsch-Carlson harmonic-mean monotone cubic Hermite matching CPU WaterlineProfile3d::evaluate_phi.
fn waterline_monotone_hermite(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let d0 = p1 - p0;
    let d1 = p2 - p1;
    let d2 = p3 - p2;
    let m1 = select(0.0, 2.0 * d0 * d1 / (d0 + d1), d0 * d1 > 0.0);
    let m2 = select(0.0, 2.0 * d1 * d2 / (d1 + d2), d1 * d2 > 0.0);
    let t2 = t * t;
    let t3 = t2 * t;
    return (2.0 * t3 - 3.0 * t2 + 1.0) * p1
        + (t3 - 2.0 * t2 + t) * m1
        + (-2.0 * t3 + 3.0 * t2) * p2
        + (t3 - t2) * m2;
}

fn evaluate_waterline_phi(fog: FogParameters, uv: vec2f) -> f32 {
    let u = clamp(uv.x, 0.0, 1.0) * 15.0;
    let v = clamp(uv.y, 0.0, 1.0) * 3.0;
    let iu = clamp(i32(floor(u)), 0, 14);
    let fu = u - f32(iu);
    let iv = clamp(i32(floor(v)), 0, 2);
    let fv = v - f32(iv);

    let u0 = u32(clamp(iu - 1, 0, 15));
    let u1 = u32(iu);
    let u2 = u32(clamp(iu + 1, 0, 15));
    let u3 = u32(clamp(iu + 2, 0, 15));

    let c0 = fog.waterline_phi[u0];
    let c1 = fog.waterline_phi[u1];
    let c2 = fog.waterline_phi[u2];
    let c3 = fog.waterline_phi[u3];

    let row = vec4f(
        waterline_monotone_hermite(c0.x, c1.x, c2.x, c3.x, fu),
        waterline_monotone_hermite(c0.y, c1.y, c2.y, c3.y, fu),
        waterline_monotone_hermite(c0.z, c1.z, c2.z, c3.z, fu),
        waterline_monotone_hermite(c0.w, c1.w, c2.w, c3.w, fu),
    );
    let r0 = u32(clamp(iv - 1, 0, 3));
    let r1 = u32(iv);
    let r2 = u32(clamp(iv + 1, 0, 3));
    let r3 = u32(clamp(iv + 2, 0, 3));
    return waterline_monotone_hermite(row[r0], row[r1], row[r2], row[r3], fv);
}

// Unified medium classification shared across inject, light, temporal_integrate, and apply:
// dry Straddling columns (e.g. dry hull or outside finite pool) reject underwater medium,
// and slices rising above the water plane never inject underwater scatter.
fn is_wet_column(fog: FogParameters, uv: vec2f) -> bool {
    let mode = submersion_mode(fog);
    return (mode == 2u) || (mode == 1u && evaluate_waterline_phi(fog, uv) < 0.0);
}

fn is_underwater_cell(fog: FogParameters, uv: vec2f, relative_y: f32) -> bool {
    return is_wet_column(fog, uv) && relative_y < fog.water_optics.x;
}

fn evaluate_waterline_grad(fog: FogParameters, uv: vec2f) -> vec2f {
    let du = 1.0 / 32.0;
    let dv = 1.0 / 12.0;
    let gx = (evaluate_waterline_phi(fog, uv + vec2f(du, 0.0))
        - evaluate_waterline_phi(fog, uv - vec2f(du, 0.0))) / (2.0 * du);
    let gy = (evaluate_waterline_phi(fog, uv + vec2f(0.0, dv))
        - evaluate_waterline_phi(fog, uv - vec2f(0.0, dv))) / (2.0 * dv);
    return vec2f(gx, gy);
}

fn aerial_sky(fog: FogParameters, direction: vec3f) -> vec3f {
    let intensity = min(max(fog.sky_flags.y, 0.0), HALF_FLOAT_MAX);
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

fn water_source_texel(fog: FogParameters) -> vec2u {
    let columns = u32(fog.temporal.w);
    let rows = (fog.grid.z + columns - 1u) / columns;
    return vec2u(0u, rows * fog.grid.y);
}

fn directional_source(fog: FogParameters, per_metre: vec3f, water_source: vec3f, is_wet: bool) -> vec4f {
    if is_wet {
        return vec4f(water_source, length(per_metre));
    }
    if fog.waterline_flags.w <= 0.5 {
        return vec4f(0.0);
    }
    let h = fog.medium.horizon;
    if h.w == 0.0 {
        return vec4f(0.0);
    }
    let direction = normalize(per_metre);
    return vec4f(aerial_sky(fog, direction), length(per_metre) * path_scale(h, direction));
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
    return nara_surface_slice_depth(fog.medium.range, f32(fog.grid.z), slice);
}

fn depth_slice(fog: FogParameters, depth: f32) -> f32 {
    return nara_surface_depth_slice(fog.medium.range, f32(fog.grid.z), depth);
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
