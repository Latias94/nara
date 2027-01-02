import package::core::color::{aces_fitted, agx, linear_to_srgb, srgb_to_linear};
import package::post::sanitize::POST_HALF_FLOAT_MAX;

fn tone_map(rgb: vec3f, alpha: f32, mapping: u32) -> vec3f {
    if mapping == 0u {
        return rgb;
    }
    if alpha <= 0.0 {
        return vec3f(0.0);
    }
    // Tone mapping is nonlinear. Apply it to straight color, then restore scene coverage.
    let straight = clamp(rgb / alpha, vec3f(0.0), vec3f(POST_HALF_FLOAT_MAX));
    if mapping == 1u {
        return aces_fitted(straight) * alpha;
    }
    return agx(straight) * alpha;
}

fn raster_precision(color: vec4f) -> vec4f {
    // Match the Rgba16Float store without requiring shader f16 support. Subnormal values
    // use the same step as the smallest normal half float (biased f32 exponent 113).
    let bounded = clamp(color, vec4f(-POST_HALF_FLOAT_MAX), vec4f(POST_HALF_FLOAT_MAX));
    let exponent = bitcast<vec4u>(abs(bounded)) & vec4u(0x7f800000u);
    let step = bitcast<vec4f>(max(exponent, vec4u(113u << 23u)) - vec4u(10u << 23u));
    return round(bounded / step) * step;
}

fn hash_pixel(pixel: vec2u, salt: u32) -> f32 {
    var bits = (pixel.x * 0x9e3779b9u) ^ (pixel.y * 0x85ebca6bu) ^ salt;
    bits = (bits ^ (bits >> 16u)) * 0x7feb352du;
    bits = (bits ^ (bits >> 15u)) * 0x846ca68bu;
    return f32((bits ^ (bits >> 16u)) & 0x00ffffffu) / 16777216.0;
}

fn quantize(color: vec4f, pixel: vec2i, rgb_limit: f32, bits: u32) -> vec4f {
    let alpha = clamp(color.a, 0.0, 1.0);
    let rgb = clamp(color.rgb, vec3f(0.0), vec3f(rgb_limit * alpha));
    if bits != 0u {
        let encoded = linear_to_srgb(rgb);
        let noise = (hash_pixel(vec2u(pixel), 0x243f6a88u) + hash_pixel(vec2u(pixel), 0x85a308d3u) - 1.0) / f32((1u << bits) - 1u);
        let high = linear_to_srgb(vec3f(alpha));
        let dithered = srgb_to_linear(clamp(encoded + noise, vec3f(0.0), high));
        return vec4f(select(rgb, dithered, (rgb > vec3f(0.0)) & (rgb < vec3f(alpha))), alpha);
    }
    return vec4f(rgb, alpha);
}
