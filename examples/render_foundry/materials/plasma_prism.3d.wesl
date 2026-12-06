fn sample_prism_scene(uv: vec2f) -> vec3f {
    return textureSampleLevel(scene_color_image, scene_color_sampler, clamp_scene_color_uv(uv), 0.0).rgb;
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let screen_right = normalize(vec3f(view.world_to_clip[0].x, view.world_to_clip[1].x, view.world_to_clip[2].x));
    let screen_down = -normalize(vec3f(view.world_to_clip[0].y, view.world_to_clip[1].y, view.world_to_clip[2].y));
    let normal = input.world_normal;
    let slope = vec2f(dot(normal, screen_right), dot(normal, screen_down));
    let viewport_span = view.scene_color_bounds.zw - view.scene_color_bounds.xy;
    let offset = slope * vec2f(0.076, 0.095) * viewport_span;
    let uv = input.screen_uv + offset;
    let dispersion = 0.19 * offset + vec2f(0.0017, 0.0) * viewport_span;
    let bent = vec3f(sample_prism_scene(uv + dispersion).r,
        sample_prism_scene(uv).g, sample_prism_scene(uv - dispersion).b);

    let fresnel = pow(1.0 - clamp(dot(normal, input.view_direction), 0.0, 1.0), 3.0);
    let edge = 0.5 - abs(input.uv0.x - 0.5);
    let seam = 1.0 - smoothstep(0.006, 0.025, edge);
    let rim = mix(vec3f(0.08, 0.78, 1.60), vec3f(0.68, 0.22, 1.40), normal.y * 0.5 + 0.5);
    let transmitted = bent * vec3f(0.77, 0.96, 1.08);
    return transmitted * (0.91 - 0.38 * fresnel) + input.shaded_color * (0.13 + 0.35 * fresnel)
        + rim * (0.07 + 0.65 * fresnel + 0.27 * seam);
}
