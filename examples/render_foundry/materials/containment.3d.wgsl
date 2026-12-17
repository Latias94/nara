fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let uv = input.uv0;
    let p = (uv - 0.5) * vec2f(5.0, 6.062178);
    let pitch = vec2f(1.0, 1.7320508);
    let a = p - pitch * round(p / pitch);
    let staggered = p - 0.5 * pitch;
    let b = staggered - pitch * round(staggered / pitch);
    let cell = abs(select(b, a, dot(a, a) < dot(b, b)));
    let aperture = max(cell.x, dot(cell, vec2f(0.5, 0.8660254)));
    let border = 0.5 - max(abs(uv.x - 0.5), abs(uv.y - 0.5));
    let rail = 1.0 - step(0.036, border);
    let alpha = max(rail, step(0.407, aperture));
    let lip = 1.0 - smoothstep(0.411, 0.462, aperture);
    let glow = vec3f(0.04, 0.63, 0.76) * (0.28 + 0.85 * max(lip, rail));
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, alpha), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive + glow, input.alpha_cutoff);
}
