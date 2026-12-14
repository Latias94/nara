import package::core::particle_math::{PARTICLE_GROUP_SIZE, particle_prefix_sum, particle_random};
import package::core::global_shader_params::GlobalShaderParams;
import package::pbr::froxel_lut::nara_surface_sample_fog;

struct Params {
    view_proj: mat4x4f,
    inv_view_proj: mat4x4f,
    emitter: mat4x4f,
    rotation: vec4f,
    right: vec4f,
    up: vec4f,
    viewport: vec4f,
    shape: vec4f,
    initial_velocity: vec4f,
    spread: vec4f,
    gravity_drag: vec4f,
    life_size: vec4f,
    start_color: vec4f,
    end_color: vec4f,
    collision: vec4f, // Enabled, restitution, friction, soft fade distance.
    time_wind: vec4f, // Delta, elapsed, wind influence, camera exposure.
    counts: vec4u, // Capacity, total emissions, new emitter emissions, virtual frame.
    control: vec4u, // Shape, seed, group count, additive blend.
    froxel_range: vec4f,
    depth_axis: vec4f,
    camera_high: vec4f,
    camera_low: vec4f,
    emitter_low: vec4f,
    gust_origin: vec4f,
    curl_origin: vec4f,
    angular_min: vec4f,
    angular_max: vec4f,
    aerodynamics: vec4f, // Aerodynamic drag, flutter lift, curl strength and frequency.
    world_control: vec4u, // Terrain collision, hydrology, accumulation cascade count, authored wind.
    rest: vec4f, // Settled lifetime, contact alignment, flow drag, ice threshold.
    terrain_uv: vec4f,
    hydrology_uv: vec4f,
    accumulation_uv: array<vec4f, 3>,
    field_heights: vec4f, // Terrain origin Y, hydrology origin Y, warm-surface melting enabled.
    globals: GlobalShaderParams,
    mesh_scale: vec4f,
    sun_direction: vec4f,
    sun_radiance: vec4f,
    ambient: vec4f,
    atlas: vec4u, // Columns, rows, random start, frame rate (f32 bits).
}

struct Particle {
    offset_age: vec4f,
    velocity_life: vec4f,
    birth_high: vec4f,
    birth_low: vec4f,
    orientation: vec4f,
    angular_velocity: vec3f,
    state_flags: u32,
    rest_timer: f32,
    frame_seed: u32,
}

struct Indirect {
    primitive_count: u32,
    instance_count: u32,
    first_index_or_vertex: u32,
    base_vertex: i32,
    first_instance: u32,
    frame: u32,
    emitted: u32,
    spawn_count: u32,
    run: u32,
    last_elapsed: f32,
    sim_dt: f32,
    initialized: u32,
}

const AIRBORNE: u32 = 0u;
const SETTLED_TERRAIN: u32 = 1u;
const FLOATING_WATER: u32 = 2u;
const SETTLED_ICE: u32 = 3u;
const TAU: f32 = 6.283185307;

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read_write> particles: array<Particle>;
@group(0) @binding(2) var<storage, read_write> alive: array<u32>;
@group(0) @binding(3) var<storage, read_write> args: Indirect;
@group(0) @binding(4) var<storage, read_write> ranks: array<u32>;
@group(0) @binding(5) var opaque_depth: texture_depth_2d;
@group(0) @binding(6) var<storage, read> draw_particles: array<Particle>;
@group(0) @binding(7) var<storage, read> draw_alive: array<u32>;
@group(0) @binding(8) var froxel_lut: texture_storage_3d<rgba16float, read>;
@group(0) @binding(9) var terrain_field: texture_2d<f32>;
@group(0) @binding(10) var hydrology_field: texture_2d<f32>;
@group(0) @binding(11) var accumulation_field: texture_2d_array<f32>;
@group(0) @binding(12) var wind_field: texture_2d<f32>;
@group(0) @binding(13) var wind_sampler: sampler;
@group(0) @binding(14) var atlas_image: texture_2d<f32>;
@group(0) @binding(15) var atlas_sampler: sampler;

