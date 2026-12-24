// Check the float exponent before the output is clamped to unorm for GPU readback.
fn water_surface(input: WaterSurfaceInput) -> vec3f {
    let exponent = vec3u(0x7f800000u);
    let color_ok = all((bitcast<vec3u>(input.base_color) & exponent) != exponent);
    let normal_ok = all((bitcast<vec3u>(input.normal) & exponent) != exponent);
    return select(vec3f(1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0), color_ok && normal_ok);
}
