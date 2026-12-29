import package::run_scan::{batch_meta, scan, inclusive_scan};

struct CullParams {
    viewport_origin: vec2u,
    instance_count: u32,
    argument_count: u32,
    current_clip: mat4x4f,
    previous_clip: mat4x4f,
    camera_origin: vec3f,
    min_screen_pixels: f32,
    viewport_size: vec2f,
    flags: u32,
    slot_stride: u32,
}

struct InstanceBounds {
    minimum: vec3f,
    draw_slot: u32,
    maximum: vec3f,
    lod_group_plus_one: u32,
}

struct DrawIndexedIndirectArgs {
    index_count: u32,
    instance_count: u32,
    first_index: u32,
    base_vertex: i32,
    first_instance: u32,
}

struct DrawTemplate {
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    bounds_base: u32,
    slot_base: u32,
    instance_count: u32,
    submesh_count: u32,
    view_instance_base: u32,
    lod_level: u32,
    lod_count: u32,
    lod_hysteresis: f32,
    lod_transition_width: f32,
    lod1_transition: vec2f,
    lod2_transition: vec2f,
}

const OCCLUDED: u32 = 1u;
const MAIN: u32 = 2u;
const RECOVERED: u32 = 4u;
const IN_TRANSITION: u32 = 1u << 12u;
const PREV_HIZ_VALID: u32 = 1u;
const PREV_LOD_HISTORY_VALID: u32 = 2u;
const MULTI_DRAW: u32 = 4u;
const SHARED_FIRST_INSTANCE: u32 = 8u;
const LOD_HISTORY_NONE: u32 = 0xffffffffu;
const UNBOUNDED_CUTOFF: f32 = 1.0e30;

@group(0) @binding(0) var<uniform> params: CullParams;
@group(0) @binding(1) var<storage, read> bounds: array<InstanceBounds>;
@group(0) @binding(2) var<storage, read> templates: array<DrawTemplate>;
@group(0) @binding(3) var<storage, read_write> indirect: array<DrawIndexedIndirectArgs>;
@group(0) @binding(4) var<storage, read_write> flags: array<u32>;
@group(0) @binding(5) var hiz: texture_2d<f32>;
@group(0) @binding(6) var<storage, read_write> draw_slots: array<vec4u>;
@group(0) @binding(7) var<storage, read_write> lod_history: array<u32>;

var<workgroup> batch_info: vec4u;
@group(0) @binding(8) var<storage, read> runs: array<vec2u>;

fn row(matrix: mat4x4f, index: u32) -> vec4f {
    return vec4f(matrix[0][index], matrix[1][index], matrix[2][index], matrix[3][index]);
}

fn outside_frustum(aabb: InstanceBounds, matrix: mat4x4f) -> bool {
    let col_x = row(matrix, 0u);
    let col_y = row(matrix, 1u);
    let col_z = row(matrix, 2u);
    let col_w = row(matrix, 3u);
    // WebGPU clip volume is -w <= x,y <= w and 0 <= z <= w.
    let planes = array(col_w + col_x, col_w - col_x, col_w + col_y, col_w - col_y, col_z, col_w - col_z);
    let center = aabb.minimum * 0.5 + aabb.maximum * 0.5;
    let half_size = aabb.maximum * 0.5 - aabb.minimum * 0.5;
    let sphere_radius = length(half_size);
    for (var plane_index = 0u; plane_index < 6u; plane_index++) {
        let plane = planes[plane_index];
        let normal = plane.xyz;
        let distance = dot(normal, center) + plane.w;
        let tolerance = 1e-6 * (dot(abs(normal), abs(center) + half_size) + abs(plane.w) + 1.0);
        if distance + sphere_radius * length(normal) < -tolerance { return true; }
        if distance + dot(abs(normal), half_size) < -tolerance { return true; }
    }
    return false;
}

