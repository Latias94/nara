fn nara_surface_shading_normal(input: Varyings, gradients: MaterialGradients, surface: SurfaceOverrideOutput) -> vec4f {
    let geometric = geometric_normal(gradients);
    let toward_camera = unit(select(-view.forward.xyz, -input.relative, view.eye.w != 0.0), geometric);
    let normal = unit(surface.world_normal, geometric);
    let facing = faceForward(normal, -toward_camera, normal);
    return vec4f(normalize(nara_surface_view.world_to_view_normal * facing), 1.0);
}
