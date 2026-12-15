import package::post::camera_inputs::{aux_at, camera, clamp_pixel, depth_at, linear_sampler,
    luma, reactive_at, reactive_footprint, scene, scene_at, scene_sample, scratch};
import package::post::sanitize::sanitize_post_color;

fn to_ycocg(rgb: vec3f) -> vec3f {
    return vec3f(dot(rgb, vec3f(0.25, 0.5, 0.25)), 0.5 * (rgb.r - rgb.b),
        dot(rgb, vec3f(-0.25, 0.5, -0.25)));
}

fn from_ycocg(color: vec3f) -> vec3f {
    let rgb = vec3f(color.x + color.y - color.z, color.x + color.z, color.x - color.y - color.z);
    // The axis-aligned YCoCg clipping box can contain colors outside the RGB range.
    return sanitize_post_color(vec4f(rgb, 1.0), 0.0).rgb;
}

fn history_at(pixel: vec2f) -> vec4f {
    let size = camera.viewport.zw;
    let uv = clamp(pixel, vec2f(0.5), size - 0.5) / size;
    return textureSampleLevel(scratch, linear_sampler, uv, 0.0);
}

fn catmull_rom(pixel: vec2f) -> vec4f {
    let base = floor(pixel - 0.5) + 0.5;
    let f = pixel - base;
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = f2 - 0.5 * (f + f3);
    let w1 = 1.0 - 2.5 * f2 + 1.5 * f3;
    let w2 = 0.5 * f + 2.0 * f2 - 1.5 * f3;
    let w3 = 0.5 * (f3 - f2);
    let w12 = w1 + w2;
    let middle = base + w2 / w12;
    // Fuse the inner pairs with the linear sampler and omit the four weak corner taps.
    let weights = vec4f(w0.x * w12.y, w3.x * w12.y, w12.x * w0.y, w12.x * w3.y);
    let center_weight = w12.x * w12.y;
    let color = history_at(middle) * center_weight
        + history_at(vec2f(base.x - 1.0, middle.y)) * weights.x
        + history_at(vec2f(base.x + 2.0, middle.y)) * weights.y
        + history_at(vec2f(middle.x, base.y - 1.0)) * weights.z
        + history_at(vec2f(middle.x, base.y + 2.0)) * weights.w;
    return color / (center_weight + dot(weights, vec4f(1.0)));
}

fn resolve_taa(local: vec2f) -> vec4f {
    // Seed and accumulate history on the same unjittered grid. The raster sample is
    // displaced by the current jitter, while motion vectors exclude raster jitter.
    let raster = local + camera.viewport.xy + camera.extra.xy;
    let pixel = vec2i(raster);
    let current = sanitize_post_color(scene_sample(raster), 0.0);
    if camera.extra.z == 0.0 || camera.parameters.x == 0.0 {
        return current;
    }
    let footprint_reactive = reactive_footprint(raster);
    if footprint_reactive >= 1.0 {
        return current;
    }

    var closest = pixel;
    var nearest_depth = depth_at(pixel);
    var mean = vec3f(0.0);
    var squares = vec3f(0.0);
    var low = vec3f(65504.0);
    var high = vec3f(-65504.0);
    var alpha_bounds = vec2f(current.a);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let tap = pixel + vec2i(x, y);
            let tap_depth = depth_at(tap);
            if tap_depth > nearest_depth {
                nearest_depth = tap_depth;
                closest = tap;
            }
            let color = sanitize_post_color(scene_at(tap), 0.0);
            let value = to_ycocg(color.rgb);
            mean += value;
            squares += value * value;
            low = min(low, value);
            high = max(high, value);
            alpha_bounds = vec2f(min(alpha_bounds.x, color.a), max(alpha_bounds.y, color.a));
        }
    }

    let reactive = clamp(max(footprint_reactive, reactive_at(closest)), 0.0, 1.0);
    if reactive >= 1.0 {
        return current;
    }
    let motion = aux_at(closest).xy * camera.viewport.zw;
    if any((bitcast<vec2u>(motion) & vec2u(0x7f800000u)) == vec2u(0x7f800000u)) {
        return current;
    }
    let previous = local - motion;
    if any(previous < vec2f(0.0)) || any(previous >= camera.viewport.zw) {
        return current;
    }

    let past = catmull_rom(previous);
    mean /= 9.0;
    let radius = camera.parameters.y * sqrt(max(squares / 9.0 - mean * mean, vec3f(0.0)));
    let box_min = max(low, mean - radius);
    let box_max = min(high, mean + radius);
    let center = 0.5 * (box_min + box_max);
    let delta = to_ycocg(past.rgb) - center;
    let deviation = abs(delta) / max(box_max - center, vec3f(1e-5));
    let scale = max(1.0, max(deviation.x, max(deviation.y, deviation.z)));
    let history = from_ycocg(clamp(center + delta / scale, box_min, box_max));

    // Karis weights reduce isolated HDR highlights without folding display tone mapping into history.
    let blend = camera.parameters.x * (1.0 - reactive) / (1.0 + 0.04 * dot(motion, motion));
    let wc = (1.0 - blend) / (1.0 + max(luma(current.rgb), 0.0));
    let wh = blend / (1.0 + luma(history));
    let resolved = vec4f((current.rgb * wc + history * wh) / (wc + wh),
        mix(current.a, clamp(past.a, alpha_bounds.x, alpha_bounds.y), blend));
    return sanitize_post_color(resolved, 0.0);
}

fn resolved_at(pixel: vec2i) -> vec4f {
    return textureLoad(scene, clamp(pixel, vec2i(0), vec2i(camera.viewport.zw) - 1), 0);
}

fn sharpen_taa(pixel: vec2f) -> vec4f {
    if camera.extra.z == 0.0 || (camera.parameters.x == 0.0 && camera.parameters.z == 0.0) {
        return textureLoad(scratch, clamp_pixel(vec2i(pixel)), 0);
    }
    let local = vec2i(pixel - camera.viewport.xy);
    let center = resolved_at(local);
    if camera.parameters.z == 0.0 || center.a <= 0.0 {
        return center;
    }

    let b = resolved_at(local - vec2i(0, 1)).rgb;
    let d = resolved_at(local - vec2i(1, 0)).rgb;
    let f = resolved_at(local + vec2i(1, 0)).rgb;
    let h = resolved_at(local + vec2i(0, 1)).rgb;
    // RCAS uses a cross-shaped negative lobe bounded by the ring's extrema. Scale the
    // white limit locally so the limiter works on linear radiance above display white.
    let ring_min = min(min(b, d), min(f, h));
    let ring_max = max(max(b, d), max(f, h));
    let peak = max(vec3f(1.0), max(ring_max, center.rgb));
    let hit_min = min(ring_min, center.rgb) / max(4.0 * ring_max, vec3f(1e-5));
    let hit_max = -(peak - max(ring_max, center.rgb))
        / min(4.0 * (ring_min - peak), vec3f(-1e-5));
    let limit = max(-hit_min, hit_max * -1.0);
    let ring = b + d + f + h;
    let contrast = max(luma(max(ring_max, center.rgb) - min(ring_min, center.rgb)), 1e-5);
    let denoise = 1.0 - 0.5 * clamp(abs(luma(ring * 0.25 - center.rgb)) / contrast, 0.0, 1.0);
    let lobe = clamp(max(limit.r, max(limit.g, limit.b)), -0.1875, 0.0)
        * denoise * camera.parameters.z;
    return sanitize_post_color(vec4f((center.rgb + ring * lobe) / (1.0 + 4.0 * lobe), center.a), 0.0);
}