@compute @workgroup_size(1)
fn cs_begin() {
    let initialized = args.initialized != 0u;
    args.run = u32(!initialized || args.frame != p.counts.w);
    if args.run == 0u { return; }
    // New streams start at zero. Resized pools inherit the last submitted emission count.
    args.spawn_count = min(p.counts.y - args.emitted, p.counts.x);
    if !initialized {
        args.sim_dt = clamp(p.time_wind.x, 0.0, 0.25);
    } else {
        var gap = p.time_wind.y - args.last_elapsed;
        if gap < 0.0 {
            gap += 65536.0;
        }
        // Catch up across skipped render frames (minimized / hidden) while staying bounded.
        args.sim_dt = clamp(max(gap, p.time_wind.x), 0.0, 0.5);
    }
    args.last_elapsed = p.time_wind.y;
    args.frame = p.counts.w;
    args.emitted = p.counts.y;
    args.initialized = 1u;
}

var<workgroup> spawning: u32;

// Rank expired slots in index order. A fixed ordering keeps birth positions and random seeds
// independent of workgroup execution order, even when the pool is almost full.
@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_rank_dead(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32,
                @builtin(workgroup_id) group: vec3u) {
    if lane == 0u { spawning = args.spawn_count * args.run; }
    if workgroupUniformLoad(&spawning) == 0u { return; }
    var dead = 0u;
    if id.x < p.counts.x {
        let particle = particles[id.x];
        dead = u32(expired(particle, args.sim_dt));
    }
    rank_slot(id.x, lane, group.x, dead);
}

fn rank_slot(slot: u32, lane: u32, group: u32, counted: u32) {
    let inclusive = particle_prefix_sum(lane, counted);
    if slot < p.counts.x { ranks[slot] = inclusive - counted; }
    if lane == PARTICLE_GROUP_SIZE - 1u { ranks[p.counts.x + group] = inclusive; }
}

@compute @workgroup_size(1)
fn cs_prefix_dead() {
    if args.run == 0u || args.spawn_count == 0u { return; }
    _ = prefix_groups();
}

fn prefix_groups() -> u32 {
    var offset = 0u;
    for (var group = 0u; group < p.control.z; group += 1u) {
        let index = p.counts.x + group;
        let count = ranks[index];
        ranks[index] = offset;
        offset += count;
    }
    return offset;
}

fn translate_particle(particle: ptr<function, Particle>, step: vec3f) {
    (*particle).offset_age += vec4f(step, 0.0);
}

fn rotate(q: vec4f, v: vec3f) -> vec3f {
    let axis_cross = 2.0 * cross(q.xyz, v);
    return v + q.w * axis_cross + cross(q.xyz, axis_cross);
}

fn quaternion_product(a: vec4f, b: vec4f) -> vec4f {
    return vec4f(a.w * b.xyz + b.w * a.xyz + cross(a.xyz, b.xyz), a.w * b.w - dot(a.xyz, b.xyz));
}

fn align_up(q: vec4f, normal: vec3f, amount: f32) -> vec4f {
    let up = rotate(q, vec3f(0.0, 1.0, 0.0));
    let w = 1.0 + dot(up, normal);
    var correction = vec4f(rotate(q, vec3f(1.0, 0.0, 0.0)), 0.0);
    if w > 1.0e-6 { correction = normalize(vec4f(cross(up, normal), w)); }
    return normalize(mix(q, quaternion_product(correction, q), amount));
}

fn spawn(index: u32) -> Particle {
    var seed = p.control.y ^ (index * 277803737u) ^ (p.counts.w * 2891336453u);
    let a = particle_random(&seed);
    let b = particle_random(&seed);
    let c = particle_random(&seed);
    let angle = a * 6.283185307;
    let ring = vec3f(cos(angle), 0.0, sin(angle));
    var offset = vec3f(0.0);
    switch p.control.x {
        case 1u: { offset = (vec3f(a, b, c) * 2.0 - 1.0) * p.shape.xyz; }
        case 2u: {
            let y = b * 2.0 - 1.0;
            offset = (ring * sqrt(max(0.0, 1.0 - y * y)) + vec3f(0.0, y, 0.0)) * p.shape.x * pow(c, 1.0 / 3.0);
        }
        case 3u: { offset = ring * sqrt(mix(p.shape.x * p.shape.x, p.shape.y * p.shape.y, b)); }
        default: {}
    }
    let local_velocity = p.initial_velocity.xyz + p.spread.xyz *
        (vec3f(particle_random(&seed), particle_random(&seed), particle_random(&seed)) * 2.0 - 1.0);
    let velocity = rotate(p.rotation, local_velocity);
    let lifetime = mix(p.life_size.x, p.life_size.y, particle_random(&seed));
    let angular = mix(p.angular_min.xyz, p.angular_max.xyz,
        vec3f(particle_random(&seed), particle_random(&seed), particle_random(&seed)));
    var particle = Particle(vec4f(0.0), vec4f(velocity, lifetime), p.emitter[3], p.emitter_low,
        p.rotation, angular, AIRBORNE, 0.0, seed);
    translate_particle(&particle, (p.emitter * vec4f(offset, 0.0)).xyz);
    return particle;
}

