import package::core::region::{ImageRegionUniform, region_clamp_texel, region_clamp_uv, region_is_in_bounds};
@if(!WATER_REACTIVE) import package::pbr::cluster_grid::cluster_table_start;
import package::core::math::{PI, unit};
@if(!WATER_REACTIVE) import package::pbr::bindings::Light;
import package::pbr::brdf::fresnel;
@if(!WATER_REACTIVE) import package::pbr::cookie_projection::cookie_modulation;
@if(!WATER_REACTIVE) import package::pbr::fog_profile::{fog_path, fog_scattering};
import package::pbr::relative_space::relative_eye;
@if(!WATER_REACTIVE) import package::pbr::irradiance::{IRRADIANCE_TERMS, irradiance_basis};
@if(!WATER_REACTIVE) import package::pbr::reflection_probe::{
    ProbeData, REFLECTION_PROBE_WORDS, box_project, decode_reflection_probe, probe_center_word_index, reflection_probe_weight,
};
@if(!WATER_REACTIVE) import package::pbr::scene_lighting::{ibl_sampler, lightmap_array, lights, pbr_view,
    cluster_words, scene_cluster_cell, scene_lighting_surface, scene_local_light, scene_local_range};
@if(!WATER_REACTIVE) import package::pbr::view_lighting::{
    DirectionalCascades, cloud_shadow_visibility, directional_visibility, hemisphere_radiance, shadow_rotation,
};
@if(!WATER_REACTIVE) import package::world3d::lighting::{
    world_cloud_shadow, world_cloud_shadow_sampler, world_csm, world_csm_sampler,
};

@if(WATER_REACTIVE)
struct ReactiveView {
    world_to_clip: mat4x4f,
    clip_to_world: mat4x4f,
    forward_exposure: vec4f,
    sun_direction: vec4f,
    sun_radiance: vec4f,
}

struct WaterExclusion {
    row_x: vec4f,
    row_y: vec4f,
    row_z: vec4f,
    half_size: vec4f, // Local half extents and shape kind (0=Box, 1=Cylinder, 2=Hull).
    hull_a: vec4f,    // (half_length, half_beam, keel_y, deck_y)
    hull_b: vec4f,    // (bow_power, stern_power, transom_ratio, wall_inset)
}

@if(WATER_HOOK)
struct WaterSurfaceInput {
    world_pos: vec3f, // Absolute coordinates for world-anchored material patterns only.
    camera_relative: vec3f,
    normal: vec3f,
    view_dir: vec3f,
    water_depth: f32,
    foam_mask: f32,
    fresnel: f32,
    refraction_rgb: vec3f,
    reflection_rgb: vec3f,
    base_color: vec3f,
    time: f32,
    custom_params: vec4f,
}

@if(WATER_HOOK)
fn water_surface(input: WaterSurfaceInput) -> vec3f {
    return input.base_color;
}

struct Water {
    relative_from_local: mat4x4f,
    normal_from_local: mat3x3f,
    world_normal_to_view: mat3x3f,
    region: ImageRegionUniform,
    attachment: vec4f, // Dimensions and inverse dimensions.
    geometry: vec4f, // XZ size, subdivisions, amplitude.
    phase: vec4f, // Three phases at the lattice anchor and the base wave number.
    band_phase: array<vec4f, 3>,
    ring_anchors: array<vec4f, 10>,
    shore_phase: vec4f,
    caustic_phase: vec4f,
    detail_phase: vec4f,
    shallow: vec4f,
    deep: vec4f,
    absorption: vec4f,
    foam: vec4f, // RGB and contact depth.
    optical: vec4f, // Refraction strength, F0, roughness, planar reflection available.
    subsurface: vec4f,
    ocean: vec4f, // Inverse patch sizes and whitecap strength.
    wave: vec4f, // Jacobian threshold, clock, caustic strength and FFT resolution.
    clipmap: vec4f, // Local camera XZ, smallest grid step and outer radius.
    foam_region: vec4f,
    control: vec4u, // FFT mode, foam layer, interactor count and clipmap ring count.
    reflection: vec4f, // SSR strength, producer linear exposure and hydrology height offset.
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    cloud_shadow_bounds: vec4f,
    cloud_shadow_direction: vec4f,
    hydrology: vec4f,
    origin_count: vec4f, // Absolute water lattice anchor and active exclusion count.
    custom_params: vec4f,
    ripple_density: f32,
    specular_steps: u32,
    grid_phase: vec2f,
    wind_tile: vec4f,
    wake_region: vec4f,         // Camera-relative SWE wake domain (min_x, min_z, inv_w, inv_h).
    terrain_height_uv: vec4f,   // Camera-relative TERRAIN_HEIGHT (min_x, min_z, inv_w, inv_h).
    terrain_height_meta: vec4f, // (height_origin_offset, enabled_flag, dominant_k, unused).
    exclusions: array<WaterExclusion, 32>,
    jitter_pixels: vec4f,
    planar_region: ImageRegionUniform,
}

@group(0) @binding(0) var<uniform> surface: Water;
@if(!WATER_REACTIVE) @group(0) @binding(1) var opaque_color: texture_2d<f32>;
@if(!WATER_REACTIVE) @group(0) @binding(2) var opaque_depth: texture_depth_2d;
@if(!WATER_REACTIVE) @group(0) @binding(3) var planar_reflection: texture_2d<f32>;
@if(WATER_REACTIVE) @group(0) @binding(1) var<uniform> reactive_view: ReactiveView;
@group(0) @binding(4) var reflection_sampler: sampler;
@group(0) @binding(5) var ocean_displacement: texture_2d_array<f32>;
@group(0) @binding(6) var ocean_normal: texture_2d_array<f32>;
@group(0) @binding(7) var ocean_sampler: sampler;
@group(0) @binding(8) var foam_history: texture_2d_array<f32>;
@group(0) @binding(9) var<storage, read> interactors: array<WakeInteractor>;
@group(0) @binding(10) var hydrology_field: texture_2d<f32>;
@group(0) @binding(11) var world_wind_noise: texture_2d<f32>;
@group(0) @binding(12) var terrain_height: texture_2d<f32>;

// Match the advected, rebased noise coordinates of vegetation. Rolling gusts
// and finer capillary patches broaden the GGX lobe without changing FFT phase.
fn capillary_roughness(relative: vec3f) -> f32 {
    let tile = surface.wind_tile;
    if tile.w == 0.0 { return surface.optical.z; }
    let uv = tile.xy + relative.xz * tile.z;
    let field = textureSampleLevel(world_wind_noise, ocean_sampler, uv, 0.0).rg * 2.0 - 1.0;
    let gust = dot(field, vec2f(0.75, 0.25)) * tile.w;
    return clamp(surface.optical.z * exp2(gust), 0.045, 1.0);
}

@if(!WATER_REACTIVE) @group(3) @binding(9) var<uniform> irradiance: array<vec4f, IRRADIANCE_TERMS>;
@if(!WATER_REACTIVE) @group(3) @binding(10) var specular_cube: texture_cube_array<f32>;
@if(!WATER_REACTIVE) @group(3) @binding(16) var<storage, read> probes: ProbeData;

struct WaterVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) relative: vec3f,
    @location(1) xz: vec2f,
    @location(2) crest_shadow: vec3f, // (crest_height, wave_shadow, optical_path)
    @location(3) river_uv: vec2f,
    @location(4) channel: vec4f,
    @location(5) tint: vec4f,
    @if(WATER_HOOK) @location(6) lattice_offset: vec3f,
    @if(WATER_REACTIVE) @location(6) ice: vec2f,
}

@if(!WATER_REACTIVE)
fn water_sky(direction: vec3f) -> vec3f {
    return hemisphere_radiance(surface.sky_horizon.rgb, surface.sky_zenith.rgb, direction);
}

@if(!WATER_REACTIVE)
fn water_directional_visibility(light: Light, caster: bool, relative: vec3f, geometric: vec3f,
        toward_light: vec3f, rotation: f32, dx: vec3f, dy: vec3f) -> f32 {
    var visibility = 1.0;
    if all(abs(toward_light - surface.cloud_shadow_direction.xyz) <= vec3f(1e-5)) {
        visibility = cloud_shadow_visibility(world_cloud_shadow, world_cloud_shadow_sampler,
            surface.cloud_shadow_bounds, relative.xz);
    }
    if caster {
        let csm = DirectionalCascades(pbr_view.shadow_matrices, pbr_view.shadow_splits,
            pbr_view.shadow_texel_sizes, pbr_view.shadow_inverse_depth_spans,
            pbr_view.shadow_depth_axis, vec4f(light.shadow_filter.xyz, pbr_view.camera_world_origin.w));
        visibility *= directional_visibility(world_csm, world_csm_sampler, csm, relative, geometric,
            toward_light, rotation, dx, dy, 16u);
    }
    return visibility;
}

@if(!WATER_REACTIVE)
struct WaterLighting {
    specular: vec3f,
    diffuse: vec3f,
    subsurface: vec3f,
    sun_disc: vec3f,
    downward: vec3f,
}

@if(!WATER_REACTIVE)
fn water_fresnel_rough(f0: vec3f, nov: f32, roughness: f32) -> vec3f {
    // Use microfacet alpha = roughness^2 so smooth dielectric water preserves physical grazing
    // Fresnel reflectance while rough/distant water still damps cleanly toward f0.
    let max_f = max(vec3f(1.0 - roughness * roughness), f0);
    return f0 + (max_f - f0) * pow(clamp(1.0 - nov, 0.0, 1.0), 5.0);
}

fn water_tangent_frame(n: vec3f) -> mat2x3<f32> {
    let local_wind = surface.band_phase[1].zw;
    var axis_local = vec3f(1.0, 0.0, 0.0);
    if dot(local_wind, local_wind) > 1e-4 {
        axis_local = vec3f(local_wind.x, 0.0, local_wind.y);
    }
    let wind_world = (surface.relative_from_local * vec4f(axis_local, 0.0)).xyz;
    var t = wind_world - n * dot(wind_world, n);
    if dot(t, t) < 1e-6 {
        let fallback = select(vec3f(1.0, 0.0, 0.0), vec3f(0.0, 0.0, 1.0), abs(n.x) > 0.9);
        t = fallback - n * dot(fallback, n);
    }
    t = normalize(t);
    let b = normalize(cross(n, t));
    return mat2x3<f32>(t, b);
}

