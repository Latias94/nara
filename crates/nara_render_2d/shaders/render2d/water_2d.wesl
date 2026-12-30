// The copied canvas stores premultiplied scene color, including transparent clears.
fn water_sample(coord: vec2f) -> vec4f {
    let inset = 0.5 / max(nara_view.viewport.zw, vec2f(1.0));
    let texel = textureSampleLevel(sprite_texture, sprite_sampler, clamp(coord, inset, 1.0 - inset), 0.0);
    return vec4f(texel.rgb / max(1e-6, texel.a), texel.a);
}

fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let p = material_parameters;
    let depth = saturate(uv.y);
    let crest = 1.0 - depth;
    let t = clamp(p.phase, -1e6, 1e6);
    let f = clamp(p.wave_freq, -1e4, 1e4);
    let q = vec2f(saturate(uv.x), depth) * f;
    let a = sin(q.x + 0.47 * q.y + t * 2.0);
    let b = sin(1.73 * q.x - q.y - t * 3.0 + a);
    let ripple = vec2f(a + 0.45 * b, 0.38 * b) * p.refraction_strength;
    let below = water_sample(nara_screen_uv + ripple);
    let line = saturate(p.surface_screen_y);
    let distance_y = clamp(nara_screen_uv.y - line, 0.0, saturate(p.screen_height_uv));
    let above = water_sample(vec2f(nara_screen_uv.x + ripple.x * 1.4, line - distance_y));

    // Normalize the exponential so the floor reaches the authored deep color.
    let absorption = (1.0 - exp(-2.5 * depth)) / (1.0 - exp(-2.5));
    let water = mix(p.shallow_color, p.deep_color, absorption);
    let opacity = saturate(water.a);
    let transmission = (1.0 - opacity) * below.a;
    let alpha = opacity + transmission;
    let body = (water.rgb * opacity + below.rgb * transmission) / max(alpha, 1e-6);
    let reflection = crest * crest * p.reflection_strength * above.a;
    let filaments = 1.0 - smoothstep(0.0, 0.22, abs(a + b));
    let shimmer = filaments * p.caustics_strength * crest * (0.45 + 0.35 * b);
    let rgb = mix(body, above.rgb, reflection) + vec3f(0.48, 0.94, 1.0) * shimmer;
    let edge = p.foam_thickness * (1.0 + 0.14 * a + 0.09 * b);
    let aa = max(1e-5, fwidth(depth));
    let foam = (1.0 - smoothstep(edge, edge + aa, depth)) * select(0.0, saturate(p.foam_color.a), edge > 0.0);
    return mix(vec4f(rgb, mix(alpha, 1.0, reflection)), vec4f(p.foam_color.rgb, 1.0), foam) * tint;
}
