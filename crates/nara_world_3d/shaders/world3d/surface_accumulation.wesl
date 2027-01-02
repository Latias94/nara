// This standalone WESL module uses the WGSL subset and has no runtime imports.
struct HeightParams {
    local_from_world: mat4x4f,
    normal_from_local: mat3x3f,
    local_grid: vec4f, // Local XZ extent, height scale, top Y relative to field origin.
    world_grid: vec4f, // World XZ extent, vertical span, unused.
    shape: vec4u,
}

@group(0) @binding(0) var<uniform> height_params: HeightParams;
@group(0) @binding(1) var<storage, read> source_heights: array<f32>;
@group(0) @binding(2) var height_out: texture_storage_2d<rgba16float, write>;

fn vertex_height(p: vec2i) -> f32 {
    return source_heights[u32(p.y) * height_params.shape.x + u32(p.x)] * height_params.local_grid.z;
}

fn triangle_hit(
    origin: vec3f, direction: vec3f, cell: vec2f, start: f32, end: f32,
    base: f32, gradient: vec2f, upper: bool,
) -> vec4f {
    let denominator = direction.y - dot(gradient, direction.xz);
    if abs(denominator) < 1e-7 {
        return vec4f(0.0);
    }
    let t = (base + dot(gradient, origin.xz - cell) - origin.y) / denominator;
    let f = origin.xz + direction.xz * t - cell;
    let diagonal = f.x + f.y;
    if t < start - 1e-5 || t > end + 1e-5 || select(diagonal > 1.0, diagonal < 1.0, upper) {
        return vec4f(0.0);
    }
    let slope = gradient * vec2f(height_params.shape.xy - 1u) / height_params.local_grid.xy;
    let n = normalize(height_params.normal_from_local * vec3f(-slope.x, 1.0, -slope.y));
    return vec4f(height_params.local_grid.w - t, n.xz * select(-1.0, 1.0, n.y >= 0.0), 1.0);
}

fn ray_height(xz: vec2f) -> vec4f {
    let grid = vec2f(height_params.shape.xy - 1u);
    let scale = grid / height_params.local_grid.xy;
    let local = height_params.local_from_world * vec4f(xz.x, height_params.local_grid.w, xz.y, 1.0);
    let cell_position = (local.xz / height_params.local_grid.xy + 0.5) * grid;
    let origin = vec3f(cell_position.x, local.y, cell_position.y);
    let local_down = -height_params.local_from_world[1].xyz;
    let direction = local_down * vec3f(scale.x, 1.0, scale.y);
    var start = 0.0;
    var end = height_params.world_grid.z;
    // Intersect the finite XZ footprint before walking the heightfield cells.
    for (var axis = 0u; axis <= 2u; axis += 2u) {
        let limit = grid[axis / 2u];
        if direction[axis] == 0.0 {
            if origin[axis] < 0.0 || origin[axis] > limit {
                return vec4f(0.0);
            }
        } else {
            let a = -origin[axis] / direction[axis];
            let b = (limit - origin[axis]) / direction[axis];
            start = max(start, min(a, b));
            end = min(end, max(a, b));
        }
    }
    let steps = vec2i(select(vec2f(-1.0), vec2f(1.0), direction.xz >= vec2f(0.0)));
    let first = origin.xz + direction.xz * start;
    var cell = vec2i(clamp(select(floor(first), ceil(first) - 1.0, steps < vec2i(0)), vec2f(0.0), grid - 1.0));
    let delta = select(abs(1.0 / direction.xz), vec2f(1e30), direction.xz == vec2f(0.0));
    let boundary = vec2f(cell + max(steps, vec2i(0)));
    var next = select((boundary - origin.xz) / direction.xz, vec2f(1e30), direction.xz == vec2f(0.0));
    for (var i = 0u; i < height_params.shape.x + height_params.shape.y; i += 1u) {
        if start > end || any(cell < vec2i(0)) || any(cell >= vec2i(grid)) {
            break;
        }
        let exit = min(end, min(next.x, next.y));
        let a = vertex_height(cell);
        let b = vertex_height(cell + vec2i(1, 0));
        let c = vertex_height(cell + vec2i(0, 1));
        let d = vertex_height(cell + vec2i(1, 1));
        let lower = triangle_hit(origin, direction, vec2f(cell), start, exit, a, vec2f(b - a, c - a), false);
        let upper = triangle_hit(origin, direction, vec2f(cell), start, exit, b + c - d, vec2f(d - c, d - b), true);
        if lower.w != 0.0 || upper.w != 0.0 {
            return select(lower, upper, lower.w == 0.0 || (upper.w != 0.0 && upper.x > lower.x));
        }
        let advance = next <= next.yx;
        if exit == end {
            break;
        }
        start = exit;
        cell += select(vec2i(0), steps, advance);
        next += select(vec2f(0.0), delta, advance);
    }
    return vec4f(0.0);
}

