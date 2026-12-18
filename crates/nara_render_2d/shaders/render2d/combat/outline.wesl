fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let x = vec2f(material_parameters.thickness_uv.x, 0.0);
    let y = vec2f(0.0, material_parameters.thickness_uv.y);
    let horizontal = max(textureSample(sprite_texture, sprite_sampler, uv - x).a,
                         textureSample(sprite_texture, sprite_sampler, uv + x).a);
    let vertical = max(textureSample(sprite_texture, sprite_sampler, uv - y).a,
                       textureSample(sprite_texture, sprite_sampler, uv + y).a);
    let ink = material_parameters.outline_color;
    let border = max(max(horizontal, vertical) - sampled.a, 0.0) * saturate(ink.a);
    let alpha = sampled.a + border;
    let rgb = (sampled.rgb * sampled.a + ink.rgb * border) / max(alpha, 1e-6);
    return vec4f(rgb, alpha) * tint;
}
