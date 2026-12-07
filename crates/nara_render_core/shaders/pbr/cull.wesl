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
    first_argument: u32,
    maximum: vec3f,
    argument_count: u32,
}

struct DrawIndexedIndirectArgs {
    index_count: u32,
    instance_count: u32,
    first_index: u32,
    base_vertex: i32,
    first_instance: u32,
}

@group(0) @binding(0) var<uniform> params: CullParams;
@group(0) @binding(1) var<storage, read> bounds: array<InstanceBounds>;
@group(0) @binding(2) var<storage, read> templates: array<DrawIndexedIndirectArgs>;
@group(0) @binding(3) var<storage, read_write> indirect: array<DrawIndexedIndirectArgs>;
@group(0) @binding(4) var<storage, read_write> occluded: array<u32>;
@group(0) @binding(5) var hiz: texture_2d<f32>;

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
    occluded[slot] = u32(behind_depth);
    let count = u32(in_frustum && !behind_depth);
    for (var arg = aabb.first_argument; arg < aabb.first_argument + aabb.argument_count; arg++) {
        let input = templates[arg];
        indirect[arg] = DrawIndexedIndirectArgs(input.index_count, count, input.first_index, input.base_vertex, 0u);
        indirect[params.argument_count + arg] = DrawIndexedIndirectArgs(input.index_count, 0u, input.first_index, input.base_vertex, 0u);
    }
}

@compute @workgroup_size(64)
fn cull_recover(@builtin(global_invocation_id) id: vec3u, @builtin(num_workgroups) groups: vec3u) {
    let slot = id.x + id.y * groups.x * 64u;
    if slot >= params.instance_count || occluded[slot] == 0u { return; }
    let aabb = bounds[slot];
    if hidden(aabb, params.current_clip) { return; }
    for (var arg = aabb.first_argument; arg < aabb.first_argument + aabb.argument_count; arg++) {
        indirect[params.argument_count + arg].instance_count = 1u;
        // Opaque shading consumes the union in the original draw order.
        indirect[arg].instance_count = 1u;
    }
}
