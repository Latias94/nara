import package::gi::lattice::{Lattice, oct_direction, tile_origin, wrap_index};
import package::gi::numeric::{finite, finite_channels, radiance_rgb};
import package::gi::screen::{ImageRegionUniform, ScreenCamera, depth_at, facing_normal, on_screen, project, raster_position, unproject};

struct Update {
    camera: ScreenCamera,
    previous_region: ImageRegionUniform,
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
const MISS = vec4f(0.0, 0.0, 0.0, -1.0);
// 2 KiB. One workgroup shares probe rays across every texel in both octahedra.
var<workgroup> ray_directions: array<vec4f, RAYS>;
var<workgroup> ray_results: array<vec4f, RAYS>;

fn incident_light(normal: vec3f) -> vec3f {
    let sky = mix(view.sky_horizon.rgb, view.sky_zenith.rgb, max(normal.y, 0.0));
    let direct = view.sun_radiance.rgb * max(dot(view.sun_direction_history.xyz, normal), 0.0);
    return radiance_rgb(view.ambient.rgb + sky + direct * (1.0 / 3.14159265));
}

fn depth_matches(projection: mat4x4f, clip: vec4f, depth: f32) -> bool {
    if !finite(depth) || !(depth > 0.0 && depth <= 1.0) {
        return false;
    }
    // A sample at depth d lies on the plane row_z - d * row_w. Dividing its
    // residual by the normal length gives linear view-axis separation for both
    // perspective and orthographic projections. Compare in world units (5 cm).
    let rows = transpose(projection);
    let scale = length(rows[2].xyz - depth * rows[3].xyz);
    return finite(scale) && scale > 0.0 && abs(clip.z - depth * clip.w) <= 0.05 * scale;
}

fn scene_bounce(point: vec3f, analytic: vec3f) -> vec3f {
    if view.sun_direction_history.w == 0.0 {
        return analytic;
    }
    let clip = view.current_to_previous * vec4f(point, 1.0);
    var previous = view.camera;
    previous.region = view.previous_region;
    let raster = raster_position(previous, clip);
    let pixel = vec2i(floor(raster.xy));
    if raster.z <= 0.0 || !on_screen(previous, pixel) {
        return analytic;
    }
    let depth = textureLoad(previous_scene_depth, pixel, 0).r;
    if !depth_matches(view.current_to_previous, clip, depth) {
        return analytic;
    }
    // Opaque history is outgoing radiance. Only the analytic term needs albedo.
    let history = textureLoad(previous_scene, pixel, 0);
    if !all(finite_channels(history).xyz) {
        return analytic;
    }
    return mix(analytic, clamp(history.rgb, vec3f(0.0), vec3f(8.0)), 0.65);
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
            previous_gap = -thickness;
            continue;
        }
        let z = depth_at(view.camera, resolved_depth, pixel);
        if z <= 0.0 {
            previous_gap = -thickness;
            continue;
        }
        let hit = unproject(view.camera, pixel, z);
        let gap = dot(position - hit, view.camera.forward.xyz);
        if gap >= 0.0 && gap <= thickness && previous_gap < 0.0 {
            let normal = facing_normal(view.camera, resolved_depth, pixel, z, hit);
            if dot(-direction, normal) > 0.03 {
                let analytic = min(incident_light(normal) * 0.35, vec3f(8.0));
                return vec4f(scene_bounce(hit, analytic), length(hit - origin));
            }
        }
        previous_gap = gap;
    }
    // Misses reserve the static diffuse environment for the material's GI fallback.
    return MISS;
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

fn box_hit(origin: vec3f, direction: vec3f, max_distance: f32) -> vec2f {
    var enter = -max_distance;
    var leave = max_distance;
    for (var axis = 0u; axis < 3u; axis += 1u) {
        let o = origin[axis];
        let d = direction[axis];
        if d == 0.0 {
            if abs(o) > 1.0 {
                return vec2f(-1.0);
            }
        } else {
            let a = (-1.0 - o) / d;
            let b = (1.0 - o) / d;
            enter = max(enter, min(a, b));
            leave = min(leave, max(a, b));
        }
    }
    if leave < enter || leave <= 0.0 {
        return vec2f(-1.0);
    }
    return vec2f(enter, leave);
}

