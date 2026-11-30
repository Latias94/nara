import package::pbr::bindings::{
    Light, SPOT, local_shadow_atlas, local_shadow_tiles, shadow_map, shadow_sampler, view,
};
import package::core::math::PI;

// A 1.4 texel radius leaves room for the half-texel comparison footprint in the overscan.
const SHADOW_FILTER_RADIUS: f32 = 1.4;
const GOLDEN_ANGLE: f32 = 2.39996323;

fn shadow_rotation(pixel: vec2f) -> f32 {
    let noise = fract(52.9829189 * fract(dot(floor(pixel), vec2f(0.06711056, 0.00583715))));
    return noise * (2.0 * PI);
}

fn shadow_sample_offset(tap: u32, count: u32, rotation: f32) -> vec2f {
    let radius = SHADOW_FILTER_RADIUS * sqrt((f32(tap) + 0.5) / f32(count));
    let angle = f32(tap) * GOLDEN_ANGLE + rotation;
    return radius * vec2f(cos(angle), sin(angle));
}

fn sample_cascade(cascade: u32, world: vec3<f32>, offset_normal: vec3<f32>, rotation: f32) -> f32 {
    let texel = view.shadow_texel_sizes[cascade];
    let receiver = world + offset_normal * (0.6 * texel);
    let clip = view.shadow_matrices[cascade] * vec4(receiver, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if any(uv < vec2(0.0)) || any(uv > vec2(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return 1.0;
    }
    let bias = 0.1 * texel * view.shadow_inverse_depth_spans[cascade];
    let extent = vec2f(textureDimensions(shadow_map));
    var visibility = 0.0;
    for (var tap = 0u; tap < 16u; tap += 1u) {
        let sample_uv = uv + shadow_sample_offset(tap, 16u, rotation) / extent;
        visibility += textureSampleCompareLevel(shadow_map, shadow_sampler, sample_uv, i32(cascade), ndc.z + bias);
    }
    return visibility / 16.0;
}

fn directional_shadow(world: vec3<f32>, geometric: vec3<f32>, light: vec3<f32>, rotation: f32) -> f32 {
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
    let current = sample_cascade(cascade, world, offset_normal, rotation);
    if depth <= start {
        return current;
    }
    var next = 1.0;
    if cascade < 2u {
        next = sample_cascade(cascade + 1u, world, offset_normal, rotation);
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

fn local_shadow(light: Light, world: vec3<f32>, geometric: vec3<f32>, to_light: vec3<f32>, rotation: f32) -> f32 {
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
    let origin = vec2f(tile.atlas_rect.xy);
    let atlas_size = vec2f(textureDimensions(local_shadow_atlas));
    let sample_center = uv * size;
    let bias = ndc.z * 0.0001 + 0.0000001;
    var visibility = 0.0;
    for (var tap = 0u; tap < 9u; tap += 1u) {
        // Keep the entire bilinear footprint inside this tile, even at point-face seams.
        let texel = clamp(sample_center + shadow_sample_offset(tap, 9u, rotation), vec2f(0.55), size - vec2f(0.55));
        let atlas_uv = (origin + texel) / atlas_size;
        visibility += textureSampleCompareLevel(local_shadow_atlas, shadow_sampler, atlas_uv, ndc.z + bias);
    }
    return visibility / 9.0;
}
