import package::post::sanitize::sanitize_post_color;

fn mask_at(mask: texture_2d<f32>, p: vec2i, last: vec2i) -> f32 {
    let coverage = textureLoad(mask, clamp(p, vec2i(0), last), 0).r;
    return sanitize_post_color(vec4f(vec3f(0.0), coverage), 0.0).a;
}

fn sobel_edge(mask: texture_2d<f32>, p: vec2i) -> f32 {
    let last = vec2i(textureDimensions(mask)) - vec2i(1);
    let tl = mask_at(mask, p + vec2i(-1, -1), last);
    let t = mask_at(mask, p + vec2i(0, -1), last);
    let tr = mask_at(mask, p + vec2i(1, -1), last);
    let l = mask_at(mask, p + vec2i(-1, 0), last);
    let r = mask_at(mask, p + vec2i(1, 0), last);
    let bl = mask_at(mask, p + vec2i(-1, 1), last);
    let b = mask_at(mask, p + vec2i(0, 1), last);
    let br = mask_at(mask, p + vec2i(1, 1), last);
    let gx = tr + 2.0 * r + br - tl - 2.0 * l - bl;
    let gy = bl + 2.0 * b + br - tl - 2.0 * t - tr;
    return clamp(length(vec2f(gx, gy)) * 0.25, 0.0, 1.0);
}
