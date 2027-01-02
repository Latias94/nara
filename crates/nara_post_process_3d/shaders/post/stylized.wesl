import package::post::fullscreen::fullscreen_position;
import package::post::finite::{finite_pair, finite_vector, unit_interval};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};

import package::core::region::{ImageRegionUniform, region_clamp_uv, region_clamp_texel, region_uv_from_display_uv};

struct Settings {
    viewport: vec4f,
    projection_z: vec4f,
    jitter_and_fade: vec4f,
    parameters: vec4f,
    extra: vec4f,
    ink: vec4f,
    calligraphy: vec4f,
    geometry: ImageRegionUniform,
};

@group(0) @binding(0) var<uniform> settings: Settings;
@group(0) @binding(1) var linear_sampler: sampler;
// The tensor blur binds the viewport-local structure tensor in place of scene color.
@group(0) @binding(2) var source: texture_2d<f32>;
@group(0) @binding(3) var depth: texture_depth_2d;
@group(0) @binding(4) var normals: texture_2d<f32>;
@group(0) @binding(5) var orientation: texture_2d<f32>;
@group(0) @binding(6) var reactive_mask: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(vertex), 0.0, 1.0);
}

fn clamp_pixel(pixel: vec2i) -> vec2i {
    let origin = vec2i(settings.viewport.xy);
    return clamp(pixel, origin, origin + vec2i(settings.viewport.zw) - 1);
}

fn scene_at(pixel: vec2i) -> vec4f {
    return sanitize_post_color(textureLoad(source, clamp_pixel(pixel), 0), 0.0);
}

fn raster_index(pixel: vec2i) -> vec2f {
    let r = settings.geometry;
    let uv = (vec2f(pixel) + 0.5 - settings.viewport.xy) / settings.viewport.zw;
    let mapped = region_uv_from_display_uv(r, uv, settings.jitter_and_fade.xy);
    return region_clamp_uv(r, mapped) * vec2f(r.allocation.xy) - 0.5;
}
fn geometry_pixel(pixel: vec2i) -> vec2i {
    return region_clamp_texel(settings.geometry, vec2i(floor(raster_index(pixel) + 0.5)));
}

fn reactive_at(pixel: vec2i) -> f32 {
    return unit_interval(textureLoad(reactive_mask, region_clamp_texel(settings.geometry, pixel), 0).r);
}

fn depth_at(pixel: vec2i) -> f32 {
    return unit_interval(textureLoad(depth, pixel, 0));
}

fn normal_at(pixel: vec2i) -> vec4f {
    let value = textureLoad(normals, pixel, 0);
    return select(vec4f(0.0), value, finite_vector(value));
}

fn jittered_reactivity(pixel: vec2i) -> f32 {
    if settings.extra.y == 0.0 || settings.extra.w == 0.0 { return 0.0; }
    let index = raster_index(pixel);
    let lo = vec2i(floor(index));
    let hi = vec2i(ceil(index));
    return max(max(reactive_at(lo), reactive_at(vec2i(hi.x, lo.y))),
        max(reactive_at(vec2i(lo.x, hi.y)), reactive_at(hi)));
}

fn view_distance(z: f32) -> f32 {
    let p = settings.projection_z;
    return clamp((p.z - z * p.w) / max(p.x - z * p.y, 1e-12), 1e-5, 1e8);
}

fn distance_fade(distance: f32) -> f32 {
    return 1.0 - smoothstep(settings.jitter_and_fade.z, settings.jitter_and_fade.w, distance);
}

fn luminance(rgb: vec3f) -> f32 {
    return dot(rgb, vec3f(0.2126, 0.7152, 0.0722));
}

fn log_luminance(pixel: vec2i) -> f32 {
    return log2(1.0 + luminance(scene_at(pixel).rgb));
}

