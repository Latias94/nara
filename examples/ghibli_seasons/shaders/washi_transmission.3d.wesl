// Red carries freedom to move. The hanging edge and rigid shoji frames have zero travel.
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let wind = input.wind_direction_speed;
    let phase = input.wind_motion.x * 6.283185 + input.world_position.x * 0.72;
    let edge = input.color.r * input.uv0.y;
    let ripple = sin(phase * 2.0 + input.uv0.x * 7.0 + edge * 2.7);
    let travel = edge * clamp(wind.z * 0.32, 0.0, 1.0) * (0.07 + 0.045 * sin(phase) + 0.032 * ripple);
    return VertexDisplacement(vec3f(wind.x, 0.14, wind.y) * travel, input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let warm = material_parameters.weather.w * material_parameters.tint.w;
    let paper = input.base_color.rgb * material_parameters.tint.rgb;
    let glow = warm * paper * vec3f(1.0, 0.45, 0.125);
    return SurfaceOverrideOutput(vec4f(paper, 1.0), input.world_normal, 0.0, input.roughness, input.ao, glow, input.alpha_cutoff);
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    let back = clamp((0.32 - dot(input.world_normal, input.light_direction)) / 1.32, 0.0, 1.0);
    let fibers = input.base_color * vec3f(1.0, 0.77, 0.51) * (0.26 * back);
    return DirectLightingOutput(input.stock_diffuse + fibers * input.light_radiance * input.shadow_visibility, input.stock_specular * 0.28);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let drift = input.world_normal.xy * 0.0015;
    let a = clamp_scene_color_uv(input.screen_uv + drift);
    let b = clamp_scene_color_uv(input.screen_uv - drift);
    let light = textureSampleLevel(scene_color_image, scene_color_sampler, a, 0.0).rgb
        + textureSampleLevel(scene_color_image, scene_color_sampler, b, 0.0).rgb;
    return mix(input.shaded_color, light * input.base_color * 0.5, material_parameters.surface.x);
}

