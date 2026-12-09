import package::post::fullscreen::fullscreen_position;
import package::world3d::froxel_grid::{
    FogParameters, HALF_FLOAT_MAX, depth_slice, ndc_from_uv, slice_depth,
};

@group(0) @binding(0) var<uniform> fog: FogParameters;
@group(0) @binding(1) var opaque_depth: texture_depth_2d;
@group(0) @binding(2) var integrated: texture_3d<f32>;
@group(0) @binding(3) var trilinear: sampler;

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(index), 0.0, 1.0);
}

@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let viewport_start = vec2i(fog.viewport.xy);
    let viewport_end = viewport_start + vec2i(fog.viewport.zw) - 1;
    let texel = clamp(vec2i(position.xy), viewport_start, viewport_end);
    let uv = clamp((position.xy - fog.viewport.xy) / fog.viewport.zw, vec2f(0.0), vec2f(1.0));
    // The renderer supplies the nearest covered reverse-Z sample for 4x MSAA.
    let depth = textureLoad(opaque_depth, texel, 0);
    var distance = fog.distance.y;
    if depth > 0.0 {
        let relative = fog.clip_to_relative * vec4f(ndc_from_uv(uv), depth, 1.0);
        if relative.w > 0.0 {
            distance = min(dot(relative.xyz, fog.view_depth_axis.xyz) / relative.w, distance);
        }
    }
    // Cleared depth represents sky. It receives the full finite fog path.
    if distance <= fog.distance.x {
        return vec4f(0.0, 0.0, 0.0, 1.0);
    }
    let slices = f32(fog.grid.z);
    let slice = depth_slice(fog, distance);
    let boundary = floor(slice);
    let front = slice_depth(fog, boundary);
    let back = slice_depth(fog, min(boundary + 1.0, slices));
    let fraction = clamp((distance - front) / max(back - front, 1.0e-8), 0.0, 1.0);
    let w = (boundary + fraction - 0.5) / slices;
    var result = textureSampleLevel(integrated, trilinear, vec3f(uv, w), 0.0);
    if boundary == 0.0 {
        // Slice zero stores the first segment's far boundary. The near boundary is vacuum.
        result = mix(vec4f(0.0, 0.0, 0.0, 1.0), result, fraction);
    }
    return vec4f(min(result.rgb * fog.origin_exposure.w, vec3f(HALF_FLOAT_MAX)), result.a);
}
