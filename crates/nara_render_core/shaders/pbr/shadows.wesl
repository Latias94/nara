import package::pbr::bindings::{
    Light, SPOT, local_shadow_atlas, local_shadow_tiles, shadow_map, shadow_sampler, view,
};

fn sample_cascade(cascade: u32, world: vec3<f32>, offset_normal: vec3<f32>) -> f32 {
    let texel = view.shadow_texel_sizes[cascade];
    let receiver = world + offset_normal * (0.6 * texel);
    let clip = view.shadow_matrices[cascade] * vec4(receiver, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if any(uv < vec2(0.0)) || any(uv > vec2(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return 1.0;
    }
    let bias = 0.1 * texel * view.shadow_inverse_depth_spans[cascade];
    return textureSampleCompareLevel(shadow_map, shadow_sampler, uv, i32(cascade), ndc.z + bias);
}

fn directional_shadow(world: vec3<f32>, geometric: vec3<f32>, light: vec3<f32>) -> f32 {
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
    let start = mix(end, previous, 0.10);
    // Keep the receiver offset on the visible side at a smooth-shaded terminator.
    let no_l = clamp(dot(geometric, light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    let offset_normal = geometric * grazing;
    let current = sample_cascade(cascade, world, offset_normal);
    if depth <= start {
        return current;
    }
    var next = 1.0;
    if cascade < 2u {
        next = sample_cascade(cascade + 1u, world, offset_normal);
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

fn local_shadow(light: Light, world: vec3<f32>, geometric: vec3<f32>, to_light: vec3<f32>) -> f32 {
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
    let receiver = tile.world_to_clip * vec4(world, 1.0);
    if receiver.w <= 0.0 {
        return 1.0;
    }
    let clip_x = vec3(tile.world_to_clip[0].x, tile.world_to_clip[1].x, tile.world_to_clip[2].x);
    let world_texel = (receiver.w / f32(tile.atlas_rect.z)) * (2.0 / length(clip_x));
    let no_l = clamp(dot(geometric, to_light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    let offset = tile.world_to_clip * vec4(geometric * (0.3 * world_texel * grazing), 0.0);
    let clip = receiver + offset;
    if clip.w <= 0.0 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) > vec2(clip.w)) {
        return 1.0;
    }
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let size = vec2<f32>(tile.atlas_rect.zw);
    // Leave half a texel of headroom beyond the bilinear footprint, even after normalization.
    let texel = vec2<f32>(tile.atlas_rect.xy) + clamp(uv * size, vec2(1.0), size - vec2(1.0));
    let atlas_uv = texel / vec2<f32>(textureDimensions(local_shadow_atlas));
    let bias = ndc.z * 0.0001 + 0.0000001;
    return textureSampleCompareLevel(local_shadow_atlas, shadow_sampler, atlas_uv, ndc.z + bias);
}
