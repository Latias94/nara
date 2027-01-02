import package::core::region::{ImageRegionUniform, region_clamp_texel};
import package::world3d::froxel_grid::{AerialMedium, aerial_transmission};
import package::core::scattering::henyey_greenstein;
import package::pbr::fog_profile::{ViewFog, fog_path};
import package::post::fullscreen::fullscreen_position;

// The two volumes share depth sampling, camera-relative rays, and temporal reconstruction.
public struct VolumeView {
    clip_to_relative: mat4x4f,
    relative_to_prev_clip: mat4x4f,
    region: ImageRegionUniform,
    image_size: vec4u, // Current and previous local grids, each starting at zero.
    eye: vec4f,
    forward: vec4f,
    fog: ViewFog,
    previous_axis: vec4f,
    depth_axis: vec4f,
    reprojection: vec4f, // Distance cap, blend, padding.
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

public fn volume_texel(view: VolumeView, uv: vec2f) -> vec2i {
    let rect = view.region.active_rect;
    return region_clamp_texel(view.region, vec2i(rect.xy) + vec2i(floor(uv * vec2f(rect.zw))));
}

public fn volume_ray(view: VolumeView, texel: vec2i) -> VolumeRay {
    let uv = (vec2f(texel) + 0.5 - vec2f(view.region.active_rect.xy)) / vec2f(view.region.active_rect.zw);
    let clip = uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let near = view.clip_to_relative * vec4f(clip, 1.0, 1.0);
    let far = view.clip_to_relative * vec4f(clip, 0.0, 1.0);
    let origin = near.xyz / near.w;
    let delta = far.xyz - origin * far.w;
    let scale = length(delta);
    return VolumeRay(origin, delta / scale, near.w, far.w, scale);
}

public fn volume_fog_transmittance(view: VolumeView, point: vec3f) -> f32 {
    return fog_path(point, view.fog, view.eye, view.forward.xyz).w;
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
    let phase = dot(vec2f(pixel) - vec2f(view.region.active_rect.xy), vec2f(0.06711056, 0.00583715));
    return fract(52.9829189 * fract(phase) + f32(view.temporal.x & 1023u) * 0.61803398875);
}

// Logarithmic axial depths retain precision in half floats even at planetary distances.
// Negative depths identify an empty volume or a ray without opaque geometry, respectively.
public fn volume_geometry(view: VolumeView, ray: VolumeRay, hit: f32, end: f32, depth: f32) -> vec4f {
    let axial = dot(ray.direction, view.depth_axis.xyz);
    let hit_depth = select(-1.0, log2(1.0 + max(dot(ray.origin, view.depth_axis.xyz) + hit * axial, 0.0)), hit >= 0.0);
    let opaque = depth > 0.0 && end < view.reprojection.x;
    let opaque_depth = select(-1.0, log2(1.0 + max(dot(ray.origin, view.depth_axis.xyz) + end * axial, 0.0)), opaque);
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
    let depths = exp2(encoded.xy) - 1.0;
    let size = view.image_size.xy;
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
    return blend_history(view, ray, encoded, current, low, high, vec2f(0.0), view.reprojection.y, prev_color, prev_geometry);
}

fn blend_history(view: VolumeView, ray: VolumeRay, encoded: vec4f, current: vec4f,
    low: vec4f, high: vec4f, wind: vec2f, blend: f32,
    prev_color: texture_2d<f32>, prev_geometry: texture_2d<f32>) -> vec4f {
    let axial = max(dot(ray.direction, view.depth_axis.xyz), 1e-5);
    let depths = exp2(encoded.xy) - 1.0;
    let point = ray.origin + ray.direction * ((depths.x - dot(ray.origin, view.depth_axis.xyz)) / axial);
    let clip = view.relative_to_prev_clip * vec4f(point - vec3f(wind.x, 0.0, wind.y), 1.0);
    if clip.w <= 1e-5 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) >= vec2f(clip.w)) {
        return current;
    }
    let hit_depth = dot(vec4f(point - vec3f(wind.x, 0.0, wind.y), 1.0), view.previous_axis);
    var surface_depth = -1.0;
    if depths.y >= 0.0 {
        let surface = ray.origin + ray.direction * ((depths.y - dot(ray.origin, view.depth_axis.xyz)) / axial);
        surface_depth = dot(vec4f(surface, 1.0), view.previous_axis);
        if surface_depth < 0.0 {
            return current;
        }
    }
    let uv = clip.xy / clip.w * vec2f(0.5, -0.5) + 0.5;
    let size = view.image_size.zw;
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

    return mix(current, clamp(history / total, low, high), blend * total);
}

