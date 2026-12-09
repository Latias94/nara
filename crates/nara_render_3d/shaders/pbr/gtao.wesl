import package::core::math::{PI, unit};
import package::post::fullscreen::fullscreen_position;
import package::post::normal_msaa::closest_reflectance;

const SLICE_COUNT: u32 = 4u;
const STEP_COUNT: u32 = 6u;
const MAX_RADIUS_PIXELS: f32 = 96.0;

struct GtaoView {
    clip_to_relative: mat4x4f,
    viewport: vec4u,
    orthographic_view_intensity: vec4f,
    radius: f32,
    world_to_view_normal: mat3x3f,
}

@group(0) @binding(0) var<uniform> gtao_view: GtaoView;
@group(0) @binding(1) var view_depth: texture_depth_2d;
@group(0) @binding(2) var raw_visibility: texture_2d<f32>;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn depth_at(pixel: vec2i) -> f32 {
    let local = pixel - vec2i(gtao_view.viewport.xy);
    if any(local < vec2i(0)) || any(local >= vec2i(gtao_view.viewport.zw)) {
        return 0.0;
    }
    // The reverse-Z clear value represents sky and missing geometry.
    return textureLoad(view_depth, pixel, 0);
}

fn homogeneous_position(pixel: vec2i, depth: f32) -> vec4f {
    let local = vec2f(pixel - vec2i(gtao_view.viewport.xy)) + 0.5;
    let ndc = local / vec2f(gtao_view.viewport.zw) * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    return gtao_view.clip_to_relative * vec4f(ndc, depth, 1.0);
}

fn position_at(pixel: vec2i, depth: f32) -> vec3f {
    let homogeneous = homogeneous_position(pixel, depth);
    return homogeneous.xyz / homogeneous.w;
}

// World-space pixel tangents at constant depth. Different x/y scales also cover a fixed
// projection aspect rendered to a viewport of another aspect.
fn pixel_tangent(homogeneous: vec4f, axis: u32, ndc_per_pixel: f32) -> vec3f {
    let column = gtao_view.clip_to_relative[axis];
    let eye_relative = homogeneous.xyz / homogeneous.w;
    return (column.xyz - column.w * eye_relative) * (ndc_per_pixel / homogeneous.w);
}

fn depth_slope_error(center: f32, neighbor: f32, outer: f32) -> f32 {
    let slope = abs(neighbor - center);
    if outer == 0.0 {
        return slope;
    }
    // Raster depth is affine within each triangle for both projections.
    return abs((neighbor - center) - (outer - neighbor)) + 0.05 * slope;
}

fn surface_tangent(
    pixel: vec2i,
    axis: vec2i,
    center: vec3f,
    depth: f32,
    fallback: vec3f,
) -> vec3f {
    let before = depth_at(pixel - axis);
    let after = depth_at(pixel + axis);
    if before > 0.0 {
        if after == 0.0 ||
            depth_slope_error(depth, before, depth_at(pixel - 2 * axis)) <
                depth_slope_error(depth, after, depth_at(pixel + 2 * axis)) {
            return center - position_at(pixel - axis, before);
        }
    }
    if after > 0.0 {
        return position_at(pixel + axis, after) - center;
    }
    return fallback;
}

fn surface_normal(pixel: vec2i, center: vec3f, depth: f32, right: vec3f, down: vec3f) -> vec3f {
    let slope_x = surface_tangent(pixel, vec2i(1, 0), center, depth, right);
    let slope_y = surface_tangent(pixel, vec2i(0, 1), center, depth, down);
    return unit(cross(slope_y, slope_x), vec3f(0.0));
}

fn view_direction(center: vec3f) -> vec3f {
    let orthographic = gtao_view.orthographic_view_intensity.xyz;
    if all(orthographic == vec3f(0.0)) {
        return normalize(-center);
    }
    return orthographic;
}

