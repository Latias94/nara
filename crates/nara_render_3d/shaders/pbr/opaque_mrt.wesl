// All outputs share one material evaluation, including parallax, alpha and LOD coverage.
struct nara_motion_outputs {
    @location(0) color: vec4f,
    @if(NORMAL) @location(1) normal: vec4f,
    @if(NORMAL && VELOCITY) @location(2) velocity: vec4f,
    @if(!NORMAL && VELOCITY) @location(1) velocity: vec4f,
};

@if(VELOCITY) alias nara_motion_input = nara_motion_varyings;
@else alias nara_motion_input = Varyings;

fn nara_motion_shade(data: nara_motion_input, front: bool, masked: bool, dithered: bool) -> nara_motion_outputs {
    @if(VELOCITY) let input = nara_motion_coverage(data);
    @else let input = data;
    let g = material_gradients(input);
    let draw = draws[input.draw_surface.x];
    let surface_index = input.draw_surface.y & SURFACE_MASK;
    let mapped = material_varyings(input, surface_index, g, front);
    let surface = lit_material_surface(mapped, input.uv, surface_index, g, front);
    if masked { clip_alpha(surface); }
    if dithered { clip_lod(input); }
    var out: nara_motion_outputs;
    out.color = vec4f(shade(mapped, input.uv, surface_index, surface, g, front, (draw.flags & USES_SCENE_COLOR) == 0u), 1.0);
    @if(NORMAL) out.normal = nara_surface_shading_normal(input, g, surface);
    @if(VELOCITY) out.velocity = nara_motion_velocity(data);
    return out;
}

@fragment
fn nara_motion_mrt_fs_opaque(input: nara_motion_input, @builtin(front_facing) front: bool) -> nara_motion_outputs {
    return nara_motion_shade(input, front, false, false);
}

@fragment
fn nara_motion_mrt_fs_mask(input: nara_motion_input, @builtin(front_facing) front: bool) -> nara_motion_outputs {
    return nara_motion_shade(input, front, true, false);
}

@fragment
fn nara_motion_mrt_fs_opaque_lod(input: nara_motion_input, @builtin(front_facing) front: bool) -> nara_motion_outputs {
    return nara_motion_shade(input, front, false, true);
}

@fragment
fn nara_motion_mrt_fs_mask_lod(input: nara_motion_input, @builtin(front_facing) front: bool) -> nara_motion_outputs {
    return nara_motion_shade(input, front, true, true);
}
