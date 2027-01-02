import package::core::math::{PI, unit};
import package::world3d::foliage::{
    Blade, CLUMP_LEAN_MAX, FAR_VERTEX_BASE, Foliage, blade_dist_width_scale, blade_thin_density,
    pack_ground_species, pack_octahedral_normal,
};

struct DrawIndirectArgs {
    vertex_count: u32,
    instance_count: u32,
    first_vertex: u32,
    first_instance: u32,
}

struct GroupCount {
    near_mask: vec2u,
    far_mask: vec2u,
    offset: vec2u,
}

@group(0) @binding(0) var<uniform> grass: Foliage;
@group(0) @binding(1) var<storage, read> heights: array<u32>;
@group(0) @binding(2) var<storage, read> splats: array<u32>;
@group(0) @binding(3) var<storage, read_write> visible: array<Blade>;
@group(0) @binding(4) var<storage, read_write> draw: array<DrawIndirectArgs, 2>;
@group(0) @binding(5) var<storage, read> terrain_splats: array<u32>;
@group(0) @binding(6) var accumulation_field: texture_2d_array<f32>;
@group(1) @binding(0) var<storage, read_write> groups: array<GroupCount>;

const CULL_LANES = 64u;
const SCAN_LANES = 128u;
var<workgroup> accepted: array<atomic<u32>, 4>;
var<workgroup> totals: array<vec2u, SCAN_LANES>;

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

// Bilinear accumulation cascade sampling matching `world3d::terrain`, evaluated once per emitted blade.
fn accumulation_layer(uv: vec2f, layer: u32, dimensions: vec2i) -> vec4f {
    let texel = uv * vec2f(dimensions) - 0.5;
    let base = vec2i(floor(texel));
    let a = clamp(base, vec2i(0), dimensions - 1);
    let b = clamp(base + 1, vec2i(0), dimensions - 1);
    let f = fract(texel);
    let north = mix(
        textureLoad(accumulation_field, a, layer, 0),
        textureLoad(accumulation_field, vec2i(b.x, a.y), layer, 0),
        f.x,
    );
    let south = mix(
        textureLoad(accumulation_field, vec2i(a.x, b.y), layer, 0),
        textureLoad(accumulation_field, b, layer, 0),
        f.x,
    );
    return mix(north, south, f.y);
}

fn sample_accumulation(position_xz: vec2f) -> vec4f {
    let count = min(u32(grass.accumulation.wet.z), min(3u, textureNumLayers(accumulation_field)));
    if count == 0u {
        return vec4f(0.0);
    }
    let dimensions = vec2i(textureDimensions(accumulation_field));
    var result = vec4f(0.0);
    for (var i = count; i > 0u; i -= 1u) {
        let cascade = grass.accumulation.cascades[i - 1u];
        let uv = (position_xz - cascade.xy) * cascade.zw;
        let centered = abs(uv - 0.5);
        let blend = 1.0 - smoothstep(0.42, 0.5, max(centered.x, centered.y));
        if blend > 0.0 {
            result = mix(result, accumulation_layer(uv, i - 1u, dimensions), blend);
        }
    }
    return clamp(result * grass.accumulation.scales, vec4f(0.0), vec4f(1.0));
}

