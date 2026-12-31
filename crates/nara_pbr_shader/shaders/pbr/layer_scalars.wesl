import package::pbr::bindings::{ScalarSource, layer_scalars};

// Address the original mip before translating to the linear atlas. Filter footprints
// can cross a source edge without reading texels from another source or mip.
fn scalar_address(pixel: i32, size: i32, mode: u32) -> i32 {
    if size <= 1 { return 0; }
    if mode == 0u {
        return clamp(pixel, 0, size - 1);
    }
    let period = select(size, 2 * size, mode == 2u);
    let wrapped = ((pixel % period) + period) % period;
    return select(wrapped, period - 1 - wrapped, wrapped >= size);
}

fn scalar_texel(pixel: vec2i, extent: vec2u, start: u32, source: ScalarSource) -> f32 {
    let x = u32(scalar_address(pixel.x, i32(extent.x), (source.filters >> 12u) & 3u));
    let y = u32(scalar_address(pixel.y, i32(extent.y), (source.filters >> 14u) & 3u));
    let component = (source.filters >> 4u) & 3u;
    let wide = (source.filters & 64u) != 0u;
    let lanes = select(4u, 2u, wide);
    let pixels = max((source.filters >> 7u) & 7u, 1u);
    let words = (source.filters >> 10u) & 3u;
    let atlas = textureDimensions(layer_scalars);
    let row_words = (extent.x + pixels - 1u) / pixels * words;
    let linear = start + y * row_words + x / pixels * words + component / lanes;
    let row = linear / atlas.x;
    let packed = textureLoad(layer_scalars, vec2i(i32(linear % atlas.x), i32(row % atlas.y)), i32(row / atlas.y), 0).r;
    let lane = x % pixels * (lanes / pixels) + component % lanes;
    let bits = select(8u, 16u, wide);
    let mask = (1u << bits) - 1u;
    return f32((packed >> (bits * lane)) & mask) / f32(mask);
}

fn scalar_mip(source: ScalarSource, uv: vec2f, level: u32, linear: bool) -> f32 {
    var size = vec2u(source.width, source.height);
    var start = source.first_texel;
    let pixels = max((source.filters >> 7u) & 7u, 1u);
    let words = (source.filters >> 10u) & 3u;
    for (var mip = 0u; mip < level; mip += 1u) {
        start += ((size.x + pixels - 1u) / pixels) * words * size.y;
        size = max(size >> vec2u(1), vec2u(1));
    }
    let texel = uv * vec2f(size);
    let footprint = select(texel, texel - 0.5, linear);
    let base = vec2i(floor(footprint));
    let weight = select(vec2f(0.0), fract(footprint), linear);
    let taps = select(1u, 4u, linear);
    // Accumulate each tap directly. Dynamic vector writes inside nested filter
    // loops can lose the first tap after fragment specialization on Vulkan.
    var sum = 0.0;
    for (var k = 0u; k < taps; k += 1u) {
        let ox = i32(k & 1u);
        let oy = i32(k >> 1u);
        let factors = select(vec2f(1.0) - weight, weight, vec2i(ox, oy) != vec2i(0));
        sum += scalar_texel(base + vec2i(ox, oy), size, start, source) * factors.x * factors.y;
    }
    return sum;
}

fn scalar_lod(source: ScalarSource, uv: vec2f, lod: f32) -> f32 {
    if source.mip_count == 0u || source.width == 0u || source.height == 0u {
        return 1.0;
    }
    let linear = (source.filters & select(2u, 1u, lod <= 0.0)) != 0u;
    let mip_filter = (source.filters >> 2u) & 3u;
    let level = clamp(lod, 0.0, f32(source.mip_count - 1u));
    var first = 0u;
    var blend = 0.0;
    if mip_filter == 0u {
        first = u32(floor(level + 0.5));
    } else if mip_filter != 2u {
        first = u32(level);
        blend = fract(level);
    }
    let passes = select(1u, 2u, blend > 0.0);
    var sum = 0.0;
    for (var mip_pass = 0u; mip_pass < passes; mip_pass += 1u) {
        let weight = select(1.0 - blend, blend, mip_pass != 0u);
        sum += scalar_mip(source, uv, first + mip_pass, linear) * weight;
    }
    return sum;
}

fn sample_layer_scalar(source: ScalarSource, uv: vec2f, gradient_x: vec2f, gradient_y: vec2f, lod_bias: f32) -> f32 {
    let size = vec2f(f32(source.width), f32(source.height));
    let dx = length(gradient_x * size);
    let dy = length(gradient_y * size);
    let major = max(dx, dy);
    let minor = max(min(dx, dy), 1.0);
    let taps = max(1u, min(source.filters >> 16u, u32(ceil(major / minor))));
    let lod = log2(max(major / f32(taps), 1e-6)) + lod_bias;
    let axis = select(gradient_y, gradient_x, dx >= dy);
    var sum = 0.0;
    for (var tap = 0u; tap < taps; tap += 1u) {
        let offset = (f32(tap) + 0.5) / f32(taps) - 0.5;
        sum += scalar_lod(source, uv + offset * axis, lod);
    }
    return sum / f32(taps);
}

// The atlas stores contiguous detail channels in RGB order, starting at lane zero.
// Select the lane before filtering so every channel shares addressing and explicit LOD.
fn detail_channel(source: ScalarSource, channel: u32) -> ScalarSource {
    var selected = source;
    selected.filters = source.filters | (channel << 4u);
    return selected;
}

// March from the top of the height field, then refine the bracket of the first intersection.
// Keep both phases in one loop so HLSL/DXC does not unroll and duplicate the sampler call tree.
fn parallax_depth(source: ScalarSource, uv: vec2f, dx: vec2f, dy: vec2f, travel: vec2f, no_v: f32, lod_bias: f32) -> f32 {
    let layers = u32(mix(32.0, 8.0, clamp(no_v, 0.0, 1.0)));
    var outside = 0.0;
    var inside = 0.0;
    var refining = false;
    var refine_left = 5u;
    var step = 0u;
    loop {
        if !refining {
            inside = f32(step) / f32(layers);
        } else {
            if refine_left == 0u {
                break;
            }
            refine_left -= 1u;
        }
        let sample_t = select(inside, (outside + inside) * 0.5, refining);
        let height = sample_layer_scalar(source, uv + travel * sample_t, dx, dy, lod_bias);
        if !refining {
            if sample_t >= 1.0 - clamp(height, 0.0, 1.0) {
                refining = true;
            } else {
                outside = inside;
                step += 1u;
                if step > layers {
                    refining = true;
                }
            }
        } else if sample_t < 1.0 - clamp(height, 0.0, 1.0) {
            outside = sample_t;
        } else {
            inside = sample_t;
        }
    }
    return (outside + inside) * 0.5;
}
