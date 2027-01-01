import package::core::color::{aces_fitted, agx, linear_to_srgb, srgb_to_linear};
import package::post::fullscreen::{fullscreen_position, canvas_pixel, canvas_linear};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};
import package::post::vignette::vignette_multiplier;

struct Settings {
    physical_rect: vec4f,
    view_rect: vec4f,
    fade: vec4f,
    bloom_threshold: f32,
    bloom_intensity: f32,
    bloom_radius: f32,
    vignette_intensity: f32,
    vignette_smoothness: f32,
    rgb_limit: f32,
    tone_mapping: u32,
    vignette_roundness: f32,
    sharpen_strength: f32,
    dither: u32,
    bloom_history: u32,
    bloom_velocity: u32,
    jitter_delta: vec2f,
    velocity_offset: vec2f,
    final_output: u32,
    finish_camera: u32,
    bloom_soft_knee: f32,
    linear_canvas: u32,
};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(1) @binding(0) var<uniform> settings: Settings;
@group(2) @binding(0) var bloom: texture_2d<f32>;
@group(3) @binding(0) var exposure_or_velocity: texture_2d<f32>;


@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn view_pixel(pixel: vec2i) -> vec2i {
    let origin = vec2i(settings.view_rect.xy);
    return clamp(pixel, origin, origin + vec2i(settings.view_rect.zw) - 1);
}

fn highlight(pixel: vec2i) -> vec3f {
    let raster = pixel + vec2i(settings.view_rect.xy);
    let rgb = sanitize_post_color(textureLoad(source, view_pixel(raster), 0), 0.0).rgb;
    let peak = max(rgb.r, max(rgb.g, rgb.b));
    let excess = peak - settings.bloom_threshold;
    let knee = settings.bloom_soft_knee;
    let transition = clamp(excess + knee, 0.0, 2.0 * knee);
    let soft = transition * transition / max(4.0 * knee, 0.00001);
    return rgb * (max(excess, soft) / max(peak, 0.00001));
}

@fragment
fn fs_extract(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy) * 2;
    // Threshold each source pixel before averaging so single-pixel highlights contribute.
    let rgb = (highlight(pixel)
        + highlight(pixel + vec2i(1, 0))
        + highlight(pixel + vec2i(0, 1))
        + highlight(pixel + vec2i(1, 1))) * 0.25;
    return vec4f(rgb, 0.0);
}

fn highlight_quad(pixel: vec2i) -> array<vec3f, 4> {
    return array(highlight(pixel), highlight(pixel + vec2i(1, 0)), highlight(pixel + vec2i(0, 1)), highlight(pixel + vec2i(1, 1)));
}

fn karis_weight(color: vec3f) -> f32 {
    return 1.0 / (1.0 + dot(color, vec3f(0.2126, 0.7152, 0.0722)));
}

fn karis_average(samples: array<vec3f, 4>) -> vec3f {
    var color = vec3f(0.0);
    var weights = 0.0;
    for (var i = 0u; i < 4u; i++) {
        let w = karis_weight(samples[i]);
        weights += w;
        color += samples[i] * w;
    }
    return color / weights;
}

@fragment
fn fs_extract_karis(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return vec4f(karis_average(highlight_quad(vec2i(position.xy) * 2)), 0.0);
}

struct BloomHistory {
    @location(0) extracted: vec4f,
    @location(1) history: vec4f,
};

fn history_texel(pixel: vec2i, high: vec2i) -> vec3f {
    return sanitize_post_color(textureLoad(bloom, clamp(pixel, vec2i(0), high), 0), 0.0).rgb;
}

fn history_at(local: vec2f) -> vec3f {
    let texel = local * 0.5 - 0.5;
    let low = vec2i(floor(texel));
    let weight = fract(texel);
    let high = vec2i(textureDimensions(bloom)) - 1;
    let a = mix(history_texel(low, high), history_texel(low + vec2i(1, 0), high), weight.x);
    let b = mix(history_texel(low + vec2i(0, 1), high), history_texel(low + vec2i(1, 1), high), weight.x);
    return mix(a, b, weight.y);
}

