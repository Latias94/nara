// Each slice holds cumulative in-scattering and optical depth at its far boundary.
fn nara_surface_slice_depth(range: vec4f, slices: f32, slice: f32) -> f32 {
    return range.x * exp(pow(slice / slices, range.z) * range.w);
}

fn nara_surface_depth_slice(range: vec4f, slices: f32, depth: f32) -> f32 {
    let normalized = clamp(log(depth / range.x) / range.w, 0.0, 1.0);
    return slices * pow(normalized, 1.0 / range.z);
}

fn nara_surface_boundary(lut: texture_storage_3d<rgba16float, read>, xy: vec2f, slice: i32) -> vec4f {
    let low = vec2i(floor(xy));
    let high = min(low + 1, vec2i(textureDimensions(lut).xy) - 1);
    let f = fract(xy);
    let a = textureLoad(lut, vec3i(low, slice));
    let b = textureLoad(lut, vec3i(high.x, low.y, slice));
    let c = textureLoad(lut, vec3i(low.x, high.y, slice));
    let d = textureLoad(lut, vec3i(high, slice));
    return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

fn nara_surface_sample_fog(lut: texture_storage_3d<rgba16float, read>, uv: vec2f, depth: f32, range: vec4f) -> vec4f {
    if range.w <= 0.0 || depth <= range.x {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let dimensions = textureDimensions(lut);
    let size = vec2f(dimensions.xy);
    let xy = clamp(uv * size - 0.5, vec2f(0.0), size - 1.0);
    let slices = f32(dimensions.z);
    let distance = min(depth, range.y);
    let slice = min(i32(nara_surface_depth_slice(range, slices, distance)), i32(dimensions.z) - 1);
    let back = nara_surface_boundary(lut, xy, slice);
    if distance >= range.y {
        return vec4f(back.rgb, exp(-back.a));
    }
    var front = vec4f(0.0);
    if slice > 0 {
        front = nara_surface_boundary(lut, xy, slice - 1);
    }
    let z0 = nara_surface_slice_depth(range, slices, f32(slice));
    let z1 = nara_surface_slice_depth(range, slices, f32(slice + 1));
    let fraction = clamp((distance - z0) / max(z1 - z0, 1.0e-8), 0.0, 1.0);
    let optical_depth = max(back.a - front.a, 0.0);
    var weight = fraction;
    if optical_depth > 1.0e-3 {
        weight = (1.0 - exp(-fraction * optical_depth)) / (1.0 - exp(-optical_depth));
    }
    return vec4f(mix(front.rgb, back.rgb, weight), exp(-(front.a + fraction * optical_depth)));
}
