import package::core::color::{linear_to_srgb, srgb_to_linear};
import package::post::fullscreen::fullscreen_position;
import package::post::fxaa::fxaa;
import package::post::outline::{outline_at, sobel_taps};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
struct EffectSettings {
    primary: vec4f,
    secondary: vec4f,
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
    if color.a <= 0.0 {
        return vec4f(0.0);
    }
    var graded = color.rgb / color.a * parameters.primary.x;
    graded = (graded - vec3f(0.18)) * parameters.primary.y + vec3f(0.18);
    let luminance = dot(graded, vec3f(0.2126, 0.7152, 0.0722));
    graded = mix(vec3f(luminance), graded, parameters.primary.z);
    let warmth = parameters.secondary.x * 0.25;
    let tint = parameters.secondary.y * 0.25;
    graded = max(graded * vec3f(1.0 + warmth + tint, 1.0 - tint, 1.0 - warmth + tint), vec3f(0.0));
    let primary_domain = parameters.secondary.z;
    let secondary_domain = parameters.secondary.w;
    let identity_mix = secondary_domain < 0.0;
    if identity_mix {
        if primary_domain != 0.0 {
            graded = mix(graded, sample_lut(color_lut, graded, primary_domain), parameters.primary.w);
        }
    } else if primary_domain != 0.0 && secondary_domain != 0.0 {
        let primary = sample_lut(color_lut, graded, primary_domain);
        let secondary = sample_lut(secondary_color_lut, graded, secondary_domain);
        graded = mix(primary, secondary, parameters.primary.w);
    } else if primary_domain != 0.0 {
        graded = sample_lut(color_lut, graded, primary_domain);
    } else if secondary_domain != 0.0 {
        graded = sample_lut(secondary_color_lut, graded, secondary_domain);
    }
    graded = min(graded, vec3f(POST_HALF_FLOAT_MAX));
    return vec4f(graded * color.a, color.a);
}

// Domain codes: 0 = unavailable, 1 = linear, 2 = sRGB.
fn sample_lut(lut: texture_3d<f32>, color: vec3f, domain: f32) -> vec3f {
    let size = vec3f(textureDimensions(lut));
    let straight = clamp(color, vec3f(0.0), vec3f(1.0));
    let srgb_domain = domain == 2.0;
    let input = select(straight, linear_to_srgb(straight), srgb_domain);
    let uvw = (input * (size - vec3f(1.0)) + vec3f(0.5)) / size;
    let texel = textureSampleLevel(lut, linear_sampler, uvw, 0.0).rgb;
    return select(texel, srgb_to_linear(texel), srgb_domain);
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
    let viewport_count = arrayLength(&selection_viewports);
    for (var count = viewport_count; count > 0u; count -= 1u) {
        let owner = count - 1u;
        let viewport = selection_viewports[owner];
        if contains_pixel(viewport, pixel) {
            let region = vec4u(
                max(viewport.xy, effect_viewport.xy),
                min(viewport.zw, effect_viewport.zw),
            );
            var taps = sobel_taps(vec2i(pixel), inclusive_texel_bounds(region), i32(round(parameters.secondary.x)));
            for (var k = owner + 1u; k < viewport_count; k += 1u) {
                let front = selection_viewports[k];
                for (var i = 0u; i < 8u; i += 1u) {
                    if contains_pixel(front, vec2u(taps[i])) {
                        taps[i] = vec2i(pixel);
                    }
                }
            }
            let outline = outline_at(selection_mask, taps, parameters.primary, parameters.secondary.y != 0.0);
            return outline + color * (1.0 - outline.a);
        }
    }
    return color;
}
