import package::core::math::{unit};
import package::pbr::bindings::{BASE_COLOR_PREMULTIPLIED, DIRECTIONAL, Light, SPOT, SurfaceData, UvRows, USE_VERTEX_COLORS, base_image, base_sampler, draws, view};
@if(PBR_LIT) import package::pbr::area_light::{AREA, area_light_center};
@if(PBR_LIT) import package::pbr::bindings::{
    emissive_image, emissive_sampler, metal_rough_image, metal_rough_sampler,
    normal_image, normal_sampler, occlusion_image, occlusion_sampler,
};
@if(PBR_FULL) import package::pbr::bindings::ScalarSource;
@if(PBR_FULL) import package::pbr::layer_scalars::{sample_layer_scalar, parallax_depth};
import package::pbr::hooks::SurfaceOverrideOutput;
@if(MATERIAL_HOOKS) import package::pbr::hooks::{SurfaceOverrideInput, surface_override};
import package::pbr::vertex::{Varyings};

fn transform_uv(uv: vec3f, rows: UvRows) -> vec2f {
    return vec2f(dot(rows.u.xyz, uv), dot(rows.v.xyz, uv));
}

fn base_color(input: Varyings, surface: SurfaceData, g: MaterialGradients) -> vec4f {
    let coord = material_coordinates(input, surface, g, 0u);
    var sampled = sample_material(base_image, base_sampler, coord);
    if (surface.flags.w & BASE_COLOR_PREMULTIPLIED) != 0u {
        var straight = vec3f(0.0);
        if sampled.a > 0.0 {
            straight = sampled.rgb / sampled.a;
        }
        sampled = vec4f(straight, sampled.a);
    }
    let vertex_color = select(vec4f(1.0), input.color, (surface.flags.w & USE_VERTEX_COLORS) != 0u);
    return sampled * surface.base_color * draws[input.draw_index].instance_color * vertex_color;
}

struct MaterialGradients {
    dx: vec3f,
    dy: vec3f,
    uv_dx: vec4f,
    uv_dy: vec4f,
    lod_bias: f32,
    lod_scale: f32,
};