@compute @workgroup_size(8, 8)
fn export_height(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(height_out);
    if any(id.xy >= size) {
        return;
    }
    let xz = ((vec2f(id.xy) + 0.5) / vec2f(size) - 0.5) * height_params.world_grid.xy;
    let hit = ray_height(xz);
    textureStore(height_out, id.xy, select(vec4f(0.0), hit, abs(hit.x) <= 65504.0));
}

struct AccumulationParams {
    cascades: array<vec4f, 3>, // Minimum XZ and texel pitch.
    previous: array<vec4f, 3>, // Previous minimum XZ and inverse extent.
    height_uv: vec4f,
    rise: vec4f, // Zero means immediate accumulation.
    decay: vec4f,
    targets: vec4f,
    climate: vec4f, // Temperature, precipitation, moisture, elapsed seconds.
    terrain: vec4f, // Slope falloff, terrain height offset, snowline, fallback height.
    wind: vec4f,
    hydrology_uv: vec4f, // World-field UV params (min_x, min_z, inv_w, inv_h) in field basis.
    hydrology_meta: vec4f, // (height_offset, shoreline_band_m, min_valid_height, enabled_flag)
    counts: vec4u, // Previous cascades, sources, update seed, unused.
}

struct Source {
    local_from_field: mat4x4f,
    shape: vec4f,
    params: vec4f,
}

@group(0) @binding(0) var<uniform> field: AccumulationParams;
@group(0) @binding(1) var<storage, read> sources: array<Source>;
@group(0) @binding(2) var history: texture_2d_array<f32>;
@group(0) @binding(3) var terrain_height: texture_2d<f32>;
@group(0) @binding(4) var coverage_out: texture_storage_2d_array<rgba16float, write>;
@group(0) @binding(5) var hydrology_field: texture_2d<f32>;

fn shelter_exposure(source: Source, point: vec3f) -> f32 {
    let origin = (source.local_from_field * vec4f(point, 1.0)).xyz;
    let direction = source.local_from_field[1].xyz;
    let feather = max(source.shape.w, 0.0001);
    let extent = source.shape.xyz + feather;
    var entry = 0.0;
    var exit = 1e30;
    for (var axis = 0u; axis < 3u; axis += 1u) {
        if abs(direction[axis]) < 1e-8 {
            if abs(origin[axis]) > extent[axis] {
                return 1.0;
            }
        } else {
            let a = (-extent[axis] - origin[axis]) / direction[axis];
            let b = (extent[axis] - origin[axis]) / direction[axis];
            entry = max(entry, min(a, b));
            exit = min(exit, max(a, b));
        }
    }
    let fade = smoothstep(0.0, 2.0 * feather, (exit - entry) * length(direction));
    // Horizontal axes also fade a ray parallel to the side of a roof.
    let near = abs(origin + direction * (entry + max(exit - entry, 0.0) * 0.5));
    let margin = extent - near;
    let mask = fade * smoothstep(0.0, feather, min(margin.x, min(margin.y, margin.z)));
    let bleed = source.params.y * field.wind.w;
    return 1.0 - mask * source.params.x * (1.0 - bleed);
}

fn previous_coverage(xz: vec2f, start: u32) -> vec4f {
    let size = vec2f(textureDimensions(history));
    for (var layer = start; layer < field.counts.x; layer += 1u) {
        let cascade = field.previous[layer];
        let uv = (xz - cascade.xy) * cascade.zw;
        if all(uv >= vec2f(0.0)) && all(uv < vec2f(1.0)) {
            return textureLoad(history, vec2i(uv * size), layer, 0);
        }
    }
    return vec4f(0.0);
}

