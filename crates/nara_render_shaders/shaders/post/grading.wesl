import package::core::color::{linear_to_srgb, srgb_to_linear};
import package::post::sanitize::POST_HALF_FLOAT_MAX;

fn grade(color: vec4f, primary_params: vec4f, secondary_params: vec4f,
    color_lut: texture_3d<f32>, secondary_color_lut: texture_3d<f32>, linear_sampler: sampler) -> vec4f {
    if color.a <= 0.0 {
        return vec4f(0.0);
    }
    var graded = color.rgb / color.a * primary_params.x;
    graded = (graded - vec3f(0.18)) * primary_params.y + vec3f(0.18);
    let luminance = dot(graded, vec3f(0.2126, 0.7152, 0.0722));
    graded = mix(vec3f(luminance), graded, primary_params.z);
    let warmth = secondary_params.x * 0.25;
    let tint = secondary_params.y * 0.25;
    graded = max(graded * vec3f(1.0 + warmth + tint, 1.0 - tint, 1.0 - warmth + tint), vec3f(0.0));
    let primary_domain = secondary_params.z;
    let secondary_domain = secondary_params.w;
    let identity_mix = secondary_domain < 0.0;
    if identity_mix {
        if primary_domain != 0.0 {
            graded = mix(graded, sample_lut(color_lut, linear_sampler, graded, primary_domain), primary_params.w);
        }
    } else if primary_domain != 0.0 && secondary_domain != 0.0 {
        let primary = sample_lut(color_lut, linear_sampler, graded, primary_domain);
        let secondary = sample_lut(secondary_color_lut, linear_sampler, graded, secondary_domain);
        graded = mix(primary, secondary, primary_params.w);
    } else if primary_domain != 0.0 {
        graded = sample_lut(color_lut, linear_sampler, graded, primary_domain);
    } else if secondary_domain != 0.0 {
        graded = sample_lut(secondary_color_lut, linear_sampler, graded, secondary_domain);
    }
    graded = min(graded, vec3f(POST_HALF_FLOAT_MAX));
    return vec4f(graded * color.a, color.a);
}

// Domain codes: 0 = unavailable, 1 = linear, 2 = sRGB.
fn sample_lut(lut: texture_3d<f32>, linear_sampler: sampler, color: vec3f, domain: f32) -> vec3f {
    let size = vec3f(textureDimensions(lut));
    let straight = clamp(color, vec3f(0.0), vec3f(1.0));
    let srgb_domain = domain == 2.0;
    let input = select(straight, linear_to_srgb(straight), srgb_domain);
    let uvw = (input * (size - vec3f(1.0)) + vec3f(0.5)) / size;
    let texel = textureSampleLevel(lut, linear_sampler, uvw, 0.0).rgb;
    return select(texel, srgb_to_linear(texel), srgb_domain);
}
