import package::pbr::bindings::{DrawData, view};
import package::pbr::ibl::diffuse_environment;
import package::pbr::irradiance::irradiance_basis;
import package::pbr::reflections::{ibl_sampler, probe_data};

@if(PBR_LIT)
@group(0) @binding(15) var lightmap_array: texture_2d_array<f32>;

const HAS_LIGHTMAP = 1u;
const USE_UV1 = 2u;
const REPLACES_DIFFUSE_IBL = 4u;
const SH_TERMS = 9u;
// Inverse axes, center and blend, view mask, then one vec4 per RGB coefficient.
const IRRADIANCE_STRIDE = 5u + SH_TERMS;

fn sample_lightmap(draw: DrawData, uv0: vec2f, uv1: vec2f) -> vec3f {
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
    let clamped = clamp(uv, min_uv, max_uv);
    return textureSampleLevel(lightmap_array, ibl_sampler, clamped, i32(draw.lightmap_meta.x), 0.0).rgb
        * bitcast<f32>(draw.lightmap_meta.z);
}

fn irradiance_probe_weight(first: u32, world: vec3f, view_mask: u32) -> f32 {
    if (probe_data.words[first + 4u].x & view_mask) == 0u {
        return 0.0;
    }
    let x = bitcast<vec4f>(probe_data.words[first]);
    let y = bitcast<vec4f>(probe_data.words[first + 1u]);
    let z = bitcast<vec4f>(probe_data.words[first + 2u]);
    let center_blend = bitcast<vec4f>(probe_data.words[first + 3u]);
    let local = mat3x3f(x.xyz, y.xyz, z.xyz) * (world - center_blend.xyz);
    let edge = vec3f(1.0) - abs(local);
    if any(edge <= vec3f(0.0)) {
        return 0.0;
    }
    if center_blend.w == 0.0 {
        return 1.0;
    }
    let distances = edge * vec3f(x.w, y.w, z.w);
    return smoothstep(0.0, center_blend.w, min(distances.x, min(distances.y, distances.z)));
}

fn has_irradiance_probes() -> bool {
    return (probe_data.header.irradiance_views & (1u << view.reflection_view.x)) != 0u;
}

fn local_irradiance(world: vec3f, normal: vec3f) -> vec3f {
    let view_mask = 1u << view.reflection_view.x;
    let basis = irradiance_basis(normal);
    var remaining = 1.0;
    var irradiance = vec3f(0.0);
    for (var i = 0u; i < probe_data.header.irradiance_count; i += 1u) {
        let first = probe_data.header.irradiance_offset + i * IRRADIANCE_STRIDE;
        let weight = irradiance_probe_weight(first, world, view_mask);
        if weight <= 0.0 {
            continue;
        }
        var diffuse = vec3f(0.0);
        for (var term = 0u; term < SH_TERMS; term += 1u) {
            diffuse += bitcast<vec3f>(probe_data.words[first + 5u + term].xyz) * basis[term];
        }
        irradiance += remaining * weight * max(diffuse, vec3f(0.0));
        remaining *= 1.0 - weight;
        if remaining <= 0.0 {
            return irradiance;
        }
    }
    if view.counts.y != 0u {
        irradiance += remaining * diffuse_environment(normal);
    }
    return irradiance;
}

fn diffuse_gi(draw: DrawData, uv0: vec2f, uv1: vec2f, world: vec3f, normal: vec3f) -> vec3f {
    let flags = draw.lightmap_meta.y;
    if (flags & HAS_LIGHTMAP) != 0u {
        let baked = sample_lightmap(draw, uv0, uv1);
        if (flags & REPLACES_DIFFUSE_IBL) == 0u && view.counts.y != 0u {
            return baked + diffuse_environment(normal);
        }
        return baked;
    }
    // Admission can omit the page while preserving its replacement of the diffuse environment.
    if (flags & REPLACES_DIFFUSE_IBL) != 0u {
        return vec3f(0.0);
    }
    if has_irradiance_probes() {
        return local_irradiance(world, normal);
    }
    if view.counts.y != 0u {
        return diffuse_environment(normal);
    }
    return vec3f(0.0);
}
