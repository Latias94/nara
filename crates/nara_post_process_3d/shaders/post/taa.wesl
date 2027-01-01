import package::post::camera_inputs::{aux_at, camera, depth_at, linear_sampler,
    luma, reactive_at, reactive_footprint, scene, scene_at, scene_sample, scratch};
import package::post::finite::finite_pair;
import package::post::sanitize::{POST_HALF_FLOAT_MAX, sanitize_post_color};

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
    return sanitize_post_color(textureSampleLevel(scratch, linear_sampler, uv, 0.0), 0.0);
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
    let pixel = vec2i(floor(raster));
    let current = scene_sample(raster);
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
    var low = vec3f(POST_HALF_FLOAT_MAX);
    var high = vec3f(-POST_HALF_FLOAT_MAX);
    var alpha_bounds = vec2f(current.a);
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let tap = pixel + vec2i(x, y);
            let tap_depth = depth_at(tap);
            if tap_depth > nearest_depth {
                nearest_depth = tap_depth;
                closest = tap;
            }
            let color = scene_at(tap);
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
    let velocity = aux_at(closest).xy;
    if !finite_pair(velocity) {
        return current;
    }
    let motion = velocity * camera.viewport.zw;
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
    let value = textureLoad(scene, clamp(pixel, vec2i(0), vec2i(camera.viewport.zw) - 1), 0);
    return sanitize_post_color(value, 0.0);
}

fn sharpen_taa(pixel: vec2f) -> vec4f {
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
