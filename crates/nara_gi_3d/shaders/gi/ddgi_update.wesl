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

struct Volume {
    center_box: vec4f,
    inverse_axes: array<vec4f, 3>,
    parameters: vec4f,
}

struct Influences {
    counts: vec4u,
    dirty: array<Volume, 16>,
    proxies: array<Volume, 32>,
}

@group(0) @binding(8) var<storage, read> influences: Influences;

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

fn trace_screen(origin: vec3f, direction: vec3f) -> vec4f {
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
        if gap >= 0.0 && gap <= thickness && previous_gap < 0.0 {
            let normal = facing_normal(view.camera, resolved_depth, pixel, z, hit);
            if dot(-direction, normal) > 0.03 {
                return vec4f(scene_bounce(hit, normal), length(hit - origin));
            }
        }
        previous_gap = gap;
    }
    // Misses reserve the static diffuse environment for the material's GI fallback.
    return vec4f(0.0, 0.0, 0.0, -1.0);
}

fn to_unit_shape(volume: Volume, vector: vec3f) -> vec3f {
    return vec3f(dot(volume.inverse_axes[0].xyz, vector), dot(volume.inverse_axes[1].xyz, vector), dot(volume.inverse_axes[2].xyz, vector));
}

fn dirty_override(origin: vec3f, base: f32) -> vec2f {
    var result = vec2f(base, 0.0);
    for (var i = 0u; i < influences.counts.x; i += 1u) {
        let region = influences.dirty[i];
        let p = to_unit_shape(region, origin - region.center_box.xyz);
        if select(dot(p, p) <= 1.0, all(abs(p) <= vec3f(1.0)), region.center_box.w != 0.0) {
            let weight = mix(base, min(region.parameters.y, base), region.parameters.x);
            result = vec2f(min(result.x, weight), 1.0);
        }
    }
    return result;
}

fn box_hit(origin: vec3f, direction: vec3f, limit: f32) -> f32 {
    var enter = -limit;
    var leave = 2.0 * limit;
    for (var axis = 0u; axis < 3u; axis += 1u) {
        let o = origin[axis];
        let d = direction[axis];
        if d == 0.0 {
            if abs(o) > 1.0 {
                return -1.0;
            }
        } else {
            let a = (-1.0 - o) / d;
            let b = (1.0 - o) / d;
            enter = max(enter, min(a, b));
            leave = min(leave, max(a, b));
        }
    }
    if leave < enter {
        return -1.0;
    }
    return select(leave, enter, enter > 0.0);
}

fn sphere_hit(origin: vec3f, direction: vec3f) -> f32 {
    let speed = length(direction);
    if speed <= 0.0 {
        return -1.0;
    }
    let axis = direction / speed;
    let nearest = -dot(origin, axis);
    let cross_ray = origin + nearest * axis;
    let discriminant = 1.0 - dot(cross_ray, cross_ray);
    if discriminant < 0.0 {
        return -1.0;
    }
    let offset = sqrt(discriminant);
    let enter = nearest - offset;
    return select(nearest + offset, enter, enter > 0.0) / speed;
}

fn trace(origin: vec3f, direction: vec3f) -> vec4f {
    return closest_hit(origin, direction, trace_screen(origin, direction));
}

fn closest_hit(origin: vec3f, direction: vec3f, screen: vec4f) -> vec4f {
    let max_distance = view.lattice.blending.y;
    var closest = screen.w;
    var radiance = screen.rgb;
    var proxy_hit = false;
    for (var i = 0u; i < influences.counts.y; i += 1u) {
        let proxy = influences.proxies[i];
        let p = to_unit_shape(proxy, origin - proxy.center_box.xyz);
        let d = to_unit_shape(proxy, direction);
        let limit = min(select(max_distance, closest, closest >= 0.0), proxy.parameters.w);
        var distance: f32;
        if proxy.center_box.w == 0.0 {
            distance = sphere_hit(p, d);
        } else {
            distance = box_hit(p, d, limit);
        }
        if distance > 0.0 && distance <= proxy.parameters.w && distance <= max_distance && (closest < 0.0 || distance < closest) {
            closest = distance;
            radiance = proxy.parameters.rgb;
            proxy_hit = true;
        }
    }
    // In attribution modes the irradiance atlas carries cosine-weighted source
    // fractions. Preserve real hit distances for the normal visibility tests.
    if view.ambient.w == 1.0 || view.ambient.w == 3.0 {
        radiance = select(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 1.0, 0.0), screen.w >= 0.0);
        radiance = select(radiance, vec3f(1.0, 0.0, 0.0), proxy_hit);
    }
    return vec4f(radiance, clamp(select(max_distance, closest, closest >= 0.0) / max_distance, 0.001, 1.0));
}

fn adaptive_hysteresis(sample: vec3f, history: vec3f, base: f32) -> f32 {
    let strength = view.lattice.blending.z;
    if strength == 0.0 {
        return base;
    }
    // Compare perceptually compressed luminance and opponent colors. The denominator
    // stabilizes very dark texels, and the smooth thresholds suppress small fluctuations.
    let a = sqrt(max(sample, vec3f(0.0)));
    let b = sqrt(max(history, vec3f(0.0)));
    let luma = vec3f(0.2126, 0.7152, 0.0722);
    let luminance_a = dot(a, luma);
    let luminance_b = dot(b, luma);
    let delta = a - b;
    let chroma = max(abs(delta.r - delta.g), abs(delta.b - delta.g));
    let scale = max(luminance_a, luminance_b) + 0.15;
    let change = max(abs(luminance_a - luminance_b), 0.5 * chroma) / scale;
    return base * (1.0 - strength * smoothstep(0.12, 0.65, change));
}