@fragment
fn fs_structure_tensor(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = clamp_pixel(vec2i(settings.viewport.xy + position.xy * 2.0));
    let tl = log_luminance(p + vec2i(-1, -1));
    let t = log_luminance(p + vec2i(0, -1));
    let tr = log_luminance(p + vec2i(1, -1));
    let l = log_luminance(p + vec2i(-1, 0));
    let r = log_luminance(p + vec2i(1, 0));
    let bl = log_luminance(p + vec2i(-1, 1));
    let b = log_luminance(p + vec2i(0, 1));
    let br = log_luminance(p + vec2i(1, 1));
    let gx = 0.125 * (tr + 2.0 * r + br - tl - 2.0 * l - bl);
    let gy = 0.125 * (bl + 2.0 * b + br - tl - 2.0 * t - tr);
    return vec4f(gx * gx, gy * gy, gx * gy, 0.0);
}

@fragment
fn fs_tensor_blur(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy);
    let edge = vec2i(textureDimensions(source)) - 1;
    let weights = array<f32, 5>(1.0, 4.0, 6.0, 4.0, 1.0);
    var tensor = vec3f(0.0);
    for (var y = -2; y <= 2; y += 1) {
        for (var x = -2; x <= 2; x += 1) {
            let tap = clamp(p + vec2i(x, y), vec2i(0), edge);
            tensor += textureLoad(source, tap, 0).rgb * (weights[x + 2] * weights[y + 2] / 256.0);
        }
    }
    // Store the tangent as a doubled angle, weighted by coherence. This lets bilinear
    // interpolation combine neighboring unoriented tangent lines across angle wraparound.
    let tangent = vec2f(tensor.y - tensor.x, -2.0 * tensor.z);
    return vec4f(tangent / max(tensor.x + tensor.y, 0.0001), 0.0, 0.0);
}

fn surface_weight(p: vec2i, z: f32, distance: f32, normal: vec4f) -> f32 {
    let tap_depth = depth_at(p);
    if (tap_depth == 0.0) != (z == 0.0) {
        return 0.0;
    }
    if z == 0.0 {
        return 1.0;
    }
    let relative = abs(view_distance(tap_depth) - distance) / distance;
    let other = normal_at(p);
    let crease = select(1.0, smoothstep(0.55, 0.9, dot(normal.xyz, other.xyz)), min(normal.w, other.w) > 0.0);
    return (1.0 - smoothstep(0.015, 0.055, relative)) * crease;
}

// A reactive-mask attachment can feed the second argument when it is available.
fn highlight_mask(luma: f32, reactive: f32) -> f32 {
    let threshold = max(settings.extra.x, 0.0001);
    return max(reactive, smoothstep(threshold * 0.75, threshold, luma));
}

