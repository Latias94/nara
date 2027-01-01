import package::core::math::unit;
import package::pbr::bindings::{cluster_words, draws, view};
import package::pbr::clusters::cluster_index;
import package::pbr::cluster_grid::cluster_table_start;
import package::pbr::fragment::{MaterialGradients, geometric_normal};
import package::pbr::gi::lightmap_array;
import package::pbr::hooks::SurfaceOverrideOutput;
import package::pbr::reflections::ibl_sampler;
import package::pbr::vertex::{Varyings, camera_eye_relative};

const NO_DECAL_RECEIVER = 1u << 6u;

// Positive finite binary16 factors without an optional shader-f16 capability.
fn decal_factors(bits: u32) -> vec2f {
    let halves = vec2u(bits & 65535u, bits >> 16u);
    let exponent = halves >> vec2u(10u);
    let mantissa = vec2f(halves & vec2u(1023u));
    return (mantissa + select(vec2f(0.0), vec2f(1024.0), exponent != vec2u(0u))) *
        exp2(vec2f(max(exponent, vec2u(1u))) - 25.0);
}

fn decal_vec(i: u32) -> vec4f {
    return bitcast<vec4f>(vec4u(cluster_words[i], cluster_words[i + 1u], cluster_words[i + 2u], cluster_words[i + 3u]));
}

fn decal_sample(rect: vec4f, layer: u32, frame: vec4f, uv: vec2f) -> vec4f {
    if layer == 65535u { return vec4f(1.0); }
    let half_pixel = 0.5 / vec2f(textureDimensions(lightmap_array, 0));
    let start = rect.xy + rect.zw * frame.xy;
    let size = max(rect.zw * frame.zw, vec2f(0.0));
    let inset = min(half_pixel, size * 0.5);
    let sub_uv = start + clamp(uv * size, inset, size - inset);
    let padding = min(half_pixel, max(rect.zw * 0.5, vec2f(0.0)));
    let lo = rect.xy + padding;
    let atlas_uv = clamp(sub_uv, lo, max(lo, rect.xy + rect.zw - padding));
    return textureSampleLevel(lightmap_array, ibl_sampler, atlas_uv, i32(layer), 0.0);
}

// Invert the screen-to-projector UV Jacobian, then recover handedness after Gram-Schmidt.
fn decal_normal(g: MaterialGradients, u: vec3f, v: vec3f, n: vec3f, sample_n: vec3f) -> vec3f {
    let dx = vec2f(dot(u, g.dx), dot(v, g.dx));
    let dy = vec2f(dot(u, g.dy), dot(v, g.dy));
    let det = dx.x * dy.y - dx.y * dy.x;
    if !(abs(det) > max(1e-6 * length(dx) * length(dy), 1e-30)) { return n; }
    let du = (g.dx * dy.y - g.dy * dx.y) / det;
    let dv = (g.dy * dx.x - g.dx * dy.x) / det;
    let tangent = unit(du - n * dot(n, du), vec3f(0.0));
    let b = cross(n, tangent);
    let handed = sign(dot(b, dv));
    if handed == 0.0 { return n; }
    return unit(tangent * sample_n.x + b * handed * sample_n.y + n * sample_n.z, n);
}

fn decal_fade(x: f32, range: vec2f) -> f32 {
    if !(range.y > range.x) { return 1.0; }
    return 1.0 - smoothstep(range.x, range.y, x);
}

fn apply_clustered_decals(input: Varyings, g: MaterialGradients, surface: SurfaceOverrideOutput) -> SurfaceOverrideOutput {
    let draw = draws[input.draw_surface.x];
    if !(view.decal_view.x != 0u && (draw.flags & NO_DECAL_RECEIVER) == 0u) { return surface; }
    let start = cluster_table_start(view.decal_view.x);
    let cell = start + cluster_index(input.position.xy, input.relative);
    let end = start + cluster_words[cell + 1u];
    let n = geometric_normal(g);
    var result = surface;
    for (var i = start + cluster_words[cell]; i < end; i += 1u) {
        let base = view.decal_view.z + cluster_words[i] * 44u;
        let x = decal_vec(base);
        let y = decal_vec(base + 4u);
        let z = decal_vec(base + 8u);
        let center = decal_vec(base + 12u);
        let p = vec4f(input.relative - center.xyz, 0.0);
        let local = vec3f(dot(x,p), dot(y,p), dot(z,p));
        if any(abs(local) > vec3f(1.0)) { continue; }
        let layers = cluster_words[base + 40u];
        let normal_layer = layers >> 16u;
        let orm_layer = cluster_words[base + 41u] & 65535u;
        let mask = cluster_words[base + 41u] >> 16u;
        let edge = select(max(abs(local.x), abs(local.y)), length(local.xy), (mask & 1u) != 0u);
        if edge > 1.0 { continue; }
        let fade = decal_vec(base + 24u);
        let anchor = select(view.fog.near_center.xyz, camera_eye_relative().xyz, view.eye.w != 0.0);
        var weight = decal_fade(edge, vec2f(1.0 - center.w, 1.0)) * decal_fade(length(input.relative - anchor), fade.zw);
        if fade.y > fade.x { weight *= smoothstep(fade.x, fade.y, dot(n, unit(z.xyz, n))); }
        let frame = decal_vec(base + 20u);
        let uv = local.xy * vec2f(0.5, -0.5) + 0.5;
        let color = decal_vec(base + 16u) * decal_sample(decal_vec(base + 28u), layers & 65535u, frame, uv);
        let a = saturate(weight * color.a);
        if a <= 0.0 { continue; }
        let factors = vec4f(decal_factors(cluster_words[base + 42u]), decal_factors(cluster_words[base + 43u]));
        let orm = decal_sample(decal_vec(base + 36u), orm_layer, frame, uv);
        if (mask & 4u) != 0u { result.base_color = vec4f(mix(result.base_color.rgb, color.rgb, a), surface.base_color.a); }
        if (mask & 8u) != 0u && normal_layer != 65535u {
            let mapped = decal_sample(decal_vec(base + 32u), normal_layer, frame, uv).xyz * 2.0 - 1.0;
            let normal = decal_normal(g, x.xyz, -y.xyz, n, vec3f(mapped.xy * factors.z, mapped.z));
            result.world_normal = unit(mix(result.world_normal, normal, a), n);
        }
        if (mask & 128u) != 0u && orm_layer != 65535u { result.ao = mix(result.ao, saturate(orm.r), a); }
        if (mask & 16u) != 0u { result.roughness = mix(result.roughness, clamp(factors.x * orm.g, 0.045, 1.0), a); }
        if (mask & 32u) != 0u { result.metallic = mix(result.metallic, saturate(factors.y * orm.b), a); }
        if (mask & 64u) != 0u { result.emissive = mix(result.emissive, color.rgb * factors.w, a); }
    }
    return result;
}
