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
};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(1) @binding(0) var<uniform> settings: Settings;
@group(2) @binding(0) var bloom: texture_2d<f32>;

const HALF_FLOAT_MAX = 65504.0;

fn fullscreen_position(index: u32) -> vec2f {
    let positions = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
    return positions[index];
}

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

// Stephen Hill's ACES RRT and ODT fit for linear sRGB primaries.
// https://github.com/TheRealMJP/BakingLab/blob/master/BakingLab/ACES.hlsl
fn aces_fitted(rgb: vec3f) -> vec3f {
    let input_matrix = mat3x3f(
        vec3f(0.59719, 0.07600, 0.02840),
        vec3f(0.35458, 0.90834, 0.13383),
        vec3f(0.04823, 0.01566, 0.83777),
    );
    let output_matrix = mat3x3f(
        vec3f(1.60475, -0.10208, -0.00327),
        vec3f(-0.53108, 1.10813, -0.07276),
        vec3f(-0.07367, -0.00605, 1.07602),
    );
    let v = input_matrix * rgb;
    let fitted = (v * (v + 0.0245786) - 0.000090537)
        / (v * (v * 0.983729 + 0.4329510) + 0.238081);
    return saturate(output_matrix * fitted);
}

// Troy Sobotka's AgX with the base contrast fit from Benjamin Wrensch's minimal implementation.
// https://iolite-engine.com/blog_posts/minimal_agx_implementation
fn agx(rgb: vec3f) -> vec3f {
    let inset = mat3x3f(
        vec3f(0.84247906, 0.04232824, 0.04237565),
        vec3f(0.07843360, 0.87846864, 0.07843360),
        vec3f(0.07922375, 0.07916613, 0.87914297),
    );
    let outset = mat3x3f(
        vec3f(1.19687901, -0.05289685, -0.05297164),
        vec3f(-0.09802088, 1.15190313, -0.09804345),
        vec3f(-0.09902974, -0.09896118, 1.15107367),
    );
    let min_ev = -12.47393;
    let max_ev = 4.026069;
    let log_rgb = log2(max(inset * rgb, vec3f(0.0001)));
    let x = saturate((log_rgb - min_ev) / (max_ev - min_ev));
    let contrast = (((((15.5 * x - 40.14) * x + 31.96) * x - 6.868) * x + 0.4298) * x + 0.1191) * x - 0.00232;
    // Decode the base look to display-linear light. An sRGB attachment encodes it on store.
    return pow(saturate(outset * contrast), vec3f(2.2));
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

fn composite(pixel: vec2i, glow: vec3f) -> vec4f {
    let scene = textureLoad(source, pixel, 0);
    let alpha = clamp(scene.a, 0.0, 1.0);
    let scene_rgb = clamp(scene.rgb, vec3f(-HALF_FLOAT_MAX), vec3f(HALF_FLOAT_MAX));
    let glow_rgb = clamp(glow, vec3f(0.0), vec3f(HALF_FLOAT_MAX));
    // Glow adds light to covered pixels. Retain scene coverage for downstream composition.
    var rgb = scene_rgb + glow_rgb * (settings.bloom_intensity * alpha);
    if settings.vignette_intensity > 0.0 {
        let uv = (vec2f(pixel) + vec2f(0.5)) / vec2f(textureDimensions(source));
        let distance = length(uv * 2.0 - vec2f(1.0)) * 0.70710678;
        let width = max(settings.vignette_smoothness, 0.0001);
        rgb *= 1.0 - smoothstep(1.0 - width, 1.0, distance) * settings.vignette_intensity;
    }
    rgb = tone_map(rgb, alpha);
    let world = vec4f(clamp(rgb, vec3f(0.0), vec3f(settings.rgb_limit * alpha)), alpha);
    // Both operands are linear and premultiplied. An sRGB target encodes the result on store.
    return settings.fade + world * (1.0 - settings.fade.a);
}

@fragment
fn fs_composite(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return composite(world_pixel(position.xy), vec3f(0.0));
}

@fragment
fn fs_composite_bloom(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = world_pixel(position.xy);
    // Each bloom texel covers two world pixels, including the clamped edge at odd extents.
    let uv = (vec2f(pixel) + vec2f(0.5)) / (2.0 * vec2f(textureDimensions(bloom)));
    let glow = textureSampleLevel(bloom, linear_sampler, uv, 0.0).rgb;
    return composite(pixel, glow);
}
