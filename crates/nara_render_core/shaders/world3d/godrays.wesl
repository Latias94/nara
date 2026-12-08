import package::post::fullscreen::fullscreen_position;
import package::world3d::clouds::{
    VolumeView, volume_texel, volume_ray, volume_end, interleaved_gradient_noise,
    henyey_greenstein, upsample_volume,
};

struct GodrayUniform {
    view: VolumeView,
    matrices: array<mat4x4f, 3>,
    splits: vec4f,
    depth_axis: vec4f,
    shadow_bias: vec4f,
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

fn cascade_visibility(point: vec4f, cascade: u32) -> f32 {
    let clip = rays.matrices[cascade] * point;
    let ndc = clip.xyz / clip.w;
    let uv = ndc.xy * vec2f(0.5, -0.5) + 0.5;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return 1.0;
    }
    let depth = min(ndc.z + rays.shadow_bias[cascade], 1.0);
    return textureSampleCompareLevel(shadow_map, shadow_sampler, uv, i32(cascade), depth);
}

fn sun_visibility(world: vec3f) -> f32 {
    let point = vec4f(world, 1.0);
    let depth = dot(point, rays.depth_axis);
    if depth >= rays.splits.z {
        return 1.0;
    }
    let cascade = u32(depth > rays.splits.x) + u32(depth > rays.splits.y);
    let previous = select(0.0, rays.splits[max(cascade, 1u) - 1u], cascade > 0u);
    let end = rays.splits[cascade];
    let start = mix(end, previous, rays.splits.w);
    let visibility = cascade_visibility(point, cascade);
    if depth <= start {
        return visibility;
    }
    var next = 1.0;
    if cascade < 2u {
        next = cascade_visibility(point, cascade + 1u);
    }
    return mix(visibility, next, smoothstep(start, end, depth));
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
        scattering += sun_visibility(point) * transmittance * (1.0 - step_transmittance);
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
