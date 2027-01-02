import package::core::color::{aces_fitted, agx, linear_to_srgb, pbr_neutral, srgb_to_linear};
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
    if mapping == 4u {
        return pbr_neutral(straight) * alpha;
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

fn clamped_view_uv(view_uv: vec2f, view_rect: vec4f, tex_size: vec2f) -> vec2f {
    let min_px = view_rect.xy + vec2f(0.5);
    let max_px = max(view_rect.xy + view_rect.zw - vec2f(0.5), min_px);
    let px = clamp(view_rect.xy + view_uv * view_rect.zw, min_px, max_px);
    return px / tex_size;
}

fn distort_uv(view_uv: vec2f, view_size: vec2f, lens_params: vec4f) -> vec2f {
    let k = lens_params.x;
    let center = lens_params.yz;
    let scale = max(lens_params.w, 1e-4);
    let offset = view_uv - center;
    let norm = view_size / max(view_size.x, view_size.y);
    let p = offset * 2.0 * norm;
    let r2 = dot(p, p);
    let c = abs(k) * 0.45 * r2;
    let factor = select(1.0 / sqrt(1.0 + c), 1.0 + c, k >= 0.0);
    return center + (offset * factor) / scale;
}

fn apply_film_grain(
    color: vec4f,
    pixel_local: vec2f,
    intensity: f32,
    response: f32,
    grain_size: f32,
    seed: u32,
) -> vec4f {
    if intensity <= 0.0 || color.a <= 0.0 {
        return color;
    }
    let cell = vec2u(floor(max(pixel_local, vec2f(0.0)) / max(grain_size, 0.5)));
    let salt_a = 0x68e31da4u ^ (seed * 0xb5297a4du);
    let salt_b = 0x1b56c4e9u ^ (seed * 0x27d4eb2du);
    let tri = hash_pixel(cell, salt_a) + hash_pixel(cell, salt_b) - 1.0;
    let straight = clamp(color.rgb / color.a, vec3f(0.0), vec3f(POST_HALF_FLOAT_MAX));
    let luma = saturate(dot(straight, vec3f(0.2126, 0.7152, 0.0722)));
    let rolloff = mix(1.0, (1.0 - luma) * (1.0 - luma), response);
    let amplitude = intensity * 0.25 * rolloff;
    let rgb = max(straight + vec3f(tri * amplitude), vec3f(0.0)) * color.a;
    return vec4f(rgb, color.a);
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