fn sphere_hit(origin: vec3f, direction: vec3f) -> vec2f {
    let speed = length(direction);
    if speed <= 0.0 {
        return vec2f(-1.0);
    }
    let axis = direction / speed;
    let nearest = -dot(origin, axis);
    let cross_ray = origin + nearest * axis;
    let discriminant = 1.0 - dot(cross_ray, cross_ray);
    if discriminant < 0.0 {
        return vec2f(-1.0);
    }
    let offset = sqrt(discriminant);
    let enter = (nearest - offset) / speed;
    let leave = (nearest + offset) / speed;
    if leave <= 0.0 {
        return vec2f(-1.0);
    }
    return vec2f(enter, leave);
}

fn closest_hit(origin: vec3f, direction: vec3f, hit: vec4f) -> vec4f {
    let max_distance = view.lattice.blending.y;
    let valid_hit = finite(hit.w) && hit.w >= 0.0;
    let geom_vis = min(select(max_distance, hit.w, valid_hit), max_distance);
    var closest_order = select(-1.0, hit.w, valid_hit);
    var closest_vis = geom_vis;
    var radiance = select(vec3f(0.0), hit.rgb, valid_hit);
    var proxy_hit = false;
    for (var i = 0u; i < influences.counts.y; i += 1u) {
        let proxy = influences.proxies[i];
        let p = to_unit_shape(proxy, origin - proxy.center_box.xyz);
        let d = to_unit_shape(proxy, direction);
        var span: vec2f;
        if proxy.center_box.w == 0.0 {
            span = sphere_hit(p, d);
        } else {
            span = box_hit(p, d, max_distance);
        }
        if span.y <= 0.0 {
            continue;
        }
        let interior = span.x <= 0.0;
        let t_order = select(span.x, min(span.y, min(0.01, proxy.parameters.w)), interior);
        if t_order > 0.0 && t_order <= proxy.parameters.w && t_order <= max_distance && (closest_order < 0.0 || t_order < closest_order) {
            closest_order = t_order;
            // Interior proxies win radiance ordering without collapsing Chebyshev
            // visibility moments to a 1 cm shell around the probe.
            closest_vis = select(t_order, min(span.y, geom_vis), interior);
            radiance = proxy.parameters.rgb;
            proxy_hit = true;
        }
    }
    // Compare proxy intersections against the actual hit before shortening its
    // visibility distance. Negative normalized distances tag backfaces for classification.
    if valid_hit && hit.x < 0.0 && !proxy_hit {
        return vec4f(0.0, 0.0, 0.0, -clamp(0.2 * closest_order / max_distance, 0.001, 1.0));
    }
    // In attribution modes the irradiance atlas carries cosine-weighted source
    // fractions. Preserve real hit distances for the normal visibility tests.
    if view.ambient.w == 1.0 || view.ambient.w == 3.0 {
        radiance = select(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 1.0, 0.0), valid_hit);
        radiance = select(radiance, vec3f(1.0, 0.0, 0.0), proxy_hit);
    }
    let fraction = closest_vis / max_distance;
    return vec4f(radiance_rgb(radiance), clamp(select(1.0, fraction, finite(fraction)), 0.001, 1.0));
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
    var total = 0.0;
    for (var ray = 0u; ray < RAYS; ray += 1u) {
        let weight = max(dot(normal, ray_directions[ray].xyz), 0.0);
        value += ray_results[ray].rgb * weight;
        total += weight;
    }
    return vec4f(radiance_rgb(value / max(total, 1e-6)), 1.0);
}

fn distance_moments(texel: vec2u, oct: u32) -> vec4f {
    let direction = oct_direction(texel, oct);
    var value = vec2f(0.0);
    var total = 0.0;
    for (var ray = 0u; ray < RAYS; ray += 1u) {
        let cosine = max(dot(direction, ray_directions[ray].xyz), 0.0);
        let weight = pow(cosine, 24.0);
        let distance = abs(ray_results[ray].w);
        value += weight * vec2f(distance, distance * distance);
        total += weight;
    }
    let moments = vec4f(value / max(total, 1e-6), 0.0, 1.0);
    return saturate(select(vec4f(1.0, 1.0, 0.0, 1.0), moments, all(finite_channels(moments))));
}

// Matches the maximum sanitized DdgiVolume3d octahedron side on the host.
const MAX_OCT_SIZE = 16u;
const TILE_TEXELS = MAX_OCT_SIZE * MAX_OCT_SIZE;
const_assert TILE_TEXELS == 256u;
var<workgroup> probe_dirty: vec2f;
var<workgroup> probe_backfaces: u32;
var<workgroup> tile_scratch: array<vec4f, TILE_TEXELS>;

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

struct ProbeRay {
    origin: vec3f,
    direction: vec3f,
    hysteresis: f32,
    retained: bool,
    refresh: bool,
}

