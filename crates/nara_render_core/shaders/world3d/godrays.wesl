import package::pbr::view_lighting::{DirectionalCascades, directional_visibility};
import package::post::fullscreen::fullscreen_position;
import package::world3d::clouds::{
    VolumeView, volume_texel, volume_ray, volume_end, interleaved_gradient_noise,
    henyey_greenstein, upsample_volume, volume_fog_transmission,
};

struct GodrayUniform {
    view: VolumeView,
    csm: DirectionalCascades,
    sun_direction: vec4f,
    radiance: vec4f,
    scattering: vec4f, // Density, anisotropy, distance cap.
    steps: vec4u,
}

@group(0) @binding(0) var<uniform> rays: GodrayUniform;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var shaft_color: texture_2d<f32>;
@group(0) @binding(3) var shaft_output: texture_storage_2d<rgba16float, write>;
@group(0) @binding(4) var shadow_map: texture_depth_2d_array;
@group(0) @binding(5) var shadow_sampler: sampler_comparison;

fn sun_visibility(world: vec3f) -> f32 {
    return directional_visibility(shadow_map, shadow_sampler, rays.csm, world, vec3f(0.0),
        rays.sun_direction.xyz, 0.0, vec3f(0.0), vec3f(0.0), 1u);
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
    let end = volume_end(ray, textureLoad(opaque_depth, texel, 0), rays.scattering.z);
    let step_length = end / f32(rays.steps.x);
    let step_transmittance = exp(-step_length * rays.scattering.x);
    let jitter = interleaved_gradient_noise(texel);
    var transmittance = 1.0;
    var scattering = 0.0;
    for (var i = 0u; i < rays.steps.x; i += 1u) {
        let point = ray.origin + ray.direction * ((f32(i) + jitter) * step_length);
        scattering += sun_visibility(point) * volume_fog_transmission(rays.view, point) * transmittance * (1.0 - step_transmittance);
        transmittance *= step_transmittance;
        if transmittance < 0.005 {
            break;
        }
    }
    let phase = henyey_greenstein(dot(ray.direction, rays.sun_direction.xyz), rays.scattering.y);
    let result = min(rays.radiance.rgb * (scattering * phase), vec3f(65504.0));
    textureStore(shaft_output, id.xy, vec4f(result, 0.0));
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) pixel: vec4f) -> @location(0) vec4f {
    let texel = vec2i(pixel.xy);
    let ray = volume_ray(rays.view, texel);
    let limit = volume_end(ray, textureLoad(opaque_depth, texel, 0), rays.scattering.z);
    return upsample_volume(rays.view, shaft_color, opaque_depth, ray, pixel.xy, limit, rays.scattering.z);
}
