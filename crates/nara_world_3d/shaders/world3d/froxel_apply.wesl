import package::pbr::froxel_lut::nara_surface_sample_fog;
import package::post::fullscreen::fullscreen_position;
import package::world3d::froxel_grid::{FogParameters, HALF_FLOAT_MAX, ndc_from_uv};

@group(0) @binding(0) var<uniform> fog: FogParameters;
@if(FROXEL_MSAA) @group(0) @binding(1) var opaque_depth_msaa: texture_depth_multisampled_2d;
@if(!FROXEL_MSAA) @group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var integrated: texture_storage_3d<rgba16float, read>;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

fn composite(position: vec4f, depth: f32) -> vec4f {
    let uv = clamp((position.xy - fog.viewport.xy) / fog.viewport.zw, vec2f(0.0), vec2f(1.0));
    // Cleared depth represents sky. It receives the full finite fog path.
    var distance = fog.distance.y;
    if depth > 0.0 {
        let relative = fog.clip_to_relative * vec4f(ndc_from_uv(uv), depth, 1.0);
        if relative.w > 0.0 {
            distance = min(dot(relative.xyz, fog.view_depth_axis.xyz) / relative.w, distance);
        }
    }
    let result = nara_surface_sample_fog(integrated, uv, distance, fog.distance);
    return vec4f(min(result.rgb * fog.origin_exposure.w, vec3f(HALF_FLOAT_MAX)), 1.0 - result.a);
}

@if(!FROXEL_MSAA) @fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let color = composite(position, textureLoad(opaque_depth, vec2i(position.xy), 0));
    // Skip ROP blending on fog-free pixels to save bandwidth and avoid sRGB round-trip drift on software Vulkan.
    if color.a <= 0.0 && all(color.rgb <= vec3f(0.0)) {
        discard;
    }
    return color;
}

@if(FROXEL_MSAA) @fragment fn fs_main(@builtin(position) position: vec4f, @builtin(sample_index) index: u32) -> @location(0) vec4f {
    let color = composite(position, textureLoad(opaque_depth_msaa, vec2i(position.xy), i32(index)));
    if color.a <= 0.0 && all(color.rgb <= vec3f(0.0)) {
        discard;
    }
    return color;
}
