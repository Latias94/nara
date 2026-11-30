fn vignette_multiplier(uv: vec2f, intensity: f32, smoothness: f32) -> f32 {
    let distance_to_center = length(uv * 2.0 - vec2f(1.0)) * 0.70710678;
    let width = max(smoothness, 0.0001);
    return 1.0 - smoothstep(1.0 - width, 1.0, distance_to_center) * intensity;
}
