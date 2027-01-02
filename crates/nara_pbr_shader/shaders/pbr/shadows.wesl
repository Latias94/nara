import package::pbr::bindings::{
    Light, LocalShadowTile, SPOT, local_shadow_atlas, local_shadow_tiles, shadow_map, shadow_sampler, view,
};
import package::pbr::view_lighting::{DirectionalCascades, directional_visibility,
    shadow_sample_offset, receiver_plane_slope, comparison_footprint_bias};
import package::pbr::fragment::MaterialGradients;

fn directional_shadow(
    world: vec3f, geometric: vec3f, light: vec3f, rotation: f32, settings: vec3f, g: MaterialGradients,
) -> f32 {
    return directional_shadow_filtered(world, geometric, light, rotation, settings, g.dx, g.dy, 16u);
}

fn directional_shadow_single(world: vec3f, light: vec3f, settings: vec3f) -> f32 {
    return directional_shadow_filtered(world, vec3f(0.0), light, 0.0, settings, vec3f(0.0), vec3f(0.0), 1u);
}

fn directional_shadow_filtered(world: vec3f, geometric: vec3f, light: vec3f, rotation: f32,
    settings: vec3f, dx: vec3f, dy: vec3f, taps: u32) -> f32 {
    let csm = DirectionalCascades(view.shadow_matrices, view.shadow_splits, view.shadow_texel_sizes,
        view.shadow_inverse_depth_spans, view.shadow_depth_axis, vec4f(settings, view.camera_world_origin.w));
    return directional_visibility(shadow_map, shadow_sampler, csm, world, geometric, light,
        rotation, dx, dy, taps);
}

// The axis and sign order matches the six consecutive projections in local_shadows.rs.
fn point_shadow_face(delta: vec3<f32>) -> u32 {
    let axis = abs(delta);
    if axis.x >= max(axis.y, axis.z) {
        return select(1u, 0u, delta.x >= 0.0);
    }
    if axis.y >= axis.z {
        return select(3u, 2u, delta.y >= 0.0);
    }
    return select(5u, 4u, delta.z >= 0.0);
}

fn local_shadow(
    light: Light, world: vec3f, geometric: vec3f, to_light: vec3f, rotation: f32, g: MaterialGradients,
) -> f32 {
    return local_visibility(light, world, geometric, to_light, rotation, g.dx, g.dy, false);
}

fn local_shadow_single(light: Light, world: vec3f) -> f32 {
    return local_visibility(light, world, vec3f(0.0), vec3f(0.0), 0.0, vec3f(0.0), vec3f(0.0), true);
}

fn local_visibility(
    light: Light, world: vec3f, geometric: vec3f, to_light: vec3f, rotation: f32,
    dx: vec3f, dy: vec3f, single: bool,
) -> f32 {
    var index = light.shadow_base - 1u;
    if light.kind != SPOT {
        index += point_shadow_face(world - light.position_range.xyz);
    }
    if index >= arrayLength(&local_shadow_tiles) {
        return 1.0;
    }
    let tile = local_shadow_tiles[index];
    return sample_local_shadow(local_shadow_atlas, shadow_sampler, tile, light, world, geometric,
        to_light, rotation, dx, dy, single);
}

// Both the stock mesh and scene lighting extension bind the same tile ABI,
// with different resource groups. Only lookup depends on the binding group.
fn sample_local_shadow(atlas: texture_depth_2d, comparison: sampler_comparison, tile: LocalShadowTile,
    light: Light, world: vec3f, geometric: vec3f, to_light: vec3f, rotation: f32,
    dx: vec3f, dy: vec3f, single: bool,
) -> f32 {
    if any(tile.atlas_rect.zw == vec2u(0u)) {
        return 1.0;
    }
    let world_to_clip = tile.world_to_clip;
    let receiver = world_to_clip * vec4(world, 1.0);
    if receiver.w <= 0.0 {
        return 1.0;
    }
    let clip_x = vec3f(world_to_clip[0].x, world_to_clip[1].x, world_to_clip[2].x);
    let size = vec2f(tile.atlas_rect.zw);
    let scale = length(clip_x);
    if !(scale > 1e-12) { return 1.0; }
    let inset = min(vec2f(0.55), 0.5 * size);
    let world_texel = (receiver.w / size.x) * (2.0 / scale);
    let no_l = clamp(dot(geometric, to_light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    var offset_normal = geometric;
    if light.kind == SPOT {
        // Keep clip W fixed so wide cones cannot magnify the offset near the tile edge.
        let axis = light.direction_outer.xyz;
        offset_normal -= axis * dot(offset_normal, axis);
    }
    let settings = light.shadow_filter.xyz;
    let offset = world_to_clip * vec4(offset_normal * (0.3 * settings.y * world_texel * grazing), 0.0);
    let clip = receiver + offset;
    if clip.w <= 1e-12 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) > vec2(clip.w)) {
        return 1.0;
    }
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let origin = vec2f(tile.atlas_rect.xy);
    let atlas_size = vec2f(textureDimensions(atlas));
    let sample_center = uv * size;
    let depth_bias = settings.x * (ndc.z * 0.0001 + 0.0000001);
    if single {
        // A point in the medium has no receiver plane. Keep the bilinear footprint inside its tile.
        let texel = clamp(sample_center, inset, size - inset);
        return textureSampleCompareLevel(atlas, comparison,
            (origin + texel) / atlas_size, clamp(ndc.z + depth_bias, 0.0, 1.0));
    }
    let clip_z = vec3f(world_to_clip[0].z, world_to_clip[1].z, world_to_clip[2].z);
    // Reverse-Z perspective depth is B/W - A, with A equal to the length of clip Z's spatial row.
    let depth_per_texel = (ndc.z + length(clip_z)) * (world_texel / clip.w);
    let slope = receiver_plane_slope(world_to_clip, clip.w, ndc, size, dx, dy, min(4.0 * depth_per_texel, 0.25));
    let bias = depth_bias + comparison_footprint_bias(slope);
    var visibility = 0.0;
    for (var tap = 0u; tap < 9u; tap += 1u) {
        // Keep the entire bilinear footprint inside this tile, even at point-face seams.
        let texel = clamp(sample_center + shadow_sample_offset(tap, 9u, rotation, settings.z), inset, size - inset);
        let atlas_uv = (origin + texel) / atlas_size;
        let depth = clamp(ndc.z + bias + dot(texel - sample_center, slope), 0.0, 1.0);
        visibility += textureSampleCompareLevel(atlas, comparison, atlas_uv, depth);
    }
    return visibility / 9.0;
}
