import package::core::math::{unit};
import package::pbr::bindings::{BASE_COLOR_PREMULTIPLIED, DIRECTIONAL, Light, SHARP_BILINEAR, SPOT, surfaces, UvRows, USE_VERTEX_COLORS, VERTEX_ALPHA_AS_AO, INSTANCE_CUSTOM_X_AS_AO, view};
@if(!BINDLESS_MATERIALS) import package::pbr::bindings::{base_image, base_sampler};
@if(BINDLESS_MATERIALS) import package::pbr::bindings::{bindless_textures, bindless_samplers, bindless_material_slots};
@if(PBR_LIT) import package::pbr::area_light::{AREA, area_light_center};
@if(PBR_LIT && !BINDLESS_MATERIALS) import package::pbr::bindings::{
    emissive_image, emissive_sampler, metal_rough_image, metal_rough_sampler,
    normal_image, normal_sampler, occlusion_image, occlusion_sampler,
};
@if(PBR_FULL) import package::pbr::bindings::{AUTHORED_DETAIL, ScalarSource};
@if(PBR_FULL) import package::pbr::layer_scalars::{detail_channel, sample_layer_scalar, parallax_depth};
import package::pbr::hooks::SurfaceOverrideOutput;
import package::pbr::bindings::MATERIAL_UNLIT;
import package::pbr::numeric::{finite_rgb, finite_scalar, surface_normal, surface_roughness};
@if(MATERIAL_HOOKS) import package::pbr::hooks::{SurfaceOverrideInput, surface_override};
import package::pbr::vertex::{Varyings};
@if(MATERIAL_HOOKS) import package::pbr::vertex::{local_direction, toward_camera};
@if(MATERIAL_HOOKS) import package::pbr::bindings::draws;

fn transform_uv(uv: vec3f, rows: UvRows) -> vec2f {
    return vec2f(dot(rows.u.xyz, uv), dot(rows.v.xyz, uv));
}

// The unused w lanes of UV rows 0..2 carry the six stock surface controls.
const DETAIL: u32 = 16u;
const TRIPLANAR: u32 = 32u;

fn projection_weights(n: vec3f, sharpness: f32) -> vec3f {
    let w = pow(abs(n), vec3f(clamp(sharpness, 0.001, 64.0)));
    return w / max(dot(w, vec3f(1.0)), 1e-20);
}

// Cyclic bases project onto YZ, ZX and XY. Transform position and gradients
// together so sampler addressing, per-map transforms and mip selection still apply.
fn projected_coordinates(input: Varyings, g: MaterialGradients, rows: UvRows, axis: u32, scale: f32) -> TextureCoordinates {
    let u = (axis + 1u) % 3u;
    let v = (axis + 2u) % 3u;
    return TextureCoordinates(
        transform_uv(vec3f(vec2f(input.world[u], input.world[v]) * scale, 1.0), rows),
        transform_uv(vec3f(vec2f(g.dx[u], g.dx[v]) * scale, 0.0), rows),
        transform_uv(vec3f(vec2f(g.dy[u], g.dy[v]) * scale, 0.0), rows),
        g.lod_bias, g.lod_scale);
}

