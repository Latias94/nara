fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    let wrapped = clamp((dot(input.world_normal, input.light_direction) + 0.35) / 1.35, 0.0, 1.0);
    let rim = 0.12 * step(0.72, 1.0 - max(dot(input.world_normal, input.view_direction), 0.0));
    let visibility = vec3f(input.shadow_visibility);
    let lavender = vec3f(0.27, 0.12, 0.51);
    let is_sun_shadow = input.light_kind == 0u && input.shadow_visibility < 0.5;
    let tint = select(visibility, lavender, is_sun_shadow);
    let diffuse = input.light_radiance * tint * input.base_color * (0.42 * wrapped + rim);
    return DirectLightingOutput(diffuse, 0.6 * input.stock_specular);
}