fn water_ggx_aniso(
    f0: vec3f, ax: f32, ay: f32, n: vec3f, t: vec3f, b: vec3f, v: vec3f, l: vec3f,
) -> vec3f {
    let nol = max(dot(n, l), 0.0);
    if nol <= 0.0 {
        return vec3f(0.0);
    }
    let h = unit(v + l, n);
    let nov = max(dot(n, v), 0.0001);
    let noh = max(dot(n, h), 0.0);
    let toh = dot(t, h);
    let boh = dot(b, h);
    let tov = dot(t, v);
    let bov = dot(b, v);
    let tol = dot(t, l);
    let bol = dot(b, l);
    let a2 = ax * ay;
    let d_vec = vec3f(ay * toh, ax * boh, a2 * noh);
    let w = a2 / max(dot(d_vec, d_vec), 1e-12);
    let d = a2 * w * w / PI;
    let lambda_v = nol * length(vec3f(ax * tov, ay * bov, nov));
    let lambda_l = nov * length(vec3f(ax * tol, ay * bol, nol));
    let vis = 0.5 / max(lambda_v + lambda_l, 0.0001);
    let f = fresnel(f0, clamp(dot(v, h), 0.0, 1.0));
    return f * (d * vis * nol);
}

fn water_foam_glint_mask(foam_layers: vec3f) -> f32 {
    return (1.0 - foam_layers.x) * (1.0 - 0.45 * foam_layers.y);
}

@if(!WATER_REACTIVE)
fn water_direct_lighting(
    input: WaterVertex, n: vec3f, v: vec3f, up: vec3f, facing: f32, f0: vec3f, roughness: f32,
    ax: f32, ay: f32,
) -> WaterLighting {
    let pixel = input.position.xy;
    let relative = input.relative;
    let geometric = up * facing;
    let receiver = scene_lighting_surface(pixel, relative, geometric);
    let footprint = mat3x3f(receiver.dx, receiver.dy, vec3f(0.0));
    let range = scene_local_range(pixel, relative);
    let crest = smoothstep(0.02, 0.48, input.crest_shadow.x) * max(facing, 0.0);
    let frame = water_tangent_frame(n);
    let t = frame[0];
    let b = frame[1];
    let sss_atten = select(
        vec3f(1.0),
        exp(-max(0.25, input.crest_shadow.z) * surface.absorption.rgb),
        (surface.control.x & 3u) == 3u,
    );
    var result = WaterLighting();
    for (var index = 0u; index < pbr_view.counts.w; index += 1u) {
        let light = lights[index];
        let l = -light.direction_outer.xyz;
        let visibility = water_directional_visibility(light, pbr_view.counts.z == index + 1u,
            relative, geometric, l, receiver.rotation, receiver.dx, receiver.dy);
        let cookie = cookie_modulation(light, relative, footprint, lightmap_array, ibl_sampler);
        let wave_vis = select(1.0, input.crest_shadow.y, index == 0u);
        let incoming_base = light.radiance * cookie * visibility;
        let incoming = incoming_base * wave_vis;
        if facing < 0.0 {
            // Use the same CSM, cloud and cookie visibility as surface lighting.
            result.downward += incoming_base * (max(dot(up, l), 0.0) / PI);
            let ray = refract(-v, n, 1.3333);
            let width = 0.00015 + 0.01 * roughness * roughness;
            let disc = smoothstep(1.0 - width, 0.99999, dot(ray, l));
            result.sun_disc += incoming_base * (disc * 0.00015 / width);
        }
        var glint = water_ggx_aniso(f0, ax, ay, n, t, b, v, l);
        if surface.specular_steps > 0u {
            // Band the achromatic GGX response before colored light, cookies and shadows.
            let levels = f32(surface.specular_steps);
            glint = floor(clamp(glint, vec3f(0.0), vec3f(1.0)) * levels + 0.5) / levels;
        }
        result.specular += glint * incoming;
        result.diffuse += incoming * (max(dot(n, l), 0.0) / PI);
        let forward = pow(clamp(dot(v, -l + n * 0.45), 0.0, 1.0), 4.0);
        result.subsurface += incoming_base * (forward * smoothstep(0.0, 0.26, dot(l, up)));
    }
    for (var word = range.x; word < range.y; word += 1u) {
        let incident = scene_local_light(word, receiver);
        let l = incident.direction;
        result.specular += water_ggx_aniso(f0, ax, ay, n, t, b, v, l) * incident.radiance;
        result.diffuse += incident.radiance * (max(dot(n, l), 0.0) / PI);
    }
    result.subsurface *= surface.subsurface.rgb * sss_atten * (crest / PI);
    return result;
}

struct Wave {
    displacement: vec3f,
    dx: vec3f,
    dz: vec3f,
}

fn gerstner(octave: u32, xz: vec2f) -> Wave {
    let directions = array(vec2f(0.8, 0.6), vec2f(-0.6, 0.8), vec2f(0.28, -0.96));
    let frequency = array(1.0, 1.91, 3.23);
    let amplitude = array(0.55, 0.29, 0.16);
    let d = directions[octave];
    let k = surface.phase.w * frequency[octave];
    let a = surface.geometry.w * amplitude[octave];
    let horizontal = min(a * 0.50, 0.24 / max(k, 0.0001));
    let phase = k * dot(d, xz) - surface.phase[octave];
    let s = sin(phase);
    let c = cos(phase);
    let derivative = vec3f(-d.x * horizontal * s, a * c, -d.y * horizontal * s) * k;
    return Wave(vec3f(d.x * horizontal * c, a * s, d.y * horizontal * c), derivative * d.x, derivative * d.y);
}

struct WakeInteractor {
    position_radius: vec4f,
    axis_half_height: vec4f,
    velocity_strength: vec4f,
    params: vec4f,
}

struct Wake {
    height: f32,
    gradient: vec3f,
    foam: f32,
}

fn kelvin_wake(interactor: WakeInteractor, relative: vec3f, up: vec3f, seconds: f32) -> Wake {
    let empty = Wake(0.0, vec3f(0.0), 0.0);
    let strength = clamp(interactor.params.y, 0.0, 4.0);
    if strength == 0.0 {
        return empty;
    }
    let from_hull = relative - interactor.position_radius.xyz;
    let radius = clamp(interactor.position_radius.w, 0.2, 20.0);
    let falloff = clamp(interactor.params.x, 0.0, 12.0);
    let axis = interactor.axis_half_height;
    let half_height = clamp(axis.w, 0.0, 24.0);
    let immersion = radius + falloff + half_height * abs(dot(axis.xyz, up));
    let contact = 1.0 - smoothstep(0.5 * immersion, immersion, abs(dot(up, from_hull)));
    if contact <= 0.0 || dot(from_hull, from_hull) > 14500.0 {
        return empty;
    }
    let velocity = clamp(interactor.velocity_strength.xyz, vec3f(-100.0), vec3f(100.0));
    let horizontal_velocity = velocity - up * dot(up, velocity);
    let speed = length(horizontal_velocity);
    if speed <= 0.2 {
        return empty;
    }
    let direction = horizontal_velocity / speed;
    let lateral_axis = cross(up, direction);
    let stern = half_height * abs(dot(axis.xyz, direction));
    let aft = -dot(direction, from_hull) - stern;
    let reach = clamp(speed * 4.0 + 5.0 * radius + falloff, 4.0, 100.0);
    if aft <= 0.0 || aft >= reach {
        return empty;
    }
    let side = dot(from_hull, lateral_axis);
    let beam = radius + half_height * abs(dot(axis.xyz, lateral_axis));
    // The envelope follows the deep-water Kelvin cusp at asin(1/3) from the track.
    let cusp = beam * 0.45 + aft * 0.35355339;
    let distance_from_arm = abs(abs(side) - cusp);
    let arm_width = 0.35 + 0.38 * beam + 0.065 * aft;
    let arm = 1.0 - smoothstep(0.12 * arm_width, arm_width, distance_from_arm);
    let wash = 1.0 - smoothstep(0.18 * beam, 0.7 + 0.65 * beam + 0.04 * aft, abs(side));
    let envelope = smoothstep(0.0, radius, aft) * (1.0 - smoothstep(0.3 * reach, reach, aft));
    let k = clamp(9.81 / max(0.33 * speed * speed, 0.6), 0.45, 9.0);
    // The divergent crests run obliquely across each arm of the cusp.
    let phase = k * (0.58 * aft + 0.82 * abs(side));
    let amplitude = min(0.3, 0.025 * speed) * strength * contact * envelope * arm;
    let gradient = k * (-0.58 * direction + 0.82 * sign(side) * lateral_axis);
    let bubbles = 0.64 + 0.36 * sin(3.3 * aft - 4.1 * seconds + sin(8.0 * side));
    let crest = smoothstep(0.0, 0.9, cos(phase));
    let foam = clamp(strength * contact * envelope * (0.72 * arm * crest + 0.67 * wash * bubbles), 0.0, 1.0);
    return Wake(amplitude * cos(phase), -amplitude * sin(phase) * gradient, foam);
}

fn water_wake(relative: vec3f, up: vec3f) -> Wake {
    var result = Wake(0.0, vec3f(0.0), 0.0);
    for (var i = 0u; i < surface.control.z; i += 1u) {
        let wake = kelvin_wake(interactors[i], relative, up, surface.wave.y);
        result.height += wake.height;
        result.gradient += wake.gradient;
        result.foam = max(result.foam, wake.foam);
    }
    return result;
}

fn ocean_uv(xz: vec2f, inverse_patch: f32, resolution: f32, phase: vec2f) -> vec2f {
    return xz * inverse_patch + phase + 0.5 / resolution;
}

fn cascade_weight(inverse_patch: vec3f, resolution: f32, cascade: u32, distance: f32, footprint: f32) -> f32 {
    let patch_size = 1.0 / inverse_patch[cascade];
    let far_scale = vec3f(45.0, 9.0, 7.0);
    let far_min = vec3f(480.0, 40.0, 10.0);
    let far_max = vec3f(2400.0, 280.0, 80.0);
    let far = clamp(patch_size * far_scale[cascade], far_min[cascade], far_max[cascade]);
    let minimum_wavelength = 2.5 * patch_size / resolution;
    let maximum_wavelength = select(2.5 / (inverse_patch[max(cascade, 1u) - 1u] * resolution),
        patch_size, cascade == 0u);
    return (1.0 - smoothstep(0.22 * far, far, distance)) *
        (1.0 - smoothstep(0.20 * minimum_wavelength, 0.50 * maximum_wavelength, footprint));
}