// Representative linear terrain albedo at the blade root using the resolved Terrain3d's
// 4-channel RGBA or 16-layer indexed TerrainMaterialSplat3d palette plus cliff slope_layer.
fn terrain_ground_albedo(uv: vec2f, normal: vec3f) -> vec3f {
    let count = grass.terrain_material_grid.z;
    if count == 0u {
        return grass.colors[0].rgb;
    }
    var weights: array<f32, 16>;
    if grass.terrain_material_grid.w == 0u {
        var rgba = vec4f(1.0, 0.0, 0.0, 0.0);
        if grass.terrain_slope.w > 0.0 && arrayLength(&terrain_splats) > 1u {
            let shape = grass.terrain_material_grid.xy;
            let last = shape - 1u;
            let p = clamp(uv, vec2f(0.0), vec2f(1.0)) * vec2f(last);
            let a = vec2u(p);
            let b = min(a + 1u, last);
            let f = fract(p);
            let stride = shape.x;
            let north = mix(
                unpack4x8unorm(terrain_splats[a.y * stride + a.x]),
                unpack4x8unorm(terrain_splats[a.y * stride + b.x]),
                f.x,
            );
            let south = mix(
                unpack4x8unorm(terrain_splats[b.y * stride + a.x]),
                unpack4x8unorm(terrain_splats[b.y * stride + b.x]),
                f.x,
            );
            let blend = mix(north, south, f.y);
            let total = dot(blend, vec4f(1.0));
            rgba = select(rgba, blend / max(total, 1.0e-20), total > 0.0);
        }
        for (var i = 0u; i < min(count, 4u); i += 1u) {
            weights[i] = rgba[i];
        }
    } else if arrayLength(&terrain_splats) >= 2u {
        let shape = grass.terrain_material_grid.xy;
        let last = shape - 1u;
        let grid = clamp(uv, vec2f(0.0), vec2f(1.0)) * vec2f(last);
        let a = vec2u(grid);
        let b = min(a + 1u, last);
        let f = fract(grid);
        let corners = array<vec2u, 4>(a, vec2u(b.x, a.y), vec2u(a.x, b.y), b);
        let bilinear = vec4f(
            (1.0 - f.x) * (1.0 - f.y),
            f.x * (1.0 - f.y),
            (1.0 - f.x) * f.y,
            f.x * f.y,
        );
        for (var corner = 0u; corner < 4u; corner += 1u) {
            let xy = corners[corner];
            let offset = 2u * (xy.y * shape.x + xy.x);
            let indices = terrain_splats[offset];
            let local_weights = unpack4x8unorm(terrain_splats[offset + 1u]);
            var valid = vec4f(0.0);
            for (var i = 0u; i < 4u; i += 1u) {
                let idx = (indices >> (i * 8u)) & 255u;
                valid[i] = select(0.0, local_weights[i], idx < count);
            }
            let total = dot(valid, vec4f(1.0));
            if total > 0.0 {
                for (var i = 0u; i < 4u; i += 1u) {
                    let idx = (indices >> (i * 8u)) & 255u;
                    if valid[i] > 0.0 {
                        weights[idx] += bilinear[corner] * valid[i] / total;
                    }
                }
            } else {
                weights[0] += bilinear[corner];
            }
        }
    } else {
        weights[0] = 1.0;
    }

    if grass.terrain_slope.x >= 0.0 {
        let terrain_up = normalize(grass.grid_axes[1]);
        let slope = 1.0 - clamp(dot(normal, terrain_up), 0.0, 1.0);
        let start = grass.terrain_slope.y;
        let end = grass.terrain_slope.z;
        let amount = select(
            smoothstep(start, max(end, start + 0.00001), slope),
            step(start, slope),
            end == start,
        );
        for (var i = 0u; i < count; i += 1u) {
            weights[i] *= 1.0 - amount;
        }
        weights[u32(grass.terrain_slope.x)] += amount;
    }

    var color = vec3f(0.0);
    var total_weight = 0.0;
    for (var i = 0u; i < count; i += 1u) {
        color += grass.terrain_layer_colors[i].rgb * weights[i];
        total_weight += weights[i];
    }
    return select(grass.colors[0].rgb, color / max(total_weight, 1.0e-20), total_weight > 0.0);
}

struct VoronoiClump {
    height_mul: f32,
    clump_factor: f32,
    clump_phase: f32,
    clump_tint: f32,
    species_roll: f32,
    bend_xz: vec2f,
}