fn too_small_on_screen(aabb: InstanceBounds, matrix: mat4x4f, viewport: vec2f, min_pixels: f32) -> bool {
    if min_pixels <= 0.0 {
        return false;
    }
    let row3 = row(matrix, 3u);
    if dot(row3.xyz, row3.xyz) <= 1e-12 {
        let w = abs(row3.w);
        if !(w > 1e-5) {
            return false;
        }
        let half = aabb.maximum * 0.5 - aabb.minimum * 0.5;
        let px_x = dot(abs(row(matrix, 0u).xyz), half) * viewport.x / w;
        let px_y = dot(abs(row(matrix, 1u).xyz), half) * viewport.y / w;
        return max(px_x, px_y) < min_pixels;
    }
    var ndc_min = vec2f(1e30);
    var ndc_max = vec2f(-1e30);
    for (var corner_index = 0u; corner_index < 8u; corner_index++) {
        let corner = select(aabb.minimum, aabb.maximum, (vec3u(corner_index) & vec3u(1u, 2u, 4u)) != vec3u(0u));
        let clip_pos = matrix * vec4f(corner, 1.0);
        if !(clip_pos.w > 1e-5) {
            return false;
        }
        let ndc = clip_pos.xy / clip_pos.w;
        ndc_min = min(ndc_min, ndc);
        ndc_max = max(ndc_max, ndc);
    }
    let span = (ndc_max - ndc_min) * 0.5 * viewport;
    return max(span.x, span.y) < min_pixels;
}

fn meets_transition(distance_to_camera: f32, footprint: f32, transition: vec2f) -> bool {
    return distance_to_camera >= transition.x && footprint <= transition.y;
}

fn meets_transition_hysteresis(
    distance_to_camera: f32,
    footprint: f32,
    transition: vec2f,
    prev_ge: bool,
    has_prev: bool,
    margin: f32,
    is_ortho: bool,
) -> bool {
    if !has_prev || margin <= 0.0 {
        return meets_transition(distance_to_camera, footprint, transition);
    }
    let d_thresh = select(transition.x + margin, max(transition.x - margin, 0.0), prev_ge);
    if transition.y >= UNBOUNDED_CUTOFF {
        return distance_to_camera >= d_thresh;
    }
    if is_ortho {
        // Orthographic screen footprint does not vary with distance; apply hysteresis
        // only to world distance and evaluate the fixed screen-fraction gate directly.
        return distance_to_camera >= d_thresh && footprint <= transition.y;
    }
    let scale = 1.0 + margin / max(transition.x, 1.0);
    let fp_thresh = select(transition.y / scale, transition.y * scale, prev_ge);
    return distance_to_camera >= d_thresh && footprint <= fp_thresh;
}

fn effective_cutoff(
    distance_to_camera: f32,
    footprint: f32,
    proj_scale: f32,
    transition: vec2f,
    is_ortho: bool,
) -> f32 {
    let base = max(transition.x, 0.0);
    if transition.y >= UNBOUNDED_CUTOFF {
        return base;
    }
    if is_ortho {
        return select(UNBOUNDED_CUTOFF, base, footprint <= transition.y);
    }
    let f_max = max(transition.y, 1.0e-6);
    let d_fp = select(proj_scale / f_max, distance_to_camera * (footprint / f_max), distance_to_camera > 1.0e-4);
    return max(base, d_fp);
}

fn encode_transition(outgoing: u32, incoming: u32, raw_fraction: f32) -> u32 {
    let q = u32(round(clamp(raw_fraction, 0.0, 1.0) * 65535.0));
    if q == 0u {
        return outgoing << 8u;
    }
    if q >= 65535u {
        return incoming << 8u;
    }
    return (outgoing << 8u) | (incoming << 10u) | IN_TRANSITION | (q << 16u);
}

