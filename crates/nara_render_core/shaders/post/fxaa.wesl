fn fxaa_luma(color: vec4f) -> f32 {
    // Estimate contrast in a perceptual space. Blend the actual samples in linear light.
    return sqrt(dot(clamp(color.rgb, vec3f(0.0), vec3f(65504.0)), vec3f(0.299, 0.587, 0.114)));
}

fn fxaa(image: texture_2d<f32>, linear_sampler: sampler, position: vec2f) -> vec4f {
    let step = 1.0 / vec2f(textureDimensions(image));
    let uv = position * step;
    let center = textureLoad(image, vec2i(position), 0);
    let nw = fxaa_luma(textureSampleLevel(image, linear_sampler, uv + vec2f(-1.0, -1.0) * step, 0.0));
    let ne = fxaa_luma(textureSampleLevel(image, linear_sampler, uv + vec2f(1.0, -1.0) * step, 0.0));
    let sw = fxaa_luma(textureSampleLevel(image, linear_sampler, uv + vec2f(-1.0, 1.0) * step, 0.0));
    let se = fxaa_luma(textureSampleLevel(image, linear_sampler, uv + vec2f(1.0, 1.0) * step, 0.0));
    let middle = fxaa_luma(center);
    let low = min(middle, min(min(nw, ne), min(sw, se)));
    let high = max(middle, max(max(nw, ne), max(sw, se)));
    if high - low < max(0.0312, high * 0.125) {
        return center;
    }

    // Filter along the estimated edge with a bounded search span.
    let dir = vec2f(sw + se - nw - ne, nw + sw - ne - se);
    let reduction = max((nw + ne + sw + se) * (0.25 * 0.125), 1.0 / 128.0);
    let span = clamp(dir / (min(abs(dir.x), abs(dir.y)) + reduction), vec2f(-8.0), vec2f(8.0)) * step;
    let inner = (textureSampleLevel(image, linear_sampler, uv - span / 6.0, 0.0)
        + textureSampleLevel(image, linear_sampler, uv + span / 6.0, 0.0)) * 0.5;
    let outer = inner * 0.5 + (textureSampleLevel(image, linear_sampler, uv - span * 0.5, 0.0)
        + textureSampleLevel(image, linear_sampler, uv + span * 0.5, 0.0)) * 0.25;
    let luma = fxaa_luma(outer);
    return select(outer, inner, luma < low || luma > high);
}
