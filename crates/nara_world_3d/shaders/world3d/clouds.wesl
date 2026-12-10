import package::pbr::fog_profile::{ViewFog, fog_path};
import package::core::math::PI;
import package::post::fullscreen::fullscreen_position;

// The two volumes share depth sampling, camera-relative rays, and temporal reconstruction.
public struct VolumeView {
    clip_to_relative: mat4x4f,
    relative_to_prev_clip: mat4x4f,
    viewport: vec4f,
    scene_bounds: vec4f,
    image_size: vec4u,
    eye: vec4f,
    forward: vec4f,
    fog: ViewFog,
    origin: vec4f,
    depth_axis: vec4f,
    reprojection: vec4f, // Distance cap, blend, previous clip-to-linear depth scale.
    temporal: vec4u, // Frame index, valid history.
}

public struct VolumeRay {
    origin: vec3f,
    direction: vec3f,
    near_w: f32,
    far_w: f32,
    far_length: f32,
}

public struct VolumeWind {
    tile: vec4f, // Camera-relative tile phase (XZ), inverse tile size, gust amplitude.
    flow: vec4f, // Mean direction (XZ), backtrace distance, turbulence strength.
}

public fn volume_wind_offset(wind: VolumeWind, point: vec2f, footprint: f32,
    noise_map: texture_2d<f32>, repeat_sampler: sampler) -> vec2f {
    let weight = 1.0 - smoothstep(0.125, 0.5, footprint * wind.tile.z);
    if wind.flow.z == 0.0 || weight == 0.0 || (wind.tile.w == 0.0 && wind.flow.w == 0.0) {
        return vec2f(0.0);
    }
    let uv = wind.tile.xy + point * wind.tile.z;
    let noise = textureSampleLevel(noise_map, repeat_sampler, uv, 0.0) * 2.0 - 1.0;
    let gust = (0.75 * noise.x + 0.25 * noise.y) * wind.tile.w;
    return (wind.flow.xy * gust + noise.zw * wind.flow.w) * (wind.flow.z * weight);
}

public fn volume_texel(view: VolumeView, full_size: vec2u, uv: vec2f) -> vec2i {
    let extent = vec2f(full_size);
    let sample_uv = (view.viewport.xy + uv * view.viewport.zw) / extent;
    return vec2i(clamp(sample_uv, view.scene_bounds.xy, view.scene_bounds.zw) * extent);
}

public fn volume_ray(view: VolumeView, texel: vec2i) -> VolumeRay {
    let uv = (vec2f(texel) + 0.5 - view.viewport.xy) / view.viewport.zw;
    let clip = uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let near = view.clip_to_relative * vec4f(clip, 1.0, 1.0);
    let far = view.clip_to_relative * vec4f(clip, 0.0, 1.0);
    let origin = near.xyz / near.w;
    let delta = far.xyz - origin * far.w;
    let scale = length(delta);
    return VolumeRay(origin, delta / scale, near.w, far.w, scale);
}

public fn volume_fog_transmittance(view: VolumeView, point: vec3f) -> f32 {
    return fog_path(point + view.origin.xyz, view.fog, view.eye, view.forward.xyz).w;
}

public fn volume_fog_transmission(view: VolumeView, point: vec3f) -> f32 {
    return volume_fog_transmittance(view, point) * view.fog.near_center.w;
}

public fn volume_end(ray: VolumeRay, depth: f32, distance_cap: f32) -> f32 {
    // Homogeneous interpolation also handles an infinite far plane (far_w == 0).
    let w = mix(ray.far_w, ray.near_w, depth);
    if w <= 0.0 {
        return distance_cap;
    }
    return min((1.0 - depth) * ray.far_length / w, distance_cap);
}

public fn volume_jitter(view: VolumeView, pixel: vec2i) -> f32 {
    let phase = dot(vec2f(pixel) - view.viewport.xy, vec2f(0.06711056, 0.00583715));
    return fract(52.9829189 * fract(phase) + f32(view.temporal.x & 1023u) * 0.61803398875);
}

