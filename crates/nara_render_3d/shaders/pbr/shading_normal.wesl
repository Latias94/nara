fn nara_surface_shading_normal(input: Varyings, gradients: MaterialGradients, surface: SurfaceOverrideOutput) -> vec4f {
    let geometric = geometric_normal(gradients);
    let toward = unit(toward_camera(input.relative), geometric);
    let normal = unit(surface.world_normal, geometric);
    let facing = faceForward(normal, -toward, normal);
    return vec4f(normalize(nara_surface_view.world_to_view_normal * facing), 1.0);
}
