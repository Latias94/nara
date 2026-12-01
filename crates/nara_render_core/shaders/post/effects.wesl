import package::core::color::{linear_to_srgb, srgb_to_linear};
import package::post::fullscreen::fullscreen_position;
import package::post::fxaa::fxaa;
import package::post::outline::{sobel_edge, sobel_taps};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};
import package::post::vignette::vignette_multiplier;

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var<uniform> parameters: vec4f;
@group(0) @binding(3) var color_lut: texture_3d<f32>;
@group(0) @binding(4) var selection_mask: texture_2d<f32>;
@group(0) @binding(5) var<storage, read> selection_viewports: array<vec4u>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment
fn fs_fxaa(@builtin(position) position: vec4f) -> @location(0) vec4f {
    return fxaa(source, position.xy);
}

@fragment
fn fs_color_grading(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = sanitize_post_color(textureLoad(source, vec2i(position.xy), 0), 0.0);
    if color.a <= 0.0 {
        return vec4f(0.0);
    }
    let size = vec3f(textureDimensions(color_lut));
    // The LUT domain spans the centers of the first and last texels.
    let straight = clamp(color.rgb / color.a, vec3f(0.0), vec3f(1.0));
    let srgb_domain = parameters.x != 0.0;
    let input = select(straight, linear_to_srgb(straight), srgb_domain);
    let uvw = (input * (size - vec3f(1.0)) + vec3f(0.5)) / size;
    let texel = textureSampleLevel(color_lut, linear_sampler, uvw, 0.0).rgb;
    let graded = select(texel, srgb_to_linear(texel), srgb_domain);
    return vec4f(graded * color.a, color.a);
}

@fragment
fn fs_vignette(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = sanitize_post_color(textureLoad(source, vec2i(position.xy), 0), -POST_HALF_FLOAT_MAX);
    let extent = vec2f(textureDimensions(source));
    let uv = position.xy / extent;
    let aspect = extent / min(extent.x, extent.y);
    let radial_scale = mix(vec2f(1.0), aspect, parameters.z);
    return vec4f(color.rgb * vignette_multiplier(uv, radial_scale, parameters.x, parameters.y), color.a);
}

@fragment
fn fs_selection_outline(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let color = sanitize_post_color(textureLoad(source, pixel, 0), -POST_HALF_FLOAT_MAX);
    let last = vec2i(textureDimensions(selection_mask)) - vec2i(1);
    let outline = parameters * sobel_edge(selection_mask, sobel_taps(pixel, vec4i(vec2i(0), last)));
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
            let bounds = vec4i(vec2i(viewport.xy), vec2i(viewport.zw) - vec2i(1));
            var taps = sobel_taps(vec2i(pixel), bounds);
            for (var k = owner + 1u; k < viewport_count; k += 1u) {
                let front = selection_viewports[k];
                for (var i = 0u; i < 8u; i += 1u) {
                    if contains_pixel(front, vec2u(taps[i])) {
                        taps[i] = vec2i(pixel);
                    }
                }
            }
            let outline = parameters * sobel_edge(selection_mask, taps);
            return outline + color * (1.0 - outline.a);
        }
    }
    return color;
}
