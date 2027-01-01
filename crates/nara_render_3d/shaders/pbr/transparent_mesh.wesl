fn nara_surface_blended_color(input: Varyings, color: vec4f) -> vec4f {
    let fog = nara_surface_medium(input);
    let fogged = vec4f(color.rgb * fog.transmission + fog.scatter * (color.a * view.fog.near_center.w), color.a);
    return nara_blend_output(input, fogged);
}

@fragment
fn nara_surface_fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return nara_surface_blended_color(input, blended_color(input, front, g));
}

@fragment
fn nara_surface_fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let g = material_gradients(input);
    return nara_surface_blended_color(input, blended_color_lod(input, front, g));
}
