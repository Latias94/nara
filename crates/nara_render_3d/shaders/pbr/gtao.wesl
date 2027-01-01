import package::core::region::{ImageRegionUniform, region_clamp_texel};
import package::core::math::{PI, unit};
import package::post::fullscreen::fullscreen_position;

const SLICE_COUNT: u32 = 4u;
const STEP_COUNT: u32 = 6u;
const MAX_RADIUS_PIXELS: f32 = 96.0;

struct GtaoView {
    clip_to_relative: mat4x4f,
    viewport: vec4u,
    orthographic_view_intensity: vec4f,
    radius: f32,
    half_resolution: u32,
    world_to_view_normal: mat3x3f,
    relative_to_prev: mat4x4f,
    prev_clip_to_relative: mat4x4f,
    ssil: vec4f,
    origin_delta: vec3f,
    bounce_limit: f32,
    previous: ImageRegionUniform,
    raw: ImageRegionUniform,
}

@group(0) @binding(0) var<uniform> gtao_view: GtaoView;
@group(0) @binding(1) var view_depth: texture_depth_2d;
@group(0) @binding(2) var raw_visibility: texture_2d<f32>;
@group(0) @binding(3) var prev_radiance: texture_2d<f32>;
@group(0) @binding(4) var prev_depth: texture_2d<f32>;
@group(0) @binding(5) var prev_indirect: texture_2d<f32>;
@group(0) @binding(6) var opaque_color: texture_2d<f32>;
@group(0) @binding(7) var<uniform> normalization: vec4f;

const NEUTRAL = vec4f(0.0, 0.0, 0.0, 1.0);

struct OpaqueHistory {
    @location(0) radiance: vec4f,
    @location(1) depth: f32,
    @location(2) indirect: vec4f,
}

