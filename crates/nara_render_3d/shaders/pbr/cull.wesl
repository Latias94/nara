struct CullParams {
    viewport_origin: vec2u,
    instance_count: u32,
    argument_count: u32,
    current_clip: mat4x4f,
    previous_clip: mat4x4f,
    previous_valid: u32,
}

struct InstanceBounds {
    minimum: vec3f,
    draw_slot: u32,
    maximum: vec3f,
    padding: u32,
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
    instance_base: u32,
    instance_count: u32,
    submesh_count: u32,
    view_instance_base: u32,
}

const OCCLUDED: u32 = 1u;
const MAIN: u32 = 2u;
const RECOVERED: u32 = 4u;

@group(0) @binding(0) var<uniform> params: CullParams;
@group(0) @binding(1) var<storage, read> bounds: array<InstanceBounds>;
@group(0) @binding(2) var<storage, read> templates: array<DrawTemplate>;
@group(0) @binding(3) var<storage, read_write> indirect: array<DrawIndexedIndirectArgs>;
@group(0) @binding(4) var<storage, read_write> flags: array<u32>;
@group(0) @binding(5) var hiz: texture_2d<f32>;
@group(0) @binding(6) var<storage, read_write> draw_slots: array<vec2u>;

var<workgroup> batch_info: vec4u;
var<workgroup> scan: array<vec2u, 64>;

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
    let in_frustum = !outside_frustum(aabb, params.current_clip);
    let behind_depth = in_frustum && params.previous_valid != 0u && hidden(aabb, params.previous_clip);
    flags[slot] = select(0u, MAIN, in_frustum && !behind_depth) | select(0u, OCCLUDED, behind_depth);
}

@compute @workgroup_size(64)
fn cull_recover(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) groups: vec3u) {
    let slot = id.x + id.y * groups.x * 64u;
    if slot >= params.instance_count || flags[slot] != OCCLUDED { return; }
    if !hidden(bounds[slot], params.current_clip) {
        flags[slot] = OCCLUDED | RECOVERED;
    }
}

fn compact(argument: u32, lane: u32, recover: bool) {
    if lane == 0u {
        batch_info = vec4u(0u);
        if argument < params.argument_count {
            let head = templates[argument];
            batch_info = vec4u(head.instance_base, head.instance_count, head.submesh_count, head.view_instance_base);
        }
    }
    let batch = workgroupUniformLoad(&batch_info);
    if batch.z == 0u { return; }
    var counts = vec2u(0u);
    // One workgroup produces all commands sharing this ordered instance stream.
    for (var offset = 0u; offset < batch.y; offset += 64u) {
        let member = offset + lane;
        let slot = batch.x + member;
        var visible = vec2u(0u);
        if member < batch.y {
            let flag = flags[slot];
            visible = vec2u(u32((flag & (MAIN | RECOVERED)) != 0u), u32((flag & RECOVERED) != 0u));
        }
        scan[lane] = visible;
        workgroupBarrier();
        for (var step = 1u; step < 64u; step *= 2u) {
            var add = vec2u(0u);
            if lane >= step { add = scan[lane - step]; }
            workgroupBarrier();
            scan[lane] += add;
            workgroupBarrier();
        }
        let prefix = counts + scan[lane];
        if visible.x != 0u {
            // Keep the original view instance index for the motion history lookup.
            let draw_instance = vec2u(bounds[slot].draw_slot, batch.w + member);
            draw_slots[batch.x + prefix.x - 1u] = draw_instance;
            if visible.y != 0u {
                draw_slots[params.instance_count + batch.x + prefix.y - 1u] = draw_instance;
            }
        }
        counts += scan[63u];
        workgroupBarrier();
    }
    for (var submesh = lane; submesh < batch.z; submesh += 64u) {
        let command = argument + submesh;
        let input = templates[command];
        indirect[command] = DrawIndexedIndirectArgs(input.index_count, counts.x, input.first_index, input.base_vertex, 0u);
        if recover {
            indirect[params.argument_count + command] = DrawIndexedIndirectArgs(input.index_count, counts.y, input.first_index, input.base_vertex, 0u);
        } else {
            indirect[params.argument_count + command] = DrawIndexedIndirectArgs(input.index_count, 0u, input.first_index, input.base_vertex, 0u);
        }
    }
    if lane == 0u {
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
