// Self-contained WESL using the WGSL subset accepted by shipping builds.
fn water_surface(input: WaterSurfaceInput) -> vec3f {
    let p = input.world_pos.xz;
    let phase = dot(p, vec2f(2.5, 3.7)) + sin(p.x * 3.0) + input.time;
    let glow = 0.5 + 0.5 * sin(phase + input.normal.x * 4.0);
    let bands = max(input.custom_params.w, 1.0);
    let tint = input.custom_params.rgb * (0.48 + 0.52 * floor(glow * bands) / bands);
    return mix(input.base_color, tint, 0.92) + vec3f(input.foam_mask);
}
