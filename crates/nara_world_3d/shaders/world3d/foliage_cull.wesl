import package::core::math::{PI, unit};
import package::world3d::foliage::{Blade, Foliage};

struct DrawIndirectArgs {
    vertex_count: u32,
    instance_count: u32,
    first_vertex: u32,
    first_instance: u32,
}

struct GroupCount {
    mask: vec2u,
    count: u32,
    offset: u32,
}

@group(0) @binding(0) var<uniform> grass: Foliage;
@group(0) @binding(1) var<storage, read> heights: array<f32>;
@group(0) @binding(2) var<storage, read> splats: array<u32>;
@group(0) @binding(3) var<storage, read_write> visible: array<Blade>;
@group(0) @binding(4) var<storage, read_write> draw: DrawIndirectArgs;
@group(1) @binding(0) var<storage, read_write> groups: array<GroupCount>;

const CULL_LANES = 64u;
const SCAN_LANES = 128u;
var<workgroup> accepted: array<atomic<u32>, 2>;
var<workgroup> totals: array<u32, SCAN_LANES>;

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
    let remainder = cell % 9;
    let negative = remainder < vec2i(0);
    let base = cell / 9 - select(vec2i(0), vec2i(1), negative);
    let fract = vec2f(remainder + select(vec2i(0), vec2i(9), negative)) / 9.0;
    let f = smoothstep(vec2f(0.0), vec2f(1.0), fract);
    let north = mix(random(hash_cell(base)), random(hash_cell(base + vec2i(1, 0))), f.x);
    let south = mix(random(hash_cell(base + vec2i(0, 1))), random(hash_cell(base + vec2i(1))), f.x);
    return mix(north, south, f.y);
}

fn splat_allowed(local: vec2f) -> bool {
    let channel = grass.field.w;
    if channel >= 4u {
        return true;
    }
    let uv = local / grass.splat_grid.zw + 0.5;
    var weights = vec4f(1.0, 0.0, 0.0, 0.0);
    if arrayLength(&splats) > 1u && all(uv >= vec2f(0.0)) && all(uv <= vec2f(1.0)) {
        let last = vec2u(grass.splat_grid.xy) - 1u;
        let p = uv * vec2f(last);
        let lo = min(vec2u(p), last - 1u);
        let fraction = p - vec2f(lo);
        let stride = last.x + 1u;
        let index = lo.x + lo.y * stride;
        let north = mix(unpack4x8unorm(splats[index]), unpack4x8unorm(splats[index + 1u]), fraction.x);
        let south = mix(unpack4x8unorm(splats[index + stride]), unpack4x8unorm(splats[index + stride + 1u]), fraction.x);
        let blend = mix(north, south, fraction.y);
        let total = dot(blend, vec4f(1.0));
        weights = select(weights, blend / max(total, 1.0e-20), total > 0.0);
    }
    return weights[channel] >= grass.limits.y;
}

struct Ground {
    normal: vec3f,
    height: f32,
}

fn last_sample() -> vec2u {
    return grass.field.xy - 1u;
}

fn grid_height(p: vec2u) -> f32 {
    return heights[p.x + p.y * grass.field.x] * grass.terrain.z;
}

fn normal_from_slope(slope: vec2f) -> vec3f {
    let local_slope = slope * vec2f(last_sample()) / grass.terrain.xy;
    return unit(vec3f(-local_slope.x, 1.0, -local_slope.y), vec3f(0.0));
}

fn source_triangle(p: vec2f) -> Ground {
    let lo = min(vec2u(p), last_sample() - 1u);
    let f = p - vec2f(lo);
    let lower = f.x + f.y <= 1.0;
    let ne = grid_height(lo + vec2u(1, 0));
    let sw = grid_height(lo + vec2u(0, 1));
    let base = grid_height(select(lo + 1u, lo, lower));
    let edge = select(vec2f(sw, ne), vec2f(ne, sw), lower);
    let slope = (edge - base) * select(-1.0, 1.0, lower);
    let weight = select(1.0 - f, f, lower);
    return Ground(normal_from_slope(slope), base * (1.0 - weight.x - weight.y) + dot(edge, weight));
}

fn bilinear_height(p: vec2f) -> f32 {
    let a = vec2u(p);
    let b = min(a + 1u, last_sample());
    let f = fract(p);
    let north = mix(grid_height(a), grid_height(vec2u(b.x, a.y)), f.x);
    let south = mix(grid_height(vec2u(a.x, b.y)), grid_height(b), f.x);
    return mix(north, south, f.y);
}

