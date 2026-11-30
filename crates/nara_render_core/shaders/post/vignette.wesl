fn vignette_multiplier(uv: vec2f, scale: vec2f, intensity: f32, smoothness: f32) -> f32 {
    let distance_to_center = length((uv * 2.0 - vec2f(1.0)) * scale);
    let inner = min(0.85, (1.0 - smoothness) * 1.41421356);
    if smoothness == 0.0 {
        return 1.0 - step(inner, distance_to_center) * intensity;
    }
    let outer = inner + max(smoothness * 1.41421356, 0.0001);
    return 1.0 - smoothstep(inner, outer, distance_to_center) * intensity;
}