fn crest_coverage(jacobian: f32, threshold: f32) -> f32 {
    return 1.0 - smoothstep(threshold - 0.17, min(threshold + 0.28, 0.995), jacobian);
}

fn clipmap_vertex(grid: vec2f, divisions: f32, ring: u32) -> vec2f {
    let step = surface.clipmap.z * f32(1u << ring);
    let center = surface.ring_anchors[ring].xy;
    let radius = max(abs(grid.x), abs(grid.y));
    let outer = 0.5 * divisions;
    let point = grid * step;
    if ring + 1u == surface.control.w {
        // Round the last ring while leaving its inner edge aligned with the preceding grid.
        let circular = point * (radius / max(length(grid), 1e-5));
        return center + mix(point, circular, smoothstep(0.55 * outer, outer, radius));
    }
    // Snap only odd world-space lattice vertices toward their preceding even neighbor so
    // adjacent vertices remain strictly monotonic across all four anchor parities (zero flips).
    let shifted = grid + surface.ring_anchors[ring].zw;
    let odd = shifted - floor(shifted * 0.5) * 2.0;
    let morph = smoothstep(outer - 4.0, outer, radius);
    return center + (grid - odd * morph) * step;
}

fn ocean_distance(xz: vec2f) -> f32 {
    return distance(xz, surface.clipmap.xy);
}

fn horizon_fade(distance: f32) -> f32 {
    let reach = surface.clipmap.w;
    if surface.control.w == 0u {
        return 0.0;
    }
    return smoothstep(0.58 * reach, 0.86 * reach, distance);
}

fn field_ice(relative: vec3f, fallback: f32) -> f32 {
    if surface.hydrology.z == 0.0 || surface.caustic_phase.z == 0.0 {
        return fallback;
    }
    let uv = (relative.xz - surface.hydrology.xy) * surface.hydrology.zw;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return fallback;
    }
    let field = textureSampleLevel(hydrology_field, ocean_sampler, clamp(uv, vec2f(0.002), vec2f(0.998)), 0.0);
    // Reject dry texels and fields for a different water level at overlapping XZ coordinates.
    return select(fallback, field.w, abs(field.x + surface.reflection.z - relative.y) < 0.3);
}

fn river_depth(cross: f32, bed: f32) -> f32 {
    return bed * max(1.0 - cross * cross, 0.0);
}

fn river_ice(relative: vec3f, cross: f32, channel: vec4f) -> vec2f {
    let depth = river_depth(cross, channel.x);
    let flow = abs(channel.y) * max(1.0 - cross * cross, 0.0);
    let cold = surface.caustic_phase.z * clamp(1.0 - flow / 1.2, 0.0, 1.0)
        * clamp(1.0 - depth / 0.85, 0.0, 1.0) * (0.7 + 0.3 * channel.w);
    let coverage = clamp((cold - 0.15) / 0.55, 0.0, 1.0);
    let thickness = field_ice(relative, min(0.22 * coverage, depth));
    return vec2f(thickness, clamp(max(thickness / 0.22, coverage * 0.65), 0.0, 1.0));
}

const FLOW_K = vec2f(6.7, 0.0);
const RIPPLE_K = vec2f(10.2, 14.0);
const CHOP_K = vec2f(15.0, 0.0);
const FOAM_K = vec2f(5.7, 26.0);

fn river_ripple(uv: vec2f, amplitude: f32) -> f32 {
    let flow = dot(uv, FLOW_K) - surface.caustic_phase.x * 2.0;
    let ripple = dot(uv, RIPPLE_K) - surface.caustic_phase.y;
    return sin(flow + 0.65 * sin(ripple)) * amplitude;
}

// Phase advance in radians per pixel. Roll off from four to two samples per cycle.
fn river_band(phase_step: vec2f) -> f32 {
    return 1.0 - smoothstep(0.5 * PI, PI, max(abs(phase_step.x), abs(phase_step.y)));
}

// Integrate the thresholded crest over the arc above the lower threshold.
// Four symmetric midpoint pairs avoid averaging the sine to zero before thresholding.
fn mean_rapid_coverage(amplitude: f32) -> f32 {
    let arc = acos(min(1.0, 0.64 / amplitude));
    let heights = amplitude * cos(arc * vec4f(0.125, 0.375, 0.625, 0.875));
    let coverage = smoothstep(vec4f(0.64), vec4f(0.96), heights);
    return dot(coverage, vec4f(0.25)) * (arc / PI);
}

// Keep absolute material coordinates independent of the raster origin. Only
// custom water needs the additional interpolant for its world-space input.
fn water_vertex(local: vec3f, displacement: vec3f, relative: vec3f, crest_shadow: vec3f,
    uv: vec2f, channel: vec4f, tint: vec4f) -> WaterVertex {
    var out: WaterVertex;
    @if(!WATER_REACTIVE) out.position = pbr_view.world_to_clip * vec4f(relative, 1.0);
    @if(WATER_REACTIVE) out.position = reactive_view.world_to_clip * vec4f(relative, 1.0);
    out.relative = relative;
    out.xz = local.xz;
    out.crest_shadow = crest_shadow;
    out.river_uv = uv;
    out.channel = channel;
    out.tint = tint;
    @if(WATER_HOOK) out.lattice_offset = (surface.relative_from_local * vec4f(local, 0.0)).xyz + displacement;
    return out;
}

fn river_vertex(local: vec3f, uv: vec2f, channel: vec4f, tint: vec4f) -> WaterVertex {
    let base = (surface.relative_from_local * vec4f(local, 1.0)).xyz;
    let ice = river_ice(base, uv.y, channel);
    let feather = 1.0 - smoothstep(0.86, 1.0, abs(uv.y));
    let crest = river_ripple(uv, 0.32 + channel.z * 0.68) * surface.geometry.w * feather * (1.0 - ice.y);
    let rise = vec3f(0.0, crest + 0.1 * ice.x, 0.0);
    var out = water_vertex(local, rise, base + rise, vec3f(crest, 1.0, 0.0), uv, channel, tint);
    @if(WATER_REACTIVE) out.ice = ice;
    return out;
}

@if(!WATER_REACTIVE)
fn vertex_wave_self_shadow(
    xz: vec2f, h0: f32, distance: f32, spacing: f32, scale: f32,
) -> vec2f {
    let sun_local = vec3f(surface.band_phase[2].z, surface.detail_phase.w, surface.band_phase[2].w);
    let horiz = length(sun_local.xz);
    if sun_local.y <= 0.01 || sun_local.y >= 0.995 || horiz <= 1e-4 || scale <= 0.0 {
        return vec2f(1.0, 0.0);
    }
    let ray_xz = sun_local.xz / horiz;
    let ray_slope = sun_local.y / horiz;
    let w0 = cascade_weight(surface.ocean.xyz, surface.wave.w, 0u, distance, spacing);
    let w1 = cascade_weight(surface.ocean.xyz, surface.wave.w, 1u, distance, spacing);
    if w0 + w1 <= 0.0 {
        return vec2f(1.0, 0.0);
    }
    var occluded = 0.0;
    var optical_path = 0.0;
    var prev_dist = 0.0;
    var step_dist = 0.6;
    for (var step = 0u; step < 14u; step += 1u) {
        let sample_xz = xz + ray_xz * step_dist;
        let uv0 = ocean_uv(sample_xz, surface.ocean.x, surface.wave.w, surface.band_phase[0].xy);
        let uv1 = ocean_uv(sample_xz, surface.ocean.y, surface.wave.w, surface.band_phase[1].xy);
        let h_c0 = textureSampleLevel(ocean_displacement, ocean_sampler, uv0, 0, 0.0).y * w0;
        let h_c1 = textureSampleLevel(ocean_displacement, ocean_sampler, uv1, 1, 0.0).y * w1;
        let sample_h = (h_c0 + h_c1) * scale;
        let ray_h = h0 + ray_slope * step_dist;
        let excess = sample_h - ray_h;
        // Strictly one-sided occlusion and optical path so flat calm waves lose 0% direct light.
        if excess > 0.0 {
            let softness = max(0.18 + 0.035 * step_dist, 0.05);
            occluded = max(occluded, smoothstep(0.0, softness, excess));
            let ds = step_dist - prev_dist;
            optical_path += ds * smoothstep(0.0, 0.16, excess);
        }
        prev_dist = step_dist;
        step_dist *= 1.32;
    }
    return vec2f(1.0 - occluded, optical_path);
}

// Samples the dynamic 2D SWE wake readout packed in an appended layer of `foam_history`.
// Returns (eta, d_eta_dx, d_eta_dz, swe_foam) and coverage in [0, 1] via a 2-tuple struct.
struct SweWakeSample {
    data: vec4f,
    coverage: f32,
}

fn sample_swe_wake(relative_xz: vec2f) -> SweWakeSample {
    let wake_layer_plus_one = (surface.control.x >> 8u) & 0xffu;
    if wake_layer_plus_one == 0u || any(surface.wake_region.zw <= vec2f(0.0)) {
        return SweWakeSample(vec4f(0.0), 0.0);
    }
    let uv = (relative_xz - surface.wake_region.xy) * surface.wake_region.zw;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return SweWakeSample(vec4f(0.0), 0.0);
    }
    let edge = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
    let coverage = smoothstep(0.0, 0.06, edge);
    let data = textureSampleLevel(foam_history, reflection_sampler, uv, wake_layer_plus_one - 1u, 0.0);
    return SweWakeSample(data * coverage, coverage);
}