@fragment
fn fs_opaque_history(@builtin(position) fragment: vec4f) -> OpaqueHistory {
    let pixel = vec2i(fragment.xy);
    let depth = textureLoad(view_depth, pixel, 0);
    let prior = textureLoad(raw_visibility, select(vec2i(0), pixel, normalization.y > 0.0), 0);
    let color = textureLoad(opaque_color, pixel, 0).rgb * normalization.x;
    let finite = (bitcast<vec3u>(color) & vec3u(0x7f800000u)) != vec3u(0x7f800000u);
    let radiance = clamp(select(vec3f(0.0), color, finite), vec3f(0.0), vec3f(65504.0));
    // Store a world-space octahedral normal in the two unused alpha lanes.
    // This keeps the previous surface atomic with its depth and lighting.
    let n = transpose(gtao_view.world_to_view_normal) * reconstruct_normal(pixel);
    var oct = n.xy / max(dot(abs(n), vec3f(1.0)), 1e-6);
    if n.z < 0.0 { oct = (1.0 - abs(oct.yx)) * select(vec2f(-1.0), vec2f(1.0), oct >= vec2f(0.0)); }
    return OpaqueHistory(vec4f(radiance, oct.x), depth, vec4f(prior.rgb, oct.y));
}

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
    if before == 0.0 && after == 0.0 { return fallback; }
    let left = before > 0.0 && (after == 0.0 ||
        depth_slope_error(depth, before, depth_at(pixel - 2 * axis)) <
        depth_slope_error(depth, after, depth_at(pixel + 2 * axis)));
    let sign = select(1, -1, left);
    let tangent = (position_at(pixel + sign * axis, select(after, before, left)) - center) * f32(sign);
    // Reject jumps longer than eight pixel footprints in world space. This works for
    // both projections, including a lone sample at the viewport boundary.
    if dot(tangent, tangent) <= 64.0 * dot(fallback, fallback) { return tangent; }
    let other = select(before, after, left);
    if other > 0.0 {
        let alternate = (center - position_at(pixel - sign * axis, other)) * f32(sign);
        if dot(alternate, alternate) <= 64.0 * dot(fallback, fallback) { return alternate; }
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

fn surface_tap(pixel: vec2i) -> vec4f {
    let depth = depth_at(pixel);
    if depth <= 0.0 {
        return vec4f(0.0);
    }
    return vec4f(position_at(pixel, depth), depth);
}

fn horizon_sample(
    tap: vec4f,
    center: vec3f,
    normal: vec3f,
    toward_camera: vec3f,
    radius: f32,
    open_horizon: f32,
) -> f32 {
    if tap.w == 0.0 {
        return open_horizon;
    }
    let relative = (tap.xyz - center) / radius;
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

fn history_facing(pixel: vec2i, normal: vec3f) -> bool {
    let oct = vec2f(textureLoad(prev_radiance, pixel, 0).a, textureLoad(prev_indirect, pixel, 0).a);
    let z = 1.0 - dot(abs(oct), vec2f(1.0));
    let xy = oct - select(vec2f(-1.0), vec2f(1.0), oct >= vec2f(0.0)) * max(-z, 0.0);
    return dot(normalize(vec3f(xy, z)), normal) > 0.75;
}

fn history_pixel(relative: vec3f) -> vec2i {
    let clip = gtao_view.relative_to_prev * vec4f(relative, 1.0);
    if clip.w <= 0.0 {
        return vec2i(-1);
    }
    let ndc = clip.xyz / clip.w;
    let uv = ndc.xy * vec2f(0.5, -0.5) + 0.5;
    if any(uv < vec2f(0.0)) || any(uv >= vec2f(1.0)) || ndc.z <= 0.0 || ndc.z > 1.0 {
        return vec2i(-1);
    }
    let region = gtao_view.previous;
    let pixel = region_clamp_texel(region, vec2i(region.active_rect.xy) + vec2i(uv * vec2f(region.active_rect.zw)));
    let depth = textureLoad(prev_depth, pixel, 0).r;
    if depth <= 0.0 {
        return vec2i(-1);
    }
    // Undoing the previous projection leaves only the camera origin shift.
    let raster = gtao_view.prev_clip_to_relative * vec4f(ndc.xy, depth, 1.0);
    let point = relative + gtao_view.origin_delta;
    let separation = length(point - raster.xyz / raster.w);
    if !(separation <= min(0.08 * gtao_view.ssil.x, 0.006 + 0.008 * length(point))) {
        return vec2i(-1);
    }
    return pixel;
}

fn bounce(tap: vec4f, center: vec3f, normal: vec3f, toward_camera: vec3f) -> vec4f {
    if tap.w == 0.0 {
        return vec4f(0.0, 0.0, 0.0, -1.0);
    }
    let position = tap.xyz;
    let delta = position - center;
    let distance = length(delta);
    let radius = gtao_view.ssil.x;
    if !(distance > 0.0001 && distance < radius) {
        return vec4f(0.0, 0.0, 0.0, -1.0);
    }
    let direction = delta / distance;
    let cosine = dot(normal, direction);
    if cosine <= 0.05 {
        return vec4f(0.0, 0.0, 0.0, -1.0);
    }
    let prior = history_pixel(position);
    if prior.x < 0 {
        return vec4f(0.0, 0.0, 0.0, -1.0);
    }
    let incoming = textureLoad(prev_radiance, prior, 0).rgb;
    let feedback = min(incoming, textureLoad(prev_indirect, prior, 0).rgb);
    let radiance = min(incoming - feedback * (1.0 - gtao_view.bounce_limit), vec3f(gtao_view.ssil.z));
    let weight = cosine * (1.0 - smoothstep(0.25, 1.0, distance / radius));
    return vec4f(radiance * weight, dot(direction, toward_camera));
}

// Analytic cosine-weighted visibility integral from the view ray to one signed horizon.
fn horizon_integral(horizon: f32, normal_angle: f32, normal_cos: f32, normal_sin: f32) -> f32 {
    return 0.25 * (normal_cos + 2.0 * horizon * normal_sin - cos(2.0 * horizon - normal_angle));
}

@fragment
fn fs_gtao(@builtin(position) fragment: vec4f) -> @location(0) vec4f {
    var pixel = vec2i(fragment.xy);
    if gtao_view.half_resolution != 0u {
        pixel = vec2i(gtao_view.viewport.xy) + 2 * pixel;
    }
    let depth = depth_at(pixel);
    if depth == 0.0 {
        return NEUTRAL;
    }

    let homogeneous = homogeneous_position(pixel, depth);
    let center = homogeneous.xyz / homogeneous.w;
    let toward_camera = view_direction(center);
    let right = pixel_tangent(homogeneous, 0u, 2.0 / f32(gtao_view.viewport.z));
    let down = pixel_tangent(homogeneous, 1u, -2.0 / f32(gtao_view.viewport.w));
    var normal = surface_normal(pixel, center, depth, right, down);
    if all(normal == vec3f(0.0)) {
        return NEUTRAL;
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
    var indirect = vec3f(0.0);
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
        let bounce_radius = min(MAX_RADIUS_PIXELS, gtao_view.ssil.x / world_per_pixel);
        let jitter = fract(rotation + f32(slice) * 0.61803398875);
        var previous_offset = vec2i(0);
        var near_bounce = vec4f(0.0, 0.0, 0.0, open_horizons.x);
        var far_bounce = vec4f(0.0, 0.0, 0.0, open_horizons.y);
        for (var step = 0u; step < STEP_COUNT; step += 1u) {
            let fraction = (f32(step) + jitter) / f32(STEP_COUNT);
            var near_tap: vec4f;
            var far_tap: vec4f;
            var tap = vec2i(0);
            if gtao_view.ssil.y > 0.0 {
                tap = vec2i(round(screen_direction * max(1.0, bounce_radius * fraction * fraction)));
                near_tap = surface_tap(pixel - tap);
                far_tap = surface_tap(pixel + tap);
                let a = bounce(near_tap, center, normal, toward_camera);
                let b = bounce(far_tap, center, normal, toward_camera);
                near_bounce = select(near_bounce, a, a.w > near_bounce.w);
                far_bounce = select(far_bounce, b, b.w > far_bounce.w);
            }
            let offset = vec2i(round(screen_direction * max(1.0, screen_radius * fraction * fraction)));
            if radius <= 0.0 || all(offset == previous_offset) {
                continue;
            }
            previous_offset = offset;
            if any(tap != offset) {
                near_tap = surface_tap(pixel - offset);
                far_tap = surface_tap(pixel + offset);
            }
            horizons.x = max(horizons.x, horizon_sample(
                near_tap, center, normal, toward_camera, radius, open_horizons.x,
            ));
            horizons.y = max(horizons.y, horizon_sample(
                far_tap, center, normal, toward_camera, radius, open_horizons.y,
            ));
        }
        indirect += near_bounce.rgb + far_bounce.rgb;

        if any(horizons > open_horizons) {
            let negative = -acos(clamp(horizons.x, -1.0, 1.0));
            let positive = acos(clamp(horizons.y, -1.0, 1.0));
            let visible_arc = horizon_integral(negative, normal_angle, normal_cos, normal_sin) +
                horizon_integral(positive, normal_angle, normal_cos, normal_sin);
            occluded += projected_length * max(open_arc - visible_arc, 0.0);
        }
    }

    let fraction = clamp(occluded / max(open_total, 1e-6), 0.0, 1.0);
    let visibility = clamp(1.0 - gtao_view.orthographic_view_intensity.w * fraction, 0.0, 1.0);
    indirect *= gtao_view.ssil.y / f32(2u * SLICE_COUNT);
    if gtao_view.ssil.y > 0.0 && any(indirect > vec3f(0.0)) {
        let prior = history_pixel(center);
        if prior.x >= 0 && history_facing(prior, normal) {
            let history = min(textureLoad(prev_indirect, prior, 0).rgb, indirect * 2.0);
            indirect = mix(indirect, history, gtao_view.ssil.w);
        }
    }
    return vec4f(indirect, visibility);
}

@fragment
fn fs_gtao_blur(@builtin(position) fragment: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(fragment.xy);
    let depth = depth_at(pixel);
    if depth == 0.0 {
        return NEUTRAL;
    }

    let homogeneous = homogeneous_position(pixel, depth);
    let center = homogeneous.xyz / homogeneous.w;
    let right = pixel_tangent(homogeneous, 0u, 2.0 / f32(gtao_view.viewport.z));
    let down = pixel_tangent(homogeneous, 1u, -2.0 / f32(gtao_view.viewport.w));
    let normal = surface_normal(pixel, center, depth, right, down);
    if gtao_view.half_resolution != 0u {
        // Match the full-resolution depth samples chosen by the evaluation grid.
        let origin = vec2i(gtao_view.viewport.xy);
        let grid = (pixel - origin) / 2;
        let sigma = max(1e-5, 1.5 * max(length(right), length(down)));
        var total = vec4f(0.0);
        var weights = 0.0;
        for (var y = -1; y <= 1; y++) {
            for (var x = -1; x <= 1; x++) {
                let tap = grid + vec2i(x, y);
                let neighbor = origin + 2 * tap;
                let z = depth_at(neighbor);
                if z == 0.0 { continue; }
                let delta = position_at(neighbor, z) - center;
                let separation = select(abs(dot(delta, normal)), length(delta), all(normal == vec3f(0.0))) / sigma;
                let offset = vec2f(neighbor - pixel);
                let weight = exp2(-0.25 * dot(offset, offset) - 2.0 * separation * separation);
                total += weight * textureLoad(raw_visibility, region_clamp_texel(gtao_view.raw, tap), 0);
                weights += weight;
            }
        }
        if weights < 1e-5 { return NEUTRAL; }
        return total / weights;
    }
    var sum = textureLoad(raw_visibility, pixel, 0);
    if all(normal == vec3f(0.0)) {
        return sum;
    }
    let pixel_width = max(length(right), length(down));
    let plane_sigma = max(1e-5, min(1.5 * pixel_width, 0.125 * max(gtao_view.radius, gtao_view.ssil.x)));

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
            sum += weight * textureLoad(raw_visibility, region_clamp_texel(gtao_view.raw, neighbor), 0);
            weight_sum += weight;
        }
    }
    return sum / weight_sum;
}

