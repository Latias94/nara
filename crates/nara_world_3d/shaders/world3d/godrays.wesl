import package::core::scattering::henyey_greenstein;
import package::pbr::view_lighting::{DirectionalCascades, directional_visibility};
import package::post::fullscreen::fullscreen_position;
import package::world3d::clouds::{
    VolumeView, VolumeWind, volume_wind_offset, volume_texel, volume_ray, volume_end, volume_jitter, volume_geometry,
    upsample_volume, volume_fog_transmission, reproject_volume,
};
import package::world3d::clouds_noise::value_noise_3d;

struct GodrayUniform {
    view: VolumeView,
    csm: DirectionalCascades,
    sun_direction: vec4f,
    radiance: vec4f,
    scattering: vec4f, // Density, anisotropy, dust strength, dust frequency.
    dust: vec4f, // Camera-relative dust phase (XYZ).
    wind: VolumeWind,
    steps: vec4u,
}

@group(0) @binding(0) var<uniform> rays: GodrayUniform;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var shaft_color: texture_2d<f32>;
@group(0) @binding(3) var shaft_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(4) var shadow_map: texture_depth_2d_array;
@group(0) @binding(5) var shadow_sampler: sampler_comparison;
@group(0) @binding(6) var geometry_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(7) var geometry: texture_2d<f32>;
@group(0) @binding(8) var history_color: texture_2d<f32>;
@group(0) @binding(9) var history_geometry: texture_2d<f32>;
@group(0) @binding(12) var wind_noise: texture_2d<f32>;
@group(0) @binding(13) var wind_sampler: sampler;

fn sun_visibility(point: vec3f) -> f32 {
    return directional_visibility(shadow_map, shadow_sampler, rays.csm, point + rays.view.origin.xyz, vec3f(0.0),
        rays.sun_direction.xyz, 0.0, vec3f(0.0), vec3f(0.0), 1u);
}

fn shaft_density(point: vec3f, stride: f32) -> f32 {
    let strength = rays.scattering.z;
    let footprint = stride * rays.scattering.w;
    if strength <= 0.0 || footprint >= 1.0 {
        return rays.scattering.x;
    }
    let wind = volume_wind_offset(rays.wind, point.xz, stride, wind_noise, wind_sampler);
    let uvw = (point - vec3f(wind.x, 0.0, wind.y)) * rays.scattering.w + rays.dust.xyz;
    let base = value_noise_3d(uvw) - 0.5;
    let fine = value_noise_3d(uvw * 2.0 + vec3f(12.5, 31.75, 5.0)) - 0.5;
    let detail = fine * (1.0 - smoothstep(0.18, 0.5, footprint));
    let contrast = strength * (1.0 - smoothstep(0.35, 1.0, footprint));
    return rays.scattering.x * (1.0 + contrast * (1.3 * base + 0.55 * detail));
}

@compute @workgroup_size(8, 8)
fn raymarch(@builtin(global_invocation_id) id: vec3u) {
    let size = rays.view.image_size.xy;
    if any(id.xy >= size) {
        return;
    }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let texel = volume_texel(rays.view, textureDimensions(opaque_depth), uv);
    let ray = volume_ray(rays.view, texel);
    let depth = textureLoad(opaque_depth, texel, 0);
    let end = volume_end(ray, depth, rays.view.reprojection.x);
    let step_length = end / f32(rays.steps.x);
    let jitter = volume_jitter(rays.view, texel);
    var transmittance = 1.0;
    var scattering = 0.0;
    var weighted_distance = 0.0;
    for (var i = 0u; i < rays.steps.x; i += 1u) {
        let t = (f32(i) + jitter) * step_length;
        let point = ray.origin + ray.direction * t;
        let step_transmittance = exp(-step_length * shaft_density(point, step_length));
        let weight = sun_visibility(point) * volume_fog_transmission(rays.view, point) * transmittance * (1.0 - step_transmittance);
        scattering += weight;
        weighted_distance += t * weight;
        transmittance *= step_transmittance;
        if transmittance < 0.005 {
            break;
        }
    }
    let phase = henyey_greenstein(dot(ray.direction, rays.sun_direction.xyz), rays.scattering.y);
    let result = min(rays.radiance.rgb * (scattering * phase), vec3f(65504.0));
    let hit = select(-1.0, weighted_distance / max(scattering, 1e-5), scattering > 1e-5);
    if all(id.xy < textureDimensions(geometry_output)) {
        textureStore(geometry_output, id.xy, volume_geometry(rays.view, ray, hit, end, depth));
    }
    textureStore(shaft_output, id.xy, vec4f(result, 0.0));
}

@compute @workgroup_size(8, 8)
fn resolve_history(@builtin(global_invocation_id) id: vec3u) {
    let size = rays.view.image_size.xy;
    if any(id.xy >= size) {
        return;
    }
    let uv = (vec2f(id.xy) + 0.5) / vec2f(size);
    let texel = volume_texel(rays.view, textureDimensions(opaque_depth), uv);
    let ray = volume_ray(rays.view, texel);
    let result = reproject_volume(rays.view, vec2i(id.xy), ray, shaft_color, geometry, history_color, history_geometry);
    textureStore(shaft_output, id.xy, result);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let texel = vec2i(pixel.xy);
    let ray = volume_ray(rays.view, texel);
    let limit = volume_end(ray, textureLoad(opaque_depth, texel, 0), rays.view.reprojection.x);
    return upsample_volume(rays.view, shaft_color, opaque_depth, pixel.xy, limit);
}
