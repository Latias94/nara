fn nara_surface_replay_normal(input: Varyings, front: bool, masked: bool, dithered: bool) -> vec4f {
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let gradients = material_gradients(input);
    let mapped = material_varyings(input, surface_index, gradients, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, gradients, front);
    nara_surface_clip(input, surface, masked, dithered);
    return nara_surface_shading_normal(input, gradients, surface);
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

// Replay only ordered transparency and transmission. OIT uses revealage.
fn nara_surface_reactive(input: Varyings, front: bool, masked: bool, dithered: bool) -> f32 {
    let index = input.draw_surface.y & SURFACE_MASK;
    let gradients = material_gradients(input);
    let mapped = material_varyings(input, index, gradients, front);
    let surface = lit_material_surface(mapped, input.uv, index, gradients, front);
    nara_surface_clip(input, surface, masked, dithered);
    @if(PBR_FULL) return saturate(max(surface.base_color.a, surfaces[index].transmission.x));
    @else return saturate(surface.base_color.a);
}

@fragment
fn nara_surface_fs_reactive(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    return nara_surface_reactive(input, front, false, false);
}

@fragment
fn nara_surface_fs_reactive_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    return nara_surface_reactive(input, front, false, true);
}

@fragment
fn nara_surface_fs_reactive_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    return nara_surface_reactive(input, front, true, false);
}

@fragment
fn nara_surface_fs_reactive_mask_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) f32 {
    return nara_surface_reactive(input, front, true, true);
}