// Match world3d::terrain's clipped coarse edge and its diagonal.
fn coarse_height(p: vec2f, ring: vec4f) -> f32 {
    let step = ring.zw * 2.0;
    let base = floor((p - ring.xy) / step) * step + ring.xy;
    let a = clamp(base, vec2f(0.0), vec2f(last_sample()));
    let b = clamp(base + step, vec2f(0.0), vec2f(last_sample()));
    let f = (p - a) / max(b - a, vec2f(1.0));
    let ne = bilinear_height(vec2f(b.x, a.y));
    let sw = bilinear_height(vec2f(a.x, b.y));
    if f.x + f.y <= 1.0 {
        return bilinear_height(a) * (1.0 - f.x - f.y) + ne * f.x + sw * f.y;
    }
    return bilinear_height(b) * (f.x + f.y - 1.0) + ne * (1.0 - f.y) + sw * (1.0 - f.x);
}

// XY contain the raster vertex's displaced, clipped grid coordinates. Z retains its original
// ring edge coordinate, which determines how much this vertex morphs toward the next ring.
fn ring_vertex(centered: vec2f, level: u32, ring: vec4f, half_grid: f32) -> vec3f {
    let edge = max(abs(centered.x), abs(centered.y)) / half_grid;
    var p = ring.xy + centered * ring.zw;
    if level > 0u {
        let shift = 1.0 - smoothstep(grass.morph_bands.x, grass.morph_bands.y, edge);
        p += (grass.rings[level - 1u].xy - ring.xy) * shift;
    }
    return vec3f(clamp(p, vec2f(0.0), vec2f(last_sample())), edge);
}

fn ring_height(vertex: vec3f, level: u32, ring: vec4f) -> f32 {
    let h = bilinear_height(vertex.xy);
    if level + 1u < grass.clipmap.y && vertex.z > grass.morph_bands.z {
        let morph = smoothstep(grass.morph_bands.z, grass.morph_bands.w, vertex.z);
        return mix(h, coarse_height(vertex.xy, ring), morph);
    }
    return h;
}

fn ring_triangle(p: vec2f, a: vec3f, b: vec3f, c: vec3f, level: u32, ring: vec4f) -> Ground {
    let east = b.xy - a.xy;
    let south = c.xy - a.xy;
    let det = east.x * south.y - east.y * south.x;
    if det <= 0.0 {
        return Ground();
    }
    let d = p - a.xy;
    let f = vec2f(d.x * south.y - d.y * south.x, east.x * d.y - east.y * d.x) / det;
    if any(f < vec2f(-1.0e-5)) || f.x + f.y > 1.00001 {
        return Ground();
    }
    let y = ring_height(a, level, ring);
    let rise = vec2f(ring_height(b, level, ring), ring_height(c, level, ring)) - y;
    let slope = vec2f(rise.x * south.y - east.y * rise.y, east.x * rise.y - rise.x * south.x) / det;
    return Ground(normal_from_slope(slope), y + dot(rise, f));
}

fn terrain_ground(p: vec2f) -> Ground {
    if grass.clipmap.y == 0u {
        return source_triangle(p);
    }
    let half_grid = f32(grass.clipmap.x) * 0.5;
    for (var level = 0u; level < grass.clipmap.y; level += 1u) {
        let ring = grass.rings[level];
        let grid = (p - ring.xy) / ring.zw;
        let radius = max(abs(grid.x), abs(grid.y));
        if radius > half_grid {
            continue;
        }
        if level == 0u && (grass.clipmap.y == 1u || radius + 1.0 <= half_grid * grass.morph_bands.z) {
            return source_triangle(p);
        }
        // The inner-edge snap moves each vertex at most +0.5 coarse cell along either axis.
        // Try the containing unshifted cell and its neighbors on the negative sides.
        let base = floor(grid);
        for (var i = 0u; i < 4u; i += 1u) {
            let cell = base - vec2f(f32(i & 1u), f32(i >> 1u));
            if any(cell < vec2f(-half_grid)) || any(cell >= vec2f(half_grid)) {
                continue;
            }
            let hole = half_grid * 0.5;
            if level > 0u && all(cell >= vec2f(-hole)) && all(cell < vec2f(hole)) {
                continue;
            }
            let a = ring_vertex(cell, level, ring, half_grid);
            let b = ring_vertex(cell + vec2f(1.0, 0.0), level, ring, half_grid);
            let c = ring_vertex(cell + vec2f(0.0, 1.0), level, ring, half_grid);
            let d = ring_vertex(cell + vec2f(1.0), level, ring, half_grid);
            let lower = ring_triangle(p, a, b, c, level, ring);
            if lower.normal.y > 0.0 {
                return lower;
            }
            let upper = ring_triangle(p, d, c, b, level, ring);
            if upper.normal.y > 0.0 {
                return upper;
            }
        }
    }
    return Ground();
}

