fn burn_hash(cell: vec2f) -> f32 {
    let p = fract(cell * vec2f(0.1031, 0.11369));
    let q = p + vec2f(dot(p, p.yx + vec2f(19.19)));
    return fract(q.x * q.y);
}

fn burn_noise(uv: vec2f) -> f32 {
    let cell = floor(uv);
    let f = fract(uv);
    let w = f * f * (vec2f(3.0) - 2.0 * f);
    let a = mix(burn_hash(cell), burn_hash(cell + vec2f(1.0, 0.0)), w.x);
    let b = mix(burn_hash(cell + vec2f(0.0, 1.0)), burn_hash(cell + vec2f(1.0)), w.x);
    return mix(a, b, w.y);
}

fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let base = sampled * tint;
    let progress = material_parameters.progress;
    let width = material_parameters.edge_width;
    let remaining = burn_noise(uv * 32.0) - progress;
    let visible = remaining >= 0.0 && progress < 1.0;
    let glow = 1.0 - smoothstep(0.0, max(width, 1e-6), remaining);
    let edge = material_parameters.edge_color;
    let rgb = base.rgb + edge.rgb * edge.a * select(0.0, glow, width > 0.0 && progress > 0.0);
    return select(vec4f(0.0), vec4f(rgb, base.a), visible);
}
