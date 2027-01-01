import package::post::sanitize::sanitize_post_color;

fn sobel_taps(p: vec2i, bounds: vec4i, width: i32) -> array<vec2i, 8> {
    let offsets = array(
        vec2i(-1, -1), vec2i(0, -1), vec2i(1, -1), vec2i(-1, 0),
        vec2i(1, 0), vec2i(-1, 1), vec2i(0, 1), vec2i(1, 1),
    );
    var taps: array<vec2i, 8>;
    for (var i = 0u; i < 8u; i += 1u) {
        taps[i] = clamp(p + offsets[i] * width, bounds.xy, bounds.zw);
    }
    return taps;
}

fn outline_at(mask: texture_2d<f32>, taps: array<vec2i, 8>, color: vec4f, colored: bool) -> vec4f {
    var coverage: array<f32, 8>;
    var nearest_color = vec4f(0.0);
    for (var index = 0u; index < 8u; index += 1u) {
        let texel = textureLoad(mask, taps[index], 0);
        // Rank and unpremultiply the same sanitized sample used by the Sobel filter.
        let sample = sanitize_post_color(vec4f(texel.rgb, select(texel.r, texel.a, colored)), 0.0);
        coverage[index] = sample.a;
        if colored && sample.a > nearest_color.a {
            nearest_color = sample;
        }
    }
    let tl = coverage[0];
    let t = coverage[1];
    let tr = coverage[2];
    let l = coverage[3];
    let r = coverage[4];
    let bl = coverage[5];
    let b = coverage[6];
    let br = coverage[7];
    let gx = tr + 2.0 * r + br - tl - 2.0 * l - bl;
    let gy = bl + 2.0 * b + br - tl - 2.0 * t - tr;
    let edge = clamp(length(vec2f(gx, gy)) * 0.25, 0.0, 1.0);
    if colored && nearest_color.a > 0.0 {
        return sanitize_post_color(vec4f(nearest_color.rgb * (edge / nearest_color.a), edge), 0.0);
    }
    return color * edge;
}