public fn upsample_volume(
    view: VolumeView,
    volume: texture_2d<f32>,
    depth_image: texture_depth_2d,
    pixel: vec2f,
    limit: f32,
) -> vec4f {
    let uv = (pixel - vec2f(view.region.active_rect.xy)) / vec2f(view.region.active_rect.zw);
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
        let texel = volume_texel(view, sample_uv);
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

struct HeroCloud {
    center_density: vec4f,
    radii_billow: vec4f,
    anvil_rim: vec4f,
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
    shadow: vec4f, // Camera-relative projection corner (XZ), extent, authored weather blend.
    steps: vec4u, // View steps, light steps, observer altitude bits, hero count.
    authored_weather: vec4f, // Camera-relative UV origin and inverse repeat period.
    hero_noise_phase: vec4f, // Wind-only phase in the hero's local detail field.
    heroes: array<HeroCloud, 8>,
    tiles: array<vec4u, 32>,
    hero_min: vec4f,
    hero_max: vec4f,
    aerial: AerialMedium,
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
@group(0) @binding(14) var procedural_weather_tex: texture_2d<f32>;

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
    let ground = sphere_range(origin, direction, -bitcast<f32>(clouds.steps.z));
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
    if clouds.layer.w <= 0.0 {
        return vec4f(0.0);
    }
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

fn cloud_density(point: vec3f, footprint: f32) -> vec2f {
    let h = (radial_altitude(point) - clouds.layer.x) / clouds.layer.y;
    if h <= 0.0 || h >= 1.0 {
        return vec2f(0.0);
    }
    let position = point.xz - volume_wind_offset(clouds.wind, point.xz, footprint, wind_noise, noise_sampler);
    let weather_uv = position * clouds.weather.z + clouds.weather.xy;
    let weather_weight = 1.0 - smoothstep(0.025, 0.20, footprint * clouds.weather.z);
    let coverage = clouds.layer.z;
    let variation = 4.0 * coverage * (1.0 - coverage);
    let blend = clouds.shadow.w;
    var procedural = vec3f(0.5);
    var authored = vec4f(0.0);
    if blend > 0.0 {
        let uv = clouds.authored_weather.xy + point.xz * clouds.authored_weather.zw;
        let lod = log2(max(1.0, footprint * length(clouds.authored_weather.zw * vec2f(textureDimensions(weather_map)))));
        authored = textureSampleLevel(weather_map, noise_sampler, uv, lod);
    }
    if blend < 1.0 && weather_weight > 0.0 {
        let baked = textureSampleLevel(procedural_weather_tex, noise_sampler, fract(weather_uv), 0.0).rgb;
        procedural = mix(vec3f(0.5), baked, weather_weight);
    }
    let procedural_coverage = clamp(coverage + (procedural.r - 0.5) * clouds.weather.w * variation, 0.0, 1.0);
    let local_coverage = mix(procedural_coverage, authored.r, blend);
    let field = mix(procedural, authored.rgb, blend);
    let rain = authored.a * blend;
    let procedural_tall = smoothstep(0.37, 0.94, procedural_coverage + (procedural.g - 0.5) * 0.35 + clouds.shape.y * 0.22);
    let tall = mix(procedural_tall, authored.g, blend);
    let top = mix(0.62, 1.0, tall);
    let profile = smoothstep(0.0, mix(0.24, 0.12, tall), h) * (1.0 - smoothstep(top - 0.27, top, h));
    if profile <= 0.0 || local_coverage <= 0.0 {
        return vec2f(0.0);
    }
    let anvil = clouds.shape.y * tall * smoothstep(0.35, 0.82, h);
    let phase = clouds.noise.xy + 0.34 * (field.gb - 0.5) + anvil * vec2f(0.21, -0.11);
    let uvw = vec3f(position.x * clouds.noise.z + phase.x, h * clouds.layer.y * clouds.noise.z,
        position.y * clouds.noise.z + phase.y);
    let threshold = mix(0.79, 0.19, local_coverage) - 0.12 * anvil;
    let mean_shape = smoothstep(threshold - 0.12, threshold + 0.36, 0.48);
    let density = clouds.layer.w * profile * mix(mix(0.65, 1.35, procedural.b), 1.6 * authored.b, blend);
    let detail_weight = 1.0 - smoothstep(0.045, 0.28, footprint * clouds.noise.z);
    if detail_weight == 0.0 {
        return (density * mean_shape) * vec2f(1.0, rain);
    }
    let detail = textureSampleLevel(noise_shape, noise_sampler, uvw, 0.0);
    let shape = smoothstep(threshold, threshold + 0.24, detail.r);
    let edge = dot(1.0 - detail.gba, vec3f(0.35, 0.40, 0.25));
    let erosion = clouds.noise.w * edge * (1.0 - shape);
    return density * mix(mean_shape, max(shape - erosion, 0.0), detail_weight) * vec2f(1.0, rain);
}

fn hero_range(hero: HeroCloud, origin: vec3f, direction: vec3f, limit: f32) -> vec2f {
    let inverse = 1.0 / hero.radii_billow.xyz;
    let eye = (origin - hero.center_density.xyz) * inverse;
    let ray = direction * inverse;
    let quadratic = dot(ray, ray);
    let center = -dot(eye, ray) / quadratic;
    let closest = eye + ray * center;
    let discriminant = 1.0 - dot(closest, closest);
    if discriminant <= 0.0 {
        return vec2f(0.0);
    }
    let half_span = sqrt(discriminant / quadratic);
    let start = max(0.0, center - half_span);
    return vec2f(start, max(start, min(limit, center + half_span)));
}

fn hero_density(hero: HeroCloud, point: vec3f, footprint: f32) -> f32 {
    let p = (point - hero.center_density.xyz) / hero.radii_billow.xyz;
    let envelope = length(p);
    if envelope >= 1.0 {
        return 0.0;
    }
    let spread = hero.anvil_rim.x * smoothstep(0.18, 0.70, p.y);
    let core = length(vec3f(p.x / (0.72 + 0.27 * spread), (p.y - 0.06) * (1.0 + 0.42 * spread),
        p.z / (0.72 + 0.27 * spread)));
    let lod = 1.0 - smoothstep(0.06, 0.26, footprint / min(hero.radii_billow.y, min(hero.radii_billow.x, hero.radii_billow.z)));
    let wind = volume_wind_offset(clouds.wind, point.xz, footprint, wind_noise, noise_sampler);
    let uv = p * vec3f(0.79, 1.06, 0.79) + vec3f(clouds.hero_noise_phase.x - wind.x * clouds.noise.z,
        0.19, clouds.hero_noise_phase.y - wind.y * clouds.noise.z);
    let cells = textureSampleLevel(noise_shape, noise_sampler, uv, 0.0).gba;
    let billows = dot(cells, vec3f(0.65, 0.26, 0.09)) - 0.28;
    let shape = 1.0 - smoothstep(0.68, 0.99, core - 1.28 * hero.radii_billow.w * lod * billows);
    let base = smoothstep(-0.86, -0.52, p.y);
    return hero.center_density.w * 0.018 * shape * base * (1.0 - smoothstep(0.91, 1.0, envelope));
}

const OPTICAL_DEPTH_LIMIT: f32 = 14.0;

fn hero_optical_depth(origin: vec3f, direction: vec3f, limit: f32, steps: u32, footprint: f32) -> f32 {
    // Light rays can reach off-screen casters. Reject the entire tower field only
    // when the ray starts outside one of its slabs and travels away from it.
    let below = origin < clouds.hero_min.xyz;
    let above = origin > clouds.hero_max.xyz;
    let outside = select(below, above, direction >= vec3f(0.0));
    if clouds.steps.w == 0u || any(outside) { return 0.0; }
    var depth = 0.0;
    for (var i = 0u; i < clouds.steps.w; i += 1u) {
        let hero = clouds.heroes[i];
        let range = hero_range(hero, origin, direction, limit);
        let stride = (range.y - range.x) / f32(steps);
        if stride <= 0.0 { continue; }
        for (var step = 0u; step < steps; step += 1u) {
            let point = origin + direction * (range.x + (f32(step) + 0.5) * stride);
            depth += hero_density(hero, point, max(stride, footprint)) * stride;
            if depth >= OPTICAL_DEPTH_LIMIT { return OPTICAL_DEPTH_LIMIT; }
        }
    }
    return depth;
}

fn optical_depth(point: vec3f, direction: vec3f, segment: vec4f, count: u32, footprint: f32) -> f32 {
    let stride = shell_length(segment) / f32(count);
    if stride <= 0.0 {
        return 0.0;
    }
    var depth = 0.0;
    for (var i = 0u; i < count; i += 1u) {
        let distance = shell_distance(segment, (f32(i) + 0.5) * stride);
        depth += cloud_density(point + direction * distance, max(stride, footprint)).x * stride;
        if depth >= OPTICAL_DEPTH_LIMIT { return OPTICAL_DEPTH_LIMIT; }
    }
    return depth;
}

fn light_transmission(point: vec3f, direction: vec3f, footprint: f32) -> f32 {
    if ground_hit(point, direction) >= 0.0 {
        return 0.0;
    }
    let segment = cloud_range(point, direction, 1e20);
    var depth = optical_depth(point, direction, segment, clouds.steps.y, footprint);
    // The powder tail decays more slowly than direct light. Fade the tower
    // contribution to zero before skipping it, at <0.34% residual transmission.
    if depth < OPTICAL_DEPTH_LIMIT {
        let weight = 1.0 - smoothstep(10.0, OPTICAL_DEPTH_LIMIT, depth);
        depth += weight * hero_optical_depth(point, direction, 1e20, clouds.steps.y, footprint);
    }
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
        let origin = vec3f(xz.x, -bitcast<f32>(clouds.steps.z), xz.y);
        let segment = cloud_range(origin, sun, 1e20);
        let count = max(12u, 2u * clouds.steps.y);
        let depth = optical_depth(origin, sun, segment, count, texel_size)
            + hero_optical_depth(origin, sun, 1e20, count, texel_size);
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
    let sparse = clouds.view.temporal.y != 0u;
    let compact = (size + 1u) / 2u;
    if any(id.xy >= select(size, compact, sparse)) { return; }
    // Duplicate the final row/column for odd extents. Every compact texel is initialized.
    let pixel = select(id.xy, min(2u * id.xy + cloud_phase_xy(), size - 1u), sparse);
    let uv = (vec2f(pixel) + 0.5) / vec2f(size);
    let texel = volume_texel(clouds.view, uv);
    let ray = volume_ray(clouds.view, texel);
    let depth = textureLoad(opaque_depth, texel, 0);
    let limit = volume_end(ray, depth, clouds.view.reprojection.x);
    let segment = cloud_range(ray.origin, ray.direction, limit);
    let step_length = shell_length(segment) / f32(clouds.steps.x);
    // Partition the ray at volume boundaries. A small tower inside a deep deck still
    // receives its own sample budget, and overlapping volumes integrate in depth order.
    var spans: array<vec3f, 10>;
    spans[0] = vec3f(segment.xy, step_length);
    spans[1] = vec3f(segment.zw, step_length);
    let ground = ground_hit(ray.origin, ray.direction);
    let hero_limit = select(limit, min(limit, ground), ground >= 0.0);
    let tile = vec2u(uv * vec2f(16.0, 8.0));
    var candidates = clouds.tiles[tile.y * 4u + tile.x / 4u][tile.x % 4u];
    var span_mask = 3u; // Two deck spans, then only towers actually intersected.
    while candidates != 0u {
        let i = firstTrailingBit(candidates);
        candidates &= candidates - 1u;
        let range = hero_range(clouds.heroes[i], ray.origin, ray.direction, hero_limit);
        let stride = (range.y - range.x) / f32(clamp(clouds.steps.x, 16u, 40u));
        spans[i + 2u] = vec3f(range, stride);
        if stride > 0.0 { span_mask |= 1u << (i + 2u); }
    }
    let has_hero = span_mask != 3u;
    var hit = -1.0;
    var deck_weight = 0.0;
    var result = vec4f(0.0);
    if step_length > 0.0 || has_hero {
        let jitter = volume_jitter(clouds.view, texel);
        let sun = clouds.sun_direction.xyz;
        let moon = clouds.moon_direction.xyz;
        let sun_phase = cloud_phase(ray.direction, sun);
        let moon_phase = cloud_phase(ray.direction, moon);
        let hero_silver_scale = 0.8 * pow(max(dot(ray.direction, sun), 0.0), 5.0);
        let has_moon = moon.y > -0.05 && any(clouds.moon_radiance.rgb > vec3f(0.0));
        let sunlight = clouds.sun_radiance.rgb;
        var color = vec3f(0.0);
        var visible_opacity = 0.0;
        var transmittance = 1.0;
        var weighted_distance = 0.0;
        var cursor = 0.0;
        var start = -1.0;
        // 64 deck steps, 8 × 40 hero steps, plus a transition at each boundary.
        for (var i = 0u; i < 408u; i += 1u) {
            var stride = step_length;
            var deck = true;
            var active_heroes = 0u;
            var distance = 0.0;
            if has_hero {
                var boundary = hero_limit;
                stride = hero_limit;
                deck = false;
                var remaining = span_mask;
                while remaining != 0u {
                    let j = firstTrailingBit(remaining);
                    remaining &= remaining - 1u;
                    let span = spans[j];
                    if span.z <= 0.0 || span.y <= cursor { continue; }
                    if cursor < span.x {
                        boundary = min(boundary, span.x);
                    } else {
                        boundary = min(boundary, span.y);
                        stride = min(stride, span.z);
                        if j < 2u { deck = true; }
                        else { active_heroes |= 1u << (j - 2u); }
                    }
                }
                if boundary <= cursor { break; }
                if !deck && active_heroes == 0u {
                    cursor = boundary;
                    continue;
                }
                let next = min(boundary, max(cursor + stride, cursor + 0.001));
                stride = next - cursor;
                distance = cursor + jitter * stride;
                cursor = next;
            } else {
                if i >= clouds.steps.x { break; }
                distance = shell_distance(segment, (f32(i) + jitter) * step_length);
            }
            let point = ray.origin + ray.direction * distance;
            let footprint = max(stride, distance * 0.018);
            var deck_sample = vec2f(0.0);
            if deck { deck_sample = cloud_density(point, footprint); }
            var density = deck_sample.x;
            var hero_rim = 0.0;
            while active_heroes != 0u {
                let j = firstTrailingBit(active_heroes);
                active_heroes &= active_heroes - 1u;
                let hero = clouds.heroes[j];
                let sample_density = hero_density(hero, point, footprint);
                density += sample_density;
                hero_rim += hero.anvil_rim.y * sample_density;
            }
            if density > 0.0 {
                if start < 0.0 { start = distance; }
                let step_transmittance = exp(-density * stride);
                let weight = transmittance * (1.0 - step_transmittance);
                let rim_density = max(clouds.layer.w, select(1e-6, 0.035, has_hero));
                let rim_weight = 1.0 - clamp(density / rim_density, 0.0, 1.0);
                let hero_silver = hero_silver_scale * hero_rim / density;
                var scatter = clouds.ambient.rgb
                    + cloud_scattering(point, footprint, sunlight, sun,
                        sun_phase + vec2f(0.0, hero_silver), rim_weight);
                if has_moon {
                    scatter += cloud_scattering(point, footprint, clouds.moon_radiance.rgb, moon, moon_phase, rim_weight);
                }
                let light = scatter * (1.0 - 0.65 * deck_sample.y / density);
                let relative = ray.origin + ray.direction * distance;
                var fog_t = volume_fog_transmittance(clouds.view, relative);
                if clouds.aerial.horizon.w > 0.0 {
                    let axis = clouds.view.depth_axis.xyz;
                    let ds = max(dot(relative, axis) - clouds.aerial.horizon.w, 0.0) / max(dot(ray.direction, axis), 1e-5);
                    // Attenuate both premultiplied light and opacity so the sky shows through.
                    fog_t *= aerial_transmission(clouds.aerial, ray.direction, ds);
                }
                color += (fog_t * clouds.view.fog.near_center.w) * light * weight;
                visible_opacity += fog_t * weight;
                weighted_distance += distance * weight;
                deck_weight += weight * (deck_sample.x / density);
                transmittance *= step_transmittance;
                if transmittance < 0.005 {
                    break;
                }
            }
        }
        let opacity = 1.0 - transmittance;
        if opacity > 1e-5 {
            hit = weighted_distance / opacity;
            deck_weight = clamp(deck_weight / opacity, 0.0, 1.0);
            let fade_start = select(shell_distance(segment, 0.0), start, has_hero);
            let fade = 1.0 - smoothstep(0.78, 1.0, fade_start / clouds.view.reprojection.x);
            result = vec4f(min(color, vec3f(65504.0)), min(visible_opacity, opacity)) * fade;
        }
    }
    var encoded = volume_geometry(clouds.view, ray, hit, limit, depth);
    // The deck moves with mean wind. Authored tower envelopes stay in world space.
    encoded.w = deck_weight;
    if sparse {
        textureStore(cloud_output, id.xy + vec2u(0u, compact.y), encoded);
    } else if clouds.view.temporal.w != 0u {
        textureStore(geometry_output, id.xy, encoded);
    }
    textureStore(cloud_output, id.xy, result);
}

fn cloud_phase_xy() -> vec2u {
    let phase = clouds.view.temporal.x & 3u;
    return vec2u(phase & 1u, phase >> 1u);
}

struct CloudHistoryTap {
    hit: f32,
    deck_weight: f32,
    pixel: vec2u,
}

// A skipped lane without a fresh hit has no depth anchor. Use the last hit at
// this pixel to predict the previous texel, then validate the actual sample.
fn skipped_cloud_history(pixel: vec2u, ray: VolumeRay, surface: f32, axial_limit: f32) -> CloudHistoryTap {
    let empty = CloudHistoryTap(-1.0, 0.0, vec2u(0u));
    let view = clouds.view;
    let last = f32((view.temporal.x - 1u) & 1023u);
    let seed = textureLoad(history_geometry, pixel, 0);
    if seed.z != last || seed.x < 0.0 { return empty; }
    let axial = max(dot(ray.direction, view.depth_axis.xyz), 1e-5);
    let wind = clouds.hero_noise_phase.zw * seed.w;
    let point = ray.origin + ray.direction * ((exp2(seed.x) - 1.0 - dot(ray.origin, view.depth_axis.xyz)) / axial);
    let clip = view.relative_to_prev_clip * vec4f(point - vec3f(wind.x, 0.0, wind.y), 1.0);
    if clip.w <= 1e-5 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) >= vec2f(clip.w)) {
        return empty;
    }
    let uv = clip.xy / clip.w * vec2f(0.5, -0.5) + 0.5;
    let tap = min(vec2u(uv * vec2f(view.image_size.xy)), view.image_size.xy - 1u);
    let previous = textureLoad(history_geometry, tap, 0);
    let depths = exp2(previous.xy) - 1.0;
    let expected = dot(vec4f(point - vec3f(wind.x, 0.0, wind.y), 1.0), view.previous_axis);
    if previous.z != last || previous.x < 0.0 || depths.x > axial_limit * 1.01
        || !similar_volume_surface(depths.y, surface) || !similar_volume_surface(depths.x, expected) {
        return empty;
    }
    return CloudHistoryTap(previous.x, previous.w, tap);
}

