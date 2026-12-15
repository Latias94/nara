fn nara_surface_blended_color(input: Varyings, front: bool, g: MaterialGradients) -> vec4f {
    let color = blended_color(input, front, g);
    let fog = nara_surface_fog(input);
    let fogged = vec4f(color.rgb * fog.a + fog.rgb * (color.a * view.fog.near_center.w), color.a);
    return nara_blend_output(input, fogged);
}

@fragment
fn nara_surface_fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return nara_surface_blended_color(input, front, g);
}

@fragment
fn nara_surface_fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    clip_lod(input);
    return nara_surface_blended_color(input, front, g);
}
