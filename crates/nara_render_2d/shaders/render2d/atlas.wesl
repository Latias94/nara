fn atlas_texel_centers(bounds: vec4f, extent: vec2f) -> vec4f {
    let midpoint = clamp(floor((bounds.xy + bounds.zw) * 0.5 * extent), vec2f(0.0), extent - 1.0);
    let first = max(min(ceil(bounds.xy * extent - 0.5), midpoint), vec2f(0.0));
    let last = min(max(floor(bounds.zw * extent - 0.5), midpoint), extent - 1.0);
    return vec4f(first, last);
}
