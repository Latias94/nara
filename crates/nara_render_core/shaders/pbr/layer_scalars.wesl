import package::pbr::bindings::{ScalarSource, layer_scalars};

// Address the original mip before translating to the linear atlas. Filter footprints
// can cross a source edge without reading texels from another source or mip.
fn scalar_address(pixel: i32, size: i32, mode: u32) -> i32 {
    if mode == 0u {
        return clamp(pixel, 0, size - 1);
    }
    let period = select(size, 2 * size, mode == 2u);
    let wrapped = ((pixel % period) + period) % period;
    return select(wrapped, period - 1 - wrapped, wrapped >= size);
}

fn scalar_texel(pixel: vec2i, extent: vec2u, start: u32, source: ScalarSource) -> f32 {
    let x = scalar_address(pixel.x, i32(extent.x), source.address_u);
    let y = scalar_address(pixel.y, i32(extent.y), source.address_v);
    let atlas = textureDimensions(layer_scalars);
    let linear = start + u32(y) * extent.x + u32(x);
    let row = linear / atlas.x;
    return textureLoad(layer_scalars, vec2i(i32(linear % atlas.x), i32(row % atlas.y)), i32(row / atlas.y), 0).r;
}

fn scalar_mip(source: ScalarSource, uv: vec2f, level: u32, linear: bool) -> f32 {
    var size = vec2u(source.width, source.height);
    var start = source.first_texel;
    for (var mip = 0u; mip < level; mip += 1u) {
        start += size.x * size.y;
        size = max(size >> vec2u(1), vec2u(1));
    }
    let texel = uv * vec2f(size);
    if !linear {
        return scalar_texel(vec2i(floor(texel)), size, start, source);
    }
    let footprint = texel - 0.5;
    let base = vec2i(floor(footprint));
    let weight = fract(footprint);
    let x0 = mix(scalar_texel(base, size, start, source), scalar_texel(base + vec2i(1, 0), size, start, source), weight.x);
    let x1 = mix(scalar_texel(base + vec2i(0, 1), size, start, source), scalar_texel(base + vec2i(1, 1), size, start, source), weight.x);
    return mix(x0, x1, weight.y);
}

fn scalar_lod(source: ScalarSource, uv: vec2f, lod: f32) -> f32 {
    if source.mip_count == 0u {
        return 1.0;
    }
    let linear = (source.filters & select(2u, 1u, lod <= 0.0)) != 0u;
    let mip_filter = source.filters >> 2u;
    let level = clamp(lod, 0.0, f32(source.mip_count - 1u));
    if mip_filter == 2u {
        return scalar_mip(source, uv, 0u, linear);
    }
    if mip_filter == 0u {
        return scalar_mip(source, uv, u32(floor(level + 0.5)), linear);
    }
    let first = u32(level);
    let low = scalar_mip(source, uv, first, linear);
    if fract(level) == 0.0 {
        return low;
    }
    return mix(low, scalar_mip(source, uv, first + 1u, linear), fract(level));
}

fn sample_layer_scalar(source: ScalarSource, uv: vec2f, gradient_x: vec2f, gradient_y: vec2f) -> f32 {
    let size = vec2f(f32(source.width), f32(source.height));
    let dx = length(gradient_x * size);
    let dy = length(gradient_y * size);
    let major = max(dx, dy);
    let minor = max(min(dx, dy), 1.0);
    let taps = min(source.anisotropy, max(1u, u32(ceil(major / minor))));
    let lod = log2(max(major / f32(taps), 1e-6));
    if taps == 1u {
        return scalar_lod(source, uv, lod);
    }
    let axis = select(gradient_y, gradient_x, dx >= dy);
    var sum = 0.0;
    for (var tap = 0u; tap < taps; tap += 1u) {
        let offset = (f32(tap) + 0.5) / f32(taps) - 0.5;
        sum += scalar_lod(source, uv + offset * axis, lod);
    }
    return sum / f32(taps);
}

// March from the top of the height field, then refine the bracket of the first intersection.
fn parallax_depth(source: ScalarSource, uv: vec2f, dx: vec2f, dy: vec2f, travel: vec2f, no_v: f32) -> f32 {
    let layers = u32(mix(32.0, 8.0, clamp(no_v, 0.0, 1.0)));
    var outside = 0.0;
    var inside = 0.0;
    for (var i = 0u; i <= layers; i += 1u) {
        inside = f32(i) / f32(layers);
        let height = sample_layer_scalar(source, uv + travel * inside, dx, dy);
        if inside >= 1.0 - clamp(height, 0.0, 1.0) {
            break;
        }
        outside = inside;
    }
    for (var i = 0u; i < 5u; i += 1u) {
        let mid = (outside + inside) * 0.5;
        let height = sample_layer_scalar(source, uv + travel * mid, dx, dy);
        if mid < 1.0 - clamp(height, 0.0, 1.0) {
            outside = mid;
        } else {
            inside = mid;
        }
    }
    return (outside + inside) * 0.5;
}