fn hidden(aabb: InstanceBounds, matrix: mat4x4f) -> bool {
    var lower = vec2f(1.0);
    var upper = vec2f(0.0);
    var nearest = 0.0;
    // For positive clip W, projecting all eight corners bounds X/W, Y/W and Z/W.
    for (var corner_index = 0u; corner_index < 8u; corner_index++) {
        let corner = select(aabb.minimum, aabb.maximum, (vec3u(corner_index) & vec3u(1u, 2u, 4u)) != vec3u(0u));
        let clip = matrix * vec4f(corner, 1.0);
        if !(clip.w > 1e-6 && clip.z < clip.w * (1.0 - 1e-6)) { return false; }
        let ndc = clip.xyz / clip.w;
        let uv = ndc.xy * vec2f(0.5, -0.5) + vec2f(0.5);
        if !all(uv >= vec2f(0.0)) || !all(uv <= vec2f(1.0)) || !(ndc.z <= 1.0) { return false; }
        lower = min(lower, uv);
        upper = max(upper, uv);
        nearest = max(nearest, ndc.z);
    }

    let size = textureDimensions(hiz, 0);
    let last = vec2i(size) - vec2i(1);
    // Include adjacent pixels for subpixel projection and coverage roundoff.
    let first_pixel = vec2u(clamp(vec2i(floor(lower * vec2f(size))) - vec2i(1), vec2i(0), last));
    let last_pixel = vec2u(clamp(vec2i(floor(upper * vec2f(size))) + vec2i(1), vec2i(0), last));
    var span = max(last_pixel.x - first_pixel.x, last_pixel.y - first_pixel.y);
    var level = 0u;
    let last_level = textureNumLevels(hiz) - 1u;
    while span > 1u && level < last_level {
        span = (span + 1u) / 2u;
        level++;
    }
    // Odd edges were folded into the last mip texel. Shift then clamp to that texel.
    let limit = textureDimensions(hiz, level) - vec2u(1u);
    let begin = min(first_pixel >> vec2u(level), limit);
    let end = min(last_pixel >> vec2u(level), limit);
    var farthest = 1.0;
    for (var pixel_y = begin.y; pixel_y <= end.y; pixel_y++) {
        for (var pixel_x = begin.x; pixel_x <= end.x; pixel_x++) {
            farthest = min(farthest, textureLoad(hiz, vec2i(i32(pixel_x), i32(pixel_y)), i32(level)).r);
        }
    }
    return nearest + 1e-6 < farthest;
}

@compute @workgroup_size(64)
fn cull_main(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) groups: vec3u) {
    let slot = id.x + id.y * groups.x * 64u;
    if slot >= params.instance_count { return; }
    let aabb = bounds[slot];
    if outside_frustum(aabb, params.current_clip)
        || too_small_on_screen(aabb, params.current_clip, params.viewport_size, params.min_screen_pixels)
    {
        flags[slot] = 0u;
        lod_history[slot] = LOD_HISTORY_NONE;
        return;
    }
    let history_valid = (params.flags & PREV_LOD_HISTORY_VALID) != 0u;
    var lod_bits = 0u;
    if aabb.lod_group_plus_one == 0u {
        lod_history[slot] = LOD_HISTORY_NONE;
    } else {
        let head = templates[aabb.lod_group_plus_one - 1u];
        let center = aabb.minimum * 0.5 + aabb.maximum * 0.5;
        let diameter = length(aabb.maximum - aabb.minimum);
        let distance_to_camera = distance(center, params.camera_origin);
        let proj_scale = diameter * length(row(params.current_clip, 1u).xyz) * 0.5;
        let clip_w = (params.current_clip * vec4f(center, 1.0)).w;
        let footprint = proj_scale / max(clip_w, 1e-6);
        let margin = max(head.lod_hysteresis, 0.0);
        let width = max(head.lod_transition_width, 0.0);
        let prev_raw = select(LOD_HISTORY_NONE, lod_history[slot], history_valid);
        let has_prev = prev_raw != LOD_HISTORY_NONE;
        let row3 = row(params.current_clip, 3u);
        let is_ortho = dot(row3.xyz, row3.xyz) <= 1e-12;
        if width > 0.0 && head.lod_count > 1u {
            var d_eff = distance_to_camera;
            if has_prev {
                let prev_d = bitcast<f32>(prev_raw);
                d_eff = clamp(prev_d, max(distance_to_camera - margin, 0.0), distance_to_camera + margin);
            }
            lod_history[slot] = bitcast<u32>(d_eff);
            let c1 = effective_cutoff(distance_to_camera, footprint, proj_scale, head.lod1_transition, is_ortho);
            let has_lod2 = head.lod_count > 2u;
            let c2_raw = select(
                UNBOUNDED_CUTOFF,
                effective_cutoff(distance_to_camera, footprint, proj_scale, head.lod2_transition, is_ortho),
                has_lod2,
            );
            let c2 = max(c2_raw, c1);
            let half_w = width * 0.5;
            if c1 >= UNBOUNDED_CUTOFF * 0.5 {
                lod_bits = 0u;
            } else {
                let left1 = min(half_w, c1 * 0.5);
                let start1 = c1 - left1;
                let end1 = c1 + half_w;
                let t1 = clamp((d_eff - start1) / max(end1 - start1, 1.0e-6), 0.0, 1.0);
                let has_finite_c2 = has_lod2 && c2 < UNBOUNDED_CUTOFF * 0.5;
                var t2 = 0.0;
                if has_finite_c2 {
                    let left2 = min(half_w, c2 * 0.5);
                    let start2 = c2 - left2;
                    let end2 = c2 + half_w;
                    t2 = min(t1, clamp((d_eff - start2) / max(end2 - start2, 1.0e-6), 0.0, 1.0));
                }
                // Project the continuous 3-LOD partition (1 - t1, t1 - t2, t2) onto its
                // dominant pair so c2 - c1 -> 0+ converges smoothly to the direct 0 -> 2 fade
                // without a midpoint LOD1 spike while emitting at most two LODs.
                let w0 = 1.0 - t1;
                let w1 = t1 - t2;
                let w2 = t2;
                if w1 <= w0 && w1 <= w2 {
                    lod_bits = encode_transition(0u, 2u, w2 / (w0 + w2));
                } else if w2 <= w0 {
                    lod_bits = encode_transition(0u, 1u, w1 / (w0 + w1));
                } else {
                    lod_bits = encode_transition(1u, 2u, w2 / (w1 + w2));
                }
            }
        } else {
            let prev_lod = select(0u, prev_raw & 3u, has_prev);
            var selected_lod = 0u;
            if head.lod_count > 1u
                && meets_transition_hysteresis(
                    distance_to_camera,
                    footprint,
                    head.lod1_transition,
                    prev_lod >= 1u,
                    has_prev,
                    margin,
                    is_ortho,
                )
            {
                selected_lod = 1u;
                if head.lod_count > 2u
                    && meets_transition_hysteresis(
                        distance_to_camera,
                        footprint,
                        head.lod2_transition,
                        prev_lod >= 2u,
                        has_prev,
                        margin,
                        is_ortho,
                    )
                {
                    selected_lod = 2u;
                }
            }
            lod_history[slot] = selected_lod;
            lod_bits = selected_lod << 8u;
        }
    }
    let occluded = (params.flags & PREV_HIZ_VALID) != 0u && hidden(aabb, params.previous_clip);
    flags[slot] = select(MAIN, OCCLUDED, occluded) | lod_bits;
}

