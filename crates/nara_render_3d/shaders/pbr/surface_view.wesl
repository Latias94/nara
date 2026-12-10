struct nara_surface_View {
    world_to_view_normal: mat3x3f,
    fog_range: vec4f,
    viewport: vec4f,
};

@group(0) @binding(21) var nara_surface_fog_lut: texture_storage_3d<rgba16float, read>;
@group(0) @binding(22) var<uniform> nara_surface_view: nara_surface_View;

fn nara_surface_fog(input: Varyings) -> vec4f {
    let range = nara_surface_view.fog_range;
    if range.w <= 0.0 {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let viewport = nara_surface_view.viewport;
    let uv = (input.position.xy - viewport.xy) / viewport.zw;
    let axis = normalize(vec3f(
        view.world_to_clip[0].w - view.world_to_clip[0].z,
        view.world_to_clip[1].w - view.world_to_clip[1].z,
        view.world_to_clip[2].w - view.world_to_clip[2].z,
    ));
    return nara_surface_sample_fog(nara_surface_fog_lut, uv, dot(input.relative, axis), range);
}

// Transparent mesh entry points.
fn nara_surface_blended_color(input: Varyings, front: bool) -> vec4f {
    let color = blended_color(input, front);
    let fog = nara_surface_fog(input);
    return vec4f(color.rgb * fog.a + fog.rgb * (color.a * view.fog.near_center.w), color.a);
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
