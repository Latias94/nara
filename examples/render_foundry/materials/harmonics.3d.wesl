@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    // The channel number is constant per column but still passes through interpolation.
    let channel = material_storage[u32(round(input.uv1.x))];
    let t = input.time_seconds;
    let y = clamp(input.uv1.y, 0.0, 0.999);
    let fundamental = 0.66 + 0.34 * sin(t * 2.8 + channel.y);
    let overtone = sin(t * channel.z + 2.0 * channel.y);
    let level = clamp(channel.x * fundamental + 0.11 * overtone, 0.10, 0.99);
    let cell = y * 17.0;
    let segment = step(0.15, fract(cell));
    let lit = step(floor(cell), floor(level * 17.0));
    let peak = step(level - 0.13, y);
    let tone = mix(vec3f(0.045, 0.86, 1.25), vec3f(0.79, 0.16, 1.31), channel.w);
    let signal = mix(tone, vec3f(1.5, 0.60, 0.15), peak * smoothstep(0.52, 0.82, level));
    return input.base_color + segment * (signal * (0.04 + 0.96 * lit));
}