@fragment
fn fs_painterly(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy);
    let center = scene_at(p);
    let geometry = geometry_pixel(p);
    let z = depth_at(geometry);
    let distance = view_distance(z);
    let normal = normal_at(geometry);
    let reactive = jittered_reactivity(p);
    let highlight = highlight_mask(luminance(center.rgb), reactive);
    let fade = select(distance_fade(distance), 1.0, z == 0.0);
    let blend = settings.parameters.x * fade * (1.0 - settings.extra.y * highlight);
    if blend <= 0.0001 || center.a <= 0.0 {
        return center;
    }

    let uv = (position.xy - settings.viewport.xy) * 0.5 / vec2f(textureDimensions(orientation));
    let direction = textureSampleLevel(orientation, linear_sampler, uv, 0.0).xy;
    if !finite_pair(direction) { return center; }
    let coherence = min(1.0, length(direction));
    let unit_direction = select(vec2f(1.0, 0.0), direction, coherence > 0.0001);
    let angle = 0.5 * atan2(unit_direction.y, unit_direction.x);
    let tangent = vec2f(cos(angle), sin(angle));
    let bitangent = vec2f(-tangent.y, tangent.x);
    let stretch = 1.0 + coherence * settings.parameters.z * 1.5;
    let radius = settings.parameters.y;

    // Four overlapping sectors gather a Gaussian-weighted mean and luminance variance.
    // Every sector includes the center, even when depth rejects all of its neighbors.
    var weights = vec4f(0.0);
    var luma_sum = vec4f(0.0);
    var luma_squared = vec4f(0.0);
    var sums: array<vec3f, 4>;
    for (var y = -2; y <= 2; y += 1) {
        for (var x = -2; x <= 2; x += 1) {
            let offset = vec2f(f32(x), f32(y)) * 0.5;
            let radius_squared = dot(offset, offset);
            if radius_squared > 1.25 {
                continue;
            }
            let delta = radius * (tangent * (offset.x * stretch) + bitangent * (offset.y / stretch));
            let tap = clamp_pixel(vec2i(floor(position.xy + delta)));
            var surface = 1.0;
            if x != 0 || y != 0 {
                surface = surface_weight(geometry_pixel(tap), z, distance, normal);
                if !(surface > 0.0) { continue; }
            }
            let sample_color = scene_at(tap);
            let sample_luma = luminance(sample_color.rgb);
            let sample_reactive = jittered_reactivity(tap);
            let sample_highlight = highlight_mask(sample_luma, sample_reactive);
            let spill = abs(highlight - sample_highlight);
            let highlight_weight = 1.0 - settings.extra.y * spill;
            let weight = exp(-2.0 * radius_squared) * surface * highlight_weight * highlight_weight;
            let lobes = vec4f(1.0) + vec4f(offset.x, offset.y, -offset.x, -offset.y);
            let sector = weight * saturate(sample_color.a) * lobes * lobes;
            let log_luma = log2(1.0 + sample_luma);
            weights += sector;
            luma_sum += sector * log_luma;
            luma_squared += sector * log_luma * log_luma;
            // Work in straight color; the output keeps the center's coverage.
            let straight = min(sample_color.rgb / max(sample_color.a, 0.0001), vec3f(POST_HALF_FLOAT_MAX));
            for (var i = 0u; i < 4u; i += 1u) {
                sums[i] += straight * sector[i];
            }
        }
    }
    if !finite_vector(weights) || !all(weights > vec4f(0.0)) { return center; }
    let mean = luma_sum / weights;
    let variance = max(luma_squared / weights - mean * mean, vec4f(0.0));
    let log_conf = -settings.parameters.w * log(1.0 + variance * 16.0);
    let max_log = max(max(log_conf.x, log_conf.y), max(log_conf.z, log_conf.w));
    let confidence = exp(log_conf - max_log);
    var filtered = vec3f(0.0);
    for (var i = 0u; i < 4u; i += 1u) {
        filtered += (sums[i] / weights[i]) * confidence[i];
    }
    filtered = filtered / dot(confidence, vec4f(1.0));
    return sanitize_post_color(vec4f(mix(center.rgb, filtered * center.a, blend), center.a), 0.0);
}

fn depth_edge(tap_z: f32, opposite_z: f32, distance: f32) -> f32 {
    if tap_z == 0.0 {
        return 1.0;
    }
    // Subtract the slope on the near side of the center to reject smooth oblique surfaces.
    let slope = select(0.0, max(0.0, distance - view_distance(opposite_z)), opposite_z > 0.0);
    let relative = (view_distance(tap_z) - distance - slope) / distance;
    let threshold = max(settings.parameters.y, 0.0001);
    return smoothstep(threshold * 0.65, threshold * 1.35, relative);
}

fn normal_edge(center: vec4f, p: vec2i, z: f32) -> f32 {
    let tap = normal_at(p);
    if min(center.w, tap.w) <= 0.0 || z == 0.0 {
        return 0.0;
    }
    let threshold = max(settings.parameters.z, 0.0001);
    return smoothstep(threshold * 0.75, threshold * 1.25, 1.0 - dot(center.xyz, tap.xyz));
}

// Ink offsets are measured in display pixels. The caller interpolates jittered
// display centers, so these taps need only the stable D-to-R transform.
fn ink_geometry(display: vec2i) -> vec2i {
    let r = settings.geometry;
    let uv = (vec2f(clamp_pixel(display)) + 0.5 - settings.viewport.xy) / settings.viewport.zw;
    let mapped = region_clamp_uv(r, region_uv_from_display_uv(r, uv, vec2f(0.0)));
    return region_clamp_texel(r, vec2i(mapped * vec2f(r.allocation.xy)));
}

