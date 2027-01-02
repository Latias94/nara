import package::core::region::{ImageRegionUniform, region_uv_from_display_uv, region_clamp_uv, region_clamp_texel, region_is_in_bounds};
import package::post::fullscreen::fullscreen_position;
import package::post::finite::{finite_scalar, finite_vector};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};


struct Reconstruction {
    render: ImageRegionUniform,
    display: ImageRegionUniform,
    previous: ImageRegionUniform,
    jitter: vec4f,
    exposure: vec4f, // scene P, previous P, GPU adaptation present, history valid
    parameters: vec4f, // base weight, variance gamma, log depth tolerance, motion attenuation
    projection: vec4f, // z.z, z.w, w.z, w.w
}
@group(0) @binding(0) var<uniform> params: Reconstruction;
@group(0) @binding(1) var linear_filter: sampler;
@group(0) @binding(2) var hdr: texture_2d<f32>;
@group(0) @binding(3) var depth: texture_depth_2d;
@group(0) @binding(4) var motion: texture_2d<f32>;
@group(0) @binding(5) var mask: texture_2d<f32>;
@group(0) @binding(6) var adaptation: texture_2d<f32>;
@group(0) @binding(7) var previous_color: texture_2d<f32>;
@group(0) @binding(8) var previous_depth: texture_2d<f32>;
@group(0) @binding(9) var statistics: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(i), 0.0, 1.0);
}
fn display_uv(pixel: vec2f) -> vec2f {
    return (pixel - vec2f(params.display.active_rect.xy)) / vec2f(params.display.active_rect.zw);
}