@fragment
fn fs_extract_temporal(@builtin(position) position: vec4f) -> BloomHistory {
    let local = position.xy * 2.0;
    let samples = highlight_quad(vec2i(position.xy) * 2);
    var color = karis_average(samples);
    if settings.bloom_history != 0u {
        let origin = settings.view_rect.xy;
        let size = settings.view_rect.zw;
        var previous = local + settings.jitter_delta;
        if settings.bloom_velocity != 0u {
            let raster = origin + local + settings.velocity_offset;
            let motion = textureLoad(exposure_or_velocity, view_pixel(vec2i(raster)), 0).xy;
            previous -= motion * size;
        }
        if all(previous >= vec2f(0.0)) && all(previous <= size) {
            let history = history_at(previous);
            let low = min(min(samples[0], samples[1]), min(samples[2], samples[3]));
            let high = max(max(samples[0], samples[1]), max(samples[2], samples[3]));
            let bounded = clamp(history, low, high);
            let history_weight = karis_weight(bounded) / (karis_weight(bounded) + karis_weight(color));
            color = mix(color, bounded, min(history_weight, 0.75));
        }
    }
    let filtered = vec4f(color, 0.0);
    return BloomHistory(filtered, filtered);
}

fn gaussian(position: vec2f, axis: vec2f) -> vec4f {
    let size = vec2f(textureDimensions(source));
    let uv = position / size;
    // The outer taps sit one radius away in full-resolution world raster pixels.
    let step = axis * (settings.bloom_radius * 0.25) / size;
    let center = textureSampleLevel(source, linear_sampler, uv, 0.0).rgb;
    let inner = textureSampleLevel(source, linear_sampler, uv - step, 0.0).rgb
        + textureSampleLevel(source, linear_sampler, uv + step, 0.0).rgb;
    let outer = textureSampleLevel(source, linear_sampler, uv - 2.0 * step, 0.0).rgb
        + textureSampleLevel(source, linear_sampler, uv + 2.0 * step, 0.0).rgb;
    return vec4f(center * 0.40262 + inner * 0.24420 + outer * 0.05449, 0.0);
}

@fragment
fn fs_horizontal(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return gaussian(position.xy, vec2f(1.0, 0.0));
}

@fragment
fn fs_vertical(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return gaussian(position.xy, vec2f(0.0, 1.0));
}

struct BloomVertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
};

@vertex
fn vs_bloom_mip(@builtin(vertex_index) index: u32) -> BloomVertex {
    let position = fullscreen_position(index);
    return BloomVertex(vec4f(position, 0.0, 1.0), position * vec2f(0.5, -0.5) + vec2f(0.5));
}

fn bloom_box(uv: vec2f, step: vec2f) -> vec3f {
    let diagonal = vec2f(step.x, -step.y);
    let a = textureSampleLevel(source, linear_sampler, uv - step, 0.0).rgb;
    let b = textureSampleLevel(source, linear_sampler, uv + step, 0.0).rgb;
    let c = textureSampleLevel(source, linear_sampler, uv - diagonal, 0.0).rgb;
    let d = textureSampleLevel(source, linear_sampler, uv + diagonal, 0.0).rgb;
    return (a + b + c + d) * 0.25;
}

@fragment
fn fs_bloom_downsample(input: BloomVertex) -> @location(0) vec4f {
    // Filter over the destination footprint, including the edges when a mip has odd dimensions.
    let extent = max(textureDimensions(source) / 2u, vec2u(1));
    return vec4f(bloom_box(input.uv, 0.25 / vec2f(extent)), 0.0);
}

@fragment
fn fs_bloom_upsample(input: BloomVertex) -> @location(0) vec4f {
    // Four bilinear taps at half-texel offsets form a tent around each source texel center.
    let step = 0.5 / vec2f(textureDimensions(source));
    return vec4f(bloom_box(input.uv, step), 0.0);
}

fn tone_map(rgb: vec3f, alpha: f32) -> vec3f {
    if settings.tone_mapping == 0u {
        return rgb;
    }
    if alpha <= 0.0 {
        return vec3f(0.0);
    }
    // Tone mapping is nonlinear. Apply it to straight color, then restore scene coverage.
    let straight = clamp(rgb / alpha, vec3f(0.0), vec3f(POST_HALF_FLOAT_MAX));
    if settings.tone_mapping == 1u {
        return aces_fitted(straight) * alpha;
    }
    return agx(straight) * alpha;
}

