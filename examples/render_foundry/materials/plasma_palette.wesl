fn plasma_ramp(heat: f32, accent: vec3f) -> vec3f {
    let copper = vec3f(1.80, 0.34, 0.055);
    let gold = vec3f(3.60, 1.43, 0.30);
    return mix(mix(accent, copper, smoothstep(0.05, 0.70, heat)),
        gold, smoothstep(0.55, 1.0, heat));
}