// Vertex-only bathymetry shoaling using WorldFieldShared::TERRAIN_HEIGHT (+0 fragment textures).
// Returns (bed_depth, breaking_intensity, k_s, valid_weight).
fn vertex_bathymetry_shoaling(base_rel: vec3f, disp_y: f32) -> vec4f {
    if surface.terrain_height_meta.y <= 0.5 || any(surface.terrain_height_uv.zw <= vec2f(0.0)) {
        return vec4f(0.0);
    }
    let uv = (base_rel.xz - surface.terrain_height_uv.xy) * surface.terrain_height_uv.zw;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return vec4f(0.0);
    }
    // Smooth border feathering so single-tile terrain boundaries have zero shoaling cliff (P1-4).
    let border = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
    let border_fade = smoothstep(0.0, 0.04, border);
    let ts = textureSampleLevel(terrain_height, reflection_sampler, uv, 0.0);
    let valid = saturate(ts.w) * border_fade;
    if valid <= 1e-3 {
        return vec4f(0.0);
    }
    let bed_y = ts.x + surface.terrain_height_meta.x;
    let bed_depth = max(base_rel.y - bed_y, 0.0);
    let k_dom = max(surface.terrain_height_meta.z, 0.08);
    let kh = clamp(k_dom * max(bed_depth, 0.05), 0.02, 8.0);
    let th = tanh(kh);
    let sh = sinh(min(2.0 * kh, 12.0));
    let n_group = 0.5 * (1.0 + (2.0 * kh) / max(sh, 1e-4));
    let k_s = clamp(1.0 / sqrt(max(2.0 * n_group * th, 0.15)), 0.85, 1.65);
    let wave_h = abs(disp_y) * 2.0 * k_s;
    let breaking = saturate((wave_h / max(bed_depth, 0.10) - 0.55) / 0.35) * valid;
    return vec4f(bed_depth, breaking, k_s, valid);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) ring: u32,
        @location(0) river_position: vec3f, @location(1) river_uv: vec2f,
        @location(2) river_channel: vec4f, @location(3) river_tint: vec4f) -> WaterVertex {
    if surface.caustic_phase.w > 0.0 {
        return river_vertex(river_position, river_uv, river_channel, river_tint);
    }
    let divisions = u32(surface.geometry.z);
    let stride = divisions + 1u;
    let grid = vec2f(f32(index % stride), f32(index / stride)) - 0.5 * f32(divisions);
    var xz = grid * (surface.geometry.xy / f32(divisions));
    var spacing = max(surface.geometry.x, surface.geometry.y) / f32(divisions);
    if surface.control.w != 0u {
        xz = clipmap_vertex(grid, f32(divisions), ring);
        spacing = max(surface.clipmap.z, ocean_distance(xz) / (0.5 * f32(divisions)));
    }
    let distance = ocean_distance(xz);
    let horizon = 1.0 - horizon_fade(distance);
    var displacement = vec3f(0.0);
    if (surface.control.x & 1u) != 0u {
        for (var cascade = 0u; cascade < 3u; cascade += 1u) {
            let weight = cascade_weight(surface.ocean.xyz, surface.wave.w, cascade, distance, spacing);
            if weight > 0.0 {
                let uv = ocean_uv(xz, surface.ocean[cascade], surface.wave.w, surface.band_phase[cascade].xy);
                displacement += textureSampleLevel(ocean_displacement, ocean_sampler, uv, cascade, 0.0).xyz * weight;
            }
        }
    } else {
        for (var i = 0u; i < 3u; i += 1u) {
            displacement += gerstner(i, xz).displacement;
        }
        if surface.control.w != 0u {
            displacement *= 1.0 - smoothstep(0.8, 2.8, spacing * surface.phase.w);
        }
    }
    let base = (surface.relative_from_local * vec4f(xz.x, 0.0, xz.y, 1.0)).xyz;
    let up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let shoal = vertex_bathymetry_shoaling(base, displacement.y);
    if shoal.w > 0.0 {
        let k_s = shoal.z;
        let valid_w = shoal.w;
        let beach_taper = smoothstep(0.0, 0.35, shoal.x);
        let shoal_scale = mix(1.0, k_s * beach_taper, valid_w);
        displacement.y *= shoal_scale;
        displacement.x *= mix(1.0, (1.0 + 0.25 * shoal.y) * beach_taper, valid_w);
        displacement.z *= mix(1.0, (1.0 + 0.25 * shoal.y) * beach_taper, valid_w);
    }
    let swe = sample_swe_wake(base.xz);
    let analytic_wake_height = water_wake(base, up).height * (1.0 - swe.coverage);
    let wake_height = analytic_wake_height + swe.data.x;
    let delta = (surface.relative_from_local * vec4f(displacement, 0.0)).xyz + up * wake_height;
    let ice = field_ice(base, 0.0);
    let freeze_coverage = clamp(ice / 0.18, 0.0, 1.0);
    let scale = horizon * (1.0 - freeze_coverage);
    let animated = delta * scale;
    let offset = animated + vec3f(0.0, 0.1 * ice, 0.0);
    var shadow_path = vec2f(1.0, 0.0);
    @if(!WATER_REACTIVE) if (surface.control.x & 3u) == 3u {
        shadow_path = vertex_wave_self_shadow(xz, displacement.y * scale, distance, spacing, scale);
    }
    var out = water_vertex(
        vec3f(xz.x, 0.0, xz.y),
        offset,
        base + offset,
        vec3f(dot(animated, up), shadow_path.x, shadow_path.y),
        vec2f(0.0),
        shoal,
        vec4f(0.0),
    );
    @if(WATER_REACTIVE) out.ice = vec2f(ice, saturate(ice / 0.22));
    return out;
}

fn wave_normal(xz: vec2f, up: vec3f, weight: f32) -> vec3f {
    var dx = vec3f(1.0, 0.0, 0.0);
    var dz = vec3f(0.0, 0.0, 1.0);
    for (var i = 0u; i < 3u; i += 1u) {
        let wave = gerstner(i, xz);
        dx += wave.dx * weight;
        dz += wave.dz * weight;
    }
    return unit(surface.normal_from_local * cross(dz, dx), up);
}

@if(!WATER_REACTIVE)
fn view_uv(pixel: vec2f) -> vec2f {
    return (pixel - vec2f(surface.region.active_rect.xy)) / vec2f(surface.region.active_rect.zw);
}

@if(!WATER_REACTIVE)
fn unproject(pixel: vec2f, depth: f32) -> vec3f {
    let clip = view_uv(pixel) * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let relative = pbr_view.clip_to_world * vec4f(clip, depth, 1.0);
    return relative.xyz / relative.w;
}

@if(!WATER_REACTIVE)
fn viewport_texel(pixel: vec2i) -> vec2i {
    return region_clamp_texel(surface.region, pixel);
}

@if(!WATER_REACTIVE)
struct SsrProbe {
    uv: vec2f,
    depth: f32,
    difference: f32,
    inside: bool,
}

@if(!WATER_REACTIVE)
fn ssr_probe(clip: vec4f) -> SsrProbe {
    if clip.w <= 0.0001 || clip.z <= 0.0 || clip.z > clip.w {
        return SsrProbe(vec2f(0.0), 0.0, 0.0, false);
    }
    let ndc = clip.xyz / clip.w;
    let pixel = vec2f(surface.region.active_rect.xy) + (ndc.xy * vec2f(0.5, -0.5) + 0.5) * vec2f(surface.region.active_rect.zw);
    let uv = pixel * surface.attachment.zw;
    if !region_is_in_bounds(surface.region, uv) {
        return SsrProbe(uv, 0.0, 0.0, false);
    }
    let texel = viewport_texel(vec2i(pixel));
    let depth = textureLoad(opaque_depth, texel, 0);
    // Reverse Z. Empty depth stays on the front side of every valid ray sample.
    return SsrProbe(uv, depth, depth - ndc.z, true);
}

@if(!WATER_REACTIVE)
fn screen_reflection(relative: vec3f, ray: vec3f, up: vec3f, n: vec3f, roughness: f32) -> vec4f {
    let grazing = smoothstep(0.025, 0.22, dot(ray, up));
    let smoothness = 1.0 - smoothstep(0.18, 0.58, roughness);
    let confidence = surface.reflection.x * grazing * smoothness;
    if confidence <= 0.0 {
        return vec4f(0.0);
    }

    // Project the ray as a homogeneous origin and direction. Subsequent steps need
    // only a multiply-add and one reverse-Z depth load.
    let origin = relative + n * 0.035;
    let start = pbr_view.world_to_clip * vec4f(origin, 1.0);
    let direction = pbr_view.world_to_clip * vec4f(ray, 0.0);
    let reach = select(60.0, clamp(start.w * 4.0, 18.0, 80.0), pbr_view.eye.w != 0.0);
    var previous_t = 0.08;
    var previous = ssr_probe(start + direction * previous_t);
    if !previous.inside {
        return vec4f(0.0);
    }
    for (var i = 1u; i <= 16u; i += 1u) {
        let step_fraction = f32(i) * (1.0 / 16.0);
        let t = 0.08 + reach * step_fraction * step_fraction;
        let sample = ssr_probe(start + direction * t);
        if !sample.inside {
            break;
        }
        if previous.difference < 0.0 && sample.difference >= 0.0 {
            var lo = previous_t;
            var hi = t;
            var hit = sample;
            for (var j = 0u; j < 4u; j += 1u) {
                let mid = 0.5 * (lo + hi);
                let refined = ssr_probe(start + direction * mid);
                if refined.inside && refined.difference >= 0.0 {
                    hi = mid;
                    hit = refined;
                } else {
                    lo = mid;
                }
            }
            let texel = viewport_texel(vec2i(hit.uv * surface.attachment.xy));
            let scene = unproject(vec2f(texel) + 0.5, hit.depth);
            let gap = dot(origin + ray * hi - scene, pbr_view.forward.xyz);
            let thickness = clamp(0.07 + hi * 0.009, 0.07, 0.40);
            // Reject silhouettes where the ray crossed a depth discontinuity, and
            // floor geometry under the water. Neither is a reflection hit.
            if gap >= -0.001 && gap < thickness && dot(scene - relative, up) > 0.025 {
                let local = view_uv(hit.uv * surface.attachment.xy);
                let edge = min(local, 1.0 - local);
                let edge_fade = smoothstep(0.01, 0.14, min(edge.x, edge.y));
                let distance_fade = 1.0 - smoothstep(0.68 * reach, reach, hi);
                let depth_fade = 1.0 - smoothstep(0.4 * thickness, thickness, gap);
                let color = textureLoad(opaque_color, texel, 0).rgb / pbr_view.fog.near_center.w;
                return vec4f(color, confidence * edge_fade * distance_fade * depth_fade);
            }
        }
        previous_t = t;
        previous = sample;
    }
    return vec4f(0.0);
}

@if(!WATER_REACTIVE)
fn has_baked_environment() -> bool {
    // Equirectangular images, HDR maps, and the atmospheric sky all use the baked cube.
    return pbr_view.counts.y == 1u || pbr_view.counts.y == 3u;
}