@compute @workgroup_size(64)
fn cull_recover(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) groups: vec3u) {
    let slot = id.x + id.y * groups.x * 64u;
    if slot >= params.instance_count { return; }
    let flag = flags[slot];
    if (flag & 0xffu) != OCCLUDED { return; }
    if !hidden(bounds[slot], params.current_clip) {
        flags[slot] = flag | RECOVERED;
    }
}

fn compact(argument: u32, lane: u32, recover: bool) {
    if lane == 0u {
        batch_info = vec4u(0u);
        batch_meta = vec2u(0u);
        if argument < params.argument_count {
            let head = templates[argument];
            batch_info = vec4u(head.bounds_base, head.instance_count, head.submesh_count, head.view_instance_base);
            batch_meta = vec2u(head.slot_base, head.lod_level);
        }
    }
    let batch = workgroupUniformLoad(&batch_info);
    let lod_info = workgroupUniformLoad(&batch_meta);
    if batch.z == 0u { return; }
    var counts = vec2u(0u);
    // One workgroup produces all commands sharing this ordered instance stream.
    for (var offset = 0u; offset < batch.y; offset += 64u) {
        let member = offset + lane;
        let slot = batch.x + member;
        var visible = vec2u(0u);
        var fade_bits = 0u;
        if member < batch.y {
            let flag = flags[slot];
            let is_primary = ((flag >> 8u) & 3u) == lod_info.y;
            let in_transition = (flag & IN_TRANSITION) != 0u;
            let is_secondary = in_transition && (((flag >> 10u) & 3u) == lod_info.y);
            if is_primary || is_secondary {
                visible = vec2u(u32((flag & (MAIN | RECOVERED)) != 0u), u32((flag & RECOVERED) != 0u));
                if in_transition {
                    let frac = f32(flag >> 16u) / 65535.0;
                    let fade = select(-frac, frac, is_primary);
                    fade_bits = bitcast<u32>(fade);
                }
            }
        }
        let prefix = counts + inclusive_scan(lane, visible);
        if visible.x != 0u {
            // Keep the original view instance index for the motion history lookup and pack signed LOD cross-fade in .z.
            let draw_instance = vec4u(bounds[slot].draw_slot, batch.w + member, fade_bits, 0u);
            draw_slots[lod_info.x + prefix.x - 1u] = draw_instance;
            if visible.y != 0u {
                draw_slots[params.slot_stride + lod_info.x + prefix.y - 1u] = draw_instance;
            }
        }
        counts += scan[63u];
        workgroupBarrier();
    }
    let shared_stream = (params.flags & SHARED_FIRST_INSTANCE) != 0u;
    let main_first = select(0u, lod_info.x, shared_stream);
    let recover_first = select(0u, params.slot_stride + lod_info.x, shared_stream);
    for (var submesh = lane; submesh < batch.z; submesh += 64u) {
        let command = argument + submesh;
        let input = templates[command];
        indirect[command] = DrawIndexedIndirectArgs(input.index_count, counts.x, input.first_index, input.base_vertex, main_first);
        indirect[params.argument_count + command] = DrawIndexedIndirectArgs(input.index_count, select(0u, counts.y, recover), input.first_index, input.base_vertex, recover_first);
    }
    if lane == 0u && !shared_stream && (params.flags & MULTI_DRAW) != 0u {
        // A batch's submeshes share visibility, so its native count is all or zero.
        indirect[2u * params.argument_count + argument].index_count = select(0u, batch.z, counts.x != 0u);
        indirect[3u * params.argument_count + argument].index_count = select(0u, batch.z, counts.y != 0u);
    }
}