fn ray_direction(index: u32, lane: u32, frame: u32) -> vec3f {
    // Accumulate two rotations in wrapping integer turns. The four-frame
    // refresh stride still advances both phases, even past f32 frame precision.
    let turns = (vec2u(0x9e3779b9u, 0x6a09e667u) * frame) >> vec2u(8u);
    let rotation = vec2f(turns) * (6.2831853 / 16777216.0);
    let y = 1.0 - 2.0 * (f32(lane) + 0.5) / f32(RAYS);
    let phase = fract(f32(index) * 0.75487766) * 6.2831853;
    let angle = f32(lane) * 2.39996323 + phase + rotation.x;
    let r = sqrt(max(0.0, 1.0 - y * y));
    let z = r * sin(angle);
    let c = cos(rotation.y);
    let s = sin(rotation.y);
    return vec3f(r * cos(angle), c * y - s * z, s * y + c * z);
}

fn begin_probe(slot: vec3u, lane: u32) -> ProbeRay {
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
    let phase = (slot.x + 2u * slot.y + 3u * slot.z) & 3u;
    let refresh = !retained || dirty.y != 0.0 || phase == lattice.oct_phase_valid.z;
    var direction = vec3f(0.0);
    if refresh {
        // Newly entered slots and camera cuts have a reproducible first sample.
        let frame = select(0u, bitcast<u32>(lattice.shift.w), retained);
        direction = ray_direction(index, lane, frame);
    }
    return ProbeRay(origin, direction, dirty.x, retained, refresh);
}

fn atlas_texel(value: vec4f, limit: f32) -> vec4f {
    // Invalidate the whole texel, including its history weight. This also heals
    // copied slots on frames where their rays are not scheduled for refresh.
    if !all(finite_channels(value)) {
        return vec4f(0.0);
    }
    return clamp(value, vec4f(0.0), vec4f(vec3f(limit), 1.0));
}

fn count_probe_backfaces() -> u32 {
    var backfaces = 0u;
    for (var r = 0u; r < RAYS; r += 1u) {
        backfaces += u32(ray_results[r].w < 0.0);
    }
    return backfaces;
}

fn probe_is_invalid(backfaces: u32) -> bool {
    return backfaces * 4u > RAYS;
}

fn finish_probe(slot: vec3u, lane: u32, ray: ProbeRay, hit: vec4f) {
    if ray.refresh {
        ray_directions[lane] = vec4f(ray.direction, 0.0);
        ray_results[lane] = closest_hit(ray.origin, ray.direction, hit);
    }
    workgroupBarrier();
    if lane == 0u {
        probe_backfaces = select(0u, count_probe_backfaces(), ray.refresh);
    }
    workgroupBarrier();
    let probe_invalid = probe_is_invalid(probe_backfaces);
    let lattice = view.lattice;
    let counts = lattice.counts.xyz;
    let ir_oct = lattice.oct_phase_valid.x;
    let distance_oct = lattice.oct_phase_valid.y;
    let ir_origin = tile_origin(slot, counts, ir_oct);
    let distance_origin = tile_origin(slot, counts, distance_oct);
    for (var index_in_tile = lane; index_in_tile < ir_oct * ir_oct; index_in_tile += RAYS) {
        let texel = vec2u(index_in_tile % ir_oct, index_in_tile / ir_oct);
        let pixel = vec2i(ir_origin + vec2u(1u) + texel);
        var value = vec4f(0.0);
        if ray.retained {
            value = atlas_texel(textureLoad(previous_irradiance, pixel, 0), 65504.0);
        }
        if ray.refresh {
            let sample = select(irradiance(texel, ir_oct), vec4f(0.0), probe_invalid);
            let adaptive = adaptive_hysteresis(sample.rgb, value.rgb, lattice.blending.x);
            value = atlas_texel(mix(sample, value, min(adaptive, ray.hysteresis) * value.a * sample.a), 65504.0);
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
        if ray.retained {
            value = atlas_texel(textureLoad(previous_distance, pixel, 0), 1.0);
        }
        if ray.refresh {
            let sample = select(distance_moments(texel, distance_oct), vec4f(0.0), probe_invalid);
            value = atlas_texel(mix(sample, value, ray.hysteresis * value.a * sample.a), 1.0);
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

@compute @workgroup_size(RAYS)
fn main(@builtin(workgroup_id) slot: vec3u, @builtin(local_invocation_index) lane: u32) {
    let ray = begin_probe(slot, lane);
    var hit = MISS;
    if ray.refresh {
        hit = trace_screen(ray.origin, ray.direction);
    }
    finish_probe(slot, lane, ray, hit);
}