fn world_pixel(position: vec2f) -> vec2i {
    return canvas_pixel(position, settings.physical_rect, textureDimensions(source));
}

fn raster_precision(color: vec4f) -> vec4f {
    // Match the Rgba16Float store without requiring shader f16 support. Subnormal values
    // use the same step as the smallest normal half float (biased f32 exponent 113).
    let bounded = clamp(color, vec4f(-POST_HALF_FLOAT_MAX), vec4f(POST_HALF_FLOAT_MAX));
    let exponent = bitcast<vec4u>(abs(bounded)) & vec4u(0x7f800000u);
    let step = bitcast<vec4f>(max(exponent, vec4u(113u << 23u)) - vec4u(10u << 23u));
    return round(bounded / step) * step;
}

fn scene_color(pixel: vec2i) -> vec4f {
    return sanitize_post_color(textureLoad(source, pixel, 0), -POST_HALF_FLOAT_MAX);
}

fn finish_camera(pixel: vec2i, color: vec4f) -> vec4f {
    var rgb = color.rgb;
    if settings.vignette_intensity > 0.0 {
        let size = settings.view_rect.zw;
        let uv = (vec2f(pixel) + vec2f(0.5) - settings.view_rect.xy) / size;
        let scale = mix(vec2f(1.0), size / min(size.x, size.y), settings.vignette_roundness);
        rgb *= vignette_multiplier(uv, scale, settings.vignette_intensity, settings.vignette_smoothness);
    }
    let faded = settings.fade + vec4f(rgb, color.a) * (1.0 - settings.fade.a);
    return raster_precision(faded);
}

fn composite(pixel: vec2i, scene: vec4f, multiplier: f32) -> vec4f {
    let rgb = max(tone_map(scene.rgb * multiplier, scene.a), vec3f(0.0));
    var color = raster_precision(vec4f(rgb, scene.a));
    if settings.finish_camera != 0u {
        color = finish_camera(pixel, color);
    }
    if settings.final_output != 0u {
        return output_color(color, pixel);
    }
    return color;
}

fn hash_pixel(pixel: vec2u, salt: u32) -> f32 {
    var bits = (pixel.x * 0x9e3779b9u) ^ (pixel.y * 0x85ebca6bu) ^ salt;
    bits = (bits ^ (bits >> 16u)) * 0x7feb352du;
    bits = (bits ^ (bits >> 15u)) * 0x846ca68bu;
    return f32((bits ^ (bits >> 16u)) & 0x00ffffffu) / 16777216.0;
}

fn output_color(color: vec4f, pixel: vec2i) -> vec4f {
    let alpha = clamp(color.a, 0.0, 1.0);
    let rgb = clamp(color.rgb, vec3f(0.0), vec3f(settings.rgb_limit * alpha));
    if settings.dither != 0u {
        let encoded = linear_to_srgb(rgb);
        let noise = (hash_pixel(vec2u(pixel), 0x243f6a88u) + hash_pixel(vec2u(pixel), 0x85a308d3u) - 1.0) / 255.0;
        let high = linear_to_srgb(vec3f(alpha));
        let dithered = srgb_to_linear(clamp(encoded + noise, vec3f(0.0), high));
        return vec4f(select(rgb, dithered, (rgb > vec3f(0.0)) & (rgb < vec3f(alpha))), alpha);
    }
    return vec4f(rgb, alpha);
}

fn cas_tap(pixel: vec2i, center: vec4f) -> vec3f {
    let sample = scene_color(view_pixel(pixel));
    // Keep the camera layer premultiplied and avoid creating fringes along coverage edges.
    return select(center.rgb, sample.rgb, abs(sample.a - center.a) < 0.01);
}