@compute @workgroup_size(64)
fn compact_main(@builtin(workgroup_id) id: vec3u, @builtin(num_workgroups) groups: vec3u, @builtin(local_invocation_index) lane: u32) {
    compact(id.x + id.y * groups.x, lane, false);
}

@compute @workgroup_size(64)
fn compact_recovered(@builtin(workgroup_id) id: vec3u, @builtin(num_workgroups) groups: vec3u, @builtin(local_invocation_index) lane: u32) {
    compact(id.x + id.y * groups.x, lane, true);
}

// The binding spans exactly the active run table, independent of buffer capacity.
fn compact_runs(run_index: u32, lane: u32, recover: bool) {
    let run_count = arrayLength(&runs);
    if run_index >= run_count { return; }
    if lane == 0u { batch_meta = runs[run_index]; }
    let run = workgroupUniformLoad(&batch_meta);
    let n = params.argument_count;
    // Recovery rewrites both the combined color stream and the depth-only
    // recovery stream. Scan their independent survival bits in one traversal.
    let dst = 2u * n + run.x;
    var total = vec2u(0u);
    for (var offset = 0u; offset < run.y; offset += 64u) {
        let member = offset + lane;
        let src = run.x + member;
        let alive = member < run.y && indirect[src].instance_count != 0u;
        let recovered = recover && member < run.y && indirect[n + src].instance_count != 0u;
        let prefix = total + inclusive_scan(lane, vec2u(u32(alive), u32(recovered)));
        if alive { indirect[dst + prefix.x - 1u] = indirect[src]; }
        if recovered { indirect[n + dst + prefix.y - 1u] = indirect[n + src]; }
        total += scan[63u];
        workgroupBarrier();
    }
    if lane == 0u {
        let count = 4u * n + run_index;
        indirect[count].index_count = total.x;
        if recover { indirect[count + run_count].index_count = total.y; }
    }
}

@compute @workgroup_size(64)
fn compact_runs_main(@builtin(workgroup_id) id: vec3u, @builtin(num_workgroups) groups: vec3u, @builtin(local_invocation_index) lane: u32) {
    compact_runs(id.x + id.y * groups.x, lane, false);
}

@compute @workgroup_size(64)
fn compact_runs_recovered(@builtin(workgroup_id) id: vec3u, @builtin(num_workgroups) groups: vec3u, @builtin(local_invocation_index) lane: u32) {
    compact_runs(id.x + id.y * groups.x, lane, true);
}
