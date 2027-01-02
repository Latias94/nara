// Matches AtmosphereLut. A disabled view has a zero range and needs no texture loads.
struct nara_surface_Atmosphere {
    range: vec4f,
    extinction: vec4f,
    horizon: vec4f,
    water: vec4f,
}

struct nara_surface_Medium {
    scatter: vec3f,
    transmission: vec3f,
}

fn nara_surface_vacuum() -> nara_surface_Medium {
    return nara_surface_Medium(vec3f(0.0), vec3f(1.0));
}

fn nara_surface_extinction(medium: nara_surface_Atmosphere) -> vec3f {
    return medium.extinction.rgb + medium.extinction.w;
}

// Each slice holds cumulative residual radiance and local opacity at its far boundary.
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
        return vec4f(back.rgb, 1.0 - back.a);
    }
    let z0 = nara_surface_slice_depth(range, coords.slices, f32(coords.slice));
    let z1 = nara_surface_slice_depth(range, coords.slices, f32(coords.slice + 1));
    let fraction = clamp((coords.distance - z0) / max(z1 - z0, 1.0e-8), 0.0, 1.0);
    let t_front = 1.0 - front.a;
    let t_back = 1.0 - back.a;
    let optical_depth = -log(clamp(t_back / max(t_front, 1e-6), 1e-6, 1.0));
    var weight = fraction;
    if optical_depth > 1.0e-3 {
        weight = (1.0 - exp(-fraction * optical_depth)) / (1.0 - exp(-optical_depth));
    }
    // Use the same weight even at a fully opaque FP16 endpoint.
    return vec4f(mix(front.rgb, back.rgb, weight), mix(t_front, t_back, weight));
}

// The directional source plane follows the finite grid. Keeping it in the same
// texture shares the atmospheric sky evaluation even with custom material replays.
fn nara_surface_grid(size: vec3u, medium: nara_surface_Atmosphere) -> vec3u {
    return vec3u(size.xy, size.z - min(size.z, u32(medium.horizon.w)));
}

// Water-2A (P1-9): Apply per-column RGB extinction + wet-column flag encoded in plane `size.z + 1`
// when Straddling (`medium.horizon.w > 1.5`) so transparent PBR, VFX, and GPU particles match
// the opaque underwater/air Beer-Lambert transport.
fn nara_surface_column_medium(
    medium: nara_surface_Atmosphere,
    column_extinction: vec4f,
) -> nara_surface_Atmosphere {
    var out = medium;
    out.extinction = vec4f(column_extinction.rgb, 0.0);
    out.water.w = select(0.0, max(medium.water.w, 0.01), column_extinction.a > 0.5);
    return out;
}

// Reconstruct the homogeneous solution analytically at the actual endpoint.
// Only the local residual saturates at the grid boundary. This avoids both
// quantization of weak Rayleigh extinction in FP16 and a change of slope there.
fn nara_surface_aerial_extend(
    medium: nara_surface_Atmosphere, depth: f32, coords: nara_surface_FroxelCoords,
    front: vec4f, back: vec4f, source: vec4f, sky: bool,
) -> nara_surface_Medium {
    var finite = coords;
    if medium.horizon.w > 0.0 && coords.slice == i32(coords.slices) - 1 && depth < medium.range.y {
        // End the finite medium with zero slope while preserving both boundary
        // integrals and the entering derivative. The homogeneous path stays linear.
        let start = nara_surface_slice_depth(medium.range, coords.slices, f32(coords.slice));
        let t = saturate((depth - start) / max(medium.range.y - start, 1e-8));
        finite.distance = mix(start, medium.range.y, t + t * t * (1.0 - t));
    }
    let local = nara_surface_froxel_combine(front, back, finite, medium.range);
    let distance = select(max(depth - medium.range.x, 0.0), 0.0, sky && medium.water.w == 0.0);
    let transmission = local.a * exp(-nara_surface_extinction(medium) * (distance * source.a));
    let scatter = local.rgb + source.rgb * (vec3f(1.0) - transmission);
    return nara_surface_Medium(max(scatter, vec3f(0.0)), transmission);
}

// Scalar coverage is required for framebuffer alpha and the SSR reflectance weight.
fn nara_surface_coverage_transmission(medium: nara_surface_Medium) -> f32 {
    return dot(medium.transmission, vec3f(1.0 / 3.0));
}
