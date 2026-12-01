import package::post::sanitize::sanitize_post_color;

fn mask_at(mask: texture_2d<f32>, p: vec2i) -> f32 {
    let coverage = textureLoad(mask, p, 0).r;
    return sanitize_post_color(vec4f(vec3f(0.0), coverage), 0.0).a;
}

fn sobel_taps(p: vec2i, bounds: vec4i) -> array<vec2i, 8> {
    let offsets = array(
        vec2i(-1, -1), vec2i(0, -1), vec2i(1, -1), vec2i(-1, 0),
        vec2i(1, 0), vec2i(-1, 1), vec2i(0, 1), vec2i(1, 1),
    );
    var taps: array<vec2i, 8>;
    for (var i = 0u; i < 8u; i += 1u) {
        taps[i] = clamp(p + offsets[i], bounds.xy, bounds.zw);
    }
    return taps;
}

fn sobel_edge(mask: texture_2d<f32>, taps: array<vec2i, 8>) -> f32 {
    let tl = mask_at(mask, taps[0]);
    let t = mask_at(mask, taps[1]);
    let tr = mask_at(mask, taps[2]);
    let l = mask_at(mask, taps[3]);
    let r = mask_at(mask, taps[4]);
    let bl = mask_at(mask, taps[5]);
    let b = mask_at(mask, taps[6]);
    let br = mask_at(mask, taps[7]);
    let gx = tr + 2.0 * r + br - tl - 2.0 * l - bl;
    let gy = bl + 2.0 * b + br - tl - 2.0 * t - tr;
    return clamp(length(vec2f(gx, gy)) * 0.25, 0.0, 1.0);
}