fn evaluate_clump(within_grid: vec2f) -> VoronoiClump {
    let strength = grass.clump_params.y;
    let step = grass.clump_params.w;
    if strength <= 0.0 || step <= 0.0 {
        return VoronoiClump(1.0, 0.0, 0.0, 0.5, 0.0, vec2f(0.0));
    }
    let p_clump = grass.clump_origin.xy + within_grid * step;
    let base_cell = vec2i(floor(p_clump));
    let local_f = p_clump - vec2f(base_cell);
    var best_d2 = 1.0e9;
    var best_diff = vec2f(0.0);
    var best_seed = 0u;
    for (var dz = -1; dz <= 1; dz += 1) {
        for (var dx = -1; dx <= 1; dx += 1) {
            let neighbor = base_cell + vec2i(dx, dz);
            let world_cell = bitcast<vec2i>(grass.clump_cell_origin.xy + bitcast<vec2u>(neighbor));
            let cseed = hash_cell(world_cell ^ vec2i(0x31a54f1d, 0x62c91b73));
            let jitter = vec2f(random(cseed ^ 0x13579bdfu), random(cseed ^ 0x2468ace1u));
            let site = vec2f(f32(dx), f32(dz)) + vec2f(0.15) + jitter * 0.70;
            let diff = local_f - site;
            let d2 = dot(diff, diff);
            if d2 < best_d2 {
                best_d2 = d2;
                best_diff = diff;
                best_seed = cseed;
            }
        }
    }
    let f1 = sqrt(best_d2);
    let clump_factor = 1.0 - smoothstep(0.0, 0.78, f1);
    let cell_height_var = mix(0.74, 1.28, random(best_seed ^ 0x51a7c391u));
    let envelope = mix(0.76, 1.24, clump_factor) * cell_height_var;
    let height_mul = clamp(mix(1.0, envelope, strength), 0.45, 1.55);

    let coherence = grass.clump_params.z;
    let clump_angle = random(best_seed ^ 0x8d42e109u) * (2.0 * PI);
    let clump_dir = vec2f(cos(clump_angle), sin(clump_angle));
    let radial_len = length(best_diff);
    let radial_dir = select(clump_dir, best_diff / radial_len, radial_len > 1.0e-4);
    let coherent_raw = mix(clump_dir, radial_dir, 0.45 * smoothstep(0.05, 0.65, f1));
    let coherent_dir = select(clump_dir, normalize(coherent_raw), dot(coherent_raw, coherent_raw) > 1.0e-6);
    let lean_mag = strength * coherence * (0.18 + 0.34 * smoothstep(0.0, 0.7, f1));
    let bend_xz = coherent_dir * min(lean_mag, CLUMP_LEAN_MAX);

    let clump_tint = random(best_seed ^ 0x9b2f44c7u);
    let clump_phase = random(best_seed ^ 0xc731e805u);
    let species_roll = random(best_seed ^ 0x6f19a2d3u);
    return VoronoiClump(height_mul, clump_factor, clump_phase, clump_tint, species_roll, bend_xz);
}

fn select_species_slot(seed: u32, clump: VoronoiClump) -> u32 {
    let blade_roll = random(seed ^ 0x77b3d129u);
    let use_clump = grass.clump_params.y > 0.0
        && grass.clump_params.w > 0.0
        && random(seed ^ 0x3e4c9a11u) < grass.clump_params.y * 0.78;
    let roll = select(blade_roll, clump.species_roll, use_clump);
    for (var i = 0u; i < 5u; i += 1u) {
        if grass.species_colors[i].w > 0.0 && roll <= grass.species_params[i].x {
            return i;
        }
    }
    return 0u;
}

fn species_width_reach(kind: u32) -> f32 {
    if grass.pixel_card_mode != 0u {
        return 1.8;
    }
    switch kind {
        case 1u: { return 2.3; }
        case 2u: { return 2.3; }
        case 3u: { return 2.5; }
        case 4u: { return 1.7; }
        default: { return 1.0; }
    }
}

fn species_bend_mul(kind: u32) -> f32 {
    if grass.pixel_card_mode != 0u {
        return 1.0;
    }
    switch kind {
        case 2u: { return 1.25; }
        case 3u: { return 1.35; }
        default: { return 1.0; }
    }
}

struct Ground {
    normal: vec3f,
    height: f32,
}

fn last_sample() -> vec2u {
    return grass.field.xy - 1u;
}

fn carved(p: vec2f) -> bool {
    if grass.clipmap.w == 0u {
        return false;
    }
    let cells = last_sample();
    let cell = min(vec2u(p), cells - 1u);
    let index = cell.y * cells.x + cell.x;
    return (heights[grass.clipmap.w + (index >> 5u)] & (1u << (index & 31u))) != 0u;
}

fn sample_height(p: vec2u) -> f32 {
    let stride = grass.field.x + 2u * grass.clipmap.z;
    return bitcast<f32>(heights[p.x + p.y * stride]) * grass.terrain.z;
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
    let pad = grass.clipmap.z;
    let a = vec2u(floor(p) + f32(pad));
    let b = min(a + 1u, last_sample() + 2u * pad);
    let f = fract(p);
    let north = mix(sample_height(a), sample_height(vec2u(b.x, a.y)), f.x);
    let south = mix(sample_height(vec2u(a.x, b.y)), sample_height(b), f.x);
    return mix(north, south, f.y);
}

