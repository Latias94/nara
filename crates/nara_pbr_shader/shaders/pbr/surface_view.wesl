import package::core::math::unit;
import package::pbr::bindings::view;
import package::pbr::froxel_lut::{
    nara_surface_froxel_bilerp,
    nara_surface_froxel_combine,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};
import package::pbr::vertex::Varyings;

struct nara_surface_View {
    world_to_view_normal: mat3x3f,
    fog_range: vec4f,
    viewport: vec4f,
};

@group(0) @binding(21) var nara_surface_fog_lut: texture_storage_3d<rgba16float, read>;
@group(0) @binding(22) var<uniform> nara_surface_view: nara_surface_View;

fn nara_surface_fog_boundary(low: vec2i, high: vec2i, f: vec2f, slice: i32) -> vec4f {
    return nara_surface_froxel_bilerp(
        textureLoad(nara_surface_fog_lut, vec3i(low, slice)),
        textureLoad(nara_surface_fog_lut, vec3i(high.x, low.y, slice)),
        textureLoad(nara_surface_fog_lut, vec3i(low.x, high.y, slice)),
        textureLoad(nara_surface_fog_lut, vec3i(high, slice)),
        f,
    );
}

fn nara_surface_sample_fog(uv: vec2f, depth: f32, range: vec4f) -> vec4f {
    if nara_surface_skip_froxel(range, depth) {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let coords = nara_surface_froxel_coords(textureDimensions(nara_surface_fog_lut), uv, depth, range);
    let back = nara_surface_fog_boundary(coords.low, coords.high, coords.frac, coords.slice);
    if coords.distance >= range.y {
        return vec4f(back.rgb, exp(-back.a));
    }
    var front = vec4f(0.0);
    if coords.slice > 0 {
        front = nara_surface_fog_boundary(coords.low, coords.high, coords.frac, coords.slice - 1);
    }
    return nara_surface_froxel_combine(front, back, coords, range);
}

fn nara_surface_fog(input: Varyings) -> vec4f {
    let range = nara_surface_view.fog_range;
    if range.w <= 0.0 {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let viewport = nara_surface_view.viewport;
    let uv = (input.position.xy - viewport.xy) / viewport.zw;
    let axis = unit(vec3f(
        view.world_to_clip[0].w - view.world_to_clip[0].z,
        view.world_to_clip[1].w - view.world_to_clip[1].z,
        view.world_to_clip[2].w - view.world_to_clip[2].z,
    ), view.forward.xyz);
    return nara_surface_sample_fog(uv, dot(input.relative - view.fog.near_center.xyz, axis), range);
}
