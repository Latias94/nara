import package::core::math::PI;

// The red channel encodes sunlight transmittance, with one representing clear sky.
fn cloud_shadow_visibility(map: texture_2d<f32>, linear_clamp: sampler, bounds: vec4f, world_xz: vec2f) -> f32 {
    if bounds.w <= 0.0 {
        return 1.0;
    }
    let uv = (world_xz - bounds.xy) * bounds.z;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return 1.0;
    }
    let transmittance = clamp(textureSampleLevel(map, linear_clamp, uv, 0.0).r, 0.0, 1.0);
    return mix(1.0, transmittance, bounds.w);
}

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
    world_to_clip: mat4x4f, clip_w: f32, ndc: vec3f, extent: vec2f, world_dx: vec3f, world_dy: vec3f, limit: f32,
) -> vec2f {
    let clip_dx = world_to_clip * vec4f(world_dx, 0.0);
    let clip_dy = world_to_clip * vec4f(world_dy, 0.0);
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

struct DirectionalCascades {
    matrices: array<mat4x4f, 3>,
    splits: vec4f,
    texel_sizes: vec4f,
    inverse_depth_spans: vec4f,
    depth_axis: vec4f,
    bias_radius: vec4f,
}

fn sample_cascade(
    map: texture_depth_2d_array, compare: sampler_comparison, csm: DirectionalCascades,
    cascade: u32, world: vec3f, offset_normal: vec3f, rotation: f32,
    world_dx: vec3f, world_dy: vec3f, taps: u32,
) -> f32 {
    let texel = csm.texel_sizes[cascade];
    let receiver = world + offset_normal * (0.6 * csm.bias_radius.y * texel);
    let world_to_clip = csm.matrices[cascade];
    let clip = world_to_clip * vec4(receiver, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if any(uv < vec2(0.0)) || any(uv > vec2(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return 1.0;
    }
    let extent = vec2f(textureDimensions(map));
    let depth_per_texel = texel * csm.inverse_depth_spans[cascade];
    let slope = receiver_plane_slope(world_to_clip, clip.w, ndc, extent, world_dx, world_dy, 4.0 * depth_per_texel);
    let bias = 0.1 * csm.bias_radius.x * depth_per_texel + comparison_footprint_bias(slope);
    var visibility = 0.0;
    for (var tap = 0u; tap < taps; tap += 1u) {
        let offset = select(vec2f(0.0), shadow_sample_offset(tap, taps, rotation, csm.bias_radius.z), taps > 1u);
        let sample_uv = uv + offset / extent;
        let depth = clamp(ndc.z + bias + dot(offset, slope), 0.0, 1.0);
        visibility += textureSampleCompareLevel(map, compare, sample_uv, i32(cascade), depth);
    }
    return visibility / f32(taps);
}

fn directional_visibility(
    map: texture_depth_2d_array, compare: sampler_comparison, csm: DirectionalCascades,
    world: vec3f, geometric: vec3f, light: vec3f, rotation: f32,
    world_dx: vec3f, world_dy: vec3f, taps: u32,
) -> f32 {
    let depth = dot(vec4(world, 1.0), csm.depth_axis);
    let splits = csm.splits;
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
    let current = sample_cascade(map, compare, csm, cascade, world, offset_normal, rotation, world_dx, world_dy, taps);
    if depth <= start {
        return current;
    }
    var next = 1.0;
    if cascade < 2u {
        next = sample_cascade(map, compare, csm, cascade + 1u, world, offset_normal, rotation, world_dx, world_dy, taps);
    }
    return mix(current, next, smoothstep(start, end, depth));
}

// Procedural hemisphere fallback shared by stock and extension shaders.
fn hemisphere_radiance(horizon: vec3f, zenith: vec3f, direction: vec3f) -> vec3f {
    return mix(horizon, zenith, clamp(direction.y, 0.0, 1.0));
}