fn irradiance(texel: vec2u, oct: u32) -> vec4f {
    let normal = oct_direction(texel, oct);
    var value = vec3f(0.0);
    for (var ray = 0u; ray < RAYS; ray += 1u) {
        let weight = max(dot(normal, ray_directions[ray].xyz), 0.0);
        value += ray_results[ray].rgb * weight;
    }
    return vec4f(min(value * (4.0 / f32(RAYS)), vec3f(65504.0)), 1.0);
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

var<workgroup> probe_dirty: vec2f;
var<workgroup> tile_scratch: array<vec4f, 256>;

fn border_mapping(b: u32, oct: u32) -> vec3u {
    if b < oct {
        return vec3u(1u + b, 0u, oct - 1u - b);
    }
    if b < 2u * oct {
        let i = b - oct;
        return vec3u(1u + i, oct + 1u, (oct - 1u) * oct + (oct - 1u - i));
    }
    if b < 3u * oct {
        let i = b - 2u * oct;
        return vec3u(0u, 1u + i, (oct - 1u - i) * oct);
    }
    if b < 4u * oct {
        let i = b - 3u * oct;
        return vec3u(oct + 1u, 1u + i, (oct - 1u - i) * oct + (oct - 1u));
    }
    let corner = b - 4u * oct;
    if corner == 0u {
        return vec3u(0u, 0u, (oct - 1u) * oct + (oct - 1u));
    }
    if corner == 1u {
        return vec3u(oct + 1u, 0u, (oct - 1u) * oct);
    }
    if corner == 2u {
        return vec3u(0u, oct + 1u, oct - 1u);
    }
    return vec3u(oct + 1u, oct + 1u, 0u);
}

@compute @workgroup_size(64)
fn main(@builtin(workgroup_id) slot: vec3u, @builtin(local_invocation_index) lane: u32) {
    let lattice = view.lattice;
    let counts = lattice.counts.xyz;
    let local = wrap_index(vec3i(slot) - lattice.scroll.xyz, counts);
    let previous_local = vec3i(local) + lattice.shift.xyz;
    let retained = lattice.oct_phase_valid.w != 0u && all(previous_local >= vec3i(0)) && all(previous_local < vec3i(counts));
    let index = (slot.z * counts.y + slot.y) * counts.x + slot.x;
    let origin = lattice.first_probe_spacing.xyz + vec3f(local) * lattice.first_probe_spacing.w;
    if lane == 0u {
        probe_dirty = dirty_override(origin, lattice.blending.x);
    }
    workgroupBarrier();
    let dirty = probe_dirty;
    // A new toroidal slot must be valid before the resolve can interpolate across it.
    let refresh = !retained || dirty.y != 0.0 || index % 4u == lattice.oct_phase_valid.z;
    if refresh {
        let y = 1.0 - 2.0 * (f32(lane) + 0.5) / f32(RAYS);
        let phase = fract(f32(index) * 0.75487766) * 6.2831853;
        let angle = f32(lane) * 2.39996323 + phase;
        let r = sqrt(max(0.0, 1.0 - y * y));
        let direction = vec3f(r * cos(angle), y, r * sin(angle));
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
        let pixel = vec2i(ir_origin + vec2u(1u) + texel);
        var value = vec4f(0.0);
        if retained {
            value = textureLoad(previous_irradiance, pixel, 0);
        }
        if refresh {
            let sample = irradiance(texel, ir_oct);
            let adaptive = adaptive_hysteresis(sample.rgb, value.rgb, lattice.blending.x);
            value = mix(sample, value, min(adaptive, dirty.x) * value.a);
        }
        tile_scratch[index_in_tile] = value;
        textureStore(current_irradiance, pixel, value);
    }
    workgroupBarrier();
    for (var b = lane; b < 4u * ir_oct + 4u; b += RAYS) {
        let map = border_mapping(b, ir_oct);
        textureStore(current_irradiance, vec2i(ir_origin + map.xy), tile_scratch[map.z]);
    }
    workgroupBarrier();
    for (var index_in_tile = lane; index_in_tile < distance_oct * distance_oct; index_in_tile += RAYS) {
        let texel = vec2u(index_in_tile % distance_oct, index_in_tile / distance_oct);
        let pixel = vec2i(distance_origin + vec2u(1u) + texel);
        var value = vec4f(0.0);
        if retained {
            value = textureLoad(previous_distance, pixel, 0);
        }
        if refresh {
            value = mix(distance_moments(texel, distance_oct), value, dirty.x * value.a);
        }
        tile_scratch[index_in_tile] = value;
        textureStore(current_distance, pixel, value);
    }
    workgroupBarrier();
    for (var b = lane; b < 4u * distance_oct + 4u; b += RAYS) {
        let map = border_mapping(b, distance_oct);
        textureStore(current_distance, vec2i(distance_origin + map.xy), tile_scratch[map.z]);
    }
}