fn reconstruct_normal(pixel: vec2i) -> vec3f {
    let depth = depth_at(pixel);
    if depth == 0.0 {
        return vec3f(0.0);
    }
    let homogeneous = homogeneous_position(pixel, depth);
    let center = homogeneous.xyz / homogeneous.w;
    let right = pixel_tangent(homogeneous, 0u, 2.0 / f32(gtao_view.viewport.z));
    let down = pixel_tangent(homogeneous, 1u, -2.0 / f32(gtao_view.viewport.w));
    var normal = surface_normal(pixel, center, depth, right, down);
    if dot(normal, view_direction(center)) < 0.0 {
        normal = -normal;
    }

    return unit(gtao_view.world_to_view_normal * normal, vec3f(0.0));
}

@fragment
fn fs_view_normal(@builtin(position) fragment: vec4f) -> @location(0) vec4f {
    let normal = reconstruct_normal(vec2i(fragment.xy));
    return vec4f(normal, select(1.0, 0.0, all(normal == vec3f(0.0))));
}

@fragment
fn fs_view_normal_msaa(@builtin(position) fragment: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(fragment.xy);
    let normal = reconstruct_normal(pixel);
    return vec4f(normal, select(closest_reflectance(pixel), 0.0, all(normal == vec3f(0.0))));
}

fn horizon_sample(
    pixel: vec2i,
    center: vec3f,
    normal: vec3f,
    toward_camera: vec3f,
    radius: f32,
    open_horizon: f32,
) -> f32 {
    let depth = depth_at(pixel);
    if depth == 0.0 {
        return open_horizon;
    }
    let relative = (position_at(pixel, depth) - center) / radius;
    let distance = length(relative);
    if !(distance > 0.0 && distance < 1.0) {
        return open_horizon;
    }
    let direction = relative / distance;
    // Reject the tangent plane so quantization and rounded tap locations do not darken it.
    if dot(direction, normal) <= 0.02 {
        return open_horizon;
    }
    let cosine = clamp(dot(direction, toward_camera), -1.0, 1.0);
    return mix(open_horizon, cosine, 1.0 - smoothstep(0.5, 1.0, distance));
}

// Analytic cosine-weighted visibility integral from the view ray to one signed horizon.
fn horizon_integral(horizon: f32, normal_angle: f32, normal_cos: f32, normal_sin: f32) -> f32 {
    return 0.25 * (normal_cos + 2.0 * horizon * normal_sin - cos(2.0 * horizon - normal_angle));
}