fn base_color(input: Varyings, surface_index: u32, g: MaterialGradients, n: vec3f) -> vec4f {
    var sampled = vec4f(0.0);
    if (surfaces[surface_index].flags.w & TRIPLANAR) != 0u {
        let projection = surfaces[surface_index].uv_transform[2];
        let weights = projection_weights(n, projection.v.w);
        for (var axis = 0u; axis < 3u; axis += 1u) {
            let coord = projected_coordinates(input, g, surfaces[surface_index].uv_transform[0], axis, projection.u.w);
            @if(!BINDLESS_MATERIALS) sampled += weights[axis] * sample_surface_map(surface_index, base_image, base_sampler, coord);
            @if(BINDLESS_MATERIALS) sampled += weights[axis] * sample_bindless_slot(surface_index, 0u, coord, true);
        }
    } else {
        @if(!BINDLESS_MATERIALS) sampled = sample_surface_map(surface_index, base_image, base_sampler, material_coordinates(input, surface_index, g, 0u));
        @if(BINDLESS_MATERIALS) sampled = sample_bindless_slot(surface_index, 0u, material_coordinates(input, surface_index, g, 0u), true);
    }
    if (surfaces[surface_index].flags.w & BASE_COLOR_PREMULTIPLIED) != 0u {
        var straight = vec3f(0.0);
        if sampled.a > 0.0 {
            straight = sampled.rgb / sampled.a;
        }
        sampled = vec4f(straight, sampled.a);
    }
    let flags = surfaces[surface_index].flags.w;
    var vertex_color = select(vec4f(1.0), input.color, (flags & USE_VERTEX_COLORS) != 0u);
    if (flags & VERTEX_ALPHA_AS_AO) != 0u {
        vertex_color.a = 1.0;
    }
    return sampled * surfaces[surface_index].base_color * input.instance_color * vertex_color;
}

struct MaterialGradients {
    dx: vec3f,
    dy: vec3f,
    uv_dx: vec4f,
    uv_dy: vec4f,
    lod_bias: f32,
    lod_scale: f32,
    // Animation phase and its screen derivatives, captured before any coverage tests.
    uv_animation: vec3f,
};

fn material_gradients_with_bias(input: Varyings, lod_bias: f32) -> MaterialGradients {
    return MaterialGradients(
        dpdx(input.relative),
        dpdy(input.relative),
        dpdx(input.uv),
        dpdy(input.uv),
        lod_bias,
        exp2(lod_bias),
        vec3f(0.0),
    );
}

fn material_gradients(input: Varyings) -> MaterialGradients {
    return material_gradients_with_bias(input, view.environment.w);
}

struct TextureCoordinates {
    uv: vec2f,
    dx: vec2f,
    dy: vec2f,
    lod_bias: f32,
    lod_scale: f32,
};

fn material_coordinates(input: Varyings, surface_index: u32, g: MaterialGradients, slot: u32) -> TextureCoordinates {
    let second = (surfaces[surface_index].flags.x & (1u << slot)) != 0u;
    let rows = surfaces[surface_index].uv_transform[slot];
    let uv = input.uv;
    return TextureCoordinates(
        transform_uv(vec3f(select(uv.xy, uv.zw, second), 1.0), rows),
        transform_uv(vec3f(select(g.uv_dx.xy, g.uv_dx.zw, second), 0.0), rows),
        transform_uv(vec3f(select(g.uv_dy.xy, g.uv_dy.zw, second), 0.0), rows),
        g.lod_bias,
        g.lod_scale,
    );
}

// Use the pre-branch derivatives for fwidth(uv * tex_size). Taking new
// derivatives inside a divergent material or projection branch is undefined.
fn sharp_bilinear_uv(coord: TextureCoordinates, tex_size: vec2f) -> vec2f {
    let texel = coord.uv * tex_size;
    let footprint = clamp((abs(coord.dx) + abs(coord.dy)) * tex_size, vec2f(1e-5), vec2f(1.0));
    let delta = texel - round(texel);
    return (round(texel) + clamp(delta / footprint, vec2f(-0.5), vec2f(0.5))) / tex_size;
}

// Keep both resource accesses at the sample site for Metal argument buffers.
@if(BINDLESS_MATERIALS)
fn sample_bindless_slot(surface_index: u32, slot: u32, coord: TextureCoordinates, sharp_bilinear: bool) -> vec4f {
    let packed = bindless_material_slots[surface_index].slots[slot];
    let tex_idx = packed & 0xffffu;
    let samp_idx = packed >> 16u;
    var uv = coord.uv;
    if sharp_bilinear && (surfaces[surface_index].flags.w & SHARP_BILINEAR) != 0u {
        uv = sharp_bilinear_uv(coord, vec2f(textureDimensions(bindless_textures[tex_idx], 0)));
    }
    return textureSampleGrad(bindless_textures[tex_idx], bindless_samplers[samp_idx], uv,
        coord.dx * coord.lod_scale, coord.dy * coord.lod_scale);
}

