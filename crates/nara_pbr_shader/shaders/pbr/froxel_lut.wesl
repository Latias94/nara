// Each slice holds cumulative in-scattering and optical depth at its far boundary.
fn nara_surface_slice_depth(range: vec4f, slices: f32, slice: f32) -> f32 {
    return range.x * exp(pow(saturate(slice / max(slices, 1.0)), max(range.z, 1e-6)) * range.w);
}

fn nara_surface_depth_slice(range: vec4f, slices: f32, depth: f32) -> f32 {
    let normalized = clamp(log(max(depth, 1e-12) / max(range.x, 1e-12)) / max(range.w, 1e-6), 0.0, 1.0);
    return slices * pow(normalized, 1.0 / max(range.z, 1e-6));
}

// Keep storage-texture sampling in the module declaring the global binding:
// naga 30.0.2 MSL writer panics when a `texture_storage_*` is passed as a WGSL function parameter.
struct nara_surface_FroxelCoords {
    low: vec2i,
    high: vec2i,
    frac: vec2f,
    slice: i32,
    distance: f32,
    slices: f32,
};

// Bypass sampling before computing logarithmic coordinates for a disabled volume.
fn nara_surface_skip_froxel(range: vec4f, depth: f32) -> bool {
    return range.x <= 0.0 || range.y <= range.x || range.z <= 0.0 || range.w <= 0.0 || depth <= range.x;
}

fn nara_surface_froxel_coords(
    dimensions: vec3u,
    uv: vec2f,
    depth: f32,
    range: vec4f,
) -> nara_surface_FroxelCoords {
    let size = max(vec2f(dimensions.xy), vec2f(1.0));
    let xy = clamp(uv * size - 0.5, vec2f(0.0), size - 1.0);
    let low = vec2i(floor(xy));
    let high = min(low + 1, vec2i(size) - 1);
    let slices = max(f32(dimensions.z), 1.0);
    let distance = min(depth, range.y);
    let slice = min(i32(nara_surface_depth_slice(range, slices, distance)), i32(slices) - 1);
    return nara_surface_FroxelCoords(low, high, fract(xy), slice, distance, slices);
}

fn nara_surface_froxel_bilerp(a: vec4f, b: vec4f, c: vec4f, d: vec4f, f: vec2f) -> vec4f {
    return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

fn nara_surface_froxel_combine(
    front: vec4f,
    back: vec4f,
    coords: nara_surface_FroxelCoords,
    range: vec4f,
) -> vec4f {
    if coords.distance >= range.y {
        return vec4f(back.rgb, exp(-back.a));
    }
    let z0 = nara_surface_slice_depth(range, coords.slices, f32(coords.slice));
    let z1 = nara_surface_slice_depth(range, coords.slices, f32(coords.slice + 1));
    let fraction = clamp((coords.distance - z0) / max(z1 - z0, 1.0e-8), 0.0, 1.0);
    let optical_depth = max(back.a - front.a, 0.0);
    var weight = fraction;
    if optical_depth > 1.0e-3 {
        weight = (1.0 - exp(-fraction * optical_depth)) / (1.0 - exp(-optical_depth));
    }
    return vec4f(mix(front.rgb, back.rgb, weight), exp(-(front.a + fraction * optical_depth)));
}
