import package::core::color::{linear_to_srgb, srgb_to_linear};
import package::post::fullscreen::fullscreen_position;
import package::post::fxaa::fxaa;
import package::post::outline::sobel_edge;
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};
import package::post::vignette::vignette_multiplier;

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var<uniform> parameters: vec4f;
@group(0) @binding(3) var color_lut: texture_3d<f32>;
@group(0) @binding(4) var selection_mask: texture_2d<f32>;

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
    let outline = parameters * sobel_edge(selection_mask, pixel);
    return outline + color * (1.0 - outline.a);
}