fn sharpen_scene(pixel: vec2i) -> vec4f {
    let center = scene_color(pixel);
    if settings.sharpen_strength == 0.0 || center.a <= 0.0 {
        return center;
    }
    let n = cas_tap(pixel + vec2i(0, -1), center);
    let s = cas_tap(pixel + vec2i(0, 1), center);
    let w = cas_tap(pixel + vec2i(-1, 0), center);
    let e = cas_tap(pixel + vec2i(1, 0), center);
    let nw = cas_tap(pixel + vec2i(-1, -1), center);
    let ne = cas_tap(pixel + vec2i(1, -1), center);
    let sw = cas_tap(pixel + vec2i(-1, 1), center);
    let se = cas_tap(pixel + vec2i(1, 1), center);
    let cross_min = min(center.rgb, min(min(n, s), min(w, e)));
    let cross_max = max(center.rgb, max(max(n, s), max(w, e)));
    let soft_min = cross_min + min(cross_min, min(min(nw, ne), min(sw, se)));
    let soft_max = cross_max + max(cross_max, max(max(nw, ne), max(sw, se)));
    // Normalize the contrast estimate by the neighborhood peak to retain HDR headroom.
    let limit = max(soft_max, vec3f(2.0 * center.a));
    let adaptation = sqrt(clamp(min(soft_min, limit - soft_max) / max(soft_max, vec3f(1e-5)), vec3f(0.0), vec3f(1.0)));
    let weight = -settings.sharpen_strength * 0.2 * adaptation;
    let rgb = (center.rgb + (n + s + w + e) * weight) / (1.0 + 4.0 * weight);
    return vec4f(clamp(rgb, vec3f(0.0), vec3f(POST_HALF_FLOAT_MAX * center.a)), center.a);
}

fn composite_pixel(position: vec2f) -> vec2i {
    if settings.final_output != 0u {
        return world_pixel(position);
    }
    return vec2i(position);
}

@fragment
fn fs_composite_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    return composite(pixel, sharpen_scene(pixel), 1.0);
}

fn bloom_at(pixel: vec2i) -> vec3f {
    // Each bloom texel covers two world pixels, including the clamped edge at odd extents.
    let local = vec2f(pixel) - settings.view_rect.xy + 0.5;
    let uv = local / (2.0 * vec2f(textureDimensions(bloom)));
    return textureSampleLevel(bloom, linear_sampler, uv, 0.0).rgb;
}

fn bloom_scene(pixel: vec2i, scene: vec4f) -> vec4f {
    let glow = sanitize_post_color(vec4f(bloom_at(pixel), 0.0), 0.0).rgb;
    // Glow adds light to covered pixels. Retain scene coverage for downstream composition.
    let rgb = scene.rgb + glow * (settings.bloom_intensity * scene.a);
    return vec4f(rgb, scene.a);
}

@fragment
fn fs_bloom_hdr(@builtin(position) position: vec4f) -> @location(0) vec4f {
    // AfterBloom effects sample a materialized half-float raster. Fused composites can
    // keep the sum in f32 through exposure and tone mapping.
    return raster_precision(bloom_scene(vec2i(position.xy), scene_color(vec2i(position.xy))));
}

@fragment
fn fs_passthrough(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureLoad(source, vec2i(position.xy), 0);
}


@fragment
fn fs_composite_bloom_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    return composite(pixel, bloom_scene(pixel, sharpen_scene(pixel)), 1.0);
}

@fragment
fn fs_output(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = world_pixel(position.xy);
    if settings.linear_canvas != 0u {
        let color = canvas_linear(source, position.xy, settings.physical_rect);
        return output_color(sanitize_post_color(color, -POST_HALF_FLOAT_MAX), pixel);
    }
    return output_color(scene_color(pixel), pixel);
}

fn exposure_multiplier() -> f32 {
    let exposure = textureLoad(exposure_or_velocity, vec2i(0), 0).r;
    // Invalid adaptation history must not poison even black pixels (0 * infinity).
    if (bitcast<u32>(exposure) & 0x7f800000u) == 0x7f800000u { return 1.0; }
    return max(exposure, 0.0);
}


@fragment
fn fs_exposure_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    return composite(pixel, sharpen_scene(pixel), exposure_multiplier());
}


@fragment
fn fs_exposure_bloom_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    return composite(pixel, bloom_scene(pixel, sharpen_scene(pixel)), exposure_multiplier());
}

@fragment
fn fs_finish_camera(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    let color = finish_camera(pixel, scene_color(pixel));
    return select(color, output_color(color, pixel), settings.final_output != 0u);
}
