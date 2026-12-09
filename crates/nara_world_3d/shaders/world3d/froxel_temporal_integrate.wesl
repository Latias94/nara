import package::world3d::froxel_grid::{
    FogParameters, HALF_FLOAT_MAX, atlas_from_froxel, depth_slice, fog_ray, froxel_position,
    froxel_uv, slice_depth, uv_from_ndc,
};

@group(0) @binding(0) var<uniform> fog: FogParameters;
@group(0) @binding(1) var current_scatter: texture_2d<f32>;
@group(0) @binding(2) var previous_scatter: texture_3d<f32>;
@group(0) @binding(3) var trilinear: sampler;
@group(0) @binding(4) var history: texture_storage_3d<rgba16float, write>;
@group(0) @binding(5) var integrated: texture_storage_3d<rgba16float, write>;

fn reproject_scatter(relative: vec3f, current: vec4f) -> vec4f {
    let clip = fog.relative_to_prev_clip * vec4f(relative, 1.0);
    let view_depth = dot(vec4f(relative, 1.0), fog.prev_depth_axis);
    if clip.w <= 0.0 || view_depth < fog.distance.x || view_depth > fog.distance.y {
        return current;
    }
    let previous_slice = depth_slice(fog, view_depth) + 0.5 - fog.temporal.y;
    let uvw = vec3f(uv_from_ndc(clip.xy / clip.w), previous_slice / f32(fog.grid.z));
    if any(uvw < vec3f(0.0)) || any(uvw > vec3f(1.0)) {
        return current;
    }
    let previous = textureSampleLevel(previous_scatter, trilinear, uvw, 0.0);
    // Reject across a change in medium density, including reprojection from vacuum.
    // Current empty cells skip history entirely so a moving emitter leaves no fog in vacuum.
    let difference = abs(previous.a - current.a) / max(max(previous.a, current.a), 1.0e-6);
    let weight = fog.temporal.z * (1.0 - smoothstep(0.25, 0.85, difference));
    return mix(current, previous, weight);
}

@compute @workgroup_size(8, 8, 1)
fn cs_main(@builtin(global_invocation_id) thread: vec3u) {
    if any(thread.xy >= fog.grid.xy) {
        return;
    }
    let ray = fog_ray(fog, froxel_uv(fog, thread.xy));
    let path_per_metre = length(ray.per_metre);
    var accumulated = vec3f(0.0);
    var transmittance = 1.0;
    var start = fog.distance.x;
    for (var z = 0u; z < fog.grid.z; z += 1u) {
        let cell = vec3u(thread.xy, z);
        var sample = textureLoad(current_scatter, atlas_from_froxel(fog, cell), 0);
        if fog.temporal.z > 0.0 && any(sample > vec4f(0.0)) {
            sample = reproject_scatter(froxel_position(fog, ray, z), sample);
        }
        textureStore(history, cell, sample);
        let end = slice_depth(fog, f32(z + 1u));
        let step = max(end - start, 0.0) * path_per_metre;
        let optical_depth = sample.a * step;
        let step_transmittance = exp(-optical_depth);
        // Analytic integral of a constant source over the segment, using its series
        // near zero to avoid cancellation and to include purely emissive media.
        var source_weight = step * (1.0 - 0.5 * optical_depth);
        if optical_depth > 1.0e-3 {
            source_weight = (1.0 - step_transmittance) / sample.a;
        }
        accumulated += transmittance * sample.rgb * source_weight;
        transmittance *= step_transmittance;
        textureStore(integrated, cell, vec4f(min(accumulated, vec3f(HALF_FLOAT_MAX)), transmittance));
        start = end;
    }
}
