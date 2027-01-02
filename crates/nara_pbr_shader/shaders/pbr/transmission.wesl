import package::pbr::bindings::{surfaces, draws, view};
import package::pbr::brdf::fresnel;
import package::pbr::numeric::{finite_scalar, finite_rgb, surface_ior};
import package::pbr::fragment::{MaterialGradients, material_coordinates, sample_scalar_map};
import package::pbr::reflections::ibl_sampler;
import package::pbr::vertex::Varyings;

@group(3) @binding(2) var scene_color_image: texture_2d<f32>;
@if(CUSTOM_MATERIAL) @group(3) @binding(3) var scene_color_sampler: sampler;

fn transmission_local_uv(attachment_uv: vec2f) -> vec2f {
    let inset = view.attachment_inverse_size.xy * 0.5;
    let bounds = view.scene_color_bounds;
    return (attachment_uv - bounds.xy + inset) / max(bounds.zw - bounds.xy + 2.0 * inset, vec2f(1e-8));
}

fn active_size() -> vec2u {
    let bounds = view.scene_color_bounds;
    return vec2u(round((bounds.zw - bounds.xy) / view.attachment_inverse_size.xy)) + vec2u(1u);
}

fn mip_uv(local: vec2f, level: u32) -> vec2f {
    let size = vec2f(max(active_size() >> vec2u(level), vec2u(1u)));
    let texel = clamp(local * size, vec2f(0.5), size - 0.5);
    return texel / vec2f(textureDimensions(scene_color_image, level));
}

fn transmission_uv(attachment_uv: vec2f) -> vec2f {
    return mip_uv(transmission_local_uv(attachment_uv), 0u);
}

fn transmission_amount(input: Varyings, surface_index: u32, g: MaterialGradients) -> f32 {
    return clamp(finite_scalar(surfaces[surface_index].transmission.x, 0.0) * sample_scalar_map(
        surfaces[surface_index].layer_sources[3], material_coordinates(input, surface_index, g, 10u),
    ), 0.0, 1.0);
}

fn transmit_scene(input: Varyings, surface_index: u32, g: MaterialGradients, geometric: vec3f,
    n: vec3f, v: vec3f, roughness: f32, base: vec3f, f0: vec3f, front_scattering: vec3f,
) -> vec3f {
    let ior = surface_ior(surfaces[surface_index].transmission.y);
    // The explicit zero IOR is a perfect dielectric reflector.
    if ior == 0.0 || !(dot(n, v) > 0.0) {
        return vec3f(0.0);
    }
    let ray = refract(-v, n, 1.0 / ior);
    if !(dot(ray, ray) > 0.0) { return vec3f(0.0); }
    let boundary = select(-geometric, geometric, dot(geometric, v) >= 0.0);
    let thickness = surfaces[surface_index].transmission.z * max(0.0, sample_scalar_map(
        surfaces[surface_index].layer_sources[4], material_coordinates(input, surface_index, g, 11u),
    ));
    let rows = draws[input.draw_surface.x].world_from_local_rows;
    // Transform the slab's plane equation by the model transpose to measure world thickness.
    let world_thickness = thickness * length(mat3x3f(rows[0].xyz, rows[1].xyz, rows[2].xyz) * boundary);
    let path = world_thickness / max(-dot(boundary, ray), 0.125);
    let exit = view.world_to_clip * vec4f(input.relative + ray * path, 1.0);
    let bounds = view.scene_color_bounds;
    let inset = view.attachment_inverse_size.xy * 0.5;
    var attachment_uv = input.position.xy * view.attachment_inverse_size.xy;
    if exit.w > 1e-8 {
        let local = exit.xy / exit.w * vec2f(0.5, -0.5) + 0.5;
        attachment_uv = mix(bounds.xy - inset, bounds.zw + inset, local);
    }
    // The snapshot contains only the active viewport, with its own mip chain.
    let uv = transmission_local_uv(clamp(attachment_uv, bounds.xy, bounds.zw));
    let size = active_size();
    let max_level = f32(firstLeadingBit(max(size.x, size.y)));
    let lod = roughness * clamp((ior - 1.0) * 2.0, 0.0, 1.0) * max_level;
    @if(CUSTOM_MATERIAL) let sampler_binding = scene_color_sampler;
    @else let sampler_binding = ibl_sampler;
    // Clamp the bilinear footprint independently on both levels, including odd dimensions.
    let low = floor(lod);
    let high = ceil(lod);
    let a = textureSampleLevel(scene_color_image, sampler_binding, mip_uv(uv, u32(low)), low);
    let b = textureSampleLevel(scene_color_image, sampler_binding, mip_uv(uv, u32(high)), high);
    let background = mix(a.rgb, b.rgb, fract(lod));
    var attenuation = vec3f(1.0);
    if path > 0.0 && surfaces[surface_index].transmission.w > 0.0 {
        let optical_depth = clamp(path * surfaces[surface_index].transmission.w, 1e-12, 1e6);
        attenuation = pow(saturate(finite_rgb(surfaces[surface_index].attenuation.rgb, vec3f(1.0))), vec3f(optical_depth));
    }
    let reflectance = select(fresnel(f0, clamp(dot(n, v), 0.0, 1.0)), f0, ior == 1.0);
    // The snapshot is already exposed and includes the camera-to-surface in-scattering.
    return max(background - front_scattering, vec3f(0.0)) * base * attenuation * (vec3f(1.0) - reflectance);
}
