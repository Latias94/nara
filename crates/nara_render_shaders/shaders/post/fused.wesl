import package::core::color::linear_to_srgb;
import package::core::region::{ImageRegionUniform, region_clamp_uv};
import package::post::color_ops::{tone_map, raster_precision, quantize};
import package::post::grading::grade;
import package::post::vignette::vignette_multiplier;
import package::post::fullscreen::fullscreen_position;
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};

struct Run {
    view: vec4u,
    glow: ImageRegionUniform,
    stages: vec4u, // flags, mapping, bloom mode, terminal bits
    light: vec4f, // bloom intensity and output limit
    primary: vec4f,
    secondary: vec4f,
    vignette: vec4f,
    fade: vec4f,
}
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_filter: sampler;
@group(0) @binding(2) var<uniform> run: Run;
@group(0) @binding(3) var primary_lut: texture_3d<f32>;
@group(0) @binding(4) var secondary_lut: texture_3d<f32>;
@group(0) @binding(5) var bloom: texture_2d<f32>;
@group(0) @binding(6) var exposure: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(i), 0.0, 1.0);
}
fn enabled(bit: u32) -> bool { return (run.stages.x & bit) != 0u; }

// Classic provides the vertical blur. MipChain provides the accumulated mip zero.
// Both represent two source pixels per texel, including the odd trailing column.
fn bloom_at(local: vec2f) -> vec3f {
    let r = run.glow;
    let uv = (vec2f(r.active_rect.xy) + 0.5 * local) / vec2f(r.allocation.xy);
    let sample = textureSampleLevel(bloom, linear_filter, region_clamp_uv(r, uv), 0.0);
    return sanitize_post_color(sample, 0.0).rgb;
}
@fragment
fn fs_fused(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(pos.xy);
    let local = pos.xy - vec2f(run.view.xy);
    var c = sanitize_post_color(textureLoad(scene, pixel, 0), -POST_HALF_FLOAT_MAX);
    if run.stages.z != 0u {
        c = vec4f(c.rgb + bloom_at(local) * (run.light.x * c.a), c.a);
        if !enabled(1u) { return raster_precision(c); }
    }
    if enabled(1u) {
        var multiplier = 1.0;
        if enabled(2u) {
            let value = textureLoad(exposure, vec2i(0), 0).r;
            if (bitcast<u32>(value) & 0x7f800000u) != 0x7f800000u { multiplier = max(0.0, value); }
        }
        let rgb = tone_map(c.rgb * multiplier, c.a, run.stages.y);
        c = raster_precision(vec4f(max(rgb, vec3f(0.0)), c.a));
    }
    if enabled(4u) {
        c = raster_precision(grade(sanitize_post_color(c, 0.0), run.primary, run.secondary,
            primary_lut, secondary_lut, linear_filter));
    }
    if enabled(8u) {
        let size = vec2f(run.view.zw);
        let scale = mix(vec2f(1.0), size / min(size.x, size.y), run.vignette.z);
        c = vec4f(c.rgb * vignette_multiplier(local / size, scale, run.vignette.x, run.vignette.y), c.a);
    }
    if enabled(16u) { c = run.fade + c * (1.0 - run.fade.a); }
    if enabled(8u | 16u) { c = raster_precision(c); }
    if enabled(32u) {
        c = quantize(c, pixel, run.light.y, run.stages.w);
        if enabled(64u) { c = vec4f(linear_to_srgb(c.rgb), c.a); }
    }
    return c;
}