fn terrain_normal(p: vec2f) -> vec3f {
    let lo = max(p - 1.0, select(vec2f(0.0), vec2f(-1.0), grass.edge_steps.xy > vec2f(0.0)));
    let hi = min(p + 1.0, vec2f(last_sample()) + select(vec2f(0.0), vec2f(1.0), grass.edge_steps.zw > vec2f(0.0)));
    let x = bilinear_height(vec2f(hi.x, p.y)) - bilinear_height(vec2f(lo.x, p.y));
    let z = bilinear_height(vec2f(p.x, hi.y)) - bilinear_height(vec2f(p.x, lo.y));
    let span = (hi - lo) * (grass.terrain.xy / vec2f(last_sample()));
    return unit(vec3f(-x / span.x, 1.0, -z / span.y), vec3f(0.0, 1.0, 0.0));
}

fn edge_step_at(max_step: f32, min_half: f32, t: f32, last_t: f32, d_perp: f32, eye_t: f32) -> f32 {
    if max_step <= 1.0 {
        return 1.0;
    }
    let reach = max(min_half * 0.5 - 1.5, 1.0);
    var s = 1.0;
    for (var k = 0u; k < 10u; k += 1u) {
        let next_s = s * 2.0;
        if next_s > max_step {
            break;
        }
        let a = floor(t / next_s) * next_s;
        let b = min(a + next_s, last_t);
        let d_far = max(d_perp, max(abs(a - eye_t), abs(b - eye_t)));
        if d_far < reach * s {
            break;
        }
        s = next_s;
    }
    return s;
}

// Match terrain's symmetric dyadic height lattice even when adjacent tiles use
// different clipmap resolutions. Normals sample the original, unstitched apron.
fn stitched_height(p: vec2f) -> f32 {
    let last = vec2f(last_sample());
    let west = p.x == 0.0 && grass.edge_steps.x > 0.0;
    let north = p.y == 0.0 && grass.edge_steps.y > 0.0;
    let on_x = west || (p.x == last.x && grass.edge_steps.z > 0.0);
    let on_y = north || (p.y == last.y && grass.edge_steps.w > 0.0);
    if on_x == on_y {
        return bilinear_height(p);
    }
    let edge = select(select(3u, 1u, north), select(2u, 0u, west), on_x);
    let axis = select(0u, 1u, on_x);
    let t = p[axis];
    let eye = grass.edge_camera.xy;
    let step = edge_step_at(grass.edge_steps[edge], grass.edge_half[edge], t, last[axis],
        abs(eye[1u - axis] - p[1u - axis]), eye[axis]);
    if step <= 1.0 { return bilinear_height(p); }
    var a = p;
    var b = p;
    a[axis] = floor(t / step) * step;
    b[axis] = min(a[axis] + step, last[axis]);
    return mix(bilinear_height(a), bilinear_height(b), (t - a[axis]) / max(b[axis] - a[axis], 1.0));
}

fn grid_height(p: vec2u) -> f32 {
    if grass.clipmap.z != 0u && (any(p == vec2u(0u)) || any(p == last_sample())) {
        return stitched_height(vec2f(p));
    }
    return sample_height(p + grass.clipmap.z);
}

// Match world3d::terrain's clipped coarse edge and its diagonal.
fn coarse_height(p: vec2f, ring: vec4f) -> f32 {
    let step = ring.zw * 2.0;
    let base = floor((p - ring.xy) / step) * step + ring.xy;
    let a = clamp(base, vec2f(0.0), vec2f(last_sample()));
    let b = clamp(base + step, vec2f(0.0), vec2f(last_sample()));
    let f = (p - a) / max(b - a, vec2f(1.0));
    let ne = stitched_height(vec2f(b.x, a.y));
    let sw = stitched_height(vec2f(a.x, b.y));
    if f.x + f.y <= 1.0 {
        return stitched_height(a) * (1.0 - f.x - f.y) + ne * f.x + sw * f.y;
    }
    return stitched_height(b) * (f.x + f.y - 1.0) + ne * (1.0 - f.y) + sw * (1.0 - f.x);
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
    let h = stitched_height(vertex.xy);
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
    uv: vec2f,
    species_slot: u32,
    clump: VoronoiClump,
}

fn blade_edge_fade(distance: f32) -> f32 {
    return 1.0 - smoothstep(grass.limits.z * 0.85, grass.limits.z, distance);
}