fn material_gradients_with_bias(input: Varyings, lod_bias: f32) -> MaterialGradients {
    return MaterialGradients(
        dpdx(input.relative),
        dpdy(input.relative),
        dpdx(input.uv),
        dpdy(input.uv),
        lod_bias,
        exp2(lod_bias),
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

fn material_coordinates(input: Varyings, surface: SurfaceData, g: MaterialGradients, slot: u32) -> TextureCoordinates {
    let second = (surface.flags.x & (1u << slot)) != 0u;
    let rows = surface.uv_transform[slot];
    let uv = input.uv;
    return TextureCoordinates(
        transform_uv(vec3f(select(uv.xy, uv.zw, second), 1.0), rows),
        transform_uv(vec3f(select(g.uv_dx.xy, g.uv_dx.zw, second), 0.0), rows),
        transform_uv(vec3f(select(g.uv_dy.xy, g.uv_dy.zw, second), 0.0), rows),
        g.lod_bias,
        g.lod_scale,
    );
}

fn sample_material(map: texture_2d<f32>, filter_sampler: sampler, coord: TextureCoordinates) -> vec4f {
    // Explicit gradients retain transformed UVs and remain valid in non-uniform material branches.
    return textureSampleGrad(map, filter_sampler, coord.uv, coord.dx * coord.lod_scale, coord.dy * coord.lod_scale);
}

@if(PBR_FULL)
fn sample_scalar_map(source: ScalarSource, coord: TextureCoordinates) -> f32 {
    return sample_layer_scalar(source, coord.uv, coord.dx, coord.dy, coord.lod_bias);
}

fn tangent_frame(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool,
    n: vec3f, slot: u32, coord: TextureCoordinates,
) -> mat3x3f {
    let bit = 1u << slot;
    // Asset tangents follow untransformed UV0. Use the sampled mapping for derivative tangents.
    var tangent = input.tangent.xyz;
    var handedness = input.tangent.w;
    if handedness == 0.0 || (surface.flags.y & bit) != 0u {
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

fn mapped_normal(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool,
    n: vec3f, slot: u32, normal_scale: f32, map: texture_2d<f32>, filter_sampler: sampler,
) -> vec3f {
    let bit = 1u << slot;
    if (surface.flags.z & bit) == 0u {
        return n;
    }
    let coord = material_coordinates(input, surface, g, slot);
    var texture_normal = sample_material(map, filter_sampler, coord).xyz * 2.0 - 1.0;
    if (surface.flags.z & (bit << 16u)) != 0u {
        texture_normal.z = sqrt(max(0.0, 1.0 - dot(texture_normal.xy, texture_normal.xy)));
    }

    let frame = tangent_frame(input, surface, g, front, n, slot, coord);
    let mapped = vec3f(texture_normal.xy * normal_scale, texture_normal.z);
    return unit(frame * mapped, n);
}

fn geometric_normal(g: MaterialGradients) -> vec3f {
    return unit(cross(g.dy, g.dx), vec3f(0.0, 1.0, 0.0));
}

fn facing_normal(input: Varyings, front: bool, geometric: vec3f) -> vec3f {
    return unit(input.normal * select(-1.0, 1.0, front), geometric);
}

fn material_varyings(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool) -> Varyings {
    @if(PBR_FULL) return parallax_varyings(input, surface, g, front,
        select(-view.forward.xyz, -input.relative, view.eye.w != 0.0));
    @if(!PBR_FULL) return input;
}

@if(PBR_FULL)
fn parallax_varyings(input: Varyings, surface: SurfaceData, g: MaterialGradients, front: bool, toward_source: vec3f) -> Varyings {
    var mapped = input;
    if surface.anisotropy_height.z > 0.0 && (surface.flags.z & (1u << 14u)) != 0u {
        let coord = material_coordinates(input, surface, g, 14u);
        let n = facing_normal(input, front, geometric_normal(g));
        let frame = tangent_frame(input, surface, g, front, n, 14u, coord);
        let ray = transpose(frame) * unit(toward_source, n);
        let area = coord.dx.x * coord.dy.y - coord.dx.y * coord.dy.x;
        if abs(area) > 1e-12 && dot(ray.xy, ray.xy) > 0.0 {
            let travel = -ray.xy * min(surface.anisotropy_height.z / max(ray.z, 0.05), 4.0);
            let offset = travel * parallax_depth(surface.layer_sources[9], coord.uv, coord.dx, coord.dy, travel, ray.z, coord.lod_bias);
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
    // NaN and both infinities have an all-ones exponent. Check the bits before
    // using floating-point comparison or clamp, which may assume finite operands.
    if (bitcast<u32>(value) & 0x7f800000u) == 0x7f800000u {
        return fallback;
    }
    return clamp(value, 0.0, 1.0);
}

fn material_surface(input: Varyings, raw_uv: vec4f, stock: SurfaceData, g: MaterialGradients, front: bool) -> SurfaceOverrideOutput {
    let base = base_color(input, stock, g);
    let geometric = geometric_normal(g);
    let facing = facing_normal(input, front, geometric);
    @if(PBR_LIT) let normal = mapped_normal(input, stock, g, front, facing, 2u, stock.surface.z, normal_image, normal_sampler);
    @if(!PBR_LIT) let normal = facing;
    @if(PBR_LIT) let metal_rough = sample_material(metal_rough_image, metal_rough_sampler, material_coordinates(input, stock, g, 1u)).bg;
    @if(!PBR_LIT) let metal_rough = vec2f(1.0);
    let metal = clamp(stock.surface.x * metal_rough.x, 0.0, 1.0);
    let rough = clamp(stock.surface.y * metal_rough.y, 0.045, 1.0);
    @if(PBR_LIT) let occlusion = sample_material(occlusion_image, occlusion_sampler, material_coordinates(input, stock, g, 3u)).r;
    @if(!PBR_LIT) let occlusion = 1.0;
    let ao = mix(1.0, occlusion, stock.surface.w);
    @if(PBR_LIT) let emissive_sample = sample_material(emissive_image, emissive_sampler, material_coordinates(input, stock, g, 4u)).rgb;
    @if(!PBR_LIT) let emissive_sample = vec3f(1.0);
    let emissive = stock.emissive_cutoff.rgb * emissive_sample;
    let cutoff = stock.emissive_cutoff.w;

    @if(MATERIAL_HOOKS) var surface = surface_override(SurfaceOverrideInput(
        input.world, normal, geometric, raw_uv.xy, raw_uv.zw, input.color, base, metal, rough, ao, emissive, cutoff, front,
        view.globals.wind_motion.z, draws[input.draw_index].custom,
    ));
    @if(!MATERIAL_HOOKS) var surface = SurfaceOverrideOutput(base, normal, metal, rough, ao, emissive, cutoff);
    surface.base_color.a = coverage_value(surface.base_color.a, 0.0);
    surface.alpha_cutoff = coverage_value(surface.alpha_cutoff, 1.0);
    return surface;
}

@if(PBR_LIT)
fn toward_light_relative(light: Light, relative: vec3<f32>) -> vec4<f32> {
    if light.kind == DIRECTIONAL {
        return vec4(-light.direction_outer.xyz, 1.0);
    }
    if light.kind == AREA {
        return area_light_center(light, relative);
    }
    let delta = light.position_range.xyz - relative;
    let distance = length(delta);
    let l = unit(delta, vec3(0.0));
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

@if(PBR_LIT)
fn toward_light(light: Light, world: vec3<f32>) -> vec4<f32> {
    return toward_light_relative(light, world - view.camera_world_origin.xyz);
}