@if(!WATER_REACTIVE)
fn environment_direction(direction: vec3f) -> vec3f {
    let s = pbr_view.environment.y;
    let c = pbr_view.environment.z;
    return vec3f(c * direction.x - s * direction.z, direction.y, s * direction.x + c * direction.z);
}

@if(!WATER_REACTIVE)
fn water_diffuse(n: vec3f) -> vec3f {
    // Baked irradiance is already cosine-convolved and divided by PI.
    if has_baked_environment() {
        let basis = irradiance_basis(environment_direction(n));
        var diffuse = vec3f(0.0);
        for (var i = 0u; i < IRRADIANCE_TERMS; i += 1u) {
            diffuse += irradiance[i].rgb * basis[i];
        }
        return pbr_view.ambient.rgb + max(diffuse, vec3f(0.0)) * pbr_view.environment.x;
    }
    // The procedural sky has no baked cube. Convolve its sky and ground hemispheres
    // analytically and use the same sky contribution as terrain.
    var sky = water_sky(n);
    if pbr_view.counts.y == 2u {
        let odd = (pbr_view.sky_zenith.rgb - pbr_view.sky_ground.rgb) * 0.5;
        let even = (pbr_view.sky_zenith.rgb + pbr_view.sky_ground.rgb) * 0.5 - pbr_view.sky_color.rgb;
        let p2 = 0.5 * (3.0 * n.y * n.y - 1.0);
        sky = max(pbr_view.sky_color.rgb + odd * ((2.0 / 3.0) * n.y) + even * (0.5 + 0.15625 * p2),
            vec3f(0.0)) * pbr_view.environment.x;
    }
    return pbr_view.ambient.rgb + sky * 0.35;
}

@if(!WATER_REACTIVE)
fn sample_environment(direction: vec3f, roughness: f32, layer: u32) -> vec3f {
    let mip = roughness * f32(textureNumLevels(specular_cube) - 1u);
    return textureSampleLevel(specular_cube, ibl_sampler, direction, i32(layer), mip).rgb;
}

@if(!WATER_REACTIVE)
fn water_reflection(ray: vec3f, roughness: f32, pixel: vec2f, relative: vec3f) -> vec3f {
    var fallback = water_sky(ray);
    if has_baked_environment() {
        let layer = probes.header.camera_slots[pbr_view.reflection_view.x];
        fallback = sample_environment(environment_direction(ray), roughness, layer) * pbr_view.environment.x;
    } else if pbr_view.counts.y == 2u {
        fallback *= pbr_view.environment.x;
    }
    if probes.header.reflection_count == 0u || pbr_view.reflection_view.y == 0u {
        return fallback;
    }
    let view_mask = 1u << pbr_view.reflection_view.x;
    let start = cluster_table_start(pbr_view.reflection_view.y);
    let cell = start + scene_cluster_cell(pixel, relative);
    let first = start + cluster_words[cell];
    let end = start + cluster_words[cell + 1u];
    var remaining = 1.0;
    var radiance = vec3f(0.0);
    for (var i = first; i < end && remaining > 0.0; i += 1u) {
        let probe_index = cluster_words[i];
        let base = probe_index * REFLECTION_PROBE_WORDS;
        let probe = decode_reflection_probe(
            probes.words[base], probes.words[base + 1u], probes.words[base + 2u],
            probes.words[base + 3u], probes.words[base + 4u],
        );
        if (probe.array_layer.y & view_mask) == 0u {
            continue;
        }
        let word = probe_center_word_index(probes.header, pbr_view.reflection_view.x, probe_index);
        let center = bitcast<vec3f>(probes.words[word].xyz);
        let origin_offset = relative - center;
        let local = (probe.world_to_box * origin_offset).xyz;
        let weight = reflection_probe_weight(local, probe.center_blend.w);
        if weight == 0.0 {
            continue;
        }
        let projected = box_project(probe, local, origin_offset, ray);
        let contribution = min(weight, remaining);
        radiance += contribution * sample_environment(projected, roughness, probe.array_layer.x);
        remaining -= contribution;
    }
    return radiance + remaining * fallback;
}

// Use the same bounded texels for color interpolation and foreground depth tests. Even
// at viewport edges the bilinear footprint never reads the neighboring view.
@if(!WATER_REACTIVE)
fn scene_sample(uv: vec2f, relative: vec3f, n: vec3f, up_facing: vec3f, column: f32, facing: f32) -> vec4f {
    let p = uv * surface.attachment.xy - 0.5;
    let base = vec2i(floor(p));
    let f = fract(p);
    let taps = array(vec2i(0, 0), vec2i(1, 0), vec2i(0, 1), vec2i(1, 1));
    let weights = array((1.0 - f.x) * (1.0 - f.y), f.x * (1.0 - f.y), (1.0 - f.x) * f.y, f.x * f.y);
    var rgb = vec3f(0.0);
    var total_w = 0.0;
    for (var i = 0u; i < 4u; i += 1u) {
        if weights[i] > 0.0 {
            let texel = viewport_texel(base + taps[i]);
            let depth = textureLoad(opaque_depth, texel, 0);
            var tap_conf = 1.0;
            if depth > 0.0 {
                let pixel = vec2f(texel) + 0.5;
                let behind = unproject(pixel, depth);
                let near = unproject(pixel, 1.0);
                let ray = unit(behind - near, pbr_view.forward.xyz);
                let neg_ray_n = -dot(ray, n);
                let delta = behind - relative;
                let up_signed = dot(delta, up_facing);
                let clearance = clamp(dot(delta, n) - up_signed, -0.11, 0.11);
                let plane_signed = up_signed + clearance;
                // Hard-reject taps at or above the water plane before loading foreground HDR color.
                if neg_ray_n <= 0.0005 || up_signed >= 0.0 || plane_signed >= 0.0 {
                    continue;
                }
                let ray_conf = smoothstep(0.0005, 0.04, neg_ray_n);
                let sub_conf = smoothstep(0.0, 0.11, -plane_signed);
                let tap_col = -plane_signed;
                let depth_jump = abs(tap_col - column) / max(column + tap_col + 0.25, 0.25);
                let disc_conf = 1.0 - smoothstep(0.55, 0.92, depth_jump);
                tap_conf = ray_conf * sub_conf * disc_conf;
            } else if facing > 0.0 && column < 5.0 {
                continue;
            }
            let w = weights[i] * tap_conf;
            if w <= 0.0 {
                continue;
            }
            rgb += textureLoad(opaque_color, texel, 0).rgb * w;
            total_w += w;
        }
    }
    if total_w <= 1e-4 {
        return vec4f(0.0);
    }
    return vec4f(rgb / total_w, saturate(total_w));
}

// The distance between the two closest refracted cells traces bright caustic ridges.
@if(!WATER_REACTIVE)
fn caustic_cells(point: vec2f, phase: vec2f) -> f32 {
    let cell = floor(point);
    let local = fract(point);
    var nearest = 8.0;
    var second = 8.0;
    for (var z = -1; z <= 1; z += 1) {
        for (var x = -1; x <= 1; x += 1) {
            let offset = vec2f(f32(x), f32(z));
            let coordinate = cell + offset;
            let seed = coordinate - 256.0 * floor(coordinate / 256.0);
            let hash = vec2f(dot(seed, vec2f(127.1, 311.7)), dot(seed, vec2f(269.5, 183.3)));
            let feature = offset + 0.5 + 0.31 * sin(hash + phase) - local;
            let distance = dot(feature, feature);
            second = min(second, max(nearest, distance));
            nearest = min(nearest, distance);
        }
    }
    return sqrt(second) - sqrt(nearest);
}

@if(!WATER_REACTIVE)
fn shallow_caustics(bottom: vec3f, up: vec3f, column: f32, pixel: vec2f) -> vec3f {
    let light = lights[0];
    let sun = -light.direction_outer.xyz;
    let elevation = max(dot(up, sun), 0.0);
    let light_ray = refract(-sun, up, 0.75);
    let surface_point = bottom - light_ray * (column / max(-dot(light_ray, up), 0.25));
    let dx = dpdx(surface_point);
    let dy = dpdy(surface_point);
    let footprint = mat3x3f(dx, dy, vec3f(0.0));
    let cookie = cookie_modulation(light, surface_point, footprint, lightmap_array, ibl_sampler);
    // The dominant sun is the first directional light. CSM uses a one-based caster index.
    let visibility = water_directional_visibility(light, pbr_view.counts.z == 1u, surface_point, up,
        sun, shadow_rotation(pixel), dx, dy);
    let local = transpose(surface.normal_from_local) * (surface_point - surface.relative_from_local[3].xyz);
    let phase = surface.caustic_phase.xy;
    let lattice = local.xz * 2.9 + surface.band_phase[0].zw;
    let angle = lattice * (2.0 * PI / 256.0);
    let warp = vec2f(sin(dot(angle, vec2f(38.0, 14.0)) + phase.x), cos(dot(angle, vec2f(-14.0, 32.0)) + phase.y));
    let p = lattice + warp * (0.22 + column * 0.17);
    let dpx = length(dpdx(p));
    let dpy = length(dpdy(p));
    let filter_width = clamp(min(dpx, dpy), 0.015, 0.45);
    let max_width = max(dpx, dpy);
    let a = caustic_cells(p, phase);
    let b = caustic_cells(vec2f(p.x - p.y, p.x + p.y), -phase.yx + 2.1);
    let primary = 1.0 - smoothstep(0.02, 0.14 + filter_width * 0.45, a);
    let secondary = 1.0 - smoothstep(0.02, 0.13 + filter_width * 0.45, b);
    let focus = (0.48 * primary * primary + 0.30 * secondary * secondary + 0.60 * primary * secondary)
        * (1.0 - smoothstep(0.95, 2.6, max_width));
    let shallows = (1.0 - smoothstep(0.3, 4.0, column)) * smoothstep(0.0, 0.10, column);
    return light.radiance * cookie * vec3f(0.56, 0.95, 0.87) *
        (surface.wave.z * elevation * shallows * focus * visibility);
}

