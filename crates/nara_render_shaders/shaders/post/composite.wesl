import package::core::region::{ImageRegionUniform, region_clamp_texel};
import package::post::color_ops::{
    apply_film_grain, clamped_view_uv, distort_uv, quantize, raster_precision, tone_map,
};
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
    motion_region: ImageRegionUniform,
    // (intensity, center.x, center.y, scale)
    lens_params: vec4f,
    // (ca_intensity, ca_start_offset, grain_intensity, grain_response)
    ca_grain_params: vec4f,
    grain_size: f32,
    grain_seed: u32,
    has_bloom_mask: u32,
    _pad1: u32,
};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(1) @binding(0) var<uniform> settings: Settings;
@group(2) @binding(0) var bloom: texture_2d<f32>;
@group(3) @binding(0) var exposure_or_velocity: texture_2d<f32>;
@group(3) @binding(1) var bloom_mask: texture_2d<f32>;


@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn view_pixel(pixel: vec2i) -> vec2i {
    let origin = vec2i(settings.view_rect.xy);
    return clamp(pixel, origin, origin + vec2i(settings.view_rect.zw) - 1);
}

fn highlight_unmasked(pixel: vec2i) -> vec3f {
    let raster = pixel + vec2i(settings.view_rect.xy);
    let rgb = sanitize_post_color(textureLoad(source, view_pixel(raster), 0), 0.0).rgb;
    let peak = max(rgb.r, max(rgb.g, rgb.b));
    let excess = peak - settings.bloom_threshold;
    let knee = settings.bloom_soft_knee;
    let transition = clamp(excess + knee, 0.0, 2.0 * knee);
    let soft = transition * transition / max(4.0 * knee, 0.00001);
    return rgb * (max(excess, soft) / max(peak, 0.00001));
}

fn bloom_mask_weight(pixel: vec2i) -> f32 {
    if settings.has_bloom_mask == 0u {
        return 1.0;
    }
    let r = settings.motion_region;
    let size = max(settings.view_rect.zw, vec2f(1.0));
    let local = clamp(vec2f(pixel) + vec2f(0.5), vec2f(0.0), size);
    let mask_raster = vec2f(r.active_rect.xy) + (local / size) * vec2f(r.active_rect.zw) + settings.velocity_offset;
    let raw = textureLoad(bloom_mask, region_clamp_texel(r, vec2i(floor(mask_raster))), 0).r;
    return clamp(sanitize_post_color(vec4f(raw, 0.0, 0.0, 0.0), 0.0).r, 0.0, 1.0);
}

fn highlight_masked(pixel: vec2i) -> vec3f {
    return highlight_unmasked(pixel) * bloom_mask_weight(pixel);
}

@fragment
fn fs_extract(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy) * 2;
    // Threshold each source pixel before averaging so single-pixel highlights contribute.
    let rgb = (highlight_unmasked(pixel)
        + highlight_unmasked(pixel + vec2i(1, 0))
        + highlight_unmasked(pixel + vec2i(0, 1))
        + highlight_unmasked(pixel + vec2i(1, 1))) * 0.25;
    return vec4f(rgb, 0.0);
}

@fragment
fn fs_extract_masked(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy) * 2;
    let rgb = (highlight_masked(pixel)
        + highlight_masked(pixel + vec2i(1, 0))
        + highlight_masked(pixel + vec2i(0, 1))
        + highlight_masked(pixel + vec2i(1, 1))) * 0.25;
    return vec4f(rgb, 0.0);
}

fn highlight_quad_unmasked(pixel: vec2i) -> array<vec3f, 4> {
    return array(
        highlight_unmasked(pixel),
        highlight_unmasked(pixel + vec2i(1, 0)),
        highlight_unmasked(pixel + vec2i(0, 1)),
        highlight_unmasked(pixel + vec2i(1, 1)),
    );
}

fn highlight_quad_masked(pixel: vec2i) -> array<vec3f, 4> {
    return array(
        highlight_masked(pixel),
        highlight_masked(pixel + vec2i(1, 0)),
        highlight_masked(pixel + vec2i(0, 1)),
        highlight_masked(pixel + vec2i(1, 1)),
    );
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
    return vec4f(karis_average(highlight_quad_unmasked(vec2i(position.xy) * 2)), 0.0);
}

