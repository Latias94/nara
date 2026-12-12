fn nara_surface_replay_normal(input: Varyings, front: bool, masked: bool, dithered: bool) -> vec4f {
    let stock = surfaces[draws[input.draw_index].surface_index];
    let gradients = material_gradients(input);
    let mapped = material_varyings(input, stock, gradients, front);
    let surface = material_surface(mapped, input.uv, stock, gradients, front);
    nara_surface_clip(input, surface, masked, dithered);
    let geometric = geometric_normal(gradients);
    let toward_camera = unit(select(-view.forward.xyz, -input.relative, view.eye.w != 0.0), geometric);
    let normal = unit(surface.world_normal, geometric);
    let facing = faceForward(normal, -toward_camera, normal);
    return vec4f(normalize(nara_surface_view.world_to_view_normal * facing), 1.0);
}

@fragment
fn nara_surface_fs_normal_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, false, false);
}

@fragment
fn nara_surface_fs_normal_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, true, false);
}

@fragment
fn nara_surface_fs_normal_opaque_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, false, true);
}

@fragment
fn nara_surface_fs_normal_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_replay_normal(input, front, true, true);
}
