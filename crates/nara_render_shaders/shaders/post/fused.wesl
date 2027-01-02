import package::core::color::linear_to_srgb;
import package::core::region::{ImageRegionUniform, region_clamp_uv};
import package::post::color_ops::{
    apply_film_grain, clamped_view_uv, distort_uv, quantize, raster_precision, tone_map,
};
import package::post::grading::grade;
import package::post::vignette::vignette_multiplier;
import package::post::fullscreen::fullscreen_position;
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};

struct Run {
    view: vec4u,
    glow: ImageRegionUniform,
    stages: vec4u, // flags, mapping, bloom mode, terminal bits
    light: vec4f, // bloom intensity, output limit, grain size, unused
    primary: vec4f,
    secondary: vec4f,
    lift_hue: vec4f,
    gamma: vec4f,
    gain: vec4f,
    lens: vec4f, // intensity, center.x, center.y, scale
    ca_grain: vec4f, // ca_intensity, ca_start_offset, grain_intensity, grain_response
    vignette: vec4f,
    fade: vec4f,
    grain_meta: vec4u, // grain_seed, unused, unused, unused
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

fn sample_scene_linear(view_uv: vec2f, view_rect: vec4f) -> vec4f {
    let uv = clamped_view_uv(view_uv, view_rect, vec2f(textureDimensions(scene)));
    return sanitize_post_color(
        textureSampleLevel(scene, linear_filter, uv, 0.0),
        -POST_HALF_FLOAT_MAX,
    );
}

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
    let view_origin = vec2f(run.view.xy);
    let view_size = vec2f(run.view.zw);
    let view_rect = vec4f(view_origin, view_size);
    let local = pos.xy - view_origin;
    let pixel_local = vec2f(pixel) - view_origin;
    let lens_active = enabled(128u);
    let ca_active = enabled(256u) && run.ca_grain.x > 0.0;
    var warped_uv = local / view_size;
    var in_bounds = true;
    var c: vec4f;
    if lens_active {
        warped_uv = distort_uv(warped_uv, view_size, run.lens);
        if any(warped_uv < vec2f(0.0)) || any(warped_uv > vec2f(1.0)) {
            c = vec4f(0.0);
            in_bounds = false;
        } else {
            c = sample_scene_linear(warped_uv, view_rect);
        }
    } else {
        c = sanitize_post_color(textureLoad(scene, pixel, 0), -POST_HALF_FLOAT_MAX);
    }
    if in_bounds && ca_active && c.a > 0.0 {
        let delta = warped_uv - run.lens.yz;
        let radius = length(delta * 2.0);
        let radial = max(radius - run.ca_grain.y, 0.0);
        if radial > 0.0 {
            let unit_dir = (delta * 2.0) / max(radius, 1e-5);
            let shift = unit_dir * (radial * run.ca_grain.x * 0.04);
            let tap_r = sample_scene_linear(warped_uv + shift, view_rect);
            let tap_b = sample_scene_linear(warped_uv - shift, view_rect);
            let red = select(
                c.r,
                clamp(tap_r.r / max(tap_r.a, 1e-5), -POST_HALF_FLOAT_MAX, POST_HALF_FLOAT_MAX) * c.a,
                tap_r.a > 0.0,
            );
            let blue = select(
                c.b,
                clamp(tap_b.b / max(tap_b.a, 1e-5), -POST_HALF_FLOAT_MAX, POST_HALF_FLOAT_MAX) * c.a,
                tap_b.a > 0.0,
            );
            c = vec4f(red, c.g, blue, c.a);
        }
    }
    if run.stages.z != 0u {
        if in_bounds && c.a > 0.0 {
            let bloom_local = select(
                local,
                clamp(warped_uv * view_size, vec2f(0.5), max(view_size - vec2f(0.5), vec2f(0.5))),
                lens_active,
            );
            c = vec4f(c.rgb + bloom_at(bloom_local) * (run.light.x * c.a), c.a);
        }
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
        c = raster_precision(grade(
            sanitize_post_color(c, 0.0),
            run.primary,
            run.secondary,
            run.lift_hue,
            run.gamma,
            run.gain,
            primary_lut,
            secondary_lut,
            linear_filter,
        ));
    }
    if enabled(8u) {
        let scale = mix(vec2f(1.0), view_size / min(view_size.x, view_size.y), run.vignette.z);
        c = raster_precision(vec4f(c.rgb * vignette_multiplier(local / view_size, scale, run.vignette.x, run.vignette.y), c.a));
    }
    if enabled(512u) {
        c = raster_precision(apply_film_grain(
            c,
            pixel_local,
            run.ca_grain.z,
            run.ca_grain.w,
            run.light.z,
            run.grain_meta.x,
        ));
    }
    if enabled(16u) { c = raster_precision(run.fade + c * (1.0 - run.fade.a)); }
    if enabled(32u) {
        c = quantize(c, pixel, run.light.y, run.stages.w);
        if enabled(64u) { c = vec4f(linear_to_srgb(c.rgb), c.a); }
    }
    return c;
}
