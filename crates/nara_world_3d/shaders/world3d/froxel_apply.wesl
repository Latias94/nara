import package::pbr::froxel_lut::{
    nara_surface_aerial_extend, nara_surface_Medium, nara_surface_vacuum,
    nara_surface_coverage_transmission,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};
import package::post::fullscreen::fullscreen_position;
import package::world3d::froxel_grid::{FogParameters, HALF_FLOAT_MAX, ndc_from_uv};

@group(0) @binding(0) var<uniform> fog: FogParameters;
@group(0) @binding(1) var opaque_depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var integrated: texture_3d<f32>;
@group(0) @binding(3) var linear_clamp: sampler;

struct CompositeVertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) attenuation: u32,
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) pass_index: u32) -> CompositeVertex {
    return CompositeVertex(vec4f(fullscreen_position(index), 0.0, 1.0), pass_index);
}

// Filter XY at slice centers. Interpolate opacity and residual together in Z.
fn froxel_apply_boundary(uv: vec2f, slice: i32, slices: f32) -> vec4f {
    let z = (f32(slice) + 0.5) / slices;
    return textureSampleLevel(integrated, linear_clamp, vec3f(uv, z), 0.0);
}

fn composite(position: vec4f, depth: f32) -> nara_surface_Medium {
    let uv = clamp((position.xy - vec2f(fog.region.active_rect.xy)) / vec2f(fog.region.active_rect.zw), vec2f(0.0), vec2f(1.0));
    // Cleared depth represents sky. It receives the full finite fog path.
    var unclamped_depth = fog.medium.range.y;
    if depth > 0.0 {
        let relative = fog.clip_to_relative * vec4f(ndc_from_uv(uv), depth, 1.0);
        if relative.w > 0.0 {
            unclamped_depth = dot(relative.xyz, fog.view_depth_axis.xyz) / relative.w;
        }
    }
    if nara_surface_skip_froxel(fog.medium.range, unclamped_depth) { return nara_surface_vacuum(); }
    let coords = nara_surface_froxel_coords(fog.grid.xyz, uv, unclamped_depth, fog.medium.range);
    let planes = f32(textureDimensions(integrated).z);
    let back = froxel_apply_boundary(uv, coords.slice, planes);
    var front = vec4f(0.0);
    if coords.slice > 0 && unclamped_depth < fog.medium.range.y {
        front = froxel_apply_boundary(uv, coords.slice - 1, planes);
    }
    var source = vec4f(0.0);
    if fog.medium.horizon.w > 0.0 {
        source = froxel_apply_boundary(uv, i32(fog.grid.z), planes);
    }
    return nara_surface_aerial_extend(fog.medium, unclamped_depth, coords, front, back, source, depth <= 0.0);
}

// Core blending has no dual-source RGB factors. Multiply the destination by
// spectral T first, then add the source. Scalar fog needs only the second draw.
fn output_medium(result: nara_surface_Medium, attenuation: u32) -> vec4f {
    if attenuation != 0u {
        if all(result.transmission >= vec3f(1.0)) { discard; }
        return vec4f(result.transmission, 1.0);
    }
    let rgb = min(result.scatter * fog.origin_exposure.w, vec3f(HALF_FLOAT_MAX));
    return vec4f(rgb, 1.0 - nara_surface_coverage_transmission(result));
}

@fragment fn fs_main(input: CompositeVertex) -> @location(0) vec4f {
    let color = output_medium(composite(input.position, textureLoad(opaque_depth, vec2i(input.position.xy), 0)), input.attenuation);
    if color.a <= 0.0 && all(color.rgb <= vec3f(0.0)) {
        discard;
    }
    return color;
}

@fragment fn fs_msaa(input: CompositeVertex, @builtin(sample_index) index: u32) -> @location(0) vec4f {
    let color = output_medium(composite(input.position, textureLoad(opaque_depth_msaa, vec2i(input.position.xy), i32(index))), input.attenuation);
    if color.a <= 0.0 && all(color.rgb <= vec3f(0.0)) {
        discard;
    }
    return color;
}
