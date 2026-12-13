import package::gi::lattice::{Lattice, oct_direction, tile_origin, wrap_index};
import package::gi::screen::{ScreenCamera, depth_at, facing_normal, on_screen, project, unproject};

struct Update {
    camera: ScreenCamera,
    lattice: Lattice,
    current_to_previous: mat4x4f,
    sun_direction_history: vec4f,
    sun_radiance: vec4f,
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    ambient: vec4f,
}

@group(0) @binding(0) var<uniform> view: Update;
@group(0) @binding(1) var previous_irradiance: texture_2d<f32>;
@group(0) @binding(2) var previous_distance: texture_2d<f32>;
@group(0) @binding(3) var current_irradiance: texture_storage_2d<rgba16float, write>;
@group(0) @binding(4) var current_distance: texture_storage_2d<rgba16float, write>;
@group(0) @binding(5) var resolved_depth: texture_depth_2d;
@group(0) @binding(6) var previous_scene: texture_2d<f32>;
@group(0) @binding(7) var previous_scene_depth: texture_2d<f32>;

const RAYS = 64u;
const TRACE_STEPS = 12u;
// 2 KiB. One workgroup shares probe rays across every texel in both octahedra.
var<workgroup> ray_directions: array<vec4f, 64>;
var<workgroup> ray_results: array<vec4f, 64>;

fn scene_bounce(point: vec3f, normal: vec3f) -> vec3f {
    let sky = mix(view.sky_horizon.rgb, view.sky_zenith.rgb, max(normal.y, 0.0));
    let direct = view.sun_radiance.rgb * max(dot(view.sun_direction_history.xyz, normal), 0.0);
    let analytic = clamp((view.ambient.rgb + sky + direct * (1.0 / 3.14159265)) * 0.35, vec3f(0.0), vec3f(8.0));
    if view.sun_direction_history.w == 0.0 {
        return analytic;
    }
    let clip = view.current_to_previous * vec4f(point, 1.0);
    if clip.w <= 0.0 {
        return analytic;
    }
    let ndc = clip.xyz / clip.w;
    let uv = ndc.xy * vec2f(0.5, -0.5) + 0.5;
    if any(uv < vec2f(0.0)) || any(uv >= vec2f(1.0)) || ndc.z <= 0.0 || ndc.z > 1.0 {
        return analytic;
    }
    let pixel = vec2i(view.camera.viewport.xy) + vec2i(uv * vec2f(view.camera.viewport.zw));
    let depth = textureLoad(previous_scene_depth, pixel, 0).r;
    if depth <= 0.0 || abs(depth - ndc.z) > max(0.004 * ndc.z, 0.00005) {
        return analytic;
    }
    return mix(analytic, min(textureLoad(previous_scene, pixel, 0).rgb, vec3f(8.0)), 0.65);
}

fn trace(origin: vec3f, direction: vec3f) -> vec4f {
    let spacing = view.lattice.first_probe_spacing.w;
    let max_distance = view.lattice.blending.y;
    let thickness = spacing * 0.26;
    var previous_gap = -thickness;
    for (var step = 1u; step <= TRACE_STEPS; step += 1u) {
        let t = f32(step) / f32(TRACE_STEPS);
        let position = origin + direction * (t * t * max_distance);
        let raster = project(view.camera, position);
        let pixel = vec2i(floor(raster.xy));
        if raster.z <= 0.0 || raster.z > 1.0 || !on_screen(view.camera, pixel) {
            continue;
        }
        let z = depth_at(view.camera, resolved_depth, pixel);
        if z <= 0.0 {
            continue;
        }
        let hit = unproject(view.camera, pixel, z);
        let gap = dot(position - hit, view.camera.forward.xyz);
        let normal = facing_normal(view.camera, resolved_depth, pixel, z, hit);
        if gap >= 0.0 && gap <= thickness && previous_gap < 0.0 && dot(-direction, normal) > 0.03 {
            return vec4f(scene_bounce(hit, normal), clamp(length(hit - origin) / max_distance, 0.001, 1.0));
        }
        previous_gap = gap;
    }
    // Misses reserve the static diffuse environment for the material's GI fallback.
    return vec4f(0.0, 0.0, 0.0, 1.0);
}

