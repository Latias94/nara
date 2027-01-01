import package::pbr::froxel_lut::{
    nara_surface_froxel_combine,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};
import package::post::fullscreen::fullscreen_position;
import package::world3d::froxel_grid::{FogParameters, HALF_FLOAT_MAX, ndc_from_uv, fog_ray, aerial_sky, aerial_transmission};

@group(0) @binding(0) var<uniform> fog: FogParameters;
@group(0) @binding(1) var opaque_depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var integrated: texture_3d<f32>;
@group(0) @binding(3) var linear_clamp: sampler;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

// Filter XY at slice centers. Optical depth and radiance have different Z weights.
fn froxel_apply_boundary(uv: vec2f, slice: i32, slices: f32) -> vec4f {
    let z = (f32(slice) + 0.5) / slices;
    return textureSampleLevel(integrated, linear_clamp, vec3f(uv, z), 0.0);
}

fn froxel_apply_sample_fog(uv: vec2f, depth: f32, range: vec4f) -> vec4f {
    if nara_surface_skip_froxel(range, depth) {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let coords = nara_surface_froxel_coords(fog.grid.xyz, uv, depth, range);
    let back = froxel_apply_boundary(uv, coords.slice, coords.slices);
    if coords.distance >= range.y {
        return vec4f(back.rgb, exp(-back.a));
    }
    var front = vec4f(0.0);
    if coords.slice > 0 {
        front = froxel_apply_boundary(uv, coords.slice - 1, coords.slices);
    }
    return nara_surface_froxel_combine(front, back, coords, range);
}

fn composite(position: vec4f, depth: f32) -> vec4f {
    let uv = clamp((position.xy - vec2f(fog.region.active_rect.xy)) / vec2f(fog.region.active_rect.zw), vec2f(0.0), vec2f(1.0));
    // Cleared depth represents sky. It receives the full finite fog path.
    var unclamped_depth = fog.distance.y;
    if depth > 0.0 {
        let relative = fog.clip_to_relative * vec4f(ndc_from_uv(uv), depth, 1.0);
        if relative.w > 0.0 {
            unclamped_depth = dot(relative.xyz, fog.view_depth_axis.xyz) / relative.w;
        }
    }
    let distance = min(unclamped_depth, fog.distance.y);
    var result = froxel_apply_sample_fog(uv, distance, fog.distance);
    if fog.sky_flags.y > 0.0 && unclamped_depth > fog.distance.y {
        let ray = fog_ray(fog, uv);
        let ds = max(unclamped_depth - fog.distance.y, 0.0) * length(ray.per_metre);
        let direction = normalize(ray.per_metre);
        let far_t = aerial_transmission(fog.aerial, direction, ds);
        if far_t < 1.0 {
            let far_light = aerial_sky(fog, direction) * (1.0 - far_t);
            result = vec4f(result.rgb + result.a * far_light, result.a * far_t);
        }
    }
    return vec4f(min(result.rgb * fog.origin_exposure.w, vec3f(HALF_FLOAT_MAX)), 1.0 - result.a);
}

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = composite(position, textureLoad(opaque_depth, vec2i(position.xy), 0));
    // Skip ROP blending on fog-free pixels to save bandwidth and avoid sRGB round-trip drift on software Vulkan.
    if color.a <= 0.0 && all(color.rgb <= vec3f(0.0)) {
        discard;
    }
    return color;
}

@fragment fn fs_msaa(@builtin(position) position: vec4f, @builtin(sample_index) index: u32) -> @location(0) vec4f {
    let color = composite(position, textureLoad(opaque_depth_msaa, vec2i(position.xy), i32(index)));
    if color.a <= 0.0 && all(color.rgb <= vec3f(0.0)) {
        discard;
    }
    return color;
}