public fn henyey_greenstein(cos_theta: f32, g: f32) -> f32 {
    let factor = max(1.0 + g * g - 2.0 * g * clamp(cos_theta, -1.0, 1.0), 0.001);
    return (1.0 - g * g) / (4.0 * PI * factor * sqrt(factor));
}

// Logarithmic axial depths retain precision in half floats even at planetary distances.
// Negative depths identify an empty volume or a ray without opaque geometry, respectively.
public fn volume_geometry(view: VolumeView, ray: VolumeRay, hit: f32, end: f32, depth: f32) -> vec4f {
    let axial = dot(ray.direction, view.depth_axis.xyz);
    let hit_depth = select(-1.0, log2(1.0 + max(hit, 0.0) * axial), hit >= 0.0);
    let opaque = depth > 0.0 && end < view.reprojection.x;
    let opaque_depth = select(-1.0, log2(1.0 + end * axial), opaque);
    return vec4f(hit_depth, opaque_depth, f32(view.temporal.x & 1023u), 0.0);
}

fn similar_volume_surface(depth: f32, expected: f32) -> bool {
    if depth < 0.0 || expected < 0.0 {
        return depth < 0.0 && expected < 0.0;
    }
    return abs(depth - expected) <= max(0.35, 0.07 * expected);
}

public fn reproject_volume(
    view: VolumeView,
    pixel: vec2i,
    ray: VolumeRay,
    raw_color: texture_2d<f32>,
    geometry: texture_2d<f32>,
    prev_color: texture_2d<f32>,
    prev_geometry: texture_2d<f32>,
) -> vec4f {
    let current = textureLoad(raw_color, pixel, 0);
    if view.temporal.y == 0u || view.reprojection.y <= 0.0 {
        return current;
    }
    let encoded = textureLoad(geometry, pixel, 0);
    if encoded.x < 0.0 {
        return current;
    }
    let axial = max(dot(ray.direction, view.depth_axis.xyz), 1e-5);
    let depths = exp2(encoded.xy) - 1.0;
    let point = ray.origin + ray.direction * (depths.x / axial);
    let clip = view.relative_to_prev_clip * vec4f(point, 1.0);
    if clip.w <= 1e-5 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) >= vec2f(clip.w)) {
        return current;
    }
    let hit_depth = (clip.w - clip.z) * view.reprojection.z;
    var surface_depth = -1.0;
    if depths.y >= 0.0 {
        let surface = ray.origin + ray.direction * (depths.y / axial);
        let surface_clip = view.relative_to_prev_clip * vec4f(surface, 1.0);
        surface_depth = (surface_clip.w - surface_clip.z) * view.reprojection.z;
        if surface_depth < 0.0 {
            return current;
        }
    }
    let uv = clip.xy / clip.w * vec2f(0.5, -0.5) + 0.5;
    let size = view.image_size.xy;
    let pixel_position = uv * vec2f(size) - 0.5;
    let base = vec2i(floor(pixel_position));
    let fraction = fract(pixel_position);
    var history = vec4f(0.0);
    var total = 0.0;
    let last_frame = f32((view.temporal.x - 1u) & 1023u);
    for (var row = 0; row <= 1; row++) {
        for (var column = 0; column <= 1; column++) {
            let tap = base + vec2i(column, row);
            if any(tap < vec2i(0)) || any(tap >= vec2i(size)) {
                continue;
            }
            let previous = textureLoad(prev_geometry, tap, 0);
            let previous_depths = exp2(previous.xy) - 1.0;
            if previous.z != last_frame || previous.x < 0.0
                || abs(previous_depths.x - hit_depth) > max(0.65, 0.12 * hit_depth)
                || !similar_volume_surface(previous_depths.y, surface_depth)
                || (previous.y >= 0.0 && hit_depth > previous_depths.y + max(0.15, 0.01 * hit_depth)) {
                continue;
            }
            let weight = select(1.0 - fraction.x, fraction.x, column == 1)
                * select(1.0 - fraction.y, fraction.y, row == 1);
            history += textureLoad(prev_color, tap, 0) * weight;
            total += weight;
        }
    }
    if total <= 1e-4 {
        return current;
    }

    var low = current;
    var high = current;
    for (var row = -1; row <= 1; row++) {
        for (var column = -1; column <= 1; column++) {
            let tap = clamp(pixel + vec2i(column, row), vec2i(0), vec2i(size) - 1);
            let tap_depth = exp2(textureLoad(geometry, tap, 0).xy) - 1.0;
            if similar_volume_surface(tap_depth.y, depths.y) && similar_volume_surface(tap_depth.x, depths.x) {
                let sample_color = textureLoad(raw_color, tap, 0);
                low = min(low, sample_color);
                high = max(high, sample_color);
            }
        }
    }
    return mix(current, clamp(history / total, low, high), view.reprojection.y * total);
}