fn relative_center(particle: Particle) -> vec3f {
    let birth = (particle.birth_high.xyz - p.camera_high.xyz) + (particle.birth_low.xyz - p.camera_low.xyz);
    return birth + particle.offset_age.xyz;
}

fn project(relative: vec3f) -> vec4f { return p.view_proj * vec4f(relative, 1.0); }

fn unproject(pixel: vec2f, depth: f32) -> vec3f {
    let uv = (pixel - p.viewport.xy) / p.viewport.zw;
    let relative = p.inv_view_proj * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), depth, 1.0);
    return relative.xyz / relative.w;
}

fn sample_pixel(clip: vec4f) -> vec2f {
    return p.viewport.xy + (clip.xy / clip.w * vec2f(0.5, -0.5) + 0.5) * p.viewport.zw;
}

fn depth_normal(pixel: vec2i, depth: f32, point: vec3f, fallback: vec3f) -> vec3f {
    let lo = vec2i(p.viewport.xy);
    let hi = lo + vec2i(p.viewport.zw) - 1;
    let px = min(pixel + vec2i(1, 0), hi);
    let py = min(pixel + vec2i(0, 1), hi);
    let dx = textureLoad(opaque_depth, max(px, lo), 0);
    let dy = textureLoad(opaque_depth, max(py, lo), 0);
    if dx <= 0.0 || dy <= 0.0 || abs(dx - depth) > depth * 0.05 || abs(dy - depth) > depth * 0.05 {
        return fallback;
    }
    let x = unproject(vec2f(px) + 0.5, dx) - point;
    let y = unproject(vec2f(py) + 0.5, dy) - point;
    let normal = cross(y, x);
    if dot(normal, normal) <= 1e-20 { return fallback; }
    let n = normalize(normal);
    return select(-n, n, dot(n, fallback) >= 0.0);
}

fn collide_point(old: vec3f, step: vec3f, velocity: ptr<function, vec3f>, hit: ptr<function, bool>) -> vec3f {
    let probe_pos = old + step;
    let clip = project(probe_pos);
    if clip.w <= 0.0 { return step; }
    let uv = clip.xy / clip.w;
    if any(abs(uv) >= vec2f(1.0)) { return step; }
    let lo = vec2i(p.viewport.xy);
    let hi = max(lo + vec2i(p.viewport.zw) - 1, lo);
    let pixel = clamp(vec2i(sample_pixel(clip)), lo, hi);
    let depth = textureLoad(opaque_depth, pixel, 0);
    if depth <= 0.0 || clip.z / clip.w >= depth { return step; }
    let surface = unproject(vec2f(pixel) + 0.5, depth);
    let toward_camera = normalize(cross(p.right.xyz, p.up.xyz));
    let normal = depth_normal(pixel, depth, surface, toward_camera);
    let old_distance = dot(old - surface, normal);
    let impact = dot(*velocity, normal);
    if old_distance < -0.002 || impact >= 0.0 { return step; }
    let next_distance = dot(probe_pos - surface, normal);
    let tangent = *velocity - normal * impact;
    *velocity = tangent * (1.0 - p.collision.z) - normal * impact * p.collision.y;
    *hit = true;
    return step + normal * (0.002 - next_distance);
}

fn collide(particle: Particle, step: vec3f, velocity: ptr<function, vec3f>) -> vec3f {
    let old = relative_center(particle);
    var hit = false;
    let mid_result = collide_point(old, step * 0.5, velocity, &hit);
    if hit { return mid_result; }
    return collide_point(old, step, velocity, &hit);
}