@if(!WATER_REACTIVE)
fn shoreline(xz: vec2f, column: f32, footprint: f32, column_width: f32) -> vec2f {
    let edge = column / max(surface.foam.w, 0.001);
    let seconds = surface.wave.y;
    // Depth contours trace the contact line. Advection and phase offsets break up the fronts.
    let uv = xz - vec2f(0.22, -0.13) * seconds;
    let swell = sin(dot(uv, vec2f(0.72, 0.51)) + surface.shore_phase.x) * 0.24;
    let phase = 2.9 * edge - 0.81 * seconds + swell;
    let filter_width = 2.9 * column_width / max(surface.foam.w, 0.001);
    let waves = 1.0 - smoothstep(0.035, 0.13 + min(filter_width, 0.16), abs(fract(phase) - 0.5));
    let ripple = waves * (1.0 - smoothstep(0.10, 0.55, filter_width)) *
        (1.0 - smoothstep(0.4, 2.5, edge));
    let lace = 0.5 + 0.5 * sin(dot(uv, vec2f(8.1, 5.3)) + surface.shore_phase.y + 1.4 * sin(uv.y * 6.7 + surface.shore_phase.z));
    let cells = 0.5 + 0.5 * cos(dot(uv, vec2f(13.4, -9.7)) + surface.shore_phase.w + sin(uv.x * 4.6 + surface.detail_phase.x));
    let details = mix(0.45, smoothstep(0.27, 0.74, max(lace, cells * 0.76)),
        1.0 - smoothstep(0.10, 0.38, footprint));
    let fringe = 1.0 - smoothstep(0.02, 0.55 + swell * 0.3, edge);
    let foam = max(fringe * mix(0.65, 1.0, details), 0.70 * ripple * details);
    if surface.ripple_density > 0.0 {
        return floor(vec2f(foam, ripple) * 3.0 + 0.5) / 3.0;
    }
    return vec2f(foam, ripple);
}

fn water_excluded(relative: vec3f) -> bool {
    let point = vec4f(relative, 1.0);
    for (var i = 0u; i < u32(surface.origin_count.w); i += 1u) {
        let volume = surface.exclusions[i];
        let local = vec3f(dot(volume.row_x, point), dot(volume.row_y, point), dot(volume.row_z, point));
        if volume.half_size.w > 1.5 {
            // Closed-form analytic open-top hull SDF (matches WaterExclusionShape3d::Hull).
            let half_len = volume.hull_a.x;
            let half_beam = volume.hull_a.y;
            let keel_y = volume.hull_a.z;
            let deck_y = volume.hull_a.w;
            let inset = max(volume.hull_b.w, 0.0);
            if local.y >= keel_y + inset && local.y <= deck_y && abs(local.z) <= max(half_len - inset, 0.0) {
                let u = clamp(local.z / max(half_len, 1e-5), -1.0, 1.0);
                let transom = clamp(volume.hull_b.z, 0.0, 1.0);
                let power = select(volume.hull_b.y, volume.hull_b.x, u >= 0.0);
                let base_plan = max(1.0 - pow(abs(u), clamp(power, 0.25, 12.0)), 0.0);
                let plan = select(transom + (1.0 - transom) * base_plan, base_plan, u >= 0.0);
                let v_t = clamp((local.y - keel_y) / max(deck_y - keel_y, 1e-5), 0.0, 1.0);
                let half_w = max(half_beam * plan * sqrt(v_t) - inset, 0.0);
                if abs(local.x) <= half_w {
                    return true;
                }
            }
        } else if all(abs(local) <= volume.half_size.xyz) {
            let radial = local.xz / volume.half_size.x;
            if volume.half_size.w == 0.0 || dot(radial, radial) <= 1.0 {
                return true;
            }
        }
    }
    return false;
}

// Smooth C-infinity lee-face redirection: guarantees N'.V > 0 everywhere while
// preserving overhead front-facing slopes to within O(epsilon^2).
fn visible_water_normal(n: vec3f, up: vec3f, v: vec3f) -> vec3f {
    let nv = dot(n, v);
    return unit(n + v * (sqrt(nv * nv + 0.0064) - nv), up);
}

fn hex_cell_edge(p: vec2f) -> f32 {
    let r = vec2f(1.0, 1.7320508);
    let h = r * 0.5;
    let a = p - r * floor(p / r) - h;
    let b = (p - h) - r * floor((p - h) / r) - h;
    let gv = select(b, a, dot(a, a) < dot(b, b));
    let q = abs(gv);
    return clamp((0.5 - max(dot(q, vec2f(0.5, 0.8660254)), q.x)) * 2.0, 0.0, 1.0);
}

// Two-octave 32 m periodic domain-warped hexagonal bubble rings in world-anchored advected
// material space (0 texture slots). Guards extreme/non-finite inputs before modulo/trig.
fn foam_air_rings(advected_xz: vec2f, footprint: f32) -> vec2f {
    let mean = vec2f(0.42, 0.775);
    if !(footprint >= 0.0) || footprint >= 0.78
        || !(abs(advected_xz.x) < 1e12) || !(abs(advected_xz.y) < 1e12)
    {
        return mean;
    }
    let wrapped = advected_xz - 32.0 * floor(advected_xz * (1.0 / 32.0));
    let ang = wrapped * (2.0 * PI / 32.0);
    let warp = 0.28 * vec2f(
        sin(ang.y * 6.0 + 0.7 * cos(ang.x * 4.0)),
        cos(ang.x * 5.0 - 0.6 * sin(ang.y * 5.0)),
    );
    let p_w = wrapped + warp;
    // Exact integer tile counts over 32 m guarantee seamless wrap without sliding across clipmap rebases.
    let p1 = p_w * vec2f(52.0 / 32.0, 30.0 * 1.7320508 / 32.0);
    let v2 = (wrapped - warp * 0.7) * (1.0 / 32.0);
    let p2 = vec2f(
        dot(v2, vec2f(96.0, 72.0)),
        dot(v2, vec2f(-42.0, 55.0)) * 1.7320508,
    );
    let ring1 = 1.0 - smoothstep(0.06, 0.36, hex_cell_edge(p1));
    let ring2 = 1.0 - smoothstep(0.08, 0.40, hex_cell_edge(p2));
    let fade1 = 1.0 - smoothstep(0.18, 0.78, footprint);
    let fade2 = 1.0 - smoothstep(0.06, 0.28, footprint);
    let o1 = mix(0.42, ring1, fade1);
    let o2 = mix(0.42, ring2, fade2);
    let lace = saturate(0.62 * o1 + 0.38 * o2);
    let bubbles = saturate(0.55 + 0.45 * mix(0.5, 1.0 - hex_cell_edge(p1 * 0.5), fade1));
    return vec2f(lace, bubbles);
}

// Persistent surface state shared by lit water shading and the persistent-only reactive mask.
struct WaterSurfaceState {
    up: vec3f,
    v: vec3f,
    facing: f32,
    normal: vec3f,
    roughness: f32,
    aniso: vec2f, // Wind-aligned (ax, ay) GGX roughnesses.
    ice: vec2f,
    grain: f32,
    ripple_xz: vec2f,
    footprint: f32,
    foam: f32,
    foam_layers: vec3f, // (dense_cap, thin_film, subsurface_bubbles)
    fade: f32,
}