fn sample_surface_map(surface_index: u32, map: texture_2d<f32>, filter_sampler: sampler, coord: TextureCoordinates) -> vec4f {
    var mapped = coord;
    if (surfaces[surface_index].flags.w & SHARP_BILINEAR) != 0u {
        mapped.uv = sharp_bilinear_uv(coord, vec2f(textureDimensions(map, 0)));
    }
    return sample_material(map, filter_sampler, mapped);
}

fn sample_material(map: texture_2d<f32>, filter_sampler: sampler, coord: TextureCoordinates) -> vec4f {
    // Explicit gradients retain transformed UVs and remain valid in non-uniform material branches.
    return textureSampleGrad(map, filter_sampler, coord.uv, coord.dx * coord.lod_scale, coord.dy * coord.lod_scale);
}

@if(PBR_FULL)
fn sample_scalar_map(source: ScalarSource, coord: TextureCoordinates) -> f32 {
    return sample_layer_scalar(source, coord.uv, coord.dx, coord.dy, coord.lod_bias);
}

fn tangent_frame(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool,
    n: vec3f, slot: u32, coord: TextureCoordinates,
) -> mat3x3f {
    let bit = 1u << slot;
    // Asset tangents follow untransformed UV0. Use the sampled mapping for derivative tangents.
    var tangent = input.tangent.xyz;
    var handedness = input.tangent.w;
    if handedness == 0.0 || (surfaces[surface_index].flags.y & bit) != 0u {
        let du = coord.dx;
        let dv = coord.dy;
        let determinant = du.x * dv.y - du.y * dv.x;
        if !(abs(determinant) > 0.0) {
            return mat3x3f(vec3f(0.0), vec3f(0.0), n);
        }
        tangent = (g.dx * dv.y - g.dy * du.y) * sign(determinant);
        let bitangent = (g.dy * du.x - g.dx * dv.x) * sign(determinant);
        handedness = sign(dot(cross(n, tangent), bitangent));
    } else {
        handedness = sign(handedness) * select(-1.0, 1.0, front);
    }
    tangent = unit(tangent - n * dot(n, tangent), vec3(0.0));
    let bitangent = cross(n, tangent) * handedness;
    return mat3x3f(tangent, bitangent, n);
}

fn mapped_normal(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool,
    n: vec3f, slot: u32, normal_scale: f32,
    @if(!BINDLESS_MATERIALS) map: texture_2d<f32>,
    @if(!BINDLESS_MATERIALS) filter_sampler: sampler,
) -> vec3f {
    let bit = 1u << slot;
    if (surfaces[surface_index].flags.z & bit) == 0u {
        return n;
    }
    if (surfaces[surface_index].flags.w & TRIPLANAR) != 0u {
        let projection = surfaces[surface_index].uv_transform[2];
        let weights = projection_weights(n, projection.v.w);
        let rows = surfaces[surface_index].uv_transform[slot];
        var perturbation = vec3f(0.0);
        for (var axis = 0u; axis < 3u; axis += 1u) {
            let coord = projected_coordinates(input, g, rows, axis, projection.u.w);
            @if(!BINDLESS_MATERIALS) let tex = sample_surface_map(surface_index, map, filter_sampler, coord).xyz * 2.0 - 1.0;
            @if(BINDLESS_MATERIALS) let tex = sample_bindless_slot(surface_index, slot, coord, true).xyz * 2.0 - 1.0;
            let z = select(tex.z, sqrt(max(0.0, 1.0 - dot(tex.xy, tex.xy))),
                (surfaces[surface_index].flags.z & (bit << 16u)) != 0u);
            let xy = unit(vec3f(rows.u.xy, 0.0), vec3f(0.0)).xy * tex.x
                + unit(vec3f(rows.v.xy, 0.0), vec3f(0.0)).xy * tex.y;
            var gradient = vec3f(0.0);
            gradient[(axis + 1u) % 3u] = xy.x;
            gradient[(axis + 2u) % 3u] = xy.y;
            perturbation += gradient * (weights[axis] / max(z, 0.1));
        }
        // Project the blended slopes into the actual tangent plane. A flat map
        // preserves the surface normal on both sides of every projection seam.
        return unit(n + normal_scale * (perturbation - n * dot(n, perturbation)), n);
    }
    let coord = material_coordinates(input, surface_index, g, slot);
    @if(!BINDLESS_MATERIALS) var texture_normal = sample_surface_map(surface_index, map, filter_sampler, coord).xyz * 2.0 - 1.0;
    @if(BINDLESS_MATERIALS) var texture_normal = sample_bindless_slot(surface_index, slot, coord, true).xyz * 2.0 - 1.0;
    if (surfaces[surface_index].flags.z & (bit << 16u)) != 0u {
        texture_normal.z = sqrt(max(0.0, 1.0 - dot(texture_normal.xy, texture_normal.xy)));
    }

    let frame = tangent_frame(input, surface_index, g, front, n, slot, coord);
    let mapped = vec3f(texture_normal.xy * normal_scale, texture_normal.z);
    return unit(frame * mapped, n);
}