fn is_settled(state: u32) -> bool {
    return state == SETTLED_TERRAIN || state == SETTLED_ICE;
}

fn expired(particle: Particle, dt: f32) -> bool {
    if particle.velocity_life.w <= 0.0 { return true; }
    if is_settled(particle.state_flags) { return particle.rest_timer + dt >= p.rest.x; }
    return particle.offset_age.w + dt >= particle.velocity_life.w;
}

fn field_uv(relative: vec3f, bounds: vec4f) -> vec2f {
    if any(bounds.zw <= vec2f(0.0)) { return vec2f(-1.0); }
    return (relative.xz - bounds.xy) * bounds.zw;
}

fn inside_field(uv: vec2f) -> bool {
    return all(uv >= vec2f(0.0)) && all(uv <= vec2f(1.0));
}

fn field_texel(uv: vec2f, size: vec2u) -> vec2i {
    return min(vec2i(uv * vec2f(size)), vec2i(size) - 1);
}

struct Surface {
    state: u32,
    height: f32,
    normal: vec3f,
    flow: vec2f,
}

fn sample_accumulation(relative: vec3f) -> vec4f {
    for (var layer = 0u; layer < min(p.world_control.z, textureNumLayers(accumulation_field)); layer += 1u) {
        let uv = field_uv(relative, p.accumulation_uv[layer]);
        if inside_field(uv) {
            let size = textureDimensions(accumulation_field);
            return textureLoad(accumulation_field, field_texel(uv, size), i32(layer), 0);
        }
    }
    return vec4f(0.0);
}

fn sample_surface(relative: vec3f) -> Surface {
    let up = vec3f(0.0, 1.0, 0.0);
    var surface = Surface(AIRBORNE, 0.0, up, vec2f(0.0));
    let terrain_uv = field_uv(relative, p.terrain_uv);
    var terrain_valid = false;
    if inside_field(terrain_uv) {
        let terrain = textureLoad(terrain_field, field_texel(terrain_uv, textureDimensions(terrain_field)), 0);
        if terrain.w > 0.0 && abs(terrain.x) <= 65504.0 {
            terrain_valid = true;
            surface.height = terrain.x + p.field_heights.x;
            surface.normal = normalize(vec3f(terrain.y, sqrt(max(0.0, 1.0 - dot(terrain.yz, terrain.yz))), terrain.z));
            if p.world_control.z > 0u {
                let snow = clamp(sample_accumulation(relative).x, 0.0, 1.0);
                surface.height += 0.04 * snow * surface.normal.y * surface.normal.y;
            }
            surface.state = select(AIRBORNE, SETTLED_TERRAIN, p.world_control.x != 0u);
        }
    }
    let hydro_uv = field_uv(relative, p.hydrology_uv);
    if p.world_control.y != 0u && inside_field(hydro_uv) {
        let water = textureLoad(hydrology_field, field_texel(hydro_uv, textureDimensions(hydrology_field)), 0);
        let ice = water.w > 0.0 && water.w >= p.rest.w;
        let height = water.x + p.field_heights.y + select(0.0, 0.1 * water.w, ice);
        if water.x >= -65472.0 && water.x <= 65504.0 && (!terrain_valid || height >= surface.height) {
            surface = Surface(select(FLOATING_WATER, SETTLED_ICE, ice), height, up, water.yz);
        }
    }
    return surface;
}

fn surface_age_rate(relative: vec3f) -> f32 {
    let warmth = p.globals.environment_scalars.y;
    if p.field_heights.z == 0.0 || warmth <= 0.0 { return 1.0; }
    let accumulation = sample_accumulation(relative);
    let cover = clamp(max(accumulation.x, accumulation.w), 0.0, 1.0);
    return 1.0 + min(warmth, 40.0) * 0.25 * (1.0 - cover);
}

