import package::core::math::unit;

// Check exponent bits before floating-point operations that assume finite inputs.
fn finite_scalar(value: f32, fallback: f32) -> f32 {
    return select(value, fallback, (bitcast<u32>(value) & 0x7f800000u) == 0x7f800000u);
}

fn finite_rgb(value: vec3f, fallback: vec3f) -> vec3f {
    let exponent = bitcast<vec3u>(value) & vec3u(0x7f800000u);
    return select(value, fallback, exponent == vec3u(0x7f800000u));
}

fn surface_normal(value: vec3f, fallback: vec3f) -> vec3f {
    if any((bitcast<vec3u>(value) & vec3u(0x7f800000u)) == vec3u(0x7f800000u)) {
        return fallback;
    }
    return unit(value, fallback);
}

// Zero denotes a perfect dielectric reflector in the material ABI.
fn surface_ior(value: f32) -> f32 {
    let ior = finite_scalar(value, 1.5);
    return select(max(ior, 1.0), 0.0, ior == 0.0);
}

fn surface_roughness(value: f32) -> f32 {
    return clamp(finite_scalar(value, 1.0), 0.045, 1.0);
}

// Finalize only after exposure, coverage and any straight-alpha conversion.
fn hdr_output(color: vec3f) -> vec3f {
    let rgb = finite_rgb(color, vec3f(0.0));
    let saturated = select(rgb, vec3f(65504.0), bitcast<vec3u>(color) == vec3u(0x7f800000u));
    return clamp(saturated, vec3f(0.0), vec3f(65504.0));
}
