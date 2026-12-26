const TRAIL_RES: u32 = 256u;

struct TrailUniform {
    // [shift_x, shift_z, interactor_count, reset_history]
    grid: vec4i,
    // [texel_size, decay_factor, extent_m, trail_ref_y]
    params: vec4f,
}

struct TrailInteractor {
    // [rel_x, world_y_minus_ref_y, rel_z, radius]
    pos_radius: vec4f,
    // [axis_x, axis_y, axis_z, half_height]
    axis_half_height: vec4f,
    // [vel_x, vel_z, strength, falloff]
    motion_strength: vec4f,
}

@group(0) @binding(0) var<uniform> trail: TrailUniform;
@group(0) @binding(1) var<storage, read> interactors: array<TrailInteractor>;
@group(0) @binding(2) var prev_trail: texture_2d<f32>;
@group(0) @binding(3) var next_trail: texture_storage_2d<rgba16float, write>;

@compute @workgroup_size(8, 8, 1)
fn cs_trail(@builtin(global_invocation_id) gid: vec3u) {
    if gid.x >= TRAIL_RES || gid.y >= TRAIL_RES {
        return;
    }
    let coord = vec2i(gid.xy);
    var state = vec4f(0.0);
    if trail.grid.w == 0 {
        let prev_coord = coord + trail.grid.xy;
        if prev_coord.x >= 0
            && prev_coord.x < i32(TRAIL_RES)
            && prev_coord.y >= 0
            && prev_coord.y < i32(TRAIL_RES)
        {
            state = textureLoad(prev_trail, prev_coord, 0) * trail.params.y;
            if state.z < 1.0e-4 {
                state = vec4f(0.0);
            }
        }
    }

    let count = u32(max(trail.grid.z, 0));
    if count > 0u {
        let texel_xz = (vec2f(gid.xy) + vec2f(0.5)) * trail.params.x;
        var stamp_crush = 0.0;
        var stamp_bend = vec2f(0.0);
        var stamp_weight = 0.0;
        var stamp_y_sum = 0.0;

        for (var i = 0u; i < count; i += 1u) {
            let row = interactors[i];
            let radius = row.pos_radius.w;
            let falloff = max(row.motion_strength.w, 1.0e-4);
            let axis_xz = row.axis_half_height.xz;
            let half_h = row.axis_half_height.w;
            let reach = radius + falloff + length(axis_xz) * half_h + trail.params.x * 0.5;
            let delta = texel_xz - row.pos_radius.xz;
            if dot(delta, delta) >= reach * reach {
                continue;
            }
            let seg_len_sq = dot(axis_xz, axis_xz);
            var seg_t = 0.0;
            if seg_len_sq > 1.0e-6 && half_h > 0.0 {
                seg_t = clamp(dot(delta, axis_xz) / seg_len_sq, -half_h, half_h);
            }
            let sep = delta - axis_xz * seg_t;
            let dist = length(sep);
            let outside = dist - radius;
            let weight = clamp(
                row.motion_strength.z * (1.0 - smoothstep(0.0, falloff, outside)),
                0.0,
                1.0,
            );
            if weight <= 0.0 {
                continue;
            }
            let radial = select(vec2f(0.0), sep / max(dist, 0.05), dist > 1.0e-4);
            let vel = row.motion_strength.xy;
            let vel_len = length(vel);
            let vel_dir = select(vec2f(0.0), vel / max(vel_len, 1.0e-4), vel_len > 0.05);
            let push_raw = radial + vel_dir * min(vel_len * 0.35, 0.65);
            let push_len = length(push_raw);
            let push_dir = select(vec2f(1.0, 0.0), push_raw / push_len, push_len > 1.0e-4);
            let w2 = weight * weight;
            stamp_bend += push_dir * w2;
            stamp_y_sum += row.pos_radius.y * w2;
            stamp_weight += w2;
            stamp_crush = max(stamp_crush, weight);
        }

        if stamp_crush > 0.0 {
            let new_dir = stamp_bend / max(stamp_weight, 1.0e-6);
            let new_dir_len = length(new_dir);
            let norm_new_dir = select(vec2f(0.0), new_dir / new_dir_len, new_dir_len > 1.0e-4);
            let new_y = stamp_y_sum / max(stamp_weight, 1.0e-6);

            let prev_crush = state.z;
            let merged_crush = max(prev_crush, stamp_crush);
            let blend = clamp(stamp_crush / max(prev_crush + stamp_crush, 1.0e-5), 0.0, 1.0);
            let prev_dir = select(vec2f(0.0), state.xy / max(prev_crush, 1.0e-4), prev_crush > 1.0e-4);
            let dir_mix = max(blend, select(0.0, 0.85, stamp_crush >= prev_crush));
            let combined_dir = mix(prev_dir, norm_new_dir, dir_mix);
            let c_len = length(combined_dir);
            let final_dir = select(norm_new_dir, combined_dir / c_len, c_len > 1.0e-4);

            let prev_y = select(new_y, state.w / max(prev_crush, 1.0e-4), prev_crush > 1.0e-4);
            let final_y = mix(prev_y, new_y, blend);
            state = vec4f(final_dir * merged_crush, merged_crush, final_y * merged_crush);
        }
    }

    textureStore(next_trail, coord, state);
}
