import package::core::math::PI;

public fn henyey_greenstein(cosine: f32, anisotropy: f32) -> f32 {
    // Bound the forward and backward peaks when the phase approaches a delta lobe.
    let g = clamp(anisotropy, -0.99, 0.99);
    let factor = max(1.0 + g * g - 2.0 * g * clamp(cosine, -1.0, 1.0), 0.001);
    return (1.0 - g * g) / (4.0 * PI * factor * sqrt(factor));
}
