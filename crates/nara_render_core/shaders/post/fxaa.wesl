fn fxaa_load(image: texture_2d<f32>, last: vec2i, pixel: vec2i) -> vec4f {
    let color = textureLoad(image, clamp(pixel, vec2i(0), last), 0);
    return vec4f(clamp(color.rgb, vec3f(0.0), vec3f(65504.0)), clamp(color.a, 0.0, 1.0));
}

fn fxaa_sample(image: texture_2d<f32>, last: vec2i, texel: vec2f) -> vec4f {
    // Sanitize each texel before interpolation. A native bilinear tap can mix an infinite
    // highlight into a neighboring pixel, even when that highlight has zero weight.
    let base = vec2i(floor(texel));
    let weight = fract(texel);
    let top = mix(fxaa_load(image, last, base),
        fxaa_load(image, last, base + vec2i(1, 0)), weight.x);
    let bottom = mix(fxaa_load(image, last, base + vec2i(0, 1)),
        fxaa_load(image, last, base + vec2i(1, 1)), weight.x);
    return mix(top, bottom, weight.y);
}

fn fxaa_contrast(color: vec4f) -> vec2f {
    // Estimate brightness in a perceptual space. Filter the original linear premultiplied color.
    return vec2f(sqrt(dot(color.rgb, vec3f(0.2126, 0.7152, 0.0722))), color.a);
}

fn fxaa(image: texture_2d<f32>, position: vec2f) -> vec4f {
    let last = vec2i(textureDimensions(image)) - vec2i(1);
    let pixel = vec2i(position);
    let center = fxaa_load(image, last, pixel);
    let nw_metrics = fxaa_contrast(fxaa_load(image, last, pixel + vec2i(-1, -1)));
    let ne_metrics = fxaa_contrast(fxaa_load(image, last, pixel + vec2i(1, -1)));
    let sw_metrics = fxaa_contrast(fxaa_load(image, last, pixel + vec2i(-1, 1)));
    let se_metrics = fxaa_contrast(fxaa_load(image, last, pixel + vec2i(1, 1)));
    let middle = fxaa_contrast(center);
    let lows = min(middle, min(min(nw_metrics, ne_metrics), min(sw_metrics, se_metrics)));
    let highs = max(middle, max(max(nw_metrics, ne_metrics), max(sw_metrics, se_metrics)));
    let ranges = highs - lows;
    let threshold = max(vec2f(0.0312), highs * 0.125);
    if all(ranges < threshold) {
        return center;
    }

    // Follow whichever edge is clearer relative to its contrast threshold.
    let coverage_edge = ranges.y * threshold.x > ranges.x * threshold.y;
    let nw = select(nw_metrics.x, nw_metrics.y, coverage_edge);
    let ne = select(ne_metrics.x, ne_metrics.y, coverage_edge);
    let sw = select(sw_metrics.x, sw_metrics.y, coverage_edge);
    let se = select(se_metrics.x, se_metrics.y, coverage_edge);
    let low = select(lows.x, lows.y, coverage_edge);
    let high = select(highs.x, highs.y, coverage_edge);

    // Filter along the estimated edge with a bounded search span in texel units.
    let dir = vec2f(sw + se - nw - ne, nw + sw - ne - se);
    let reduction = max((nw + ne + sw + se) * (0.25 * 0.125), 1.0 / 128.0);
    let span = clamp(dir / (min(abs(dir.x), abs(dir.y)) + reduction), vec2f(-8.0), vec2f(8.0));
    let texel = position - vec2f(0.5);
    let inner = (fxaa_sample(image, last, texel - span / 6.0)
        + fxaa_sample(image, last, texel + span / 6.0)) * 0.5;
    let outer = inner * 0.5 + (fxaa_sample(image, last, texel - span * 0.5)
        + fxaa_sample(image, last, texel + span * 0.5)) * 0.25;
    let metrics = fxaa_contrast(outer);
    let contrast = select(metrics.x, metrics.y, coverage_edge);
    return select(outer, inner, contrast < low || contrast > high);
}