fn wind_at(relative: vec3f) -> vec3f {
    if p.time_wind.z == 0.0 { return vec3f(0.0); }
    if p.world_control.w == 0u {
        return sin(p.gust_origin.xyz + relative.zxy * 0.61 + p.time_wind.y * vec3f(0.81, 1.13, 0.94)) * p.time_wind.z;
    }
    let globals = p.globals;
    let uv = globals.wind_tile.xy + relative.xz * globals.wind_tile.z;
    let noise = textureSampleLevel(wind_field, wind_sampler, uv, 0.0) * 2.0 - 1.0;
    let gust = dot(noise.xy, vec2f(0.75, 0.25)) * globals.wind_tile.w;
    let direction = globals.wind.xy * (1.0 + gust) + noise.zw * globals.wind_motion.w;
    return vec3f(direction.x, 0.0, direction.y) * (globals.wind.z * p.time_wind.z);
}

// Each wave's amplitude is perpendicular to its spatial frequency, so the sum is
// divergence-free. Multiple axes and time phases give moving, three-dimensional eddies.
fn curl_noise(relative: vec3f) -> vec3f {
    let point = p.curl_origin.xyz + relative * p.aerodynamics.w;
    let phase = p.globals.wind_motion.x * TAU;
    let a = sin(dot(point, vec3f(1.0, 2.0, 0.0)) + phase);
    let b = sin(dot(point, vec3f(0.0, 1.0, 2.0)) - phase * 2.0 + 2.0);
    let c = sin(dot(point, vec3f(2.0, 0.0, 1.0)) + phase * 3.0 + 4.0);
    return (a * vec3f(2.0, -1.0, 1.0) + b * vec3f(1.0, 2.0, -1.0) + c * vec3f(-1.0, 1.0, 2.0)) * 0.33;
}

fn advance_air(particle: ptr<function, Particle>, relative: vec3f, dt: f32) -> vec3f {
    let spin = (*particle).angular_velocity;
    let q = (*particle).orientation;
    if any(spin != vec3f(0.0)) {
        (*particle).orientation = normalize(q + 0.5 * dt * quaternion_product(vec4f(spin, 0.0), q));
    }
    let wind = wind_at(relative);
    var acceleration = p.gravity_drag.xyz + wind;
    if p.aerodynamics.z > 0.0 && p.aerodynamics.w > 0.0 {
        acceleration += curl_noise(relative) * p.aerodynamics.z;
    }
    let flow = (*particle).velocity_life.xyz - wind;
    var drag = 0.0;
    if (p.aerodynamics.x > 0.0 || p.aerodynamics.y > 0.0) && dot(flow, flow) > 1.0e-10 {
        let direction = normalize(flow);
        let normal = rotate((*particle).orientation, vec3f(0.0, 1.0, 0.0));
        let facing = dot(normal, direction);
        drag = p.aerodynamics.x * mix(0.15, 1.0, abs(facing));
        let lift = (normal - direction * facing) * (-facing * min(length(flow), 100.0));
        acceleration += lift * p.aerodynamics.y;
    }
    let velocity = (*particle).velocity_life.xyz + acceleration * dt;
    return (wind + (velocity - wind) * exp(-drag * dt)) * exp(-p.gravity_drag.w * dt);
}