fn blade_density(distance: f32) -> f32 {
    return blade_thin_density(distance, grass.limits.w, grass.limits.z) * blade_edge_fade(distance);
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

    let p = uv * vec2f(last_sample());
    if !skip_verified && carved(p) {
        return Candidate();
    }
    var ground = terrain_ground(p);
    if grass.clipmap.y != 0u && ground.normal.y > 0.0 {
        ground.normal = terrain_normal(p);
    }
    let normal = unit(grass.normal_from_local * ground.normal, vec3f(0.0));
    let height_from_eye = dot(grass.height_from_eye, vec4f(local.x, ground.height, local.y, 1.0));
    let root = grass.grid_axes * vec3f(from_eye.x, height_from_eye, from_eye.y);
    if !skip_verified && !(root.y >= grass.terrain.w && normal.y >= grass.limits.x && dot(normal, normal) > 0.0) {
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
    let clump = evaluate_clump(within_grid);
    let species_slot = select_species_slot(seed, clump);
    let species = grass.species_params[species_slot];
    let kind = min(u32(species.w + 0.5), 4u);
    // Shrink disappearing blades through a short band at each rank's LOD boundary.
    let lod = smoothstep(0.0, max(0.0001, min(0.16, (1.0 - density) * 0.5)), density - rank);
    let height = mix(grass.blade.y, grass.blade.z, random(seed ^ 0x0b9d263du))
        * lod
        * clump.height_mul
        * species.y;
    let dist_width_scale = blade_dist_width_scale(
        distance_to_eye,
        grass.limits.w,
        grass.limits.z,
        grass.style_params.z,
        grass.pixel_card_mode,
    );
    let width = grass.blade.x
        * mix(0.70, 1.27, random(seed ^ 0xb8e168abu))
        * lod
        * species.z
        * dist_width_scale;
    if !skip_verified {
        let clump_lean = length(clump.bend_xz);
        let maximum_bend = max(0.97, (grass.wind.z + 0.31 + clump_lean) * species_bend_mul(kind));
        if !in_frustum(root, height * (1.0 + maximum_bend) + width * species_width_reach(kind)) {
            return Candidate();
        }
    }
    return Candidate(root, normal, height, width, cell, seed, uv, species_slot, clump);
}

@compute @workgroup_size(CULL_LANES) fn cs_count(
    @builtin(global_invocation_id) invocation: vec3u,
    @builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    if lane < 4u {
        atomicStore(&accepted[lane], 0u);
    }
    workgroupBarrier();
    if invocation.x < priority_count() {
        let blade = candidate(invocation.x, false);
        if blade.height > 0.0 {
            let distant = grass.pixel_card_mode == 0u && length(blade.position_from_eye) >= grass.edge_camera.z;
            atomicOr(&accepted[select(0u, 2u, distant) + lane / 32u], 1u << (lane % 32u));
        }
    }
    workgroupBarrier();
    if lane == 0u {
        let near_mask = vec2u(atomicLoad(&accepted[0]), atomicLoad(&accepted[1]));
        let far_mask = vec2u(atomicLoad(&accepted[2]), atomicLoad(&accepted[3]));
        groups[group.x] = GroupCount(near_mask, far_mask, vec2u(0u));
    }
}

fn mask_count(mask: vec2u) -> u32 {
    let counts = countOneBits(mask);
    return counts.x + counts.y;
}

// Scan contiguous blocks of groups in parallel, then scan the block totals in shared memory.
@compute @workgroup_size(SCAN_LANES) fn cs_scan(@builtin(local_invocation_index) lane: u32) {
    let group_count = (priority_count() + CULL_LANES - 1u) / CULL_LANES;
    let block = (group_count + SCAN_LANES - 1u) / SCAN_LANES;
    let start = lane * block;
    let end = min(start + block, group_count);
    var total = vec2u(0u);
    for (var i = start; i < end; i += 1u) {
        groups[i].offset = total;
        total += vec2u(mask_count(groups[i].near_mask), mask_count(groups[i].far_mask));
    }
    totals[lane] = total;
    workgroupBarrier();
    for (var step = 1u; step < SCAN_LANES; step <<= 1u) {
        var prefix = vec2u(0u);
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
        let mixed = grass.clump_cell_origin.z != 0u;
        let strip = select(select(7u, 8u, mixed), 20u, grass.pixel_card_mode != 0u);
        draw[0] = DrawIndirectArgs(strip, totals[lane].x, 0u, 0u);
        draw[1] = DrawIndirectArgs(select(3u, 4u, mixed), totals[lane].y, FAR_VERTEX_BASE, 0u);
    }
}

fn preceding(mask: vec2u, lane: u32, bit: u32) -> u32 {
    return select(0u, countOneBits(mask.x), lane >= 32u) + countOneBits(mask[lane / 32u] & (bit - 1u));
}

@compute @workgroup_size(CULL_LANES) fn cs_main(
    @builtin(global_invocation_id) invocation: vec3u,
    @builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    let record = groups[group.x];
    let limit = u32(grass.blade.w);
    let bit = 1u << (lane % 32u);
    let word = lane / 32u;
    if record.offset.x + record.offset.y >= limit || ((record.near_mask[word] | record.far_mask[word]) & bit) == 0u {
        return;
    }
    let distant = (record.far_mask[word] & bit) != 0u;
    let ranks = record.offset + vec2u(preceding(record.near_mask, lane, bit), preceding(record.far_mask, lane, bit));
    // Cap the combined Morton prefix, independent of bucket and dispatch order. Only
    // the final admitted lane truncates the counts when the field fills its budget.
    let priority_rank = ranks.x + ranks.y;
    if priority_rank >= limit {
        return;
    }
    if priority_rank + 1u == limit {
        draw[0].instance_count = ranks.x + select(1u, 0u, distant);
        draw[1].instance_count = ranks.y + select(0u, 1u, distant);
    }
    let slot = select(ranks.x, limit - 1u - ranks.y, distant);
    let blade = candidate(invocation.x, true);
    let angle = random(blade.seed ^ 0xa1e3592fu) * (2.0 * PI);
    let raw_lean = mix(-0.21, 0.31, random(blade.seed ^ 0x458de747u));
    let lean_atten = mix(1.0, 0.35, grass.clump_params.y * grass.clump_params.z * select(0.0, 1.0, grass.clump_params.w > 0.0));
    let lean = raw_lean * lean_atten;
    let base_tint = mix(patch_tint(blade.cell), random(blade.seed ^ 0x4e8219e5u), 0.28);
    let clump_active = grass.clump_params.y > 0.0 && grass.clump_params.w > 0.0;
    let clump_tint = mix(blade.clump.clump_tint, random(blade.seed ^ 0x4e8219e5u), 0.18);
    let tint = select(base_tint, mix(base_tint, clump_tint, grass.clump_params.y * 0.85), clump_active);
    let variant = random(blade.seed ^ 0x91d36b27u);
    var ground_albedo = grass.colors[0].rgb;
    if grass.clump_origin.z > 0.0 && grass.terrain_material_grid.z > 0u {
        ground_albedo = terrain_ground_albedo(blade.uv, blade.normal);
    }
    var snow_frost = 0.0;
    if grass.accumulation.wet.z > 0.0 {
        let accum = sample_accumulation(blade.position_from_eye.xz);
        let terrain_up = normalize(grass.grid_axes[1]);
        let up = clamp(dot(blade.normal, terrain_up), 0.0, 1.0);
        let snow = accum.x * smoothstep(0.28, 0.80, up);
        let wet = accum.y;
        let litter = accum.z * up * up * 0.65;
        let frost = accum.w * (1.0 - snow);
        ground_albedo *= 1.0 - wet * grass.accumulation.wet.x;
        ground_albedo = mix(ground_albedo, grass.accumulation.litter.rgb, litter);
        ground_albedo = mix(ground_albedo, grass.accumulation.frost.rgb, frost * 0.28);
        ground_albedo = mix(ground_albedo, grass.accumulation.snow.rgb, snow);
        snow_frost = clamp(max(snow, frost * 0.65), 0.0, 1.0);
    }
    let packed_normal = pack_octahedral_normal(blade.normal);
    let packed_ground_species = pack_ground_species(ground_albedo, blade.species_slot, snow_frost);
    let packed_variation = pack4x8unorm(vec4f(tint, blade.clump.clump_factor, blade.clump.clump_phase, variant));
    let clump_bend_xy = pack2x16snorm(clamp(blade.clump.bend_xz / CLUMP_LEAN_MAX, vec2f(-1.0), vec2f(1.0)));
    visible[slot] = Blade(
        blade.position_from_eye,
        blade.height,
        vec2f(sin(angle), cos(angle)),
        blade.width,
        lean,
        packed_normal,
        packed_ground_species,
        packed_variation,
        clump_bend_xy,
    );
}