public fn upsample_volume(
    view: VolumeView,
    volume: texture_2d<f32>,
    depth_image: texture_depth_2d,
    pixel: vec2f,
    limit: f32,
) -> vec4f {
    let uv = (pixel - view.viewport.xy) / view.viewport.zw;
    let size = view.image_size.xy;
    let p = uv * vec2f(size) - 0.5;
    let first = vec2i(floor(p));
    let f = fract(p);
    let taps = array(vec2i(0, 0), vec2i(1, 0), vec2i(0, 1), vec2i(1, 1));
    let weights = array((1.0 - f.x) * (1.0 - f.y), f.x * (1.0 - f.y), (1.0 - f.x) * f.y, f.x * f.y);
    let tolerance = max(0.35, limit * 0.08);
    var result = vec4f(0.0);
    var total = 0.0;
    var best_sample = vec4f(0.0);
    var best_limit = limit;
    var best_diff = 1.0e20;
    for (var i = 0u; i < 4u; i += 1u) {
        let coord = clamp(first + taps[i], vec2i(0), vec2i(size) - 1);
        let sample_uv = (vec2f(coord) + 0.5) / vec2f(size);
        let texel = volume_texel(view, textureDimensions(depth_image), sample_uv);
        let tap_ray = volume_ray(view, texel);
        let tap_limit = volume_end(tap_ray, textureLoad(depth_image, texel, 0), view.reprojection.x);
        let sample_val = textureLoad(volume, coord, 0);
        let diff = abs(tap_limit - limit);
        if diff < best_diff {
            best_diff = diff;
            best_sample = sample_val;
            best_limit = tap_limit;
        }
        let weight = weights[i] * (1.0 - smoothstep(0.0, tolerance, diff));
        result += sample_val * weight;
        total += weight;
    }
    if total > 1e-4 {
        return result / total;
    }
    // At a discontinuity retain scattering proportional to the unoccluded depth.
    let scale = clamp(limit / max(best_limit, 1e-3), 0.0, 1.0);
    return best_sample * scale;
}

struct CloudUniform {
    view: VolumeView,
    sun_direction: vec4f,
    sun_radiance: vec4f,
    moon_direction: vec4f,
    moon_radiance: vec4f,
    ambient: vec4f,
    wind: VolumeWind,
    layer: vec4f, // Base altitude, thickness, coverage, density.
    noise: vec4f, // Camera-relative base phase (XZ), frequency, erosion.
    weather: vec4f, // Camera-relative weather phase (XZ), frequency, contrast.
    shape: vec4f, // Planet radius, anvil bias, forward lobe, silver lining.
    shadow: vec4f, // Camera-relative projection corner (XZ), extent.
    steps: vec4u, // View steps and light steps.
}

@group(0) @binding(0) var<uniform> clouds: CloudUniform;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var cloud_color: texture_2d<f32>;
@group(0) @binding(3) var cloud_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(4) var noise_shape: texture_3d<f32>;
@group(0) @binding(5) var noise_sampler: sampler;
@group(0) @binding(6) var geometry_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(7) var geometry: texture_2d<f32>;
@group(0) @binding(8) var history_color: texture_2d<f32>;
@group(0) @binding(9) var history_geometry: texture_2d<f32>;
@group(0) @binding(10) var shadow_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(11) var weather_map: texture_2d<f32>;
@group(0) @binding(12) var wind_noise: texture_2d<f32>;