fn geometric_normal(g: MaterialGradients) -> vec3f {
    return unit(cross(g.dy, g.dx), vec3f(0.0, 1.0, 0.0));
}

fn facing_normal(input: Varyings, front: bool, geometric: vec3f) -> vec3f {
    return unit(input.normal * select(-1.0, 1.0, front), geometric);
}

@if(PBR_FULL)
fn parallax_varyings(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool, toward_source: vec3f) -> Varyings {
    var mapped = input;
    if surfaces[surface_index].anisotropy_height.z > 0.0 && (surfaces[surface_index].flags.z & (1u << 14u)) != 0u {
        let coord = material_coordinates(input, surface_index, g, 14u);
        let n = facing_normal(input, front, geometric_normal(g));
        let frame = tangent_frame(input, surface_index, g, front, n, 14u, coord);
        let ray = transpose(frame) * unit(toward_source, n);
        let area = coord.dx.x * coord.dy.y - coord.dx.y * coord.dy.x;
        if abs(area) > 1e-12 && dot(ray.xy, ray.xy) > 0.0 {
            let travel = -ray.xy * min(surfaces[surface_index].anisotropy_height.z / max(ray.z, 0.05), 4.0);
            let offset = travel * parallax_depth(surfaces[surface_index].layer_sources[9], coord.uv, coord.dx, coord.dy, travel, ray.z, coord.lod_bias);
            // Convert the height-map offset to screen derivatives so every map retains its UV set and transform.
            let pixels = vec2f(offset.x * coord.dy.y - offset.y * coord.dy.x,
                coord.dx.x * offset.y - coord.dx.y * offset.x) / area;
            let shifted = input.uv + g.uv_dx * pixels.x + g.uv_dy * pixels.y;
            if all((bitcast<vec4u>(shifted) & vec4u(0x7f800000u)) != vec4u(0x7f800000u)) {
                mapped.uv = shifted;
            }
        }
    }
    return mapped;
}

fn coverage_value(value: f32, fallback: f32) -> f32 {
    return saturate(finite_scalar(value, fallback));
}

// Both graph-generated and handwritten hooks feed this boundary before decals,
// transmission coverage, blended shading and the Full/Lean lighting paths.
fn sanitize_surface(raw: SurfaceOverrideOutput, facing: vec3f, lit: bool) -> SurfaceOverrideOutput {
    var surface = raw;
    surface.base_color.a = coverage_value(raw.base_color.a, 0.0);
    surface.alpha_cutoff = coverage_value(raw.alpha_cutoff, 1.0);
    if lit {
        surface.roughness = surface_roughness(raw.roughness);
        surface.metallic = coverage_value(raw.metallic, 0.0);
        surface.ao = coverage_value(raw.ao, 1.0);
        surface.world_normal = surface_normal(raw.world_normal, facing);
        surface.base_color = vec4f(finite_rgb(raw.base_color.rgb, vec3f(0.0)), surface.base_color.a);
        surface.emissive = finite_rgb(raw.emissive, vec3f(0.0));
    }
    return surface;
}