fn irradiance(texel: vec2u, oct: u32) -> vec4f {
    let normal = oct_direction(texel, oct);
    var value = vec3f(0.0);
    for (var ray = 0u; ray < RAYS; ray += 1u) {
        let weight = max(dot(normal, ray_directions[ray].xyz), 0.0);
        value += ray_results[ray].rgb * weight;
    }
    return vec4f(value * (4.0 / f32(RAYS)), 1.0);
}

fn distance_moments(texel: vec2u, oct: u32) -> vec4f {
    let direction = oct_direction(texel, oct);
    var value = vec2f(0.0);
    var total = 0.0;
    for (var ray = 0u; ray < RAYS; ray += 1u) {
        let cosine = max(dot(direction, ray_directions[ray].xyz), 0.0);
        let weight = pow(cosine, 24.0);
        let distance = ray_results[ray].w;
        value += weight * vec2f(distance, distance * distance);
        total += weight;
    }
    return vec4f(value / max(total, 1e-6), 0.0, 1.0);
}

@compute @workgroup_size(64)
fn main(@builtin(workgroup_id) slot: vec3u, @builtin(local_invocation_index) lane: u32) {
    let lattice = view.lattice;
    let counts = lattice.counts.xyz;
    let local = wrap_index(vec3i(slot) - lattice.scroll.xyz, counts);
    let previous_local = vec3i(local) + lattice.shift.xyz;
    let retained = lattice.oct_phase_valid.w != 0u && all(previous_local >= vec3i(0)) && all(previous_local < vec3i(counts));
    let index = (slot.z * counts.y + slot.y) * counts.x + slot.x;
    // A new toroidal slot must be valid before the resolve can interpolate across it.
    let refresh = !retained || index % 4u == lattice.oct_phase_valid.z;
    if refresh {
        let y = 1.0 - 2.0 * (f32(lane) + 0.5) / f32(RAYS);
        let phase = fract(f32(index) * 0.75487766) * 6.2831853;
        let angle = f32(lane) * 2.39996323 + phase;
        let r = sqrt(max(0.0, 1.0 - y * y));
        let direction = vec3f(r * cos(angle), y, r * sin(angle));
        let origin = lattice.first_probe_spacing.xyz + vec3f(local) * lattice.first_probe_spacing.w;
        ray_directions[lane] = vec4f(direction, 0.0);
        ray_results[lane] = trace(origin, direction);
    }
    workgroupBarrier();
    let ir_oct = lattice.oct_phase_valid.x;
    let distance_oct = lattice.oct_phase_valid.y;
    let ir_origin = tile_origin(slot, counts, ir_oct);
    let distance_origin = tile_origin(slot, counts, distance_oct);
    for (var index_in_tile = lane; index_in_tile < ir_oct * ir_oct; index_in_tile += RAYS) {
        let texel = vec2u(index_in_tile % ir_oct, index_in_tile / ir_oct);
        let pixel = vec2i(ir_origin + texel);
        var value = vec4f(0.0);
        if retained {
            value = textureLoad(previous_irradiance, pixel, 0);
        }
        if refresh {
            value = mix(irradiance(texel, ir_oct), value, lattice.blending.x * value.a);
        }
        textureStore(current_irradiance, pixel, value);
    }
    for (var index_in_tile = lane; index_in_tile < distance_oct * distance_oct; index_in_tile += RAYS) {
        let texel = vec2u(index_in_tile % distance_oct, index_in_tile / distance_oct);
        let pixel = vec2i(distance_origin + texel);
        var value = vec4f(0.0);
        if retained {
            value = textureLoad(previous_distance, pixel, 0);
        }
        if refresh {
            value = mix(distance_moments(texel, distance_oct), value, lattice.blending.x * value.a);
        }
        textureStore(current_distance, pixel, value);
    }
}
