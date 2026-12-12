import package::core::math::PI;

fn charlie_distribution(no_h: f32, inverse_alpha: f32) -> f32 {
    let sin_squared = max(0.0, 1.0 - no_h * no_h);
    if sin_squared == 0.0 { return 0.0; }
    return (2.0 + inverse_alpha) * pow(sin_squared, 0.5 * inverse_alpha) / (2.0 * PI);
}

struct CharlieSmith {
    fit: vec4f,
    offset: f32,
    log_lambda_half: f32,
};

fn charlie_log_lambda(x: f32, fit: vec4f, offset: f32) -> f32 {
    return fit.x / (1.0 + fit.y * pow(max(x, 0.0001), fit.z)) + fit.w * x + offset;
}

fn charlie_smith(roughness: f32) -> CharlieSmith {
    // Estevez and Kulla (2017), section 3 and table 1, evaluated at the Charlie NDF alpha.
    let one_minus_alpha = 1.0 - roughness * roughness;
    let t = one_minus_alpha * one_minus_alpha;
    let fit = mix(vec4f(21.5473, 3.82987, 0.19823, -1.97760),
                  vec4f(25.3245, 3.32435, 0.16801, -1.27393), t);
    let offset = mix(-4.32054, -4.85967, t);
    return CharlieSmith(fit, offset, charlie_log_lambda(0.5, fit, offset));
}

fn charlie_lambda(cosine: f32, smith: CharlieSmith) -> f32 {
    let mu = clamp(cosine, 0.0001, 1.0);
    let log_fit = charlie_log_lambda(min(mu, 1.0 - mu), smith.fit, smith.offset);
    let log_lambda = select(2.0 * smith.log_lambda_half - log_fit, log_fit, mu < 0.5);
    // Apply the section 4 terminator softening on both paths to preserve reciprocity.
    let grazing = 1.0 - mu;
    let grazing_squared = grazing * grazing;
    let grazing_fourth = grazing_squared * grazing_squared;
    return exp(log_lambda * (1.0 + 2.0 * grazing_fourth * grazing_fourth));
}

fn charlie_masking(no_l: f32, view_lambda: f32, smith: CharlieSmith) -> f32 {
    return 1.0 / (1.0 + view_lambda + charlie_lambda(no_l, smith));
}

// Smith visibility times NoL, the cosine in the direct-light integral.
fn charlie_projected_visibility(no_l: f32, no_v: f32, view_lambda: f32, smith: CharlieSmith) -> f32 {
    return charlie_masking(no_l, view_lambda, smith) / (4.0 * max(no_v, 0.0001));
}