@if(PBR_FULL)
const DETAIL_ALBEDO = 1u;
@if(PBR_FULL)
const DETAIL_NORMAL = 2u;
@if(PBR_FULL)
const DETAIL_ROUGHNESS = 4u;
@if(PBR_FULL)
const DETAIL_MASK = 8u;

@if(PBR_FULL)
struct DetailedSurface {
    color: vec3f,
    normal: vec3f,
    roughness: f32,
}

@if(PBR_FULL)
fn authored_detail(input: Varyings, surface_index: u32, g: MaterialGradients, front: bool,
    facing: vec3f, base: DetailedSurface) -> DetailedSurface {
    let layer = surfaces[surface_index].detail;
    let second = layer.mapping == 1u;
    let mesh = TextureCoordinates(select(input.uv.xy, input.uv.zw, second),
        select(g.uv_dx.xy, g.uv_dx.zw, second), select(g.uv_dy.xy, g.uv_dy.zw, second),
        g.lod_bias, g.lod_scale);
    var mask = layer.strength;
    if (layer.maps & DETAIL_MASK) != 0u {
        mask *= sample_scalar_map(surfaces[surface_index].detail_mask, mesh);
    }
    if mask <= 0.0 {
        return base;
    }

    let scale = layer.uv_scale;
    let projected = layer.mapping == 2u;
    var weights = vec3f(1.0, 0.0, 0.0);
    if projected {
        weights = projection_weights(facing, layer.sharpness);
    }
    var albedo = vec3f(0.0);
    var roughness = 0.0;
    var slopes = vec3f(0.0);
    var result = base;
    for (var axis = 0u; axis < select(1u, 3u, projected); axis += 1u) {
        var coord = TextureCoordinates(mesh.uv * scale, mesh.dx * scale, mesh.dy * scale,
            g.lod_bias, g.lod_scale);
        if projected {
            let rows = UvRows(vec4f(scale.x, 0.0, 0.0, 0.0), vec4f(0.0, scale.y, 0.0, 0.0));
            coord = projected_coordinates(input, g, rows, axis, 1.0);
        }
        let weight = weights[axis];
        if (layer.maps & DETAIL_ALBEDO) != 0u {
            albedo += weight * vec3f(sample_scalar_map(surfaces[surface_index].detail_albedo, coord),
                sample_scalar_map(detail_channel(surfaces[surface_index].detail_albedo, 1u), coord),
                sample_scalar_map(detail_channel(surfaces[surface_index].detail_albedo, 2u), coord));
        }
        if (layer.maps & DETAIL_ROUGHNESS) != 0u {
            roughness += weight * sample_scalar_map(surfaces[surface_index].detail_roughness, coord);
        }
        if (layer.maps & DETAIL_NORMAL) != 0u {
            let xy = 2.0 * vec2f(sample_scalar_map(surfaces[surface_index].detail_normal, coord),
                sample_scalar_map(detail_channel(surfaces[surface_index].detail_normal, 1u), coord)) - 1.0;
            let z = sqrt(max(0.0, 1.0 - dot(xy, xy)));
            if projected {
                var slope = vec3f(0.0);
                slope[(axis + 1u) % 3u] = xy.x;
                slope[(axis + 2u) % 3u] = xy.y;
                slopes += slope * (weight / max(z, 0.1));
            } else {
                // Whiteout in the detail tangent frame. Slot 16 selects derivative tangents for UV1.
                let frame = tangent_frame(input, surface_index, g, front, facing, 16u, coord);
                // A collapsed derivative frame can have a valid tangent but zero handedness.
                // Only an orthonormal frame (including mirrored charts) has transpose as inverse.
                if dot(frame[0], frame[0]) > 0.5 && dot(frame[1], frame[1]) > 0.5
                    && abs(determinant(frame)) > 0.5 {
                    let mapped = transpose(frame) * base.normal;
                    let amount = mask * layer.normal_strength;
                    let blended = vec3f(mapped.xy + amount * xy, mapped.z * mix(1.0, z, amount));
                    result.normal = unit(frame * blended, base.normal);
                }
            }
        }
    }
    if (layer.maps & DETAIL_ALBEDO) != 0u {
        result.color = base.color * mix(vec3f(1.0), 2.0 * albedo, mask * layer.albedo_strength);
    }
    if (layer.maps & DETAIL_ROUGHNESS) != 0u {
        result.roughness = clamp(base.roughness + (2.0 * roughness - 1.0) * mask * layer.roughness_strength, 0.045, 1.0);
    }
    if projected && (layer.maps & DETAIL_NORMAL) != 0u {
        let tangent = slopes - base.normal * dot(base.normal, slopes);
        result.normal = unit(base.normal + tangent * (mask * layer.normal_strength), base.normal);
    }
    return result;
}