fn sample_water_waves(input: WaterVertex, forward: vec3f, eye: vec4f) -> WaterSurfaceState {
    // Differentiate continuous coordinates before snapping or masking in either fragment entry.
    let dx = dpdx(input.xz);
    let dy = dpdy(input.xz);
    let footprint = max(length(dx), length(dy));
    let channel_steps = transpose(mat2x2f(dpdx(input.river_uv), dpdy(input.river_uv)));
    let up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    var v = -forward;
    if eye.w != 0.0 {
        v = unit(eye.xyz - input.relative, v);
    }
    let facing = select(-1.0, 1.0, dot(up, v) >= 0.0);
    let distance = ocean_distance(input.xz);
    let horizon = horizon_fade(distance);
    let river = surface.caustic_phase.w > 0.0;
    // Snap only the shading sample. Depth, projection and the optical path stay continuous.
    var ripple_xz = input.xz;
    var ripple_uv = input.river_uv;
    if surface.ripple_density > 0.0 {
        let density = surface.ripple_density;
        let snapped = (floor(input.relative.xz * density + surface.grid_phase) - surface.grid_phase) / density;
        let local = transpose(surface.normal_from_local) *
            (vec3f(snapped.x, input.relative.y, snapped.y) - surface.relative_from_local[3].xyz);
        ripple_xz = local.xz;
        if river {
            ripple_uv = ripple_xz;
        }
    }
    // The mask follows the same ice coverage that displaced the vertices.
    @if(WATER_REACTIVE) var ice = input.ice;
    @if(!WATER_REACTIVE) let sampled_ice = field_ice(input.relative, 0.0);
    @if(!WATER_REACTIVE) var ice = vec2f(sampled_ice, saturate(sampled_ice / 0.22));
    var n: vec3f;
    var crest_foam = 0.0;
    var foam = 0.0;
    var foam_layers = vec3f(0.0);
    var roughness = capillary_roughness(input.relative);
    var slope_var = 0.0;
    if river {
        @if(!WATER_REACTIVE) ice = river_ice(input.relative, input.river_uv.y, input.channel);
        var steps = channel_steps;
        if surface.ripple_density > 0.0 { steps = transpose(mat2x2f(dx, dy)); }
        let flow_step = steps * FLOW_K;
        let flow_weight = river_band(flow_step);
        // The modulation creates sidebands at flow +/- ripple. Its phase
        // average is J0(0.65) times the carrier when those bands disappear.
        let side_step = abs(flow_step) + abs(steps * RIPPLE_K);
        let side_weight = river_band(side_step);
        let chop_weight = river_band(steps * CHOP_K);
        let amplitude = 0.32 + input.channel.z * 0.68;
        let bump = river_ripple(ripple_uv, amplitude);
        let carrier = amplitude * sin(dot(ripple_uv, FLOW_K) - surface.caustic_phase.x * 2.0);
        let j0 = 0.89713;
        let filtered = flow_weight * mix(j0 * carrier, bump, side_weight);
        let chop = chop_weight * sin(dot(ripple_uv, CHOP_K) - surface.caustic_phase.y);
        n = unit(up + vec3f(0.15 * filtered, 0.0, 0.11 * chop), up);

        // Each sinusoidal slope contributes A^2/2. Add lost slope variance
        // to GGX alpha^2 (perceptual roughness^4), including the ice blend.
        let flow_power = flow_weight * flow_weight * mix(j0 * j0, 1.0, side_weight * side_weight);
        let slopes = vec2f(0.15 * amplitude, 0.11) * (1.0 - ice.y);
        let variance = 0.5 * dot(slopes * slopes, vec2f(1.0 - flow_power, 1.0 - chop_weight * chop_weight));
        let alpha = roughness * roughness;
        roughness = sqrt(sqrt(min(1.0, alpha * alpha + variance)));

        // Thresholding and breakup introduce harmonics and sum frequencies.
        // Fade final coverage, including any artistic quantization, to its mean.
        let breakup_step = channel_steps * FOAM_K;
        let foam_weight = river_band(max(2.0 * abs(flow_step), side_step) + abs(breakup_step));
        let broken = 0.5 + 0.5 * sin(dot(input.river_uv, FOAM_K));
        var rapids = smoothstep(0.64, 0.96, bump) * input.channel.z * broken;
        if surface.ripple_density > 0.0 {
            rapids = floor(rapids * 3.0 + 0.5) / 3.0;
        }
        let mean = 0.5 * input.channel.z * mean_rapid_coverage(amplitude);
        foam = mix(mean, rapids, foam_weight) * (1.0 - ice.y) * 0.72;
        foam_layers = vec3f(foam, 0.0, 0.0);
    } else if (surface.control.x & 1u) != 0u {
        var slope = vec2f(0.0);
        var jacobian = 1.0;
        var foam_lod = 0.0;
        for (var cascade = 0u; cascade < 3u; cascade += 1u) {
            let inv_patch = surface.ocean[cascade];
            let weight = cascade_weight(surface.ocean.xyz, surface.wave.w, cascade, distance, footprint);
            let uv = ocean_uv(ripple_xz, inv_patch, surface.wave.w, surface.band_phase[cascade].xy);
            let sample = textureSampleGrad(
                ocean_normal,
                ocean_sampler,
                uv,
                cascade,
                dx * inv_patch,
                dy * inv_patch,
            );
            let resolved_s2 = dot(sample.xy, sample.xy);
            let mip_var = max(0.0, sample.z - resolved_s2);
            slope += sample.xy * weight;
            slope_var += mip_var + (1.0 - weight * weight) * resolved_s2;
            jacobian += weight * (sample.w - 1.0);
            foam_lod = max(foam_lod, weight);
        }
        // Conserve slope energy removed when macro normals flatten toward the horizon.
        slope_var += horizon * (2.0 - horizon) * dot(slope, slope);
        slope_var *= (1.0 - ice.y) * (1.0 - ice.y);
        crest_foam = crest_coverage(jacobian, surface.wave.x) * foam_lod;
        n = unit(surface.normal_from_local * vec3f(slope.x, 1.0, slope.y), up);
    } else {
        var detail = 1.0;
        if surface.control.w != 0u {
            let spacing = max(max(surface.clipmap.z, footprint), distance / (0.5 * surface.geometry.z));
            detail = 1.0 - smoothstep(0.8, 2.8, spacing * surface.phase.w);
        }
        n = wave_normal(ripple_xz, up, detail);
    }
    let alpha0 = roughness * roughness;
    let a2_base = alpha0 * alpha0;
    let aniso = vec2f(
        sqrt(clamp(a2_base + 1.22 * slope_var, 0.002025 * 0.002025, 1.0)),
        sqrt(clamp(a2_base + 0.78 * slope_var, 0.002025 * 0.002025, 1.0)),
    );
    roughness = clamp(sqrt(sqrt(min(1.0, a2_base + slope_var))), 0.045, 1.0);
    let base = (surface.relative_from_local * vec4f(ripple_xz.x, 0.0, ripple_xz.y, 1.0)).xyz;
    let wake = water_wake(base, up);
    let swe = sample_swe_wake(base.xz);
    let analytic_grad = wake.gradient * (1.0 - swe.coverage);
    let swe_grad = vec3f(swe.data.y, 0.0, swe.data.z);
    let grain = sin(input.xz.x * 63.0 + sin(input.xz.y * 38.0)) * sin(input.xz.y * 71.0);
    let glaze = unit(up + vec3f(grain * 0.10, 0.0, grain * 0.06), up);
    n = unit(mix(mix(n - analytic_grad - swe_grad, up, horizon), glaze, ice.y), up) * facing;
    if facing > 0.0 { n = visible_water_normal(n, up, v); }
    if !river && facing > 0.0 {
        let history_uv = (ripple_xz - surface.foam_region.xy) * surface.foam_region.zw;
        let margin = min(history_uv, vec2f(1.0) - history_uv);
        let tile_fade = smoothstep(0.0, 0.025, min(margin.x, margin.y));
        // P2-1: `control.y` encodes regular foam layer as `layer + 1` (0 = none), preventing
        // wake-only Gerstner water from sampling SWE wake layer 0 as foam history.
        var raw_history = vec4f(0.0);
        if surface.control.y != 0u {
            raw_history = textureSampleLevel(foam_history, reflection_sampler, history_uv,
                surface.control.y - 1u, 0.0);
        }
        let hist_cap = raw_history.r * tile_fade;
        let hist_offset = raw_history.gb * tile_fade;
        let hist_air = raw_history.a * tile_fade;
        let foam_anchor = vec2f(surface.shallow.w, surface.deep.w);
        let rings = foam_air_rings(ripple_xz + foam_anchor - hist_offset, footprint);
        let wake_foam = max(0.72 * wake.foam * (1.0 - swe.coverage), 0.85 * swe.data.w);
        // Bathymetry breaking / swash foam forwarded from vertex stage (P1-4, +0 frag textures).
        let shoal_foam = saturate(input.channel.y * 0.82);
        let cap_signal = max(max(max(0.78 * crest_foam * surface.ocean.w, wake_foam), shoal_foam), hist_cap);
        let air_signal = max(max(hist_air, swe.data.w * 0.72), cap_signal * 0.65);
        var dense_cap = saturate(cap_signal * mix(0.68, 1.15, rings.x)) * (1.0 - horizon);
        var thin_film = saturate((air_signal * 0.75 + cap_signal * 0.35) * rings.x) * (1.0 - horizon);
        var subsurface_bubbles = saturate(air_signal * 0.85 * rings.y) * (1.0 - horizon);
        if surface.ripple_density > 0.0 {
            dense_cap = floor(dense_cap * 3.0 + 0.5) / 3.0;
            thin_film = floor(thin_film * 3.0 + 0.5) / 3.0;
            subsurface_bubbles = floor(subsurface_bubbles * 3.0 + 0.5) / 3.0;
        }
        foam_layers = vec3f(dense_cap, thin_film, subsurface_bubbles);
        foam = saturate(max(dense_cap, max(thin_film * 0.65, subsurface_bubbles * 0.30)));
    }
    let bank = select(0.0, smoothstep(0.94, 1.0, abs(input.river_uv.y)), river);
    return WaterSurfaceState(
        up, v, facing, n, roughness, aniso, ice, grain, ripple_xz, footprint, foam, foam_layers,
        max(bank, horizon),
    );
}

@if(!WATER_REACTIVE)
struct WaterSample {
    up: vec3f,
    v: vec3f,
    facing: f32,
    normal: vec3f,
    ice: vec2f,
    grain: f32,
    roughness: f32,
    direct: WaterLighting,
    behind_water: bool,
    bottom: vec3f,
    column: f32,
    path: f32,
    shore: vec2f,
    foam: f32,
    foam_layers: vec3f,
    fade: f32,
}

@if(!WATER_REACTIVE)
fn sample_water(input: WaterVertex) -> WaterSample {
    let base = sample_water_waves(input, pbr_view.forward.xyz, relative_eye(pbr_view.clip_to_world));
    let pixel = input.position.xy;
    let texel = viewport_texel(vec2i(pixel));
    let depth = textureLoad(opaque_depth, texel, 0);
    let behind_water = depth > 0.0 && depth <= input.position.z + 0.000001;
    let f0 = vec3f(mix(surface.optical.y, 0.052, base.ice.y));
    let roughness = base.roughness;
    let direct = water_direct_lighting(
        input, base.normal, base.v, base.up, base.facing, f0, roughness, base.aniso.x, base.aniso.y,
    );
    var column = 1000.0;
    var path = 1000.0;
    var bottom = input.relative;
    if behind_water {
        bottom = unproject(vec2f(texel) + 0.5, depth);
        let water_to_bottom = bottom - input.relative;
        column = max(dot(water_to_bottom, -base.up * base.facing), 0.0);
        path = max(dot(water_to_bottom, -base.v), 0.0);
    }
    var shore = vec2f(0.0);
    let column_width = fwidth(column);
    if surface.foam.w > 0.0 && behind_water && base.facing > 0.0 && base.ice.y < 0.95 {
        shore = shoreline(base.ripple_xz, column, base.footprint, column_width);
        shore.x *= 1.0 - base.ice.y;
    }
    return WaterSample(base.up, base.v, base.facing, base.normal, base.ice, base.grain, roughness, direct,
        behind_water, bottom, column, path, shore, base.foam, base.foam_layers, base.fade);
}

fn discard_uncovered_water(input: WaterVertex) {
    if water_excluded(input.relative) || horizon_fade(ocean_distance(input.xz)) >= 1.0 { discard; }
}

// Reuse the displaced surface and its exact holes. No previous wave field is retained.
@if(WATER_REACTIVE)
@fragment fn fs_invalid_motion(input: WaterVertex) -> @location(0) vec4f {
    discard_uncovered_water(input);
    return vec4f(0.0);
}

@if(WATER_REACTIVE)
@fragment fn fs_reactive(input: WaterVertex) -> @location(0) f32 {
    let water = sample_water_waves(
        input,
        reactive_view.forward_exposure.xyz,
        relative_eye(reactive_view.clip_to_world),
    );
    discard_uncovered_water(input);
    let f0 = vec3f(mix(surface.optical.y, 0.052, water.ice.y));
    let l = -reactive_view.sun_direction.xyz;
    let roughness = water.roughness;
    let frame = water_tangent_frame(water.normal);
    var brdf = water_ggx_aniso(
        f0, water.aniso.x, water.aniso.y, water.normal, frame[0], frame[1], water.v, l,
    );
    if surface.specular_steps > 0u {
        let levels = f32(surface.specular_steps);
        brdf = floor(clamp(brdf, vec3f(0.0), vec3f(1.0)) * levels + 0.5) / levels;
    }
    let glint_mask = water_foam_glint_mask(water.foam_layers);
    let specular = brdf * glint_mask * reactive_view.sun_radiance.rgb * reactive_view.forward_exposure.w;
    let glint = max(specular.x, max(specular.y, specular.z));
    // Guard IEEE-754 +Inf / -Inf / NaN explicitly before tone-mapping (Inf / Inf == NaN).
    let glint_bits = bitcast<u32>(glint);
    let glint_special = (glint_bits & 0x7f800000u) == 0x7f800000u;
    let glint_pos_inf = (glint_bits & 0x007fffffu) == 0u && (glint_bits & 0x80000000u) == 0u;
    let safe_glint = max(glint, 0.0);
    let glint_term = select(
        safe_glint / (safe_glint + 0.35),
        select(0.0, 1.0, glint_pos_inf),
        glint_special,
    );
    let slope = length(water.normal - water.up * water.facing);
    let ripples = smoothstep(0.0, 0.28, slope) * (1.0 - roughness);
    let response = water.foam + 0.45 * ripples + glint_term;
    let result = clamp(response, 0.0, 1.0) * (1.0 - water.fade) * (1.0 - water.ice.y);
    let result_bits = bitcast<u32>(result);
    let result_finite = (result_bits & 0x7f800000u) != 0x7f800000u;
    return select(0.0, clamp(result, 0.0, 1.0), result_finite);
}