fn in_frustum(root: vec3f, radius: f32) -> bool {
    for (var plane = 0u; plane < 6u; plane += 1u) {
        if dot(grass.frustum[plane], vec4f(root, 1.0)) < -radius {
            return false;
        }
    }
    return true;
}

fn compact_even_bits(value: u32) -> u32 {
    var bits = value & 0x55555555u;
    bits = (bits | (bits >> 1u)) & 0x33333333u;
    bits = (bits | (bits >> 2u)) & 0x0f0f0f0fu;
    bits = (bits | (bits >> 4u)) & 0x00ff00ffu;
    return (bits | (bits >> 8u)) & 0x0000ffffu;
}

fn priority_count() -> u32 {
    return 1u << (grass.cells.z + grass.cells.w);
}

// Visit a power-of-two rectangle in a scrambled, bit-reversed Morton order. The two
// XORs are reversible, giving each wrapped world cell a unique, dispersed priority.
fn priority_cell(priority: u32) -> vec2u {
    let bits = grass.cells.zw;
    let paired_bits = min(bits.x, bits.y);
    let morton_bits = paired_bits * 2u;
    let reversed = reverseBits(priority) >> (32u - max(1u, bits.x + bits.y));
    let paired = reversed & ((1u << morton_bits) - 1u);
    let excess = (reversed >> morton_bits) << paired_bits;
    let x = compact_even_bits(paired) | select(0u, excess, bits.x > bits.y);
    let z = compact_even_bits(paired >> 1u) | select(0u, excess, bits.y > bits.x);
    let mask = (vec2u(1u) << bits) - 1u;
    let world_x = (x ^ hash(z ^ grass.field.z ^ 0x19d6990bu)) & mask.x;
    let world_z = (z ^ hash(world_x ^ grass.field.z ^ 0xa71f3509u)) & mask.y;
    return (vec2u(world_x, world_z) - grass.cell_origin.xy) & mask;
}

struct Candidate {
    position_from_eye: vec3f,
    normal: vec3f,
    height: f32,
    width: f32,
    cell: vec2i,
    seed: u32,
}

fn blade_density(distance: f32) -> f32 {
    let thin = smoothstep(grass.limits.w, grass.limits.z, distance);
    let edge_fade = 1.0 - smoothstep(grass.limits.z * 0.85, grass.limits.z, distance);
    return (1.0 - 0.84 * thin * (1.35 - 0.35 * thin)) * edge_fade;
}

fn candidate(priority: u32, skip_verified: bool) -> Candidate {
    let offset = priority_cell(priority);
    if !skip_verified && any(offset >= grass.cells.xy) {
        return Candidate();
    }
    let cell = bitcast<vec2i>(grass.cell_origin.xy + offset);
    let seed = hash_cell(cell);
    let jitter = vec2f(random(seed ^ 0xb2d42115u), random(seed ^ 0x52170ba3u));
    let within_grid = vec2f(offset) + vec2f(0.11) + jitter * 0.78;
    let from_eye = fma(within_grid, vec2f(grass.camera_spacing.w), grass.grid_offsets.xy);
    let horizontal_distance = length(from_eye);
    if !skip_verified && horizontal_distance >= grass.limits.z {
        return Candidate();
    }
    let rank = random(seed ^ 0x75bb4eb7u);
    // grid_axes is orthonormal, so length(root) >= horizontal_distance and density is
    // monotonically non-increasing with distance. Reject far thinned cells before splat
    // sampling and clipmap terrain reconstruction.
    if !skip_verified && rank >= blade_density(horizontal_distance) {
        return Candidate();
    }
    let from_field = fma(within_grid, vec2f(grass.camera_spacing.w), grass.grid_offsets.zw);
    let local = grass.local_from_grid[0].xy * from_field.x + grass.local_from_grid[1].xy * from_field.y;
    let uv = local / grass.terrain.xy + 0.5;
    if !skip_verified && (any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) || !splat_allowed(local)) {
        return Candidate();
    }

    let ground = terrain_ground(uv * vec2f(last_sample()));
    let normal = unit(grass.normal_from_local * ground.normal, vec3f(0.0));
    let height_from_eye = dot(grass.height_from_eye, vec4f(local.x, ground.height, local.y, 1.0));
    let root = grass.grid_axes * vec3f(from_eye.x, height_from_eye, from_eye.y);
    if !skip_verified && !(root.y + grass.camera_spacing.y >= grass.terrain.w && normal.y >= grass.limits.x && dot(normal, normal) > 0.0) {
        return Candidate();
    }
    let distance_to_eye = length(root);
    if !skip_verified && distance_to_eye >= grass.limits.z {
        return Candidate();
    }
    let density = blade_density(distance_to_eye);
    if !skip_verified && rank >= density {
        return Candidate();
    }
    // Shrink disappearing blades through a short band at each rank's LOD boundary.
    let lod = smoothstep(0.0, max(0.0001, min(0.16, (1.0 - density) * 0.5)), density - rank);
    let height = mix(grass.blade.y, grass.blade.z, random(seed ^ 0x0b9d263du)) * lod;
    let width = grass.blade.x * mix(0.70, 1.27, random(seed ^ 0xb8e168abu)) * lod;
    if !skip_verified {
        let maximum_bend = max(0.97, grass.wind.z + 0.31);
        if !in_frustum(root, height * (1.0 + maximum_bend) + width) {
            return Candidate();
        }
    }
    return Candidate(root, normal, height, width, cell, seed);
}

