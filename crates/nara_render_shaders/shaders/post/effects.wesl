import package::post::grading::grade;
import package::post::color_ops::raster_precision;
import package::post::fullscreen::fullscreen_position;
import package::post::fxaa::fxaa;
import package::post::outline::{outline_at, sobel_taps};
import package::post::sanitize::sanitize_post_color;

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
struct EffectSettings {
    primary: vec4f,
    secondary: vec4f,
    lift_hue: vec4f,
    gamma: vec4f,
    gain: vec4f,
};
@group(0) @binding(2) var<uniform> parameters: EffectSettings;
@group(0) @binding(3) var color_lut: texture_3d<f32>;
@group(0) @binding(4) var secondary_color_lut: texture_3d<f32>;
@group(0) @binding(7) var selection_mask: texture_2d<f32>;
@group(0) @binding(5) var<storage, read> selection_viewports: array<vec4u>;
// Raster pixel bounds with an inclusive origin and exclusive end.
@group(0) @binding(6) var<uniform> effect_viewport: vec4u;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn inclusive_texel_bounds(viewport: vec4u) -> vec4i {
    return vec4i(vec2i(viewport.xy), vec2i(viewport.zw) - vec2i(1));
}

@fragment
fn fs_fxaa(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return fxaa(source, position.xy, inclusive_texel_bounds(effect_viewport), parameters.primary.xyz);
}

@fragment
fn fs_color_grading(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = sanitize_post_color(textureLoad(source, vec2i(position.xy), 0), 0.0);
    return raster_precision(grade(
        color,
        parameters.primary,
        parameters.secondary,
        parameters.lift_hue,
        parameters.gamma,
        parameters.gain,
        color_lut,
        secondary_color_lut,
        linear_sampler,
    ));
}

@fragment
fn fs_selection_outline(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let color = sanitize_post_color(textureLoad(source, pixel, 0), -POST_HALF_FLOAT_MAX);
    let taps = sobel_taps(pixel, inclusive_texel_bounds(effect_viewport), 1);
    let outline = outline_at(selection_mask, taps, parameters.primary, false);
    return outline + color * (1.0 - outline.a);
}

fn contains_pixel(viewport: vec4u, pixel: vec2u) -> bool {
    return all(pixel >= viewport.xy) && all(pixel < viewport.zw);
}

@fragment
fn fs_selection_outline_views(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2u(position.xy);
    let color = sanitize_post_color(textureLoad(source, vec2i(pixel), 0), -POST_HALF_FLOAT_MAX);
    let viewport_count = arrayLength(&selection_viewports) / 2u;
    for (var count = viewport_count; count > 0u; count -= 1u) {
        let owner = count - 1u;
        let viewport = selection_viewports[owner * 2u];
        if contains_pixel(viewport, pixel) {
            let region = vec4u(
                max(viewport.xy, effect_viewport.xy),
                min(viewport.zw, effect_viewport.zw),
            );
            var taps = sobel_taps(vec2i(pixel), inclusive_texel_bounds(region), i32(round(parameters.secondary.x)));
            for (var k = owner + 1u; k < viewport_count; k += 1u) {
                let front = selection_viewports[k * 2u];
                for (var i = 0u; i < 8u; i += 1u) {
                    if contains_pixel(front, vec2u(taps[i])) {
                        taps[i] = vec2i(pixel);
                    }
                }
            }
            let raster = selection_viewports[owner * 2u + 1u];
            let scale = vec2f(raster.zw - raster.xy) / vec2f(viewport.zw - viewport.xy);
            for (var i = 0u; i < 8u; i += 1u) {
                let local = vec2f(taps[i]) + 0.5 - vec2f(viewport.xy);
                let texel = vec2i(floor(local * scale + parameters.secondary.zw)) + vec2i(raster.xy);
                taps[i] = clamp(texel, vec2i(raster.xy), vec2i(raster.zw) - 1);
            }
            let outline = outline_at(selection_mask, taps, parameters.primary, parameters.secondary.y != 0.0);
            return outline + color * (1.0 - outline.a);
        }
    }
    return color;
}