fn radial_altitude(point: vec3f) -> f32 {
    let radius = clouds.shape.x;
    let radial = vec3f(point.x, radius + point.y, point.z);
    // Rationalize length(radial) - radius to retain sub-metre altitude at large radii.
    return (dot(point.xz, point.xz) + point.y * (2.0 * radius + point.y))
        / (length(radial) + radius);
}

fn sphere_range(origin: vec3f, direction: vec3f, altitude: f32) -> vec2f {
    let radius = clouds.shape.x;
    let half_linear = dot(origin, direction) + radius * direction.y;
    // Factor the difference of squared radii before evaluating the quadratic.
    let constant = dot(origin.xz, origin.xz) + (origin.y - altitude) * (2.0 * radius + origin.y + altitude);
    let discriminant = fma(half_linear, half_linear, -constant);
    if discriminant < 0.0 {
        return vec2f(-1.0);
    }
    let stable_root = -half_linear - select(-1.0, 1.0, half_linear >= 0.0) * sqrt(discriminant);
    if stable_root == 0.0 {
        return vec2f(0.0);
    }
    let other = constant / stable_root;
    return vec2f(min(stable_root, other), max(stable_root, other));
}

fn ground_hit(origin: vec3f, direction: vec3f) -> f32 {
    let ground = sphere_range(origin, direction, 0.0);
    if ground.y <= 0.0 {
        return -1.0;
    }
    if ground.x >= 0.0 {
        return ground.x;
    }
    // Origin lies below the planet surface (e.g., sea-level near plane angled downward).
    // Block downward/horizontal rays from sampling far-side clouds while keeping upward sky rays open.
    let half_linear = dot(origin, direction) + clouds.shape.x * direction.y;
    return select(-1.0, 0.0, half_linear <= 0.0);
}

// Subtract the inner sphere and truncate at the near planet surface. A grazing ray
// from above the deck may traverse both disjoint parts of the layer.
fn cloud_range(origin: vec3f, direction: vec3f, limit: f32) -> vec4f {
    let outer = sphere_range(origin, direction, clouds.layer.x + clouds.layer.y);
    let ground = ground_hit(origin, direction);
    let start = max(0.0, outer.x);
    let end = max(start, min(outer.y, select(limit, min(limit, ground), ground >= 0.0)));
    let inner = clamp(sphere_range(origin, direction, clouds.layer.x), vec2f(start), vec2f(end));
    return vec4f(start, inner, end);
}

fn shell_length(segment: vec4f) -> f32 {
    return (segment.y - segment.x) + (segment.w - segment.z);
}

fn shell_distance(segment: vec4f, offset: f32) -> f32 {
    let front = segment.y - segment.x;
    return select(segment.z + (offset - front), segment.x + offset, offset < front);
}

fn cloud_density(point: vec3f, footprint: f32) -> f32 {
    let h = (radial_altitude(point) - clouds.layer.x) / clouds.layer.y;
    if h <= 0.0 || h >= 1.0 {
        return 0.0;
    }
    let position = point.xz - volume_wind_offset(clouds.wind, point.xz, footprint, wind_noise, noise_sampler);
    let weather_uv = position * clouds.weather.z + clouds.weather.xy;
    let weather_weight = 1.0 - smoothstep(0.025, 0.20, footprint * clouds.weather.z);
    let field = mix(vec3f(0.5), textureSampleLevel(weather_map, noise_sampler, weather_uv, 0.0).rgb, weather_weight);
    let coverage = clouds.layer.z;
    let variation = 4.0 * coverage * (1.0 - coverage);
    let local_coverage = clamp(coverage + (field.r - 0.5) * clouds.weather.w * variation, 0.0, 1.0);
    let tall = smoothstep(0.37, 0.94, local_coverage + (field.g - 0.5) * 0.35 + clouds.shape.y * 0.22);
    let top = mix(0.62, 1.0, tall);
    let profile = smoothstep(0.0, mix(0.24, 0.12, tall), h) * (1.0 - smoothstep(top - 0.27, top, h));
    if profile <= 0.0 || local_coverage <= 0.0 {
        return 0.0;
    }
    let anvil = clouds.shape.y * tall * smoothstep(0.35, 0.82, h);
    let phase = clouds.noise.xy + 0.34 * (field.gb - 0.5) + anvil * vec2f(0.21, -0.11);
    let uvw = vec3f(position.x * clouds.noise.z + phase.x, h * clouds.layer.y * clouds.noise.z,
        position.y * clouds.noise.z + phase.y);
    let threshold = mix(0.79, 0.19, local_coverage) - 0.12 * anvil;
    let mean_shape = smoothstep(threshold - 0.12, threshold + 0.36, 0.48);
    let density = clouds.layer.w * profile * mix(0.65, 1.35, field.b);
    let detail_weight = 1.0 - smoothstep(0.045, 0.28, footprint * clouds.noise.z);
    if detail_weight == 0.0 {
        return density * mean_shape;
    }
    let detail = textureSampleLevel(noise_shape, noise_sampler, uvw, 0.0);
    let shape = smoothstep(threshold, threshold + 0.24, detail.r);
    let edge = dot(1.0 - detail.gba, vec3f(0.35, 0.40, 0.25));
    let erosion = clouds.noise.w * edge * (1.0 - shape);
    return density * mix(mean_shape, max(shape - erosion, 0.0), detail_weight);
}

