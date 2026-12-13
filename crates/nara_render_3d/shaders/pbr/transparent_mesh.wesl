fn nara_surface_blended_color(input: Varyings, front: bool) -> vec4f {
    let color = blended_color(input, front);
    let fog = nara_surface_fog(input);
    let fogged = vec4f(color.rgb * fog.a + fog.rgb * (color.a * view.fog.near_center.w), color.a);
    return nara_blend_output(input, fogged);
}

@fragment
fn nara_surface_fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return nara_surface_blended_color(input, front);
}

@fragment
fn nara_surface_fs_blend_lod(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let color = nara_surface_blended_color(input, front);
    clip_lod(input);
    return color;
}