@compute @workgroup_size(8, 8)
fn resolve_history(@builtin(global_invocation_id) id: vec3u) {
    let view = clouds.view;
    let size = view.image_size.xy;
    if any(id.xy >= size) { return; }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let texel = volume_texel(view, uv);
    let ray = volume_ray(view, texel);
    let depth = textureLoad(opaque_depth, texel, 0);
    let limit = volume_end(ray, depth, view.reprojection.x);
    var encoded = volume_geometry(view, ray, -1.0, limit, depth);
    let axial_limit = dot(ray.origin, view.depth_axis.xyz) + limit * dot(ray.direction, view.depth_axis.xyz);
    let surface = exp2(encoded.y) - 1.0;
    let compact = (size + 1u) / 2u;
    let phase = cloud_phase_xy();
    let center = id.xy / 2u;
    var low = vec4f(65504.0);
    var high = vec4f(0.0);
    var color = vec4f(0.0);
    var weight = 0.0;
    var hit = 0.0;
    var hit_weight = 0.0;
    var deck_weight = 0.0;
    var fresh = false;
    var result = vec4f(0.0);
    // Fresh taps only. Reject foreground/background crossings before deriving a
    // reprojection anchor, so newly revealed surfaces cannot inherit a stale cloud.
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let tap = vec2i(center) + vec2i(x, y);
            if any(tap < vec2i(0)) || any(tap >= vec2i(compact)) { continue; }
            let geom = textureLoad(cloud_color, tap + vec2i(0, i32(compact.y)), 0);
            let depths = exp2(geom.xy) - 1.0;
            if !similar_volume_surface(depths.y, surface) || depths.x > axial_limit * 1.01 { continue; }
            let sample_color = textureLoad(cloud_color, tap, 0);
            low = min(low, sample_color);
            high = max(high, sample_color);
            let coord = min(2u * vec2u(tap) + phase, size - 1u);
            if all(coord == id.xy) {
                fresh = true;
                if sample_color.a > 1e-5 {
                    result = sample_color;
                    encoded.x = geom.x;
                    encoded.w = geom.w;
                }
                continue;
            }
            let delta = abs(vec2i(coord) - vec2i(id.xy));
            let k = max(vec2i(0), vec2i(2) - delta);
            let w = f32(k.x * k.y);
            color += sample_color * w;
            weight += w;
            let opacity = w * sample_color.a;
            hit += depths.x * opacity;
            deck_weight += geom.w * opacity;
            hit_weight += opacity;
        }
    }
    if !fresh && hit_weight <= 1e-5 {
        let previous = skipped_cloud_history(id.xy, ray, surface, axial_limit);
        if previous.hit >= 0.0 {
            encoded.x = previous.hit;
            encoded.w = previous.deck_weight;
            result = textureLoad(history_color, previous.pixel, 0);
        }
    } else {
        if !fresh {
            result = color / max(weight, 1.0);
            encoded.x = log2(1.0 + max(0.0, hit / hit_weight));
            encoded.w = deck_weight / hit_weight;
        }
        if encoded.x >= 0.0 {
            let blend = select(mix(view.reprojection.y, 1.0, 0.75), view.reprojection.y, fresh);
            result = blend_history(view, ray, encoded, result, low, high, clouds.hero_noise_phase.zw * encoded.w,
                blend, history_color, history_geometry);
        }
    }
    textureStore(geometry_output, id.xy, encoded);
    textureStore(cloud_output, id.xy, result);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let texel = vec2i(pixel.xy);
    let ray = volume_ray(clouds.view, texel);
    let limit = volume_end(ray, textureLoad(opaque_depth, texel, 0), clouds.view.reprojection.x);
    if clouds.steps.w == 0u && shell_length(cloud_range(ray.origin, ray.direction, limit)) <= 0.0 {
        return vec4f(0.0);
    }
    return upsample_volume(clouds.view, cloud_color, opaque_depth, pixel.xy, limit);
}

// Compare the resolved cloud layer alone, before tonemapping or sky compositing.
@fragment fn fs_reactive(@builtin(position) pixel: vec4f) -> @location(0) f32 {
    let view = clouds.view;
    let rect = view.region.active_rect;
    let uv = (pixel.xy - vec2f(rect.xy)) / vec2f(rect.zw);
    let tap = min(vec2u(uv * vec2f(view.image_size.xy)), view.image_size.xy - 1u);
    let current = textureLoad(cloud_color, tap, 0);
    if view.temporal.y == 0u { return saturate(current.a); }
    let prior = textureLoad(history_color, tap, 0);
    let weights = vec3f(0.2126, 0.7152, 0.0722);
    let delta = abs(dot(current.rgb - prior.rgb, weights)) / (1.0 + dot(max(current.rgb, prior.rgb), weights));
    let uncertainty = current.a * (1.0 - saturate(view.reprojection.y));
    return saturate(max(uncertainty, abs(current.a - prior.a) + delta));
}
