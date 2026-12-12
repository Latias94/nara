import package::core::color::{aces_fitted, agx};
import package::post::fullscreen::fullscreen_position;
import package::post::vignette::vignette_multiplier;

struct Settings {
    physical_rect: vec4f,
    fade: vec4f,
    bloom_threshold: f32,
    bloom_intensity: f32,
    bloom_radius: f32,
    vignette_intensity: f32,
    vignette_smoothness: f32,
    rgb_limit: f32,
    tone_mapping: u32,
    vignette_roundness: f32,
};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(1) @binding(0) var<uniform> settings: Settings;
@group(2) @binding(0) var bloom: texture_2d<f32>;
@group(3) @binding(0) var exposure: texture_2d<f32>;

const HALF_FLOAT_MAX = 65504.0;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn highlight(pixel: vec2i, last: vec2i) -> vec3f {
    // A scene attachment can yield infinity when a highlight exceeds the f16 range.
    let rgb = clamp(textureLoad(source, min(pixel, last), 0).rgb, vec3f(0.0), vec3f(HALF_FLOAT_MAX));
    let peak = max(rgb.r, max(rgb.g, rgb.b));
    return rgb * (max(peak - settings.bloom_threshold, 0.0) / max(peak, 0.00001));
}

@fragment
fn fs_extract(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy) * 2;
    let last = vec2i(textureDimensions(source)) - vec2i(1);
    // Threshold each source pixel before averaging so single-pixel highlights contribute.
    let rgb = (highlight(pixel, last)
        + highlight(pixel + vec2i(1, 0), last)
        + highlight(pixel + vec2i(0, 1), last)
        + highlight(pixel + vec2i(1, 1), last)) * 0.25;
    return vec4f(rgb, 0.0);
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
    let straight = clamp(rgb / alpha, vec3f(0.0), vec3f(HALF_FLOAT_MAX));
    if settings.tone_mapping == 1u {
        return aces_fitted(straight) * alpha;
    }
    return agx(straight) * alpha;
}

fn world_pixel(position: vec2f) -> vec2i {
    let size = textureDimensions(source);
    let rect = settings.physical_rect;
    let uv = (position - rect.xy) / (rect.zw - rect.xy);
    return clamp(vec2i(floor(uv * vec2f(size))), vec2i(0), vec2i(size) - vec2i(1));
}

fn raster_precision(color: vec4f) -> vec4f {
    // Match the Rgba16Float store without requiring shader f16 support. Subnormal values
    // use the same step as the smallest normal half float (biased f32 exponent 113).
    let bounded = clamp(color, vec4f(-HALF_FLOAT_MAX), vec4f(HALF_FLOAT_MAX));
    let exponent = bitcast<vec4u>(abs(bounded)) & vec4u(0x7f800000u);
    let step = bitcast<vec4f>(max(exponent, vec4u(113u << 23u)) - vec4u(10u << 23u));
    return round(bounded / step) * step;
}

fn scene_color(pixel: vec2i) -> vec4f {
    let scene = textureLoad(source, pixel, 0);
    return vec4f(
        clamp(scene.rgb, vec3f(-HALF_FLOAT_MAX), vec3f(HALF_FLOAT_MAX)),
        clamp(scene.a, 0.0, 1.0),
    );
}

fn composite(pixel: vec2i, scene: vec4f, multiplier: f32) -> vec4f {
    let alpha = scene.a;
    var rgb = scene.rgb;
    if settings.vignette_intensity > 0.0 {
        let size = vec2f(textureDimensions(source));
        let uv = (vec2f(pixel) + vec2f(0.5)) / size;
        let scale = mix(vec2f(1.0), size / min(size.x, size.y), settings.vignette_roundness);
        rgb *= vignette_multiplier(uv, scale, settings.vignette_intensity, settings.vignette_smoothness);
    }
    rgb = tone_map(rgb * multiplier, alpha);
    return raster_precision(vec4f(clamp(rgb, vec3f(0.0), vec3f(settings.rgb_limit * alpha)), alpha));
}

fn output_color(color: vec4f) -> vec4f {
    let alpha = clamp(color.a, 0.0, 1.0);
    let world = vec4f(clamp(color.rgb, vec3f(0.0), vec3f(settings.rgb_limit * alpha)), alpha);
    // Both operands are linear and premultiplied. An sRGB target encodes the result on store.
    return settings.fade + world * (1.0 - settings.fade.a);
}

@fragment
fn fs_composite(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = world_pixel(position.xy);
    return output_color(composite(pixel, scene_color(pixel), 1.0));
}

@fragment
fn fs_composite_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    return composite(pixel, scene_color(pixel), 1.0);
}

fn bloom_at(pixel: vec2i) -> vec3f {
    // Each bloom texel covers two world pixels, including the clamped edge at odd extents.
    let uv = (vec2f(pixel) + vec2f(0.5)) / (2.0 * vec2f(textureDimensions(bloom)));
    return textureSampleLevel(bloom, linear_sampler, uv, 0.0).rgb;
}

fn bloom_scene(pixel: vec2i) -> vec4f {
    let scene = scene_color(pixel);
    let glow = clamp(bloom_at(pixel), vec3f(0.0), vec3f(HALF_FLOAT_MAX));
    // Glow adds light to covered pixels. Retain scene coverage for downstream composition.
    let rgb = scene.rgb + glow * (settings.bloom_intensity * scene.a);
    return vec4f(rgb, scene.a);
}

@fragment
fn fs_bloom_hdr(@builtin(position) position: vec4f) -> @location(0) vec4f {
    // AfterBloom effects sample a materialized half-float raster. Fused composites can
    // keep the sum in f32 through exposure and tone mapping.
    return raster_precision(bloom_scene(vec2i(position.xy)));
}

@fragment
fn fs_passthrough(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return textureLoad(source, vec2i(position.xy), 0);
}

@fragment
fn fs_composite_bloom(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = world_pixel(position.xy);
    return output_color(composite(pixel, bloom_scene(pixel), 1.0));
}

@fragment
fn fs_composite_bloom_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    return composite(pixel, bloom_scene(pixel), 1.0);
}

@fragment
fn fs_output(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return output_color(textureLoad(source, world_pixel(position.xy), 0));
}

fn exposure_multiplier() -> f32 {
    return textureLoad(exposure, vec2i(0), 0).r;
}

@fragment
fn fs_exposure(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = world_pixel(position.xy);
    return output_color(composite(pixel, scene_color(pixel), exposure_multiplier()));
}

@fragment
fn fs_exposure_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    return composite(pixel, scene_color(pixel), exposure_multiplier());
}

@fragment
fn fs_exposure_bloom(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = world_pixel(position.xy);
    return output_color(composite(pixel, bloom_scene(pixel), exposure_multiplier()));
}

@fragment
fn fs_exposure_bloom_world(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    return composite(pixel, bloom_scene(pixel), exposure_multiplier());
}