fn optical_depth(point: vec3f, direction: vec3f, segment: vec4f, count: u32, footprint: f32) -> f32 {
    let stride = shell_length(segment) / f32(count);
    if stride <= 0.0 {
        return 0.0;
    }
    var depth = 0.0;
    for (var i = 0u; i < count; i += 1u) {
        let distance = shell_distance(segment, (f32(i) + 0.5) * stride);
        depth += cloud_density(point + direction * distance, max(stride, footprint)) * stride;
        if depth > 10.0 {
            break;
        }
    }
    return depth;
}

fn light_transmission(point: vec3f, direction: vec3f, footprint: f32) -> f32 {
    if ground_hit(point, direction) >= 0.0 {
        return 0.0;
    }
    let segment = cloud_range(point, direction, 1e20);
    let depth = optical_depth(point, direction, segment, clouds.steps.y, footprint);
    let beer = exp(-depth);
    let powder = 1.0 - exp(-2.0 * depth);
    return beer + 0.45 * exp(-0.35 * depth) * powder;
}

fn cloud_phase(ray: vec3f, direction: vec3f) -> vec2f {
    let angle = clamp(dot(ray, direction), -1.0, 1.0);
    let phase = mix(henyey_greenstein(angle, -0.22), henyey_greenstein(angle, clouds.shape.z), 0.80);
    return vec2f(4.0 * phase, clouds.shape.w * pow(max(angle, 0.0), 8.0));
}

fn cloud_scattering(point: vec3f, footprint: f32, direct: vec3f, direction: vec3f,
    phase: vec2f, rim_weight: f32) -> vec3f {
    if all(direct <= vec3f(0.0)) {
        return vec3f(0.0);
    }
    return direct * (phase.x + phase.y * rim_weight) * light_transmission(point, direction, footprint);
}

@compute @workgroup_size(8, 8)
fn project_shadow(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(shadow_output);
    if any(id.xy >= size) {
        return;
    }
    let sun = clouds.sun_direction.xyz;
    var visibility = 1.0;
    if sun.y > 0.0 && any(clouds.sun_radiance.rgb > vec3f(0.0)) {
        let texel_size = clouds.shadow.z / f32(size.x);
        let xz = clouds.shadow.xy + (vec2f(id.xy) + 0.5) * texel_size;
        let origin = vec3f(xz.x, 0.0, xz.y);
        let segment = cloud_range(origin, sun, 1e20);
        let depth = optical_depth(origin, sun, segment, max(12u, 2u * clouds.steps.y), texel_size);
        visibility = mix(1.0, exp(-depth), smoothstep(0.0, 0.065, sun.y));
        // Fade inside the map boundary where receivers transition to unobstructed light.
        let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
        let edge = min(uv, 1.0 - uv);
        visibility = mix(1.0, visibility, smoothstep(0.0, 0.12, min(edge.x, edge.y)));
    }
    textureStore(shadow_output, id.xy, vec4f(visibility, 0.0, 0.0, 1.0));
}

