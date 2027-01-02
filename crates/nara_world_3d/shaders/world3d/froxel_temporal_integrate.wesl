import package::pbr::froxel_lut::nara_surface_extinction;
import package::world3d::froxel_grid::{
    FogParameters, HALF_FLOAT_MAX, atlas_from_froxel, depth_slice, directional_source,
    fog_ray, froxel_position, froxel_uv, is_wet_column, slice_depth, submersion_mode,
    uv_from_ndc, water_source_texel,
};

@group(0) @binding(0) var<uniform> fog: FogParameters;
@group(0) @binding(1) var current_scatter: texture_2d<f32>;
@group(0) @binding(2) var previous_scatter: texture_3d<f32>;
@group(0) @binding(3) var trilinear: sampler;
@group(0) @binding(4) var history: texture_storage_3d<rgba16float, write>;
@group(0) @binding(5) var integrated: texture_storage_3d<rgba16float, write>;

fn reproject_scatter(cell: vec3u, relative: vec3f, current: vec4f) -> vec4f {
    let clip = fog.relative_to_prev_clip * vec4f(relative, 1.0);
    let view_depth = dot(vec4f(relative, 1.0), fog.prev_depth_axis);
    if clip.w <= 0.0 || view_depth < fog.medium.range.x || view_depth > fog.medium.range.y {
        return current;
    }
    let previous_slice = depth_slice(fog, view_depth) + 0.5 - fog.temporal.y;
    let uvw = vec3f(uv_from_ndc(clip.xy / clip.w), previous_slice / f32(fog.grid.z));
    if any(uvw < vec3f(0.0)) || any(uvw > vec3f(1.0)) {
        return current;
    }
    let previous = textureSampleLevel(previous_scatter, trilinear, uvw, 0.0);
    // Check radiance too so a purely emissive volume can enter or leave vacuum.
    if all(previous == vec4f(0.0)) {
        return current;
    }
    let difference = abs(previous.a - current.a) / max(max(previous.a, current.a), 1.0e-6);
    // Angular distance rejects hue flips independently of brightness and extinction.
    let agreement = dot(current.rgb, previous.rgb) /
        max(length(current.rgb) * length(previous.rgb), 1.0e-12);
    let hue_weight = select(smoothstep(0.55, 0.9, agreement), 1.0,
        all(current.rgb == vec3f(0.0)) && all(previous.rgb == vec3f(0.0)));
    let weight = fog.temporal.z * hue_weight * (1.0 - smoothstep(0.25, 0.85, difference));
    if weight <= 0.0 { return current; }

    var low = current;
    var high = current;
    for (var y = -1; y <= 1; y += 1) {
        for (var x = -1; x <= 1; x += 1) {
            let xy = clamp(vec2i(cell.xy) + vec2i(x, y), vec2i(0), vec2i(fog.grid.xy) - 1);
            let texel = atlas_from_froxel(fog, vec3u(vec2u(xy), cell.z));
            let neighbor = textureLoad(current_scatter, texel, 0);
            low = min(low, neighbor);
            high = max(high, neighbor);
        }
    }
    // Keep a soft shoulder outside the range for gradual changes in illumination.
    let tolerance = max(high - low, vec4f(0.25 * length(current.rgb)));
    let bounded = clamp(previous, max(low - tolerance, vec4f(0.0)), high + tolerance);
    let excess = length(previous.rgb - bounded.rgb) / max(length(high.rgb), 1.0e-6);
    // Preserve convergence through moderate exposure changes. Once the excess
    // exceeds ten current neighborhood peaks, discard history in one frame.
    let rejection = smoothstep(4.5, 10.0, excess);
    return mix(current, mix(previous, bounded, 0.08), weight * (1.0 - rejection));
}

@compute @workgroup_size(8, 8, 1)
fn cs_main(@builtin(global_invocation_id) thread: vec3u) {
    if any(thread.xy >= fog.grid.xy) {
        return;
    }
    let uv = froxel_uv(fog, thread.xy);
    let ray = fog_ray(fog, uv);
    let path_per_metre = length(ray.per_metre);
    let mode = submersion_mode(fog);
    // Water-2A (P1-1 & P1-8): Unified wet-column classification matching inject, light, and apply.
    let is_wet = is_wet_column(fog, uv);

    var water_source = vec3f(0.0);
    if mode != 0u {
        water_source = textureLoad(current_scatter, water_source_texel(fog), 0).rgb;
    }
    let source = directional_source(fog, ray.per_metre, water_source, is_wet);
    if fog.medium.horizon.w > 0.0 {
        textureStore(integrated, vec3u(thread.xy, fog.grid.z), source);
    }
    var col_extinction = vec3f(0.0);
    if is_wet {
        col_extinction = fog.origin_exposure.xyz;
    } else if fog.waterline_flags.w > 0.5 {
        col_extinction = nara_surface_extinction(fog.medium);
    }
    // Water-2A (P1-9): Publish per-column RGB extinction + wet flag in plane `grid.z + 1` during
    // Straddling so transparent PBR, VFX, and GPU particles reconstruct exact underwater/air paths.
    if fog.medium.horizon.w > 1.5 {
        textureStore(
            integrated,
            vec3u(thread.xy, fog.grid.z + 1u),
            vec4f(col_extinction, select(0.0, 1.0, is_wet)),
        );
    }
    let axial_extinction = col_extinction * source.a;
    var accumulated = vec3f(0.0);
    var accumulated_depth = 0.0;
    var start = fog.medium.range.x;
    for (var z = 0u; z < fog.grid.z; z += 1u) {
        let cell = vec3u(thread.xy, z);
        var sample = textureLoad(current_scatter, atlas_from_froxel(fog, cell), 0);
        if fog.temporal.z > 0.0 && any(sample > vec4f(0.0)) {
            sample = reproject_scatter(cell, froxel_position(fog, ray, z), sample);
        }
        textureStore(history, cell, sample);
        let end = slice_depth(fog, f32(z + 1u));
        let step = max(end - start, 0.0) * path_per_metre;
        let optical_depth = sample.a * step;
        let tau = optical_depth + axial_extinction * max(end - start, 0.0);
        let weight = select(vec3f(1.0) - 0.5 * tau,
            (vec3f(1.0) - exp(-tau)) / max(tau, vec3f(1.0e-6)), tau > vec3f(1.0e-3));
        let incident = exp(-accumulated_depth - axial_extinction * (start - fog.medium.range.x));
        accumulated += incident * (sample.rgb - sample.a * source.rgb) * weight * step;
        accumulated_depth += optical_depth;
        // Filter the residual and its matching local opacity in the same linear space.
        let opacity = saturate(1.0 - exp(-accumulated_depth));
        textureStore(integrated, cell, vec4f(clamp(accumulated,
            vec3f(-HALF_FLOAT_MAX), vec3f(HALF_FLOAT_MAX)), opacity));
        start = end;
    }
}
