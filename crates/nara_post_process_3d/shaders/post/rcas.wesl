import package::post::camera_inputs::{camera, scene};
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};

fn resolved_at(pixel: vec2i) -> vec4f {
    let origin = vec2i(camera.viewport.xy);
    let value = textureLoad(scene, origin + clamp(pixel, vec2i(0), vec2i(camera.viewport.zw) - 1), 0);
    return sanitize_post_color(value, 0.0);
}

fn sharpen(pixel: vec2f) -> vec4f {
    // The resolve also seeds the unjittered current texture on a cut.
    let local = vec2i(pixel - camera.viewport.xy);
    let center = resolved_at(local);
    if camera.parameters.z == 0.0 || center.a <= 0.0 {
        return center;
    }

    let b = resolved_at(local - vec2i(0, 1)).rgb;
    let d = resolved_at(local - vec2i(1, 0)).rgb;
    let f = resolved_at(local + vec2i(1, 0)).rgb;
    let h = resolved_at(local + vec2i(0, 1)).rgb;
    return rcas(center, b, d, f, h, camera.parameters.z);
}

// Per-channel Reinhard bounds even strongly saturated HDR primaries.
fn to_rcas(rgb: vec3f) -> vec3f {
    let c = max(rgb, vec3f(0.0));
    return c / (1.0 + c);
}

fn rcas(center: vec4f, north: vec3f, west: vec3f, east: vec3f, south: vec3f, strength: f32) -> vec4f {
    let c = to_rcas(center.rgb);
    let b = to_rcas(north);
    let d = to_rcas(west);
    let f = to_rcas(east);
    let h = to_rcas(south);
    let ring_min = min(min(b, d), min(f, h));
    let ring_max = max(max(b, d), max(f, h));
    let low = min(ring_min, c);
    let high = max(ring_max, c);
    let hit_min = low / max(4.0 * ring_max, vec3f(1e-5));
    let hit_max = (1.0 - high) / max(4.0 * (1.0 - ring_min), vec3f(1e-5));
    let limit = -min(hit_min, hit_max);
    let ring = b + d + f + h;
    // Measure the high-pass residual against the actual five-tap RCAS luma range.
    // Component-wise extrema can combine unrelated saturated colors.
    let y = vec3f(0.5, 1.0, 0.5);
    let bd = vec2f(dot(b, y), dot(d, y));
    let fh = vec2f(dot(f, y), dot(h, y));
    let pair_low = min(bd, fh);
    let pair_high = max(bd, fh);
    let y_min = min(dot(c, y), min(pair_low.x, pair_low.y));
    let y_max = max(dot(c, y), max(pair_high.x, pair_high.y));
    let denoise = 1.0 - 0.5 * saturate(abs(dot(ring * 0.25 - c, y)) / max(y_max - y_min, 1e-5));
    let lobe = clamp(max(limit.r, max(limit.g, limit.b)), -0.1875, 0.0) * denoise * strength;
    // Evaluate the inverse as a delta from the linear center to preserve flat channels.
    let base = max(center.rgb, vec3f(0.0));
    let delta = (ring - 4.0 * c) * (lobe / (1.0 + 4.0 * lobe));
    let inv = 1.0 / (1.0 + base);
    let linear = base + delta / (inv * max(inv - delta, vec3f(1.0 / POST_HALF_FLOAT_MAX)));
    let peak = max(max(north, south), max(east, west));
    let floor_rgb = min(min(north, south), min(east, west));
    let allowance = 0.5 * (max(peak, base) - min(floor_rgb, base));
    let bounded = clamp(linear, base - allowance, base + allowance);
    return sanitize_post_color(vec4f(bounded, center.a), 0.0);
}
