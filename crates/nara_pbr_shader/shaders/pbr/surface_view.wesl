import package::pbr::froxel_lut::{
    nara_surface_froxel_bilerp,
    nara_surface_Atmosphere, nara_surface_Medium, nara_surface_vacuum,
    nara_surface_column_medium,
    nara_surface_coverage_transmission, nara_surface_grid, nara_surface_aerial_extend,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};
import package::pbr::vertex::Varyings;

struct nara_surface_View {
    world_to_view_normal: mat3x3f,
    atmosphere: nara_surface_Atmosphere,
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

fn nara_surface_sample_fog(uv: vec2f, depth: f32, range: vec4f) -> nara_surface_Medium {
    if nara_surface_skip_froxel(range, depth) { return nara_surface_vacuum(); }
    let medium = nara_surface_view.atmosphere;
    let size = nara_surface_grid(textureDimensions(nara_surface_fog_lut), medium);
    if size.z == 0u { return nara_surface_vacuum(); }
    let coords = nara_surface_froxel_coords(size, uv, depth, range);
    let back = nara_surface_fog_boundary(coords.low, coords.high, coords.frac, coords.slice);
    var source = vec4f(0.0);
    if medium.horizon.w > 0.0 {
        source = nara_surface_fog_boundary(coords.low, coords.high, coords.frac, i32(size.z));
    }
    var front = vec4f(0.0);
    if coords.slice > 0 && depth < range.y {
        front = nara_surface_fog_boundary(coords.low, coords.high, coords.frac, coords.slice - 1);
    }
    var pixel_medium = medium;
    if medium.horizon.w > 1.5 {
        let col_xy = select(coords.low, coords.high, coords.frac >= vec2f(0.5));
        let col_ext = textureLoad(nara_surface_fog_lut, vec3i(col_xy, i32(size.z) + 1));
        pixel_medium = nara_surface_column_medium(medium, col_ext);
    }
    return nara_surface_aerial_extend(pixel_medium, depth, coords, front, back, source, false);
}

fn nara_surface_medium(input: Varyings) -> nara_surface_Medium {
    let range = nara_surface_view.atmosphere.range;
    if range.w <= 0.0 {
        return nara_surface_vacuum();
    }
    let viewport = nara_surface_view.viewport;
    let uv = (input.position.xy - viewport.xy) / viewport.zw;
    let depth = -(nara_surface_view.world_to_view_normal * input.relative).z;
    return nara_surface_sample_fog(uv, depth, range);
}

// SSR reflectance has a single coverage weight.
fn nara_surface_fog(input: Varyings) -> vec4f {
    let result = nara_surface_medium(input);
    return vec4f(result.scatter, nara_surface_coverage_transmission(result));
}