@fragment
fn fs_gtao(@builtin(position) fragment: vec4f) -> @location(0) f32 {
    let pixel = vec2i(fragment.xy);
    let depth = depth_at(pixel);
    if depth == 0.0 {
        return 1.0;
    }

    let homogeneous = homogeneous_position(pixel, depth);
    let center = homogeneous.xyz / homogeneous.w;
    let toward_camera = view_direction(center);
    let right = pixel_tangent(homogeneous, 0u, 2.0 / f32(gtao_view.viewport.z));
    let down = pixel_tangent(homogeneous, 1u, -2.0 / f32(gtao_view.viewport.w));
    var normal = surface_normal(pixel, center, depth, right, down);
    if all(normal == vec3f(0.0)) {
        return 1.0;
    }
    if dot(normal, toward_camera) < 0.0 {
        normal = -normal;
    }

    let local = vec2f(pixel - vec2i(gtao_view.viewport.xy));
    // Interleaved gradient noise rotates each pixel's slices without temporal shimmer.
    let rotation = fract(52.9829189 * fract(dot(local, vec2f(0.06711056, 0.00583715))));
    let radius = gtao_view.radius;
    var open_total = 0.0;
    var occluded = 0.0;
    for (var slice = 0u; slice < SLICE_COUNT; slice += 1u) {
        let angle = (f32(slice) + rotation) * (PI / f32(SLICE_COUNT));
        let screen_direction = vec2f(cos(angle), sin(angle));
        let pixel_step = right * screen_direction.x + down * screen_direction.y;
        let slice_tangent = pixel_step - toward_camera * dot(pixel_step, toward_camera);
        let world_per_pixel = length(slice_tangent);
        if !(world_per_pixel > 0.0) {
            continue;
        }
        let side = slice_tangent / world_per_pixel;
        let projected_normal = vec2f(dot(normal, toward_camera), dot(normal, side));
        let projected_length = length(projected_normal);
        if !(projected_length > 0.0) {
            continue;
        }
        let normal_angle = atan2(projected_normal.y, projected_normal.x);
        let normal_cos = projected_normal.x / projected_length;
        let normal_sin = projected_normal.y / projected_length;
        // Start each half-slice at the surface tangent. Missing samples leave it open.
        let open_horizons = vec2f(normal_sin, -normal_sin);
        let open_arc = normal_cos + normal_angle * normal_sin;
        open_total += projected_length * open_arc;
        var horizons = open_horizons;

        let screen_radius = min(MAX_RADIUS_PIXELS, radius / world_per_pixel);
        let jitter = fract(rotation + f32(slice) * 0.61803398875);
        var previous_offset = vec2i(0);
        for (var step = 0u; step < STEP_COUNT; step += 1u) {
            let fraction = (f32(step) + jitter) / f32(STEP_COUNT);
            let offset = vec2i(round(screen_direction * max(1.0, screen_radius * fraction * fraction)));
            if all(offset == previous_offset) {
                continue;
            }
            previous_offset = offset;
            horizons.x = max(horizons.x, horizon_sample(
                pixel - offset, center, normal, toward_camera, radius, open_horizons.x,
            ));
            horizons.y = max(horizons.y, horizon_sample(
                pixel + offset, center, normal, toward_camera, radius, open_horizons.y,
            ));
        }

        if any(horizons > open_horizons) {
            let negative = -acos(clamp(horizons.x, -1.0, 1.0));
            let positive = acos(clamp(horizons.y, -1.0, 1.0));
            let visible_arc = horizon_integral(negative, normal_angle, normal_cos, normal_sin) +
                horizon_integral(positive, normal_angle, normal_cos, normal_sin);
            occluded += projected_length * max(open_arc - visible_arc, 0.0);
        }
    }

    let fraction = clamp(occluded / max(open_total, 1e-6), 0.0, 1.0);
    return clamp(1.0 - gtao_view.orthographic_view_intensity.w * fraction, 0.0, 1.0);
}

@fragment
fn fs_gtao_blur(@builtin(position) fragment: vec4f) -> @location(0) f32 {
    let pixel = vec2i(fragment.xy);
    let depth = depth_at(pixel);
    if depth == 0.0 {
        return 1.0;
    }

    let homogeneous = homogeneous_position(pixel, depth);
    let center = homogeneous.xyz / homogeneous.w;
    let right = pixel_tangent(homogeneous, 0u, 2.0 / f32(gtao_view.viewport.z));
    let down = pixel_tangent(homogeneous, 1u, -2.0 / f32(gtao_view.viewport.w));
    let normal = surface_normal(pixel, center, depth, right, down);
    var sum = textureLoad(raw_visibility, pixel, 0).r;
    if all(normal == vec3f(0.0)) {
        return sum;
    }
    let pixel_width = max(length(right), length(down));
    let plane_sigma = max(1e-5, min(1.5 * pixel_width, 0.125 * gtao_view.radius));

    var weight_sum = 1.0;
    // Weight a two-pixel diamond by screen distance and separation from the center tangent plane.
    for (var y = -2; y <= 2; y += 1) {
        let span = 2 - abs(y);
        for (var x = -span; x <= span; x += 1) {
            if x == 0 && y == 0 {
                continue;
            }
            let neighbor = pixel + vec2i(x, y);
            let neighbor_depth = depth_at(neighbor);
            if neighbor_depth == 0.0 {
                continue;
            }
            let delta = position_at(neighbor, neighbor_depth) - center;
            let plane_distance = abs(dot(delta, normal)) / plane_sigma;
            let weight = exp2(-0.5 * f32(x * x + y * y) - 2.0 * plane_distance * plane_distance);
            sum += weight * textureLoad(raw_visibility, neighbor, 0).r;
            weight_sum += weight;
        }
    }
    return sum / weight_sum;
}