@compute @workgroup_size(8, 8)
fn raymarch(@builtin(global_invocation_id) id: vec3u) {
    let size = clouds.view.image_size.xy;
    if any(id.xy >= size) {
        return;
    }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let texel = volume_texel(clouds.view, textureDimensions(opaque_depth), uv);
    let ray = volume_ray(clouds.view, texel);
    let depth = textureLoad(opaque_depth, texel, 0);
    let limit = volume_end(ray, depth, clouds.view.reprojection.x);
    let sea_origin = ray.origin + vec3f(0.0, bitcast<f32>(clouds.steps.z), 0.0);
    let segment = cloud_range(sea_origin, ray.direction, limit);
    let step_length = shell_length(segment) / f32(clouds.steps.x);
    var hit = -1.0;
    var result = vec4f(0.0);
    if step_length > 0.0 {
        let jitter = volume_jitter(clouds.view, texel);
        let sun = clouds.sun_direction.xyz;
        let moon = clouds.moon_direction.xyz;
        let sun_phase = cloud_phase(ray.direction, sun);
        let moon_phase = cloud_phase(ray.direction, moon);
        let sunlight = clouds.sun_radiance.rgb;
        var color = vec3f(0.0);
        var visible_opacity = 0.0;
        var transmittance = 1.0;
        var weighted_distance = 0.0;
        for (var i = 0u; i < clouds.steps.x; i += 1u) {
            let distance = shell_distance(segment, (f32(i) + jitter) * step_length);
            let point = sea_origin + ray.direction * distance;
            let footprint = max(step_length, distance * 0.018);
            let density = cloud_density(point, footprint);
            if density > 0.0 {
                let step_transmittance = exp(-density * step_length);
                let weight = transmittance * (1.0 - step_transmittance);
                let rim_weight = 1.0 - clamp(density / clouds.layer.w, 0.0, 1.0);
                let light = clouds.ambient.rgb
                    + cloud_scattering(point, footprint, sunlight, sun, sun_phase, rim_weight)
                    + cloud_scattering(point, footprint, clouds.moon_radiance.rgb, moon, moon_phase, rim_weight);
                let relative = ray.origin + ray.direction * distance;
                let fog_t = volume_fog_transmittance(clouds.view, relative);
                color += (fog_t * clouds.view.fog.near_center.w) * light * weight;
                visible_opacity += fog_t * weight;
                weighted_distance += distance * weight;
                transmittance *= step_transmittance;
                if transmittance < 0.005 {
                    break;
                }
            }
        }
        let opacity = 1.0 - transmittance;
        if opacity > 1e-5 {
            hit = weighted_distance / opacity;
            let start = shell_distance(segment, 0.0);
            let fade = 1.0 - smoothstep(0.78, 1.0, start / clouds.view.reprojection.x);
            result = vec4f(min(color, vec3f(65504.0)), min(visible_opacity, opacity)) * fade;
        }
    }
    if all(id.xy < textureDimensions(geometry_output)) {
        textureStore(geometry_output, id.xy, volume_geometry(clouds.view, ray, hit, limit, depth));
    }
    textureStore(cloud_output, id.xy, result);
}

@compute @workgroup_size(8, 8)
fn resolve_history(@builtin(global_invocation_id) id: vec3u) {
    let size = clouds.view.image_size.xy;
    if any(id.xy >= size) {
        return;
    }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let texel = volume_texel(clouds.view, textureDimensions(opaque_depth), uv);
    let ray = volume_ray(clouds.view, texel);
    let result = reproject_volume(clouds.view, vec2i(id.xy), ray, cloud_color, geometry, history_color, history_geometry);
    textureStore(cloud_output, id.xy, result);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let texel = vec2i(pixel.xy);
    let ray = volume_ray(clouds.view, texel);
    let limit = volume_end(ray, textureLoad(opaque_depth, texel, 0), clouds.view.reprojection.x);
    let sea_origin = ray.origin + vec3f(0.0, bitcast<f32>(clouds.steps.z), 0.0);
    if shell_length(cloud_range(sea_origin, ray.direction, limit)) <= 0.0 {
        return vec4f(0.0);
    }
    return upsample_volume(clouds.view, cloud_color, opaque_depth, pixel.xy, limit);
}
