import package::pbr::bindings::{
    Light, SPOT, local_shadow_atlas, local_shadow_tiles, shadow_map, shadow_sampler, view,
};
import package::core::math::PI;
import package::pbr::fragment::MaterialGradients;

const GOLDEN_ANGLE: f32 = 2.39996323;

fn shadow_rotation(pixel: vec2f) -> f32 {
    let noise = fract(52.9829189 * fract(dot(floor(pixel), vec2f(0.06711056, 0.00583715))));
    return noise * (2.0 * PI);
}

fn shadow_sample_offset(tap: u32, count: u32, rotation: f32, softness: f32) -> vec2f {
    let radius = softness * sqrt((f32(tap) + 0.5) / f32(count));
    let angle = f32(tap) * GOLDEN_ANGLE + rotation;
    return radius * vec2f(cos(angle), sin(angle));
}

// Project the world-space derivatives evaluated before light, cascade and face selection.
fn receiver_plane_slope(
    world_to_clip: mat4x4f, clip_w: f32, ndc: vec3f, extent: vec2f, g: MaterialGradients, limit: f32,
) -> vec2f {
    let clip_dx = world_to_clip * vec4f(g.dx, 0.0);
    let clip_dy = world_to_clip * vec4f(g.dy, 0.0);
    // Differentiate the perspective divide and convert XY to shadow texel coordinates.
    let scale = vec3f(0.5 * extent.x, -0.5 * extent.y, 1.0) / clip_w;
    let dx = (clip_dx.xyz - ndc * clip_dx.w) * scale;
    let dy = (clip_dy.xyz - ndc * clip_dy.w) * scale;
    let determinant = dx.x * dy.y - dx.y * dy.x;
    if !(abs(determinant) > max(1e-8, 1e-4 * length(dx.xy) * length(dy.xy))) {
        return vec2f(0.0);
    }
    let slope = (dx.z * vec2f(dy.y, -dy.x) + dy.z * vec2f(-dx.y, dx.x)) / determinant;
    return clamp(slope, vec2f(-limit), vec2f(limit));
}

fn comparison_footprint_bias(slope: vec2f) -> f32 {
    // A bilinear tap shares one reference across four texels. This complements the
    // raster bias of 1.5 times the maximum texel slope when the plane slopes on both axes.
    return 0.5 * max(abs(slope.x), abs(slope.y));
}

fn sample_cascade(
    cascade: u32, world: vec3f, offset_normal: vec3f, rotation: f32, settings: vec3f, g: MaterialGradients,
) -> f32 {
    let texel = view.shadow_texel_sizes[cascade];
    let receiver = world + offset_normal * (0.6 * settings.y * texel);
    let world_to_clip = view.shadow_matrices[cascade];
    let clip = world_to_clip * vec4(receiver, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if any(uv < vec2(0.0)) || any(uv > vec2(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return 1.0;
    }
    let extent = vec2f(textureDimensions(shadow_map));
    let depth_per_texel = texel * view.shadow_inverse_depth_spans[cascade];
    let slope = receiver_plane_slope(world_to_clip, clip.w, ndc, extent, g, 4.0 * depth_per_texel);
    let bias = 0.1 * settings.x * depth_per_texel + comparison_footprint_bias(slope);
    var visibility = 0.0;
    for (var tap = 0u; tap < 16u; tap += 1u) {
        let offset = shadow_sample_offset(tap, 16u, rotation, settings.z);
        let sample_uv = uv + offset / extent;
        let depth = clamp(ndc.z + bias + dot(offset, slope), 0.0, 1.0);
        visibility += textureSampleCompareLevel(shadow_map, shadow_sampler, sample_uv, i32(cascade), depth);
    }
    return visibility / 16.0;
}

fn directional_shadow(
    world: vec3f, geometric: vec3f, light: vec3f, rotation: f32, settings: vec3f, g: MaterialGradients,
) -> f32 {
    let depth = dot(vec4(world, 1.0), view.shadow_depth_axis);
    let splits = view.shadow_splits;
    if depth >= splits.z {
        return 1.0;
    }
    var cascade = 0u;
    if depth > splits.x { cascade = 1u; }
    if depth > splits.y { cascade = 2u; }
    let previous = select(0.0, splits[max(cascade, 1u) - 1u], cascade > 0u);
    let end = splits[cascade];
    let start = mix(end, previous, splits.w);
    // Keep the receiver offset on the visible side at a smooth-shaded terminator.
    let no_l = clamp(dot(geometric, light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    let offset_normal = geometric * grazing;
    let current = sample_cascade(cascade, world, offset_normal, rotation, settings, g);
    if depth <= start {
        return current;
    }
    var next = 1.0;
    if cascade < 2u {
        next = sample_cascade(cascade + 1u, world, offset_normal, rotation, settings, g);
    }
    return mix(current, next, smoothstep(start, end, depth));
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
    var index = light.shadow_base - 1u;
    if light.kind != SPOT {
        index += point_shadow_face(world - light.position_range.xyz);
    }
    if index >= arrayLength(&local_shadow_tiles) {
        return 1.0;
    }
    let tile = local_shadow_tiles[index];
    if tile.atlas_rect.z == 0u {
        return 1.0;
    }
    let world_to_clip = tile.world_to_clip;
    let receiver = world_to_clip * vec4(world, 1.0);
    if receiver.w <= 0.0 {
        return 1.0;
    }
    let clip_x = vec3f(world_to_clip[0].x, world_to_clip[1].x, world_to_clip[2].x);
    let size = vec2f(tile.atlas_rect.zw);
    let world_texel = (receiver.w / size.x) * (2.0 / length(clip_x));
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
    if clip.w <= 0.0 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) > vec2(clip.w)) {
        return 1.0;
    }
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let origin = vec2f(tile.atlas_rect.xy);
    let atlas_size = vec2f(textureDimensions(local_shadow_atlas));
    let sample_center = uv * size;
    let clip_z = vec3f(world_to_clip[0].z, world_to_clip[1].z, world_to_clip[2].z);
    // Reverse-Z perspective depth is B/W - A, with A equal to the length of clip Z's spatial row.
    let depth_per_texel = (ndc.z + length(clip_z)) * (world_texel / clip.w);
    let slope = receiver_plane_slope(world_to_clip, clip.w, ndc, size, g, min(4.0 * depth_per_texel, 0.25));
    let bias = settings.x * (ndc.z * 0.0001 + 0.0000001) + comparison_footprint_bias(slope);
    var visibility = 0.0;
    for (var tap = 0u; tap < 9u; tap += 1u) {
        // Keep the entire bilinear footprint inside this tile, even at point-face seams.
        let texel = clamp(sample_center + shadow_sample_offset(tap, 9u, rotation, settings.z), vec2f(0.55), size - vec2f(0.55));
        let atlas_uv = (origin + texel) / atlas_size;
        let depth = clamp(ndc.z + bias + dot(texel - sample_center, slope), 0.0, 1.0);
        visibility += textureSampleCompareLevel(local_shadow_atlas, shadow_sampler, atlas_uv, depth);
    }
    return visibility / 9.0;
}