fn random_unit(seed: u32) -> f32 {
    var hash = seed * 747796405u + 2891336453u;
    hash = ((hash >> ((hash >> 28u) + 4u)) ^ hash) * 277803737u;
    return f32(((hash >> 22u) ^ hash) >> 8u) * (1.0 / 16777216.0);
}

// Preserve sub-half-ULP changes in expectation, so long time constants still converge.
fn stochastic_half(value: f32, seed: u32) -> f32 {
    // For coverage in [0, 1], binary16 has ten fraction bits and a minimum step of 2^-24.
    let exponent = max(bitcast<u32>(value) >> 23u, 113u);
    let step_size = bitcast<f32>((exponent - 10u) << 23u);
    let nearest = round(value / step_size) * step_size;
    if nearest == value { return value; }
    let other = nearest + select(step_size, -step_size, nearest > value);
    let fraction = abs(value - nearest) / abs(other - nearest);
    return select(nearest, other, random_unit(seed) < fraction);
}

// Sub-texel-smooth 2x2 valid-only bilinear interpolation of HYDROLOGY water_y (P1-5).
fn sample_hydrology_smooth(xz: vec2f) -> vec2f {
    if field.hydrology_meta.w <= 0.5 || any(field.hydrology_uv.zw <= vec2f(0.0)) {
        return vec2f(0.0, 0.0);
    }
    let uv = (xz - field.hydrology_uv.xy) * field.hydrology_uv.zw;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return vec2f(0.0, 0.0);
    }
    let dims = vec2i(textureDimensions(hydrology_field));
    let p = uv * vec2f(dims) - 0.5;
    let base = vec2i(floor(p));
    let f = fract(p);
    let max_coord = dims - vec2i(1);
    let min_valid = field.hydrology_meta.z;
    var sum_y = 0.0;
    var sum_w = 0.0;
    for (var oz = 0; oz <= 1; oz += 1) {
        for (var ox = 0; ox <= 1; ox += 1) {
            let c = clamp(base + vec2i(ox, oz), vec2i(0), max_coord);
            let wx = select(1.0 - f.x, f.x, ox == 1);
            let wz = select(1.0 - f.y, f.y, oz == 1);
            let h = textureLoad(hydrology_field, c, 0).x;
            if h >= min_valid {
                let w = wx * wz;
                sum_y += h * w;
                sum_w += w;
            }
        }
    }
    if sum_w <= 1e-4 {
        return vec2f(0.0, 0.0);
    }
    return vec2f(sum_y / sum_w + field.hydrology_meta.x, saturate(sum_w));
}

