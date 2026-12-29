fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let wave = uv.yx * material_parameters.ripple_freq + vec2f(material_parameters.phase);
    let offset = sin(wave) * material_parameters.strength;
    let coord = clamp(uv + offset, vec2f(0.0), vec2f(1.0));
    let snapshot = textureSample(sprite_texture, sprite_sampler, coord);
    // The canvas copy contains premultiplied RGB. Material blending expects straight alpha.
    let rgb = select(vec3f(0.0), snapshot.rgb / max(snapshot.a, 1e-6), snapshot.a > 0.0);
    return vec4f(rgb, snapshot.a) * tint * material_parameters.tint;
}