fn advance_particle(particle: ptr<function, Particle>, dt: f32) {
    let world_fields = p.terrain_uv.z > 0.0 || p.hydrology_uv.z > 0.0;
    var old = vec3f(0.0);
    if world_fields || p.time_wind.z > 0.0 || p.aerodynamics.z > 0.0 {
        old = relative_center(*particle);
    }
    let previous = (*particle).state_flags;
    var velocity = vec3f(0.0);
    if previous == AIRBORNE {
        velocity = advance_air(particle, old, dt);
    } else if previous == FLOATING_WATER {
        let surface = sample_surface(old);
        let drift = mix((*particle).velocity_life.xz, surface.flow, 1.0 - exp(-p.rest.z * dt));
        velocity = vec3f(drift.x, 0.0, drift.y);
    }

    var step = velocity * dt;
    var age_rate = 1.0;
    var state = AIRBORNE;
    var use_depth = true;
    if world_fields {
        let next = old + step;
        let surface = sample_surface(next);
        use_depth = surface.state == AIRBORNE;
        // Existing contacts follow changes in the same surface's elevation.
        if surface.state != AIRBORNE && (next.y <= surface.height + 0.002 ||
            previous == surface.state) {
            state = surface.state;
            step.y = surface.height + 0.002 - old.y;
            age_rate = surface_age_rate(next);
            if state != previous {
                let alignment = select(p.rest.y, 1.0, state == FLOATING_WATER);
                (*particle).orientation = align_up((*particle).orientation, surface.normal, alignment);
            }
            if is_settled(state) {
                if state != previous { (*particle).rest_timer = 0.0; }
                (*particle).rest_timer += dt * age_rate;
                velocity = vec3f(0.0);
            } else {
                velocity.y = 0.0;
            }
        }
    }
    if use_depth && p.collision.x > 0.0 && previous == AIRBORNE {
        step = collide(*particle, step, &velocity);
    }
    translate_particle(particle, step);
    (*particle).velocity_life = vec4f(velocity, (*particle).velocity_life.w);
    (*particle).state_flags = state;
    if !is_settled(state) { (*particle).offset_age.w += dt * age_rate; }
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_simulate(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if id.x >= p.counts.x || args.run == 0u { return; }
    var particle = particles[id.x];
    let total_dt = args.sim_dt;
    if expired(particle, total_dt) {
        if args.spawn_count == 0u || ranks[id.x] + ranks[p.counts.x + group.x] >= args.spawn_count {
            particles[id.x].velocity_life.w = 0.0;
            return;
        }
        particle = spawn(id.x);
    } else {
        let steps = clamp(u32(ceil(total_dt / 0.0333333)), 1u, 16u);
        let dt = total_dt / f32(steps);
        for (var s = 0u; s < steps; s += 1u) {
            advance_particle(&particle, dt);
            if expired(particle, 0.0) {
                particle.velocity_life.w = 0.0;
                break;
            }
        }
    }
    particles[id.x] = particle;
}

fn is_alive(slot: u32) -> bool {
    return particles[slot].velocity_life.w > 0.0;
}

// Compact in slot order so overlapping transparent particles blend consistently.
@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_rank_alive(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32,
                 @builtin(workgroup_id) group: vec3u) {
    var live = 0u;
    if id.x < p.counts.x && is_alive(id.x) {
        live = 1u;
    }
    rank_slot(id.x, lane, group.x, live);
}

@compute @workgroup_size(1)
fn cs_prefix_alive() {
    if args.run == 0u { return; }
    args.instance_count = prefix_groups();
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_scatter_alive(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if args.run == 0u || id.x >= p.counts.x || !is_alive(id.x) { return; }
    alive[ranks[id.x] + ranks[p.counts.x + group.x]] = id.x;
}

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
    @location(2) relative: vec3f,
    @location(3) normal: vec3f,
    @location(4) @interpolate(flat) frame: u32,
}

fn life_fraction(particle: Particle) -> f32 {
    return clamp(particle.offset_age.w / particle.velocity_life.w, 0.0, 1.0);
}

fn particle_tint(particle: Particle, life: f32) -> vec4f {
    var color = mix(p.start_color, p.end_color, life);
    if is_settled(particle.state_flags) {
        color.a *= 1.0 - smoothstep(0.75, 1.0, particle.rest_timer / max(p.rest.x, 1.0e-6));
    }
    return color;
}

fn quad_vertex(index: u32, particle: Particle) -> Vertex {
    let corners = array(vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
        vec2f(-1.0, -1.0), vec2f(1.0, 1.0), vec2f(-1.0, 1.0));
    let life = life_fraction(particle);
    let uv = corners[index];
    let size = 0.5 * mix(p.life_size.z, p.life_size.w, life);
    let center = relative_center(particle);
    let offset = (p.right.xyz * uv.x + p.up.xyz * uv.y) * size;
    let clip = project(center) + p.view_proj * vec4f(offset, 0.0);
    return Vertex(clip, uv, particle_tint(particle, life), center + offset, vec3f(0.0), u32(is_settled(particle.state_flags)) << 31u);
}

@vertex fn vs_quad(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    return quad_vertex(index, draw_particles[draw_alive[instance]]);
}

@vertex fn vs_atlas(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    let particle = draw_particles[draw_alive[instance]];
    var quad = quad_vertex(index, particle);
    let grid = p.atlas.xy;
    let frames = grid.x * grid.y;
    let start = select(0u, particle.frame_seed % frames, p.atlas.z != 0u);
    let advance = u32(floor(particle.offset_age.w * bitcast<f32>(p.atlas.w)) % f32(frames));
    quad.frame = ((start + advance) % frames) | (u32(is_settled(particle.state_flags)) << 31u);
    return quad;
}

@vertex fn vs_mesh(@location(0) position: vec3f, @location(1) normal: vec3f,
                   @location(5) tint: vec4f, @builtin(instance_index) instance: u32) -> Vertex {
    let particle = draw_particles[draw_alive[instance]];
    let life = life_fraction(particle);
    let size = mix(p.life_size.z, p.life_size.w, life);
    let scale = p.mesh_scale.xyz;
    let offset = rotate(particle.orientation, position * scale * size);
    let center = relative_center(particle);
    let clip = project(center) + p.view_proj * vec4f(offset, 0.0);
    let surface_normal = rotate(particle.orientation, normal / scale);
    return Vertex(clip, vec2f(0.0), tint * particle_tint(particle, life), center + offset, surface_normal, u32(is_settled(particle.state_flags)) << 31u);
}

fn soft_fade(input: Vertex, opaque: f32) -> f32 {
    if (input.frame & 0x80000000u) != 0u {
        return 1.0;
    }
    if opaque > 0.0 && p.collision.w > 0.0 {
        let surface = unproject(input.position.xy, opaque);
        return clamp(distance(surface, input.relative) / p.collision.w, 0.0, 1.0);
    }
    return 1.0;
}

fn shade_particle(input: Vertex, rgb: vec3f, alpha: f32) -> vec4f {
    let uv = (input.position.xy - p.viewport.xy) / p.viewport.zw;
    let distance = dot(input.relative, p.depth_axis.xyz);
    let fog = nara_surface_sample_fog(froxel_lut, uv, distance, p.froxel_range);
    // Additive particles contribute only light attenuated along their own path.
    let scatter = select(fog.rgb, vec3f(0.0), p.control.w != 0u);
    return vec4f((rgb * fog.a + scatter) * (alpha * p.time_wind.w), alpha);
}

@fragment fn fs_billboard(input: Vertex) -> @location(0) vec4f {
    let opaque = textureLoad(opaque_depth, vec2i(input.position.xy), 0);
    if input.position.z < opaque { discard; }
    let coverage = 1.0 - smoothstep(0.6, 1.0, length(input.uv));
    return shade_particle(input, input.color.rgb, input.color.a * coverage * soft_fade(input, opaque));
}

@fragment fn fs_atlas(input: Vertex) -> @location(0) vec4f {
    let grid = p.atlas.xy;
    let frame = input.frame & 0x7fffffffu;
    let cell = vec2u(frame % grid.x, frame / grid.x);
    let size = textureDimensions(atlas_image);
    let first = vec2f(cell * size / grid) + 0.5;
    let last = vec2f((cell + 1u) * size / grid) - 0.5;
    let uv = mix(first, last, input.uv * vec2f(0.5, -0.5) + 0.5) / vec2f(size);
    let color = input.color * textureSampleLevel(atlas_image, atlas_sampler, uv, 0.0);
    let opaque = textureLoad(opaque_depth, vec2i(input.position.xy), 0);
    if input.position.z < opaque || color.a <= 0.0 { discard; }
    return shade_particle(input, color.rgb, color.a * soft_fade(input, opaque));
}

@fragment fn fs_mesh(input: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let geometric = cross(dpdy(input.relative), dpdx(input.relative));
    var normal = geometric * inverseSqrt(max(dot(geometric, geometric), 1.0e-20));
    if dot(input.normal, input.normal) > 1.0e-20 {
        normal = normalize(input.normal) * select(-1.0, 1.0, front);
    }
    let toward_sun = dot(normal, -p.sun_direction.xyz);
    let diffuse = max(toward_sun, 0.0);
    let transmitted = 0.45 * max(-toward_sun, 0.0);
    let light = p.ambient.rgb + p.sun_radiance.rgb * (diffuse + transmitted);
    var fade = 1.0;
    if p.collision.w > 0.0 {
        fade = soft_fade(input, textureLoad(opaque_depth, vec2i(input.position.xy), 0));
    }
    return shade_particle(input, input.color.rgb * light, input.color.a * fade);
}