@compute @workgroup_size(CULL_LANES) fn cs_count(
    @builtin(global_invocation_id) invocation: vec3u,
    @builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    if lane < 2u {
        atomicStore(&accepted[lane], 0u);
    }
    workgroupBarrier();
    if invocation.x < priority_count() && candidate(invocation.x, false).height > 0.0 {
        atomicOr(&accepted[lane / 32u], 1u << (lane % 32u));
    }
    workgroupBarrier();
    if lane == 0u {
        let mask = vec2u(atomicLoad(&accepted[0]), atomicLoad(&accepted[1]));
        let count = countOneBits(mask);
        groups[group.x] = GroupCount(mask, count.x + count.y, 0u);
    }
}

// Scan contiguous blocks of groups in parallel, then scan the block totals in shared memory.
@compute @workgroup_size(SCAN_LANES) fn cs_scan(@builtin(local_invocation_index) lane: u32) {
    let group_count = (priority_count() + CULL_LANES - 1u) / CULL_LANES;
    let block = (group_count + SCAN_LANES - 1u) / SCAN_LANES;
    let start = lane * block;
    let end = min(start + block, group_count);
    var total = 0u;
    for (var i = start; i < end; i += 1u) {
        groups[i].offset = total;
        total += groups[i].count;
    }
    totals[lane] = total;
    workgroupBarrier();
    for (var step = 1u; step < SCAN_LANES; step <<= 1u) {
        var prefix = 0u;
        if lane >= step {
            prefix = totals[lane - step];
        }
        workgroupBarrier();
        totals[lane] += prefix;
        workgroupBarrier();
    }
    let base = totals[lane] - total;
    for (var i = start; i < end; i += 1u) {
        groups[i].offset += base;
    }
    if lane == SCAN_LANES - 1u {
        draw.vertex_count = select(7u, 20u, grass.pixel_card_mode != 0u);
        draw.instance_count = min(totals[lane], u32(grass.blade.w));
    }
}

@compute @workgroup_size(CULL_LANES) fn cs_main(
    @builtin(global_invocation_id) invocation: vec3u,
    @builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    let record = groups[group.x];
    let limit = u32(grass.blade.w);
    if record.offset >= limit {
        return;
    }
    let word = record.mask[lane / 32u];
    let bit = 1u << (lane % 32u);
    if (word & bit) == 0u {
        return;
    }
    let earlier = select(0u, countOneBits(record.mask.x), lane >= 32u);
    let slot = record.offset + earlier + countOneBits(word & (bit - 1u));
    if slot >= limit {
        return;
    }
    let blade = candidate(invocation.x, true);
    let angle = random(blade.seed ^ 0xa1e3592fu) * (2.0 * PI);
    let lean = mix(-0.21, 0.31, random(blade.seed ^ 0x458de747u));
    let tint = mix(patch_tint(blade.cell), random(blade.seed ^ 0x4e8219e5u), 0.28);
    visible[slot] = Blade(blade.position_from_eye, blade.height, vec2f(sin(angle), cos(angle)), blade.width, lean, blade.normal, tint);
}
