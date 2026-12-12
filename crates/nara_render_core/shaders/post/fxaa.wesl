import package::post::sanitize::sanitize_post_color;

fn fxaa_load(image: texture_2d<f32>, bounds: vec4i, pixel: vec2i) -> vec4f {
    let color = textureLoad(image, clamp(pixel, bounds.xy, bounds.zw), 0);
    return sanitize_post_color(color, 0.0);
}

fn fxaa_sample(image: texture_2d<f32>, bounds: vec4i, texel: vec2f) -> vec4f {
    // Clamp and sanitize all four texels before interpolation. A native bilinear tap can
    // cross the viewport or mix an infinite highlight into a neighboring pixel.
    let base = vec2i(floor(texel));
    let weight = fract(texel);
    let top = mix(fxaa_load(image, bounds, base),
        fxaa_load(image, bounds, base + vec2i(1, 0)), weight.x);
    let bottom = mix(fxaa_load(image, bounds, base + vec2i(0, 1)),
        fxaa_load(image, bounds, base + vec2i(1, 1)), weight.x);
    return mix(top, bottom, weight.y);
}

fn fxaa_contrast(color: vec4f) -> vec2f {
    // Estimate brightness in a perceptual space. Filter the original linear premultiplied color.
    return vec2f(sqrt(dot(color.rgb, vec3f(0.2126, 0.7152, 0.0722))), color.a);
}

fn fxaa_in_range(color: vec4f, lows: vec2f, highs: vec2f) -> bool {
    let metrics = fxaa_contrast(color);
    return all(metrics >= lows - vec2f(0.0001)) && all(metrics <= highs + vec2f(0.0001));
}

fn fxaa(image: texture_2d<f32>, position: vec2f, bounds: vec4i, quality: vec3f) -> vec4f {
    let pixel = vec2i(position);
    let center = fxaa_load(image, bounds, pixel);
    let nw = fxaa_contrast(fxaa_load(image, bounds, pixel + vec2i(-1, -1)));
    let ne = fxaa_contrast(fxaa_load(image, bounds, pixel + vec2i(1, -1)));
    let sw = fxaa_contrast(fxaa_load(image, bounds, pixel + vec2i(-1, 1)));
    let se = fxaa_contrast(fxaa_load(image, bounds, pixel + vec2i(1, 1)));
    let middle = fxaa_contrast(center);
    let lows = min(middle, min(min(nw, ne), min(sw, se)));
    let highs = max(middle, max(max(nw, ne), max(sw, se)));
    let ranges = highs - lows;
    let threshold = max(vec2f(quality.y), highs * quality.x);
    if all(ranges < threshold) {
        return center;
    }

    // Try the stronger edge first. An isolated feature can pass the contrast test yet have
    // no direction, and a valid direction can run along a flat row or column.
    let first = select(0u, 1u, ranges.y * threshold.x > ranges.x * threshold.y);
    let dx = (sw + se) - (nw + ne);
    let dy = (nw + sw) - (ne + se);
    let reduction = max((nw + ne + sw + se) * (0.25 * 0.125), vec2f(1.0 / 128.0));
    let texel = position - vec2f(0.5);
    let rounding = max(abs(center), vec4f(0.1)) * 0.000001;
    for (var attempt = 0u; attempt < 2u; attempt++) {
        let metric = first ^ attempt;
        let dir = vec2f(dx[metric], dy[metric]);
        if ranges[metric] < threshold[metric] || all(dir == vec2f(0.0)) {
            continue;
        }

        // Filter along the estimated edge with a bounded search span in texel units.
        let span = clamp(dir / (min(abs(dir.x), abs(dir.y)) + reduction[metric]),
            vec2f(-quality.z), vec2f(quality.z));
        let inner = (fxaa_sample(image, bounds, texel - span / 6.0)
            + fxaa_sample(image, bounds, texel + span / 6.0)) * 0.5;
        let outer = inner * 0.5 + (fxaa_sample(image, bounds, texel - span * 0.5)
            + fxaa_sample(image, bounds, texel + span * 0.5)) * 0.25;
        if fxaa_in_range(outer, lows, highs) && any(abs(outer - center) > rounding) {
            return outer;
        }
        if fxaa_in_range(inner, lows, highs) && any(abs(inner - center) > rounding) {
            return inner;
        }
    }
    return center;
}