@compute @workgroup_size(8, 8)
fn accumulate(@builtin(global_invocation_id) id: vec3u) {
    let dimensions = textureDimensions(coverage_out);
    if any(id.xy >= dimensions) {
        return;
    }
    let cascade = field.cascades[id.z];
    let xz = cascade.xy + (vec2f(id.xy) + 0.5) * cascade.z;
    let old = previous_coverage(xz, id.z);
    let instant = field.rise == vec4f(0.0);
    if field.climate.w == 0.0 && !any(instant) && field.hydrology_meta.w <= 0.5 {
        textureStore(coverage_out, id.xy, id.z, old);
        return;
    }
    var terrain_sample = vec4f(0.0);
    let uv = (xz - field.height_uv.xy) * field.height_uv.zw;
    if all(field.height_uv.zw > vec2f(0.0)) && all(uv >= vec2f(0.0)) && all(uv < vec2f(1.0)) {
        terrain_sample = textureLoad(terrain_height, vec2i(uv * vec2f(textureDimensions(terrain_height))), 0);
    }
    let y = select(field.terrain.w, terrain_sample.x + field.terrain.y, terrain_sample.w > 0.0);
    let point = vec3f(xz.x, y, xz.y);
    var exposure = 1.0;
    var snow_melt = 0.0;
    var dry = 0.0;
    var track = 0.0;
    var splash_wet = 0.0;
    for (var index = 0u; index < field.counts.y; index += 1u) {
        let source = sources[index];
        switch u32(source.params.w) {
            case 0u: { exposure = min(exposure, shelter_exposure(source, point)); }
            case 1u: {
                let heat = (1.0 - smoothstep(0.2, 1.0, distance(point, source.shape.xyz) / source.shape.w)) * source.params.z;
                snow_melt += heat * source.params.x;
                dry += heat * source.params.y;
            }
            case 3u: {
                // P1-9: gate waterfall plunge wetness by both horizontal radius and 3D vertical
                // elevation band so an upper-terrace waterfall never wets terrain directly below it.
                let dist = distance(point.xz, source.shape.xz);
                let vert = abs(point.y - source.shape.y);
                let vert_band = max(source.shape.w * 0.75, 2.0);
                let h_fade = 1.0 - smoothstep(0.2 * source.shape.w, source.shape.w, dist);
                let v_fade = 1.0 - smoothstep(0.35 * vert_band, vert_band, vert);
                splash_wet = max(splash_wet, h_fade * v_fade * source.params.z);
            }
            default: {
                let previous_position = source.local_from_field[0].xyz;
                let movement = source.shape.xyz - previous_position;
                let along = clamp(dot(point - previous_position, movement) / max(dot(movement, movement), 1e-8), 0.0, 1.0);
                let delta = point - (previous_position + along * movement);
                let axis = source.local_from_field[1];
                let distance_to_axis = length(delta - axis.xyz * clamp(dot(delta, axis.xyz), -axis.w, axis.w));
                track = max(track, source.params.z * (1.0 - smoothstep(source.shape.w, source.shape.w + source.params.x, distance_to_axis)));
            }
        }
    }
    let hydro = sample_hydrology_smooth(xz);
    var shore_wet = splash_wet;
    if hydro.y > 0.0 && terrain_sample.w > 0.0 {
        let height_above_water = y - hydro.x;
        let band = max(field.hydrology_meta.y, 0.25);
        shore_wet = max(shore_wet, hydro.y * (1.0 - smoothstep(-0.15, band, height_above_water)));
    }
    let up = sqrt(max(0.0, 1.0 - dot(terrain_sample.yz, terrain_sample.yz)));
    let slope = pow(max(up, 0.0001), field.terrain.x);
    let snowline_offset = y - field.terrain.z + clamp(-field.climate.x, 0.0, 20.0) * 5.0;
    let altitude = smoothstep(-30.0, 30.0, snowline_offset);
    let cold = 1.0 - smoothstep(-1.0, 4.0, field.climate.x);
    let weather = vec4f(
        cold * altitude * slope,
        mix(0.35, 1.0, max(field.climate.y, field.climate.z)),
        slope,
        cold * mix(0.4, 1.0, field.climate.z),
    );
    var target_value = clamp(field.targets * weather * exposure, vec4f(0.0), vec4f(1.0));
    target_value.y = max(target_value.y, shore_wet);
    let rise = select(field.rise, field.decay, instant);
    var rate = select(field.decay, rise, target_value > old);
    if shore_wet > old.y {
        rate.y = max(rate.y, 4.0);
    }
    let clearing = vec4f(snow_melt, dry, 0.0, snow_melt) + track * vec4f(12.0, 6.0, 9.0, 10.0);
    let total = rate + clearing;
    let equilibrium = select(vec4f(0.0), target_value * rate / max(total, vec4f(1e-12)), total > vec4f(0.0));
    let integrated = equilibrium + (old - equilibrium) * exp(-field.climate.w * total);
    var next = select(integrated, old, field.climate.w == 0.0);
    if field.climate.w == 0.0 && shore_wet > 0.0 {
        next.y = max(next.y, shore_wet);
    }
    let seed = id.x + dimensions.x * (id.y + dimensions.y * id.z) + field.counts.z * 0x9e3779b9u;
    // Immediate accumulation keeps the weather target as the lower bound.
    let value = clamp(select(next, max(next, target_value), instant), vec4f(0.0), vec4f(1.0));
    textureStore(coverage_out, id.xy, id.z, vec4f(
        stochastic_half(value.x, seed), stochastic_half(value.y, seed ^ 0xa341316cu),
        stochastic_half(value.z, seed ^ 0xc8013ea4u), stochastic_half(value.w, seed ^ 0xad90777du),
    ));
}
