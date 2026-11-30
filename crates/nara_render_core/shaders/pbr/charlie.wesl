import package::core::math::PI;

fn charlie_distribution(no_h: f32, inverse_alpha: f32) -> f32 {
    let sin_squared = max(0.0, 1.0 - no_h * no_h);
    if sin_squared == 0.0 { return 0.0; }
    return (2.0 + inverse_alpha) * pow(sin_squared, 0.5 * inverse_alpha) / (2.0 * PI);
}

fn charlie_visibility(no_l: f32, no_v: f32) -> f32 {
    return 0.25 / max(no_l + no_v - no_l * no_v, 0.0001);
}
