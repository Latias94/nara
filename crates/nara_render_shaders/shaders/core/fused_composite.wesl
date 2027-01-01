import package::post::composite::{settings, scene_color, linear_sampler, composite_pixel, tone_map, bloom_scene, exposure_multiplier, raster_precision, finish_camera, output_color};
import package::core::color::{linear_to_srgb, srgb_to_linear};

struct Grade {
    adjustment: vec4f,
    tint_domains: vec4f,
    sources: vec4u,
}
@group(1) @binding(1) var<uniform> grade: Grade;
@group(1) @binding(2) var first_lut: texture_3d<f32>;
@group(1) @binding(3) var second_lut: texture_3d<f32>;

fn lookup(lut: texture_3d<f32>, rgb: vec3f, domain: f32) -> vec3f {
    let side = vec3f(textureDimensions(lut));
    let linear = clamp(rgb, vec3f(0.0), vec3f(1.0));
    let value = select(linear, linear_to_srgb(linear), domain == 2.0);
    let encoded = textureSampleLevel(lut, linear_sampler, (value * (side - 1.0) + 0.5) / side, 0.0).rgb;
    return select(encoded, srgb_to_linear(encoded), domain == 2.0);
}

fn grading(color: vec4f) -> vec4f {
    if color.a <= 0.0 { return vec4f(0.0); }
    let a = grade.adjustment;
    let b = grade.tint_domains;
    let contrast = (color.rgb / color.a * a.x - 0.18) * a.y + 0.18;
    let luma = dot(contrast, vec3f(0.2126, 0.7152, 0.0722));
    let warmth = b.x * 0.25;
    let tint = b.y * 0.25;
    let gains = vec3f(1.0 + warmth + tint, 1.0 - tint, 1.0 - warmth + tint);
    let rgb = max(mix(vec3f(luma), contrast, a.z) * gains, vec3f(0.0));
    var result = rgb;
    if b.z > 0.0 {
        result = lookup(first_lut, rgb, b.z);
        if b.w < 0.0 { result = mix(rgb, result, a.w); }
    }
    if b.w > 0.0 {
        let secondary = lookup(second_lut, rgb, b.w);
        result = select(secondary, mix(result, secondary, a.w), b.z > 0.0);
    }
    return raster_precision(vec4f(min(result, vec3f(65504.0)) * color.a, color.a));
}

@fragment
fn fs_fused(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = composite_pixel(position.xy);
    var scene = scene_color(pixel);
    if grade.sources.x != 0u { scene = bloom_scene(pixel, scene); }
    var gain = 1.0;
    if grade.sources.y != 0u { gain = exposure_multiplier(); }
    let mapped = max(tone_map(scene.rgb * gain, scene.a), vec3f(0.0));
    var color = grading(raster_precision(vec4f(mapped, scene.a)));
    if settings.finish_camera != 0u { color = finish_camera(pixel, color); }
    if settings.final_output != 0u { color = output_color(color, pixel); }
    return color;
}