fn material_surface(input: Varyings, raw_uv: vec4f, surface_index: u32, g: MaterialGradients, front: bool) -> SurfaceOverrideOutput {
    let geometric = geometric_normal(g);
    let facing = facing_normal(input, front, geometric);
    var base = base_color(input, surface_index, g, facing);
    @if(PBR_LIT && !BINDLESS_MATERIALS) var normal = mapped_normal(input, surface_index, g, front, facing, 2u, surfaces[surface_index].surface.z, normal_image, normal_sampler);
    @if(BINDLESS_MATERIALS) var normal = mapped_normal(input, surface_index, g, front, facing, 2u, surfaces[surface_index].surface.z);
    @if(!PBR_LIT) let normal = facing;
    @if(PBR_LIT && !BINDLESS_MATERIALS) let metal_rough = sample_surface_map(surface_index, metal_rough_image, metal_rough_sampler, material_coordinates(input, surface_index, g, 1u)).bg;
    @if(BINDLESS_MATERIALS) let metal_rough = sample_bindless_slot(surface_index, 1u, material_coordinates(input, surface_index, g, 1u), true).bg;
    @if(!PBR_LIT) let metal_rough = vec2f(1.0);
    let metal = clamp(surfaces[surface_index].surface.x * metal_rough.x, 0.0, 1.0);
    var rough = clamp(surfaces[surface_index].surface.y * metal_rough.y, 0.045, 1.0);
    if (surfaces[surface_index].flags.w & DETAIL) != 0u {
        let detail = surfaces[surface_index].uv_transform[0];
        let strengths = surfaces[surface_index].uv_transform[1];
        let coord = material_coordinates(input, surface_index, g, 0u);
        var p = vec3f(coord.uv, 0.0);
        var footprint = max(length(coord.dx), length(coord.dy));
        let projected = (surfaces[surface_index].flags.w & TRIPLANAR) != 0u;
        if projected {
            let scale = surfaces[surface_index].uv_transform[2].u.w;
            p = input.world * scale;
            footprint = max(length(g.dx), length(g.dy)) * scale;
        }
        // Band-limit the micro-height field as the pattern approaches Nyquist.
        let fade = 1.0 - smoothstep(0.2, 0.5, footprint * detail.u.w);
        let phase = p * (6.2831853 * detail.u.w);
        let wave = sin(phase);
        let height = fade * (wave.x + wave.y + wave.z) / 3.0;
        base = vec4f(base.rgb * (1.0 + height * detail.v.w), base.a);
        rough = clamp(rough + height * strengths.u.w, 0.045, 1.0);
        @if(PBR_LIT) if strengths.v.w > 0.0 {
            var gradient = cos(phase);
            if !projected {
                let frame = tangent_frame(input, surface_index, g, front, facing, 0u, coord);
                gradient = frame * vec3f(gradient.xy, 0.0);
            }
            let slope = gradient - normal * dot(normal, gradient);
            normal = unit(normal - slope * (fade * strengths.v.w / 3.0), normal);
        }
    }
    @if(PBR_FULL) if (surfaces[surface_index].flags.w & AUTHORED_DETAIL) != 0u {
        let detailed = authored_detail(input, surface_index, g, front, facing, DetailedSurface(base.rgb, normal, rough));
        base = vec4f(detailed.color, base.a);
        normal = detailed.normal;
        rough = detailed.roughness;
    }
    @if(PBR_LIT && !BINDLESS_MATERIALS) let occlusion = sample_material(occlusion_image, occlusion_sampler, material_coordinates(input, surface_index, g, 3u)).r;
    @if(BINDLESS_MATERIALS) let occlusion = sample_bindless_slot(surface_index, 3u, material_coordinates(input, surface_index, g, 3u), false).r;
    @if(!PBR_LIT) let occlusion = 1.0;
    var ao = mix(1.0, occlusion, surfaces[surface_index].surface.w);
    if (surfaces[surface_index].flags.w & VERTEX_ALPHA_AS_AO) != 0u {
        ao *= clamp(input.color.a, 0.0, 1.0);
    }
    if (surfaces[surface_index].flags.w & INSTANCE_CUSTOM_X_AS_AO) != 0u {
        ao *= clamp(input.instance_custom.x, 0.0, 1.0);
    }
    @if(PBR_LIT && !BINDLESS_MATERIALS) let emissive_sample = sample_surface_map(surface_index, emissive_image, emissive_sampler, material_coordinates(input, surface_index, g, 4u)).rgb;
    @if(BINDLESS_MATERIALS) let emissive_sample = sample_bindless_slot(surface_index, 4u, material_coordinates(input, surface_index, g, 4u), true).rgb;
    @if(!PBR_LIT) let emissive_sample = vec3f(1.0);
    let emissive = surfaces[surface_index].emissive_cutoff.rgb * emissive_sample;
    let cutoff = surfaces[surface_index].emissive_cutoff.w;

    @if(MATERIAL_HOOKS) let rows = draws[input.draw_surface.x].world_from_local_rows;
    @if(MATERIAL_HOOKS) let basis = transpose(mat3x3f(rows[0].xyz, rows[1].xyz, rows[2].xyz));
    @if(MATERIAL_HOOKS) let surface = surface_override(SurfaceOverrideInput(
        input.relative, input.world, normal, geometric, raw_uv.xy, raw_uv.zw, input.color, base, metal, rough, ao, emissive, cutoff, front,
        view.globals.wind_motion.z, input.instance_custom, input.instance_color,
        local_direction(input.draw_surface.x, toward_camera(input.relative)), basis[0], basis[1], basis[2],
    ));
    @if(!MATERIAL_HOOKS) let surface = SurfaceOverrideOutput(base, normal, metal, rough, ao, emissive, cutoff);
    @if(PBR_LIT) let lit = (surfaces[surface_index].flags.w & MATERIAL_UNLIT) == 0u;
    @if(!PBR_LIT) let lit = false;
    return sanitize_surface(surface, facing, lit);
}

@if(PBR_LIT)
fn toward_light_relative(light: Light, relative: vec3<f32>) -> vec4<f32> {
    if light.kind == AREA {
        return area_light_center(light, relative);
    }
    return punctual_light_relative(light, relative);
}

@if(PBR_LIT)
fn punctual_light_relative(light: Light, relative: vec3f) -> vec4f {
    if light.kind == DIRECTIONAL {
        return vec4(-light.direction_outer.xyz, 1.0);
    }
    let delta = light.position_range.xyz - relative;
    let distance = length(delta);
    let l = unit(delta, vec3(0.0));
    if !(light.position_range.w > distance) { return vec4f(0.0); }
    let ratio = distance / light.position_range.w;
    let window = max(0.0, 1.0 - pow(ratio, 4.0));
    var attenuation = window * window / max(distance * distance, 0.01);
    if light.kind == SPOT {
        let cos_angle = dot(-l, light.direction_outer.xyz);
        let outer = light.direction_outer.w;
        let ramp = clamp((cos_angle - outer) / max(light.inner - outer, 0.00001), 0.0, 1.0);
        attenuation *= ramp * ramp;
    }
    return vec4(l, attenuation);
}