fn ink_at(p: vec2i, distance: f32, normal: vec4f, radius: i32) -> f32 {
    let axes = array<vec2i, 4>(vec2i(1, 0), vec2i(0, 1), vec2i(1, 1), vec2i(-1, 1));
    var depth_amount = 0.0;
    var crease_amount = 0.0;
    var bilateral_depth = 0.0;
    var bilateral_normal = 0.0;
    var active_normal_axes = 0.0;
    for (var i = 0u; i < 4u; i += 1u) {
        let tap = ink_geometry(p + axes[i] * radius);
        let opposite = ink_geometry(p - axes[i] * radius);
        let a = depth_at(tap);
        let b = depth_at(opposite);
        let coverage = select(1.0, 0.707, i >= 2u);
        let d_a = depth_edge(a, b, distance);
        let d_b = depth_edge(b, a, distance);
        let n_a = normal_edge(normal, tap, a);
        let n_b = normal_edge(normal, opposite, b);
        depth_amount = max(depth_amount, coverage * max(d_a, d_b));
        crease_amount = max(crease_amount, coverage * max(n_a, n_b));
        bilateral_depth += coverage * min(d_a, d_b);
        bilateral_normal += coverage * min(n_a, n_b);
        active_normal_axes += max(n_a, n_b);
    }
    let silhouette = depth_amount * settings.parameters.w;
    let raw_ink = mix(silhouette, 1.0, crease_amount * settings.extra.x);
    let suppression = clamp(settings.calligraphy.z, 0.0, 1.0);
    if suppression <= 0.0 {
        return raw_ink;
    }
    // Bilateral depth spikes and isotropic multi-axis normal chatter mark thin foliage blades;
    // crisp architectural creases and silhouettes remain one-sided and coherent.
    let chatter = clamp(
        bilateral_depth * 0.72
            + bilateral_normal * 0.40
            + max(0.0, active_normal_axes - 2.1) * 0.40,
        0.0,
        1.0,
    );
    return raw_ink * (1.0 - suppression * smoothstep(0.16, 0.72, chatter));
}

fn ink_coverage_at(display: vec2i) -> f32 {
    let geometry = ink_geometry(display);
    let z = depth_at(geometry);
    if z == 0.0 {
        return 0.0;
    }
    let distance = view_distance(z);
    let fade_t = smoothstep(settings.jitter_and_fade.z, settings.jitter_and_fade.w, distance);
    let opacity_scale = mix(1.0, settings.calligraphy.x, fade_t);
    if opacity_scale <= 0.0 {
        return 0.0;
    }
    let normal = normal_at(geometry);
    let width = settings.parameters.x * mix(1.0, settings.calligraphy.y, fade_t);
    if width <= 0.0 {
        return 0.0;
    }
    let radius = i32(floor(max(1.0, width)));
    var coverage = ink_at(display, distance, normal, radius) * min(1.0, width);
    if width > f32(radius) {
        coverage = mix(coverage, ink_at(display, distance, normal, radius + 1), fract(width));
    }
    return coverage * opacity_scale;
}

@fragment
fn fs_ink_crease(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let p = vec2i(position.xy);
    let scene = scene_at(p);
    let geometry = geometry_pixel(p);
    if depth_at(geometry) == 0.0 {
        return scene;
    }
    let jitter_d = settings.jitter_and_fade.xy * settings.viewport.zw / vec2f(settings.geometry.active_rect.zw);
    if all(abs(jitter_d) < vec2f(1e-4)) {
        let alpha = ink_coverage_at(p) * settings.ink.a;
        return sanitize_post_color(vec4f(mix(scene.rgb, settings.ink.rgb * scene.a, alpha), scene.a), 0.0);
    }
    let base = p + vec2i(floor(jitter_d));
    let fraction = fract(jitter_d);
    var coverage = 0.0;
    // Resample the ink coverage back onto the same unjittered grid as TAA color.
    // The center depth test keeps interpolated ink inside the geometry silhouette.
    for (var y = 0; y <= 1; y += 1) {
        for (var x = 0; x <= 1; x += 1) {
            let offset = vec2i(x, y);
            let weight = mix(1.0 - fraction, fraction, vec2f(offset));
            if weight.x * weight.y > 0.0 {
                coverage += weight.x * weight.y * ink_coverage_at(base + offset);
            }
        }
    }
    let color = mix(scene.rgb, settings.ink.rgb * scene.a, coverage * settings.ink.a);
    return sanitize_post_color(vec4f(color, scene.a), 0.0);
}
