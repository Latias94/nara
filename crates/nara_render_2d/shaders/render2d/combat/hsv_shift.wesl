fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let rgb = max(sampled.rgb, vec3f(0.0));
    let value = max(max(rgb.r, rgb.g), rgb.b);
    let chroma = value - min(min(rgb.r, rgb.g), rgb.b);
    let divisor = max(chroma, 1e-6);
    var sector = (rgb.g - rgb.b) / divisor;
    if value == rgb.g {
        sector = 2.0 + (rgb.b - rgb.r) / divisor;
    } else if value == rgb.b {
        sector = 4.0 + (rgb.r - rgb.g) / divisor;
    }
    let hue = sector / 6.0 + material_parameters.hue_shift;
    let sat = saturate(chroma / max(value, 1e-6) * material_parameters.saturation_scale);
    let wheel = fract(vec3f(hue) + vec3f(0.0, 2.0 / 3.0, 1.0 / 3.0));
    let primary = saturate(abs(wheel * 6.0 - vec3f(3.0)) - vec3f(1.0));
    let shifted = mix(vec3f(1.0), primary, sat) * value * material_parameters.value_scale;
    return vec4f(shifted, sampled.a) * tint;
}