@fragment
fn fs_extract_karis_masked(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return vec4f(karis_average(highlight_quad_masked(vec2i(position.xy) * 2)), 0.0);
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
    let local = min(position.xy * 2.0, settings.view_rect.zw - 0.5);
    let samples = highlight_quad_masked(vec2i(position.xy) * 2);
    var color = karis_average(samples);
    if settings.bloom_history != 0u {
        let size = settings.view_rect.zw;
        var valid = true;
        var previous = local + settings.jitter_delta;
        if settings.bloom_velocity != 0u {
            let r = settings.motion_region;
            let raster = vec2f(r.active_rect.xy) + (local / size) * vec2f(r.active_rect.zw) + settings.velocity_offset;
            let motion = textureLoad(exposure_or_velocity, region_clamp_texel(r, vec2i(floor(raster))), 0);
            valid = motion.w != 0.0;
            previous -= motion.xy * size;
        }
        if valid && all(previous >= vec2f(0.0)) && all(previous < size) {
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

fn world_pixel(position: vec2f) -> vec2i {
    return canvas_pixel(position, settings.physical_rect, textureDimensions(source));
}

fn scene_color(pixel: vec2i) -> vec4f {
    return sanitize_post_color(textureLoad(source, pixel, 0), -POST_HALF_FLOAT_MAX);
}

fn finish_camera(pixel: vec2i, color: vec4f) -> vec4f {
    var c = color;
    if settings.vignette_intensity > 0.0 {
        let size = settings.view_rect.zw;
        let uv = (vec2f(pixel) + vec2f(0.5) - settings.view_rect.xy) / size;
        let scale = mix(vec2f(1.0), size / min(size.x, size.y), settings.vignette_roundness);
        c = raster_precision(vec4f(c.rgb * vignette_multiplier(uv, scale, settings.vignette_intensity, settings.vignette_smoothness), c.a));
    }
    if settings.ca_grain_params.z > 0.0 {
        let pixel_local = vec2f(pixel) - settings.view_rect.xy;
        c = raster_precision(apply_film_grain(
            c,
            pixel_local,
            settings.ca_grain_params.z,
            settings.ca_grain_params.w,
            settings.grain_size,
            settings.grain_seed,
        ));
    }
    if settings.fade.a > 0.0 {
        c = raster_precision(settings.fade + c * (1.0 - settings.fade.a));
    }
    return c;
}

fn composite(pixel: vec2i, scene: vec4f, multiplier: f32) -> vec4f {
    let rgb = max(tone_map(scene.rgb * multiplier, scene.a, settings.tone_mapping), vec3f(0.0));
    var color = raster_precision(vec4f(rgb, scene.a));
    if settings.finish_camera != 0u {
        color = finish_camera(pixel, color);
    }
    if settings.final_output != 0u {
        return output_color(color, pixel);
    }
    return color;
}

fn output_color(color: vec4f, pixel: vec2i) -> vec4f {
    return quantize(color, pixel, settings.rgb_limit, select(0u, 8u, settings.dither != 0u));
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

struct OpticsSample {
    color: vec4f,
    warped_uv: vec2f,
    in_bounds: bool,
};

fn is_lens_active() -> bool {
    return (settings.lens_params.x != 0.0)
        || (settings.lens_params.w != 0.0 && settings.lens_params.w != 1.0);
}

fn view_uv_of(pixel: vec2i) -> vec2f {
    return (vec2f(pixel) + vec2f(0.5) - settings.view_rect.xy) / settings.view_rect.zw;
}

fn sample_source_linear(view_uv: vec2f) -> vec4f {
    let uv = clamped_view_uv(view_uv, settings.view_rect, vec2f(textureDimensions(source)));
    return sanitize_post_color(
        textureSampleLevel(source, linear_sampler, uv, 0.0),
        -POST_HALF_FLOAT_MAX,
    );
}

fn sample_scene_optics(pixel: vec2i) -> OpticsSample {
    let lens_active = is_lens_active();
    let ca_intensity = settings.ca_grain_params.x;
    let ca_active = ca_intensity > 0.0;
    let uv = view_uv_of(pixel);
    if !lens_active && !ca_active {
        return OpticsSample(sharpen_scene(pixel), uv, true);
    }
    var warped_uv = uv;
    if lens_active {
        warped_uv = distort_uv(uv, settings.view_rect.zw, settings.lens_params);
        if any(warped_uv < vec2f(0.0)) || any(warped_uv > vec2f(1.0)) {
            return OpticsSample(vec4f(0.0), warped_uv, false);
        }
    }
    var center: vec4f;
    if lens_active {
        center = sample_source_linear(warped_uv);
    } else {
        center = sharpen_scene(pixel);
    }
    if !ca_active || center.a <= 0.0 {
        return OpticsSample(center, warped_uv, true);
    }
    let delta = warped_uv - settings.lens_params.yz;
    let radius = length(delta * 2.0);
    let radial = max(radius - settings.ca_grain_params.y, 0.0);
    if radial <= 0.0 {
        return OpticsSample(center, warped_uv, true);
    }
    let unit_dir = (delta * 2.0) / max(radius, 1e-5);
    let shift = unit_dir * (radial * ca_intensity * 0.04);
    let tap_r = sample_source_linear(warped_uv + shift);
    let tap_b = sample_source_linear(warped_uv - shift);
    let red = select(
        center.r,
        clamp(tap_r.r / max(tap_r.a, 1e-5), -POST_HALF_FLOAT_MAX, POST_HALF_FLOAT_MAX) * center.a,
        tap_r.a > 0.0,
    );
    let blue = select(
        center.b,
        clamp(tap_b.b / max(tap_b.a, 1e-5), -POST_HALF_FLOAT_MAX, POST_HALF_FLOAT_MAX) * center.a,
        tap_b.a > 0.0,
    );
    return OpticsSample(vec4f(red, center.g, blue, center.a), warped_uv, true);
}

@fragment
fn fs_composite_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    return composite(pixel, sample_scene_optics(pixel).color, 1.0);
}

fn bloom_at(pixel: vec2i) -> vec3f {
    // Each bloom texel covers two world pixels, including the clamped edge at odd extents.
    let local = vec2f(pixel) - settings.view_rect.xy + 0.5;
    let uv = local / (2.0 * vec2f(textureDimensions(bloom)));
    return textureSampleLevel(bloom, linear_sampler, uv, 0.0).rgb;
}

fn bloom_at_uv(warped_uv: vec2f) -> vec3f {
    let size = settings.view_rect.zw;
    let local = clamp(warped_uv * size, vec2f(0.5), max(size - vec2f(0.5), vec2f(0.5)));
    let uv = local / (2.0 * vec2f(textureDimensions(bloom)));
    return textureSampleLevel(bloom, linear_sampler, uv, 0.0).rgb;
}

fn bloom_scene(pixel: vec2i, scene: vec4f) -> vec4f {
    let glow = sanitize_post_color(vec4f(bloom_at(pixel), 0.0), 0.0).rgb;
    // Glow adds light to covered pixels. Retain scene coverage for downstream composition.
    let rgb = scene.rgb + glow * (settings.bloom_intensity * scene.a);
    return vec4f(rgb, scene.a);
}

fn bloom_scene_optics(pixel: vec2i, sample: OpticsSample) -> vec4f {
    if !sample.in_bounds || sample.color.a <= 0.0 {
        return sample.color;
    }
    var sampled_bloom: vec3f;
    if is_lens_active() {
        sampled_bloom = bloom_at_uv(sample.warped_uv);
    } else {
        sampled_bloom = bloom_at(pixel);
    }
    let glow = sanitize_post_color(vec4f(sampled_bloom, 0.0), 0.0).rgb;
    let rgb = sample.color.rgb + glow * (settings.bloom_intensity * sample.color.a);
    return vec4f(rgb, sample.color.a);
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
    return composite(pixel, bloom_scene_optics(pixel, sample_scene_optics(pixel)), 1.0);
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
    return composite(pixel, sample_scene_optics(pixel).color, exposure_multiplier());
}


@fragment
fn fs_exposure_bloom_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    return composite(pixel, bloom_scene_optics(pixel, sample_scene_optics(pixel)), exposure_multiplier());
}

@fragment
fn fs_finish_camera(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    let color = finish_camera(pixel, scene_color(pixel));
    return select(color, output_color(color, pixel), settings.final_output != 0u);
}
