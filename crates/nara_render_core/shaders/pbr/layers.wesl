import package::core::math::unit;
import package::pbr::bindings::{
    ScalarSource, SurfaceData, layer_scalars,
    coat_normal_image, coat_normal_sampler, sheen_image, sheen_sampler,
};
import package::pbr::fragment::{MaterialGradients, TextureCoordinates, mapped_normal, material_coordinates, sample_material};
import package::pbr::charlie::{CharlieSmith, charlie_distribution, charlie_projected_visibility};
import package::pbr::vertex::Varyings;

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

fn sample_layer_scalar(source: ScalarSource, coord: TextureCoordinates) -> f32 {
    let size = vec2f(f32(source.width), f32(source.height));
    let dx = length(coord.dx * size);
    let dy = length(coord.dy * size);
    let major = max(dx, dy);
    let minor = max(min(dx, dy), 1.0);
    let taps = min(source.anisotropy, max(1u, u32(ceil(major / minor))));
    let lod = log2(max(major / f32(taps), 1e-6));
    if taps == 1u {
        return scalar_lod(source, coord.uv, lod);
    }
    let axis = select(coord.dy, coord.dx, dx >= dy);
    var sum = 0.0;
    for (var tap = 0u; tap < taps; tap += 1u) {
        let offset = (f32(tap) + 0.5) / f32(taps) - 0.5;
        sum += scalar_lod(source, coord.uv + offset * axis, lod);
    }
    return sum / f32(taps);
}

struct CoatLayer {
    amount: f32,
    roughness: f32,
    normal: vec3f,
};

fn coat_layer(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool, n: vec3f) -> CoatLayer {
    var coat = CoatLayer(0.0, 0.0, n);
    if surface.coat.x > 0.0 {
        coat.amount = surface.coat.x * sample_layer_scalar(
            surface.layer_sources[0], material_coordinates(input, surface, g, 5u),
        );
        coat.roughness = clamp(surface.coat.y * sample_layer_scalar(
            surface.layer_sources[1], material_coordinates(input, surface, g, 6u),
        ), 0.045, 1.0);
        coat.normal = mapped_normal(input, surface, g, front, n, 7u, surface.coat.z, coat_normal_image, coat_normal_sampler);
    }
    return coat;
}

struct SheenLayer {
    color: vec3f,
    roughness: f32,
};

fn sheen_layer(input: Varyings, surface: SurfaceData, g: MaterialGradients) -> SheenLayer {
    var sheen = SheenLayer(vec3f(0.0), 0.0);
    if any(surface.sheen.rgb > vec3f(0.0)) {
        sheen.color = surface.sheen.rgb * sample_material(
            sheen_image, sheen_sampler, material_coordinates(input, surface, g, 8u),
        ).rgb;
        sheen.roughness = clamp(surface.sheen.w * sample_layer_scalar(
            surface.layer_sources[2], material_coordinates(input, surface, g, 9u),
        ), 0.07, 1.0);
    }
    return sheen;
}

fn direct_sheen(
    layer: SheenLayer, n: vec3f, v: vec3f, l: vec3f, cosines: vec2f, view_lambda: f32, smith: CharlieSmith,
) -> vec3f {
    let h = unit(v + l, n);
    let no_h = clamp(dot(n, h), 0.0, 1.0);
    let inv_alpha = 1.0 / (layer.roughness * layer.roughness);
    let distribution = charlie_distribution(no_h, inv_alpha);
    let projected_visibility = charlie_projected_visibility(cosines.x, cosines.y, view_lambda, smith);
    return layer.color * (distribution * projected_visibility);
}
