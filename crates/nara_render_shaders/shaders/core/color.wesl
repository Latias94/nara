// Stephen Hill's ACES RRT and ODT fit for linear sRGB primaries.
// https://github.com/TheRealMJP/BakingLab/blob/master/BakingLab/ACES.hlsl
public fn aces_fitted(rgb: vec3f) -> vec3f {
    let input_matrix = mat3x3f(
        vec3f(0.59719, 0.07600, 0.02840),
        vec3f(0.35458, 0.90834, 0.13383),
        vec3f(0.04823, 0.01566, 0.83777),
    );
    let output_matrix = mat3x3f(
        vec3f(1.60475, -0.10208, -0.00327),
        vec3f(-0.53108, 1.10813, -0.07276),
        vec3f(-0.07367, -0.00605, 1.07602),
    );
    let v = input_matrix * rgb;
    let fitted = (v * (v + 0.0245786) - 0.000090537)
        / (v * (v * 0.983729 + 0.4329510) + 0.238081);
    return saturate(output_matrix * fitted);
}

// Troy Sobotka's AgX with the base contrast fit from Benjamin Wrensch's minimal implementation.
// https://iolite-engine.com/blog_posts/minimal_agx_implementation
public fn agx(rgb: vec3f) -> vec3f {
    let inset = mat3x3f(
        vec3f(0.84247906, 0.04232824, 0.04237565),
        vec3f(0.07843360, 0.87846864, 0.07843360),
        vec3f(0.07922375, 0.07916613, 0.87914297),
    );
    let outset = mat3x3f(
        vec3f(1.19687901, -0.05289685, -0.05297164),
        vec3f(-0.09802088, 1.15190313, -0.09804345),
        vec3f(-0.09902974, -0.09896118, 1.15107367),
    );
    let min_ev = -12.47393;
    let max_ev = 4.026069;
    let log_rgb = log2(max(inset * rgb, vec3f(0.0001)));
    let x = saturate((log_rgb - min_ev) / (max_ev - min_ev));
    let contrast = (((((15.5 * x - 40.14) * x + 31.96) * x - 6.868) * x + 0.4298) * x + 0.1191) * x - 0.00232;
    // Decode the base look to display-linear light. An sRGB attachment encodes it on store.
    return pow(saturate(outset * contrast), vec3f(2.2));
}
public fn linear_to_srgb(linear: vec3f) -> vec3f {
    return select(1.055 * pow(max(linear, vec3f(0.0)), vec3f(1.0 / 2.4)) - 0.055,
        linear * 12.92, linear <= vec3f(0.0031308));
}

public fn srgb_to_linear(encoded: vec3f) -> vec3f {
    return select(pow((max(encoded, vec3f(0.0)) + 0.055) / 1.055, vec3f(2.4)),
        encoded / 12.92, encoded <= vec3f(0.04045));
}
