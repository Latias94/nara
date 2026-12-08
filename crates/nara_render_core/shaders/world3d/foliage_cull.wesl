import package::core::math::{PI, unit};
import package::world3d::foliage::{Blade, Foliage};

struct DrawIndirectArgs {
    vertex_count: u32,
    instance_count: atomic<u32>,
    first_vertex: u32,
    first_instance: u32,
}

@group(0) @binding(0) var<uniform> grass: Foliage;
@group(0) @binding(1) var<storage, read> heights: array<f32>;
@group(0) @binding(2) var<storage, read> splats: array<u32>;
@group(0) @binding(3) var<storage, read_write> visible: array<Blade>;
@group(0) @binding(4) var<storage, read_write> draw: DrawIndirectArgs;

fn hash(value: u32) -> u32 {
    var bits = value;
    bits ^= bits >> 16u;
    bits *= 0x7feb352du;
    bits ^= bits >> 15u;
    bits *= 0x846ca68bu;
    return bits ^ (bits >> 16u);
}

fn hash_cell(cell: vec2i) -> u32 {
    return hash(bitcast<u32>(cell.x) ^ hash(bitcast<u32>(cell.y) ^ grass.field.z));
}

fn random(seed: u32) -> f32 {
    return f32(hash(seed) >> 8u) * (1.0 / 16777216.0);
}

fn patch_tint(cell: vec2i) -> f32 {
    let position = vec2f(cell) / 9.0;
    let base = vec2i(floor(position));
    let f = smoothstep(vec2f(0.0), vec2f(1.0), fract(position));
    let north = mix(random(hash_cell(base)), random(hash_cell(base + vec2i(1, 0))), f.x);
    let south = mix(random(hash_cell(base + vec2i(0, 1))), random(hash_cell(base + vec2i(1))), f.x);
    return mix(north, south, f.y);
}

fn splat_allowed(index: u32, fraction: vec2f) -> bool {
    let channel = grass.field.w;
    if channel >= 4u {
        return true;
    }
    let stride = grass.field.x;
    var weights = vec4f(1.0, 0.0, 0.0, 0.0);
    if arrayLength(&splats) > 1u {
        let north = mix(unpack4x8unorm(splats[index]), unpack4x8unorm(splats[index + 1u]), fraction.x);
        let south = mix(unpack4x8unorm(splats[index + stride]), unpack4x8unorm(splats[index + stride + 1u]), fraction.x);
        let blend = mix(north, south, fraction.y);
        let total = dot(blend, vec4f(1.0));
        weights = select(weights, blend / max(total, 1.0e-20), total > 0.0);
    }
    return weights[channel] >= grass.limits.y;
}

fn in_frustum(root: vec3f, radius: f32) -> bool {
    for (var plane = 0u; plane < 6u; plane += 1u) {
        if dot(grass.frustum[plane], vec4f(root, 1.0)) < -radius {
            return false;
        }
    }
    return true;
}

@compute @workgroup_size(8, 8, 1) fn cs_main(@builtin(global_invocation_id) invocation: vec3u) {
    if any(invocation.xy >= vec2u(grass.cells.zw)) {
        return;
    }
    let cell = grass.cells.xy + vec2i(invocation.xy);
    let seed = hash_cell(cell);
    let jitter = vec2f(random(seed ^ 0xb2d42115u), random(seed ^ 0x52170ba3u));
    let grid_position = (vec2f(cell) + vec2f(0.11) + jitter * 0.78) * grass.camera_spacing.w;
    if distance(grid_position, grass.grid_origin_eye.zw) >= grass.limits.z {
        return;
    }
    let relative = grid_position - grass.grid_origin_eye.xy;
    let local = grass.local_from_grid[0].xy * relative.x + grass.local_from_grid[1].xy * relative.y;
    let uv = local / grass.terrain.xy + 0.5;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return;
    }
    let last = grass.field.xy - 1u;
    let p = uv * vec2f(last);
    let lo = min(vec2u(p), last - 1u);
    let f = p - vec2f(lo);
    let stride = grass.field.x;
    let index = lo.x + lo.y * stride;
    let lower_triangle = f.x + f.y <= 1.0;
    let east = heights[index + 1u] * grass.terrain.z;
    let south = heights[index + stride] * grass.terrain.z;
    let base = heights[select(index + stride + 1u, index, lower_triangle)] * grass.terrain.z;
    let weight = select(1.0 - f, f, lower_triangle);
    let edge = select(vec2f(south, east), vec2f(east, south), lower_triangle);
    // Same diagonal and barycentric surface as Heightfield3dAsset::sample_height.
    let elevation = base * (1.0 - weight.x - weight.y) + dot(edge, weight);
    let slope = (edge - base) * select(-1.0, 1.0, lower_triangle) * (vec2f(last) / grass.terrain.xy);
    let local_normal = unit(vec3f(-slope.x, 1.0, -slope.y), vec3f(0.0));
    let normal = unit(grass.normal_from_local * local_normal, vec3f(0.0));
    let root = (grass.world_from_local * vec4f(local.x, elevation, local.y, 1.0)).xyz;
    if !(root.y >= grass.terrain.w && normal.y >= grass.limits.x && dot(normal, normal) > 0.0) {
        return;
    }
    let depth = distance(root, grass.camera_spacing.xyz);
    if depth >= grass.limits.z {
        return;
    }
    let thin = smoothstep(grass.limits.w, grass.limits.z, depth);
    let edge_fade = 1.0 - smoothstep(grass.limits.z * 0.85, grass.limits.z, depth);
    let density = (1.0 - 0.76 * thin) * edge_fade;
    let rank = random(seed ^ 0x75bb4eb7u);
    if rank >= density || !splat_allowed(index, f) {
        return;
    }
    // Shrink disappearing blades through a short band at each rank's LOD boundary.
    let lod = smoothstep(0.0, max(0.0001, min(0.16, (1.0 - density) * 0.5)), density - rank);
    let height = mix(grass.blade.y, grass.blade.z, random(seed ^ 0x0b9d263du)) * lod;
    let width = grass.blade.x * mix(0.70, 1.27, random(seed ^ 0xb8e168abu)) * lod;
    if !in_frustum(root, height * (1.37 + grass.wind.z * 1.2) + width) {
        return;
    }

    let capacity = u32(grass.blade.w);
    if atomicLoad(&draw.instance_count) >= capacity {
        return;
    }
    let slot = atomicAdd(&draw.instance_count, 1u);
    if slot >= capacity {
        // The checked load avoids a contended add once full. Clamp any racing additions.
        atomicMin(&draw.instance_count, capacity);
        return;
    }
    let angle = random(seed ^ 0xa1e3592fu) * (2.0 * PI);
    let lean = mix(-0.21, 0.31, random(seed ^ 0x458de747u));
    let tint = mix(patch_tint(cell), random(seed ^ 0x4e8219e5u), 0.28);
    visible[slot] = Blade(root, height, vec2f(sin(angle), cos(angle)), width, lean, normal, tint);
}
