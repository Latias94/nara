// Check the float exponent before the output is clamped to unorm for GPU readback.
fn water_surface(input: WaterSurfaceInput) -> vec3f {
    // Expand packed Metal float3 fields before reinterpreting their bits.
    let exponent = vec4u(0x7f800000u);
    let color_ok = all((bitcast<vec4u>(vec4f(input.base_color, 0.0)) & exponent) != exponent);
    let normal_ok = all((bitcast<vec4u>(vec4f(input.normal, 0.0)) & exponent) != exponent);
    return select(vec3f(1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0), color_ok && normal_ok);
}