@if(!WATER_REACTIVE)
fn finite_hdr(rgb: vec3f) -> vec3f {
    let clamped = clamp(rgb, vec3f(0.0), vec3f(65000.0));
    let bits = bitcast<vec3u>(rgb);
    let finite_mask = (bits & vec3u(0x7f800000u)) != vec3u(0x7f800000u);
    let pos_inf = bits == vec3u(0x7f800000u);
    return select(select(vec3f(0.0), vec3f(65000.0), pos_inf), clamped, finite_mask);
}

@if(!WATER_REACTIVE)
@fragment fn fs_main(input: WaterVertex) -> @location(0) vec4f {
    let water = sample_water(input);
    let pixel = input.position.xy;
    let texel = viewport_texel(vec2i(pixel));
    let eye = relative_eye(pbr_view.clip_to_world);
    let river = surface.caustic_phase.w > 0.0;
    let n = water.normal;
    let up = water.up;
    let v = water.v;
    let facing = water.facing;
    let ice = water.ice;
    let grain = water.grain;
    let direct = water.direct;
    let f0 = vec3f(mix(surface.optical.y, 0.052, ice.y));
    let behind_water = water.behind_water;
    let column = water.column;
    let bottom = water.bottom;
    let path = water.path;
    var caustics = vec3f(0.0);
    let diffuse = water_diffuse(n) + direct.diffuse;
    let shallow_radiance = select(surface.shallow.rgb, input.tint.rgb, river) * diffuse;
    let deep_radiance = surface.deep.rgb * diffuse;
    let foam_radiance = surface.foam.rgb * diffuse;
    // Evaluate shadow receiver derivatives before masking by the fragment's depth or facing.
    if surface.wave.z > 0.0 && pbr_view.counts.w != 0u {
        let caustic_column = select(0.0, column, behind_water && facing > 0.0);
        caustics = shallow_caustics(bottom, up, caustic_column, pixel) * (1.0 - ice.y);
    }

    // All quad derivatives, including caustic shadow footprints, have run.
    // Leave cleared sky depth untouched beyond the continuous color fade.
    discard_uncovered_water(input);
    let nv = unit(surface.world_normal_to_view * n, vec3f(0.0, 1.0, 0.0));
    let offset = vec2f(nv.x, -nv.y) * surface.optical.x;
    let shallow_fade = smoothstep(0.0, max(surface.foam.w, 0.15), column);
    let uv = pixel * surface.attachment.zw;
    let projected_uv = uv + offset * shallow_fade * vec2f(surface.region.active_rect.zw) * surface.attachment.zw;
    let refracted_uv = region_clamp_uv(surface.region, projected_uv);
    let exposure = pbr_view.fog.near_center.w;
    let fog = pbr_view.fog;
    let camera_path = fog_path(input.relative, fog, eye, pbr_view.forward.xyz);
    let front_scattering = fog_scattering(camera_path, fog) * exposure;
    let radiance_scale = camera_path.w * exposure;
    let background = textureLoad(opaque_color, texel, 0).rgb;
    // The snapshot already includes front scattering and extinction. Remove front
    // scattering before applying water attenuation and coverage to the transmitted light.
    var refracted = select(deep_radiance * radiance_scale, background - front_scattering, behind_water);
    if behind_water && surface.optical.x > 0.0 && shallow_fade > 0.0 {
        let candidate = scene_sample(refracted_uv, input.relative, n, up * facing, column, facing);
        refracted = mix(refracted, candidate.rgb - front_scattering, candidate.a);
    }

    if facing < 0.0 {
        // Trace the reciprocal water-to-air ray. Basic radiance conservation multiplies
        // transmitted air radiance by n_water^2 = 1.7778 inside Snell's window.
        let snell_n2 = 1.7778;
        let eta = 1.3333;
        let ci = saturate(dot(n, v));
        let sin2 = eta * eta * max(1.0 - ci * ci, 0.0);
        let bed = surface.deep.rgb * (water_diffuse(up) + direct.downward);
        var radiance = bed * camera_path.w;
        if sin2 < 1.0 {
            let ct = sqrt(max(1.0 - sin2, 0.0));
            let ray = unit(-eta * v + (eta * ci - ct) * n, up);
            let rs = (eta * ci - ct) / max(eta * ci + ct, 1e-6);
            let rp = (ci - eta * ct) / max(ci + eta * ct, 1e-6);
            let reflectance = saturate(0.5 * (rs * rs + rp * rp));
            var transmitted = refracted / max(exposure, 1e-6);
            if !behind_water || any(projected_uv != refracted_uv) {
                transmitted = (water_reflection(ray, water.roughness, pixel, input.relative)
                    + direct.sun_disc) * camera_path.w;
            }
            radiance = mix(transmitted * snell_n2, bed * camera_path.w, reflectance);
        }
        let underside = mix(radiance, bed * camera_path.w, ice.y) * exposure + front_scattering;
        return vec4f(finite_hdr(mix(underside, background, water.fade)), 1.0);
    }

    let clarity = select(1.0, mix(1.65, 0.66, input.tint.w), river);
    let extinction = exp(-min(path, 1000.0) * (surface.absorption.rgb * clarity + 2.0 * ice.x));
    let depth_tint = mix(shallow_radiance, deep_radiance, 1.0 - exp(-column));
    var transmitted = refracted * extinction + depth_tint * radiance_scale * (vec3f(1.0) - extinction);
    // Layer 1 (Foam): subsurface bubble plume sits beneath surface Fresnel reflection and glints.
    let dense_cap = water.foam_layers.x;
    let thin_film = water.foam_layers.y;
    let subsurface_bubbles = water.foam_layers.z;
    if subsurface_bubbles > 0.0 {
        let plume_color = mix(surface.shallow.rgb, surface.foam.rgb, 0.55) * diffuse * radiance_scale;
        transmitted = mix(transmitted, plume_color, subsurface_bubbles * 0.72);
    }
    // Steep cross-slopes can still send a visible facet's ray below the plane.
    // Project it onto the horizon before both environment and screen tracing.
    var reflected_ray = reflect(-v, n);
    let elevation = dot(reflected_ray, up);
    if elevation < 0.0 {
        let horizon_fallback = unit(-v + dot(v, up) * up, up);
        reflected_ray = unit(reflected_ray - elevation * up, horizon_fallback);
    }
    var planar_sample = vec4f(0.0);
    if surface.optical.w != 0.0 {
        var base_uv = view_uv(pixel - surface.jitter_pixels.xy);
        if surface.optical.w < 0.0 {
            base_uv.x = 1.0 - base_uv.x;
        }
        // The published planar RTT is a full display image after reconstruction.
        let reflection_uv = region_clamp_uv(surface.planar_region, base_uv + offset * 0.25);
        planar_sample = textureSampleLevel(planar_reflection, reflection_sampler, reflection_uv, 0.0);
    }
    var reflection = water_reflection(reflected_ray, water.roughness, pixel, input.relative);
    let reflectance = water_fresnel_rough(f0, clamp(dot(n, v), 0.0, 1.0), water.roughness);
    if facing > 0.0 && surface.reflection.x > 0.0 && planar_sample.a < 0.98 {
        let ssr = screen_reflection(input.relative, reflected_ray, up, n, water.roughness);
        reflection = mix(reflection, ssr.rgb, ssr.a);
    }
    if surface.optical.w != 0.0 {
        reflection = planar_sample.rgb / surface.reflection.y + reflection * (1.0 - planar_sample.a);
    }
    // Layer 3 dense whitecaps and Layer 2 thin film attenuate wet specular glints.
    let glint_mask = water_foam_glint_mask(water.foam_layers);
    var color = mix(transmitted, reflection * radiance_scale, reflectance)
        + (direct.specular * glint_mask + direct.subsurface) * radiance_scale;
    color = mix(color + shallow_radiance * (0.13 * water.shore.y * radiance_scale),
        foam_radiance * radiance_scale, water.shore.x);
    color += caustics * radiance_scale * extinction * (vec3f(1.0) - reflectance);
    // Layer 2 (Foam): translucent backlit thin foam film over surface reflection.
    if thin_film > 0.0 {
        let backlit_film = (foam_radiance * 0.92 + direct.subsurface * 0.45) * radiance_scale;
        color = mix(color, backlit_film, thin_film * 0.58);
    }
    // Layer 3 (Foam): relief-shaded opaque dense whitecap.
    if dense_cap > 0.0 {
        let relief = 0.88 + 0.12 * saturate(dot(n, up) + 0.15 * grain);
        color = mix(color, foam_radiance * relief * radiance_scale, dense_cap);
    }
    @if(WATER_HOOK) let foam_mask = mix(water.shore.x, 1.0, water.foam);
    // River banks and the ocean rim share continuous background coverage.
    let frosting = vec3f(0.48, 0.68, 0.78) * diffuse * (0.66 + 0.16 * grain);
    color = mix(color, frosting * radiance_scale + direct.specular * radiance_scale, ice.y * 0.76);
    @if(WATER_HOOK) color = water_surface(WaterSurfaceInput(
        surface.origin_count.xyz + input.lattice_offset, input.relative, n, v, column, clamp(foam_mask, 0.0, 1.0),
        reflectance.x, refracted, reflection * radiance_scale, color, surface.wave.y, surface.custom_params));
    return vec4f(finite_hdr(mix(color + front_scattering, background, water.fade)), 1.0);
}
