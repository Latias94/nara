struct FogParameters {
    clip_to_relative: mat4x4f,
    relative_to_prev_clip: mat4x4f,
    viewport: vec4f,
    grid: vec4u, // Dimensions and local volume count.
    view_depth_axis: vec4f,
    prev_depth_axis: vec4f,
    origin_exposure: vec4f,
    distance: vec4f, // Near, far, slice exponent, log(far / near).
    density: vec4f, // Base density, height falloff, relative base height, extinction scale.
    albedo_phase: vec4f,
    ambient_sky: vec4f,
    sky_horizon: vec4f,
    sky_zenith: vec4f,
    emissive: vec4f,
    temporal: vec4f, // Current and previous jitter, history weight, atlas columns.
    cloud_bounds: vec4f,
    cloud_direction: vec4f,
}

const HALF_FLOAT_MAX: f32 = 65504.0;

struct FogRay {
    base: vec3f,
    per_metre: vec3f,
}

fn ndc_from_uv(uv: vec2f) -> vec2f {
    return uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
}

fn uv_from_ndc(ndc: vec2f) -> vec2f {
    return ndc * vec2f(0.5, -0.5) + 0.5;
}

fn froxel_uv(fog: FogParameters, xy: vec2u) -> vec2f {
    return (vec2f(xy) + 0.5) / vec2f(fog.grid.xy);
}

fn fog_ray(fog: FogParameters, uv: vec2f) -> FogRay {
    let ndc = ndc_from_uv(uv);
    let near = fog.clip_to_relative * vec4f(ndc, 1.0, 1.0);
    // A nonzero reverse-Z sample is finite even with an infinite perspective far plane.
    let second = fog.clip_to_relative * vec4f(ndc, 0.5, 1.0);
    let start = near.xyz / near.w;
    let delta = second.xyz / second.w - start;
    let axis = fog.view_depth_axis.xyz;
    let per_metre = delta / dot(delta, axis);
    return FogRay(start - dot(start, axis) * per_metre, per_metre);
}

fn slice_depth(fog: FogParameters, slice: f32) -> f32 {
    let normalized = slice / f32(fog.grid.z);
    return fog.distance.x * exp(pow(normalized, fog.distance.z) * fog.distance.w);
}

fn depth_slice(fog: FogParameters, depth: f32) -> f32 {
    let normalized = clamp(log(depth / fog.distance.x) / fog.distance.w, 0.0, 1.0);
    return f32(fog.grid.z) * pow(normalized, 1.0 / fog.distance.z);
}

fn froxel_position(fog: FogParameters, ray: FogRay, slice: u32) -> vec3f {
    return ray.base + ray.per_metre * slice_depth(fog, f32(slice) + fog.temporal.x);
}

fn atlas_from_froxel(fog: FogParameters, cell: vec3u) -> vec2u {
    let columns = u32(fog.temporal.w);
    return cell.xy + fog.grid.xy * vec2u(cell.z % columns, cell.z / columns);
}

fn froxel_from_atlas(fog: FogParameters, texel: vec2u) -> vec3u {
    let tile = texel / fog.grid.xy;
    return vec3u(texel % fog.grid.xy, tile.x + tile.y * u32(fog.temporal.w));
}
