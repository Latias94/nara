import package::pbr::bindings::{DrawData, view};
import package::pbr::clusters::cluster_index;
import package::pbr::ibl::{diffuse_environment, diffuse_environment_dc};
import package::pbr::irradiance::irradiance_basis;
import package::pbr::reflections::{ibl_sampler, probe_data, probe_center};
import package::pbr::reflection_probe::IRRADIANCE_STRIDE;

@if(PBR_LIT)
@group(0) @binding(15) var lightmap_array: texture_2d_array<f32>;

const HAS_LIGHTMAP = 1u;
const USE_UV1 = 2u;
const REPLACES_DIFFUSE_IBL = 4u;
const LIGHTMAP_DIRECTIONAL = 8u;
const HAS_SHADOWMASK = 16u;
const SH_TERMS = 9u;
// Inverse axes, center and blend, view mask, then one vec4 per RGB coefficient.
const_assert IRRADIANCE_STRIDE == 5u + SH_TERMS;
const DIFFUSE_OVERFLOW = 0x80000000u;

fn lightmap_uv(draw: DrawData, uv0: vec2f, uv1: vec2f) -> vec2f {
    let flags = draw.lightmap_meta.y;
    let scale = draw.lightmap_uv_rect.xy;
    let offset = draw.lightmap_uv_rect.zw;
    let uv = select(uv0, uv1, (flags & USE_UV1) != 0u) * scale + offset;
    // Clamp to the first and last texel centers strictly inside the chart so bilinear
    // taps never bleed across fractional texel boundaries; subtexel charts snap to center.
    let dims = vec2f(textureDimensions(lightmap_array, 0));
    let lo_px = ceil(offset * dims - 0.5);
    let hi_px = floor((offset + scale) * dims - 0.5);
    let center_px = clamp(floor((offset + 0.5 * scale) * dims), vec2f(0.0), dims - 1.0);
    let valid = lo_px <= hi_px;
    let min_uv = select((center_px + 0.5) / dims, (lo_px + 0.5) / dims, valid);
    let max_uv = select((center_px + 0.5) / dims, (hi_px + 0.5) / dims, valid);
    return clamp(uv, min_uv, max_uv);
}

fn sample_lightmap(draw: DrawData, uv: vec2f, normal: vec3f) -> vec3f {
    let page = i32(draw.lightmap_meta.x);
    var irradiance = textureSampleLevel(lightmap_array, ibl_sampler, uv, page, 0.0).rgb;
    if (draw.lightmap_meta.y & LIGHTMAP_DIRECTIONAL) != 0u && any(normal != vec3f(0.0)) {
        let x = textureSampleLevel(lightmap_array, ibl_sampler, uv, page + 1, 0.0).rgb;
        let y = textureSampleLevel(lightmap_array, ibl_sampler, uv, page + 2, 0.0).rgb;
        let z = textureSampleLevel(lightmap_array, ibl_sampler, uv, page + 3, 0.0).rgb;
        irradiance = max(irradiance + mat3x3f(x, y, z) * normal, vec3f(0.0));
    }
    return irradiance * bitcast<f32>(draw.lightmap_meta.z);
}

fn mixed_shadow_visibility(draw: DrawData, uv0: vec2f, uv1: vec2f, light_key: vec4u) -> f32 {
    if (draw.lightmap_meta.y & HAS_SHADOWMASK) == 0u || all(light_key == vec4u(0u)) {
        return 1.0;
    }
    for (var channel = 0u; channel < 4u; channel += 1u) {
        if all(draw.shadowmask_lights[channel] == light_key) {
            let shift = select(1, 4, (draw.lightmap_meta.y & LIGHTMAP_DIRECTIONAL) != 0u);
            let uv = lightmap_uv(draw, uv0, uv1);
            let visibility = textureSampleLevel(lightmap_array, ibl_sampler, uv, i32(draw.lightmap_meta.x) + shift, 0.0);
            return visibility[channel];
        }
    }
    return 1.0;
}

fn irradiance_probe_weight(first: u32, index: u32, relative: vec3f, view_mask: u32) -> f32 {
    if (probe_data.words[first + 4u].x & view_mask) == 0u {
        return 0.0;
    }
    let x = bitcast<vec4f>(probe_data.words[first]);
    let y = bitcast<vec4f>(probe_data.words[first + 1u]);
    let z = bitcast<vec4f>(probe_data.words[first + 2u]);
    let center_blend = bitcast<vec4f>(probe_data.words[first + 3u]);
    let local = mat3x3f(x.xyz, y.xyz, z.xyz) * (relative - probe_center(probe_data.header.reflection_count + index));
    let edge = vec3f(1.0) - abs(local);
    if any(edge <= vec3f(0.0)) {
        return 0.0;
    }
    if !(center_blend.w > 0.0) {
        return 1.0;
    }
    let distances = edge * vec3f(x.w, y.w, z.w);
    return smoothstep(0.0, center_blend.w, min(distances.x, min(distances.y, distances.z)));
}

fn has_spatial_irradiance() -> bool {
    return (probe_data.header.irradiance_views & (1u << view.reflection_view.x)) != 0u
        || probe_data.header.ambient_cubes[view.reflection_view.x] != 0u;
}

fn rgb9e5(word: u32) -> vec3f {
    let rgb = vec3u(word, word >> 9u, word >> 18u) & vec3u(511u);
    return vec3f(rgb) * exp2(f32(word >> 27u) - 24.0);
}

fn cube_face(offset: u32, index: u32) -> vec3f {
    return rgb9e5(probe_data.words[offset + index / 4u][index % 4u]);
}

