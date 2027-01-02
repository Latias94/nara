import package::pbr::froxel_lut::{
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

fn nara_surface_fog_boundary_weighted(low: vec2i, high: vec2i, w: vec4f, slice: i32) -> vec4f {
    return textureLoad(nara_surface_fog_lut, vec3i(low, slice)) * w.x
        + textureLoad(nara_surface_fog_lut, vec3i(high.x, low.y, slice)) * w.y
        + textureLoad(nara_surface_fog_lut, vec3i(low.x, high.y, slice)) * w.z
        + textureLoad(nara_surface_fog_lut, vec3i(high, slice)) * w.w;
}

fn nara_surface_sample_fog(uv: vec2f, depth: f32, range: vec4f) -> nara_surface_Medium {
    if nara_surface_skip_froxel(range, depth) { return nara_surface_vacuum(); }
    let medium = nara_surface_view.atmosphere;
    let size = nara_surface_grid(textureDimensions(nara_surface_fog_lut), medium);
    if size.z == 0u { return nara_surface_vacuum(); }
    let coords = nara_surface_froxel_coords(size, uv, depth, range);
    let fx = coords.frac.x;
    let fy = coords.frac.y;
    var weights = vec4f((1.0 - fx) * (1.0 - fy), fx * (1.0 - fy), (1.0 - fx) * fy, fx * fy);
    var pixel_medium = medium;
    var is_dry_straddle = false;
    if medium.horizon.w > 1.5 {
        let ext_slice = i32(size.z) + 1;
        let e00 = textureLoad(nara_surface_fog_lut, vec3i(coords.low, ext_slice));
        let e10 = textureLoad(nara_surface_fog_lut, vec3i(coords.high.x, coords.low.y, ext_slice));
        let e01 = textureLoad(nara_surface_fog_lut, vec3i(coords.low.x, coords.high.y, ext_slice));
        let e11 = textureLoad(nara_surface_fog_lut, vec3i(coords.high, ext_slice));
        let pick_x = fx >= 0.5;
        let pick_y = fy >= 0.5;
        let col_ext = select(select(e00, e10, pick_x), select(e01, e11, pick_x), pick_y);
        let target_wet = col_ext.a > 0.5;
        let match_mask = vec4f(
            select(0.0, 1.0, (e00.a > 0.5) == target_wet),
            select(0.0, 1.0, (e10.a > 0.5) == target_wet),
            select(0.0, 1.0, (e01.a > 0.5) == target_wet),
            select(0.0, 1.0, (e11.a > 0.5) == target_wet),
        );
        let masked = weights * match_mask;
        let total = masked.x + masked.y + masked.z + masked.w;
        let fallback = vec4f(
            select(0.0, 1.0, !pick_x && !pick_y),
            select(0.0, 1.0, pick_x && !pick_y),
            select(0.0, 1.0, !pick_x && pick_y),
            select(0.0, 1.0, pick_x && pick_y),
        );
        weights = select(fallback, masked / max(total, 1e-6), total > 1e-5);
        pixel_medium = nara_surface_column_medium(medium, col_ext);
        is_dry_straddle = !target_wet;
    }
    let back = nara_surface_fog_boundary_weighted(coords.low, coords.high, weights, coords.slice);
    var source = vec4f(0.0);
    if medium.horizon.w > 0.0 {
        source = nara_surface_fog_boundary_weighted(coords.low, coords.high, weights, i32(size.z));
    }
    if is_dry_straddle && source.a <= 1e-5 {
        pixel_medium.horizon.w = 0.0;
        source = vec4f(0.0);
    }
    var front = vec4f(0.0);
    if coords.slice > 0 && depth < range.y {
        front = nara_surface_fog_boundary_weighted(coords.low, coords.high, weights, coords.slice - 1);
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