// Negative cubic lobes can cancel coverage while retaining bright radiance.
fn premultiplied(value: vec4f) -> vec4f {
    let c = sanitize_post_color(value, 0.0);
    // Coverage at or below half the smallest f16 subnormal stores as zero.
    if c.a <= 2.98023223876953125e-8 { return vec4f(0.0); }
    return vec4f(min(c.rgb, vec3f(c.a * POST_HALF_FLOAT_MAX)), c.a);
}
fn cubic(image: texture_2d<f32>, r: ImageRegionUniform, uv: vec2f) -> vec4f {
    let size = vec2f(r.allocation.xy);
    let pixel = uv * size;
    let base = floor(pixel - 0.5) + 0.5;
    let f = pixel - base;
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = f2 - 0.5 * (f + f3);
    let w1 = 1.0 - 2.5 * f2 + 1.5 * f3;
    let w2 = 0.5 * f + 2.0 * f2 - 1.5 * f3;
    let w3 = 0.5 * (f3 - f2);
    let w12 = w1 + w2;
    let middle = base + w2 / w12;
    // Combine the inner pair with bilinear filtering, retaining all four corners.
    let taps = array(base - 1.0, middle, base + 2.0);
    let weights = array(w0, w12, w3);
    var sum = vec4f(0.0);
    for (var y = 0; y < 3; y++) {
        for (var x = 0; x < 3; x++) {
            let coord = region_clamp_uv(r, vec2f(taps[x].x, taps[y].y) / size);
            let sample = textureSampleLevel(image, linear_filter, coord, 0.0);
            sum += premultiplied(sample) * weights[x].x * weights[y].y;
        }
    }
    return premultiplied(sum);
}
@fragment
fn fs_spatial(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    return cubic(hdr, params.render, region_uv_from_display_uv(params.render, display_uv(pos.xy), params.jitter.xy));
}
struct History {
    @location(0) color: vec4f,
    @location(1) z: f32,
}
struct ExtendedHistory {
    @location(0) color: vec4f,
    @location(1) z: f32,
    @location(2) moments: vec4f,
}
struct Resolve {
    color: vec4f,
    z: f32,
    previous_texel: vec2i,
    confidence: f32,
    current: vec4f,
}
fn luminance(c: vec3f) -> f32 {
    return dot(c, vec3f(0.2126, 0.7152, 0.0722));
}
fn reconstruct(pixel_d: vec2f) -> Resolve {
    let stable = display_uv(pixel_d);
    let r = params.render;
    let uv = region_uv_from_display_uv(r, stable, params.jitter.xy);
    let current = cubic(hdr, r, uv);
    let pixel = vec2i(floor(uv * vec2f(r.allocation.xy)));
    var closest = region_clamp_texel(r, pixel);
    var z = textureLoad(depth, closest, 0);
    if !finite_scalar(z) { z = -1.0; }
    var mean = vec3f(0.0);
    var squares = vec3f(0.0);
    var low = vec3f(POST_HALF_FLOAT_MAX);
    var high = vec3f(-POST_HALF_FLOAT_MAX);
    var reactive = 0.0;
    var alpha_bounds = vec2f(current.a);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let tap = region_clamp_texel(r, pixel + vec2i(x,y));
            let tap_z = textureLoad(depth, tap, 0);
            if finite_scalar(tap_z) && tap_z > z {
                closest = tap;
                z = tap_z;
            }
            let sample = premultiplied(textureLoad(hdr, tap, 0));
            let value = to_ycocg(sample.rgb);
            mean += value;
            squares += value * value;
            low = min(low, value);
            high = max(high, value);
            alpha_bounds = vec2f(min(alpha_bounds.x, sample.a), max(alpha_bounds.y, sample.a));
            reactive = max(reactive, textureLoad(mask, tap, 0).r);
        }
    }
    let reject = Resolve(current, max(z, 0.0), vec2i(0), 0.0, current);
    let m = textureLoad(motion, closest, 0);
    if params.exposure.w == 0.0 || reactive >= 1.0 || !finite_vector(m) || z < 0.0 ||
       m.w != select(1.0, 2.0, z == 0.0) { return reject; }
    // D history is stable. Previous R jitter must not be applied a second time.
    let prev = params.previous;
    let history_uv = region_uv_from_display_uv(prev, stable - m.xy, vec2f(0.0));
    if !region_is_in_bounds(prev, history_uv) { return reject; }
    let coord = region_clamp_texel(prev, vec2i(history_uv * vec2f(prev.allocation.xy)));
    let old_z = textureLoad(previous_depth, coord, 0).x;
    if !finite_scalar(old_z) || old_z < 0.0 || old_z > 1.0 || (old_z == 0.0) != (z == 0.0) { return reject; }
    var geometric = 1.0;
    if z > 0.0 {
        let p = params.projection;
        let distance = (p.z - old_z * p.w) / max(p.x - old_z * p.y, 1e-12);
        if !finite_scalar(distance) || distance <= 0.0 { return reject; }
        let error = abs(log2(distance) - m.z);
        geometric = 1.0 - smoothstep(0.01, params.parameters.z, error);
        if geometric <= 0.0 { return reject; }
    }
    let ratio = params.exposure.x / params.exposure.y;
    if !finite_scalar(ratio) || ratio <= 0.0 { return reject; }
    let old = cubic(previous_color, prev, history_uv);
    let past = premultiplied(vec4f(old.rgb * ratio, old.a));
    mean /= 9.0;
    let radius = params.parameters.y * sqrt(max(squares / 9.0 - mean * mean, vec3f(0.0)));
    let box_min = max(low, mean - radius);
    let box_max = min(high, mean + radius);
    let center = 0.5 * (box_min + box_max);
    let delta = to_ycocg(past.rgb) - center;
    let deviation = abs(delta) / max(box_max - center, vec3f(1e-5));
    let scale = max(1.0, max(deviation.x, max(deviation.y, deviation.z)));
    let history = from_ycocg(clamp(center + delta / scale, box_min, box_max));

    // Adaptation informs confidence only. Tone mapping applies it downstream.
    var exposure = 1.0;
    if params.exposure.z != 0.0 {
        let e = textureLoad(adaptation, vec2i(0), 0).r;
        if !finite_scalar(e) || e <= 0.0 { return reject; }
        exposure = clamp(e, 1e-6, 1e6);
    }
    let speed = m.xy * vec2f(params.display.active_rect.zw);
    let movement = 1.0 / (1.0 + params.parameters.w * dot(speed, speed));
    let yc = luminance(current.rgb) * exposure;
    let yh = luminance(history) * exposure;
    let luma_conf = 1.0 - abs(yc - yh) / (1.0 + yc + yh);
    let confidence = geometric * movement * (1.0 - reactive) * luma_conf;
    let weight = params.parameters.x * confidence;
    let wc = (1.0 - weight) / (1.0 + yc);
    let wh = weight / (1.0 + yh);
    let karis = min(weight, wh / (wc + wh));
    let resolved = mix(current, vec4f(history, clamp(past.a, alpha_bounds.x, alpha_bounds.y)), karis);
    return Resolve(premultiplied(resolved), z, coord, confidence, current);
}
@fragment
fn fs_tier0(@builtin(position) pos: vec4f) -> History {
    let result = reconstruct(pos.xy);
    return History(result.color, result.z);
}
@fragment
fn fs_tier1(@builtin(position) pos: vec4f) -> ExtendedHistory {
    let result = reconstruct(pos.xy);
    let y = log2(1.0 + luminance(result.current.rgb));
    // Store mean and standard deviation directly. Quantizing E[Y²] separately
    // would amplify cancellation on bright, low-variance surfaces.
    var mean = y;
    var deviation = 0.0;
    var trust = 1.0;
    var lock = 0.0;
    if result.confidence > 0.0 {
        let prior = textureLoad(statistics, result.previous_texel, 0);
        if finite_vector(prior) {
            let old_mean = prior.x * 16.0;
            let sigma = prior.y * 8.0;
            let delta = old_mean - y;
            let stable = 1.0 - smoothstep(0.05, 0.5 + sigma, abs(delta));
            lock = min(1.0, saturate(prior.w) + 0.125) * stable * result.confidence;
            trust = mix(0.5, 1.0, max(lock, stable * saturate(prior.z)));
            let weight = 0.8 * lock;
            mean += weight * delta;
            deviation = sqrt(weight * (sigma * sigma + (1.0 - weight) * delta * delta));
        }
    }
    return ExtendedHistory(premultiplied(mix(result.current, result.color, trust)), result.z, vec4f(mean / 16.0, deviation / 8.0, result.confidence, lock));
}

fn to_ycocg(rgb: vec3f) -> vec3f {
    return vec3f(dot(rgb, vec3f(0.25, 0.5, 0.25)), 0.5 * (rgb.r - rgb.b),
        dot(rgb, vec3f(-0.25, 0.5, -0.25)));
}

fn from_ycocg(color: vec3f) -> vec3f {
    let rgb = vec3f(color.x + color.y - color.z, color.x + color.z, color.x - color.y - color.z);
    // The axis-aligned YCoCg clipping box can contain colors outside the RGB range.
    return sanitize_post_color(vec4f(rgb, 1.0), 0.0).rgb;
}