fn voxel_irradiance(base: u32, index: u32, normal: vec3f) -> vec3f {
    let first = index * 6u;
    if all(normal == vec3f(0.0)) {
        var dc = vec3f(0.0);
        for (var i = 0u; i < 6u; i++) { dc += cube_face(base, first + i); }
        return dc / 6.0;
    }
    let faces = select(vec3u(1u, 3u, 5u), vec3u(0u, 2u, 4u), normal >= vec3f(0.0));
    let weights = normal * normal;
    return cube_face(base, first + faces.x) * weights.x
        + cube_face(base, first + faces.y) * weights.y
        + cube_face(base, first + faces.z) * weights.z;
}

fn diffuse_fallback(relative: vec3f, normal: vec3f) -> vec3f {
    let offset = probe_data.header.ambient_cubes[view.reflection_view.x];
    if offset != 0u {
        for (var grid = 0u; grid < 16u; grid += 1u) {
            let entry = probe_data.words[offset - 1u + grid / 4u][grid % 4u];
            if entry == 0u {
                break;
            }
            let first = entry - 1u;
            let lo = bitcast<vec3f>(probe_data.words[first].xyz);
            let hi = bitcast<vec3f>(probe_data.words[first + 1u].xyz);
            if all(relative >= lo) && all(relative <= hi) {
                let size = probe_data.words[first + 2u].xyz;
                if any(size == vec3u(0u)) { continue; }
                let extent = select(hi - lo, vec3f(1.0), hi <= lo);
                let coord = clamp((relative - lo) / extent, vec3f(0.0), vec3f(1.0)) * vec3f(size - vec3u(1u));
                let a = vec3u(coord);
                let b = min(a + vec3u(1u), size - vec3u(1u));
                let fraction = fract(coord);
                var sum = vec3f(0.0);
                for (var i = 0u; i < 8u; i += 1u) {
                    let corner = vec3u(i & 1u, (i >> 1u) & 1u, i >> 2u) != vec3u(0u);
                    let p = select(a, b, corner);
                    let weights = select(1.0 - fraction, fraction, corner);
                    let index = p.x + size.x * (p.y + size.y * p.z);
                    sum += voxel_irradiance(probe_data.words[first + 2u].w, index, normal) * weights.x * weights.y * weights.z;
                }
                return sum;
            }
        }
    }
    if view.counts.y != 0u {
        if all(normal == vec3f(0.0)) { return diffuse_environment_dc(); }
        return diffuse_environment(normal);
    }
    return vec3f(0.0);
}

fn local_irradiance(pixel: vec2f, relative: vec3f, normal: vec3f) -> vec3f {
    let view_mask = 1u << view.reflection_view.x;
    var remaining = 1.0;
    var irradiance = vec3f(0.0);
    if (probe_data.header.irradiance_views & view_mask) != 0u {
        let offset = probe_data.header.irradiance_clusters[view.reflection_view.x];
        var cell = 0u;
        var full_list = true;
        if offset != 0u {
            cell = offset - 1u + cluster_index(pixel, relative) * 2u;
            full_list = (probe_data.words[cell].x & DIFFUSE_OVERFLOW) != 0u;
        }
        let basis = irradiance_basis(normal);
        let candidates = select(8u, probe_data.header.irradiance_count, full_list);
        for (var i = 0u; i < candidates; i += 1u) {
            var candidate = i + 1u;
            if !full_list {
                candidate = probe_data.words[cell + i / 4u][i % 4u];
                if candidate == 0u {
                    break;
                }
            }
            let first = probe_data.header.irradiance_offset + (candidate - 1u) * IRRADIANCE_STRIDE;
            let weight = irradiance_probe_weight(first, candidate - 1u, relative, view_mask);
            if weight <= 0.0 {
                continue;
            }
            var diffuse = vec3f(0.0);
            let terms = select(SH_TERMS, 1u, all(normal == vec3f(0.0)));
            for (var term = 0u; term < terms; term += 1u) {
                diffuse += bitcast<vec3f>(probe_data.words[first + 5u + term].xyz) * basis[term];
            }
            irradiance += remaining * weight * max(diffuse, vec3f(0.0));
            remaining *= 1.0 - weight;
            if remaining <= 0.0 {
                break;
            }
        }
    }
    if remaining > 0.0 {
        irradiance += remaining * diffuse_fallback(relative, normal);
    }
    return irradiance;
}

fn diffuse_gi(draw: DrawData, uv0: vec2f, uv1: vec2f, relative: vec3f, normal: vec3f, pixel: vec2f) -> vec3f {
    let flags = draw.lightmap_meta.y;
    if (flags & HAS_LIGHTMAP) != 0u {
        let baked = sample_lightmap(draw, lightmap_uv(draw, uv0, uv1), normal);
        if (flags & REPLACES_DIFFUSE_IBL) == 0u && view.counts.y != 0u {
            if all(normal == vec3f(0.0)) { return baked + diffuse_environment_dc(); }
            return baked + diffuse_environment(normal);
        }
        return baked;
    }
    // Admission can omit the page while preserving its replacement of the diffuse environment.
    if (flags & REPLACES_DIFFUSE_IBL) != 0u {
        return vec3f(0.0);
    }
    return local_irradiance(pixel, relative, normal);
}

// A zero direction requests the spherical mean, sharing the spatial lookup.
fn diffuse_gi_dc(draw: DrawData, uv0: vec2f, uv1: vec2f, relative: vec3f, pixel: vec2f) -> vec3f {
    return diffuse_gi(draw, uv0, uv1, relative, vec3f(0.0), pixel);
}
