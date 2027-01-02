import package::core::region::ImageRegionUniform;
import package::vfx3d::lighting::lit_vfx;
import package::pbr::relative_space::relative_translation;
import package::core::particle_math::{PARTICLE_GROUP_SIZE, particle_prefix_sum, particle_random};
import package::core::global_shader_params::GlobalShaderParams;
import package::pbr::froxel_lut::{
    nara_surface_Atmosphere, nara_surface_Medium, nara_surface_vacuum,
    nara_surface_column_medium,
    nara_surface_grid, nara_surface_aerial_extend,
    nara_surface_froxel_coords,
    nara_surface_skip_froxel,
};

struct Params {
    view_proj: mat4x4f,
    inv_view_proj: mat4x4f,
    emitter: mat4x4f,
    rotation: vec4f,
    right: vec4f,
    up: vec4f,
    region: ImageRegionUniform,
    shape: vec4f,
    initial_velocity: vec4f,
    spread: vec4f,
    gravity_drag: vec4f,
    life_size: vec4f,
    start_color: vec4f,
    end_color: vec4f,
    collision: vec4f, // Enabled, restitution, friction, soft fade distance.
    time_wind: vec4f, // Simulation step, wrapped wind phase, wind influence, camera exposure.
    counts: vec4u, // Capacity, total emissions, committed baseline, virtual frame.
    control: vec4u, // Shape, seed, group count, additive blend.
    atmosphere: nara_surface_Atmosphere,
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
    stream: vec4u, // stream generation, step, emitter index, capacity
    interaction: vec4u, // count, rule count, max depth, SDF enabled
    rules: array<vec4u, 16>,
    sdf_from_relative: mat4x4f,
    trail: vec4f,
    trail_counts: vec4u, // Slot count, samples per slot, workgroup count, unused.
    emitter_minus_anchor: vec4f, // Simulation offset in xyz, contact radius in w.
    atlas: vec4u, // Columns, rows, random start, frame rate (f32 bits).
}

struct Particle {
    offset_age: vec4f,
    velocity_life: vec4f,
    birth_high: vec4f, // xyz birth position, w elapsed simulation seconds
    birth_low: vec4f, // xyz birth position, w collision cooldown deadline
    orientation: vec4f,
    angular_velocity: vec3f,
    state_flags: u32,
    rest_timer: f32,
    frame_seed: u32,
    generation: u32,
    lineage_flags: u32,
}

struct Indirect {
    primitive_count: u32,
    instance_count: u32,
    first_index_or_vertex: u32,
    base_vertex: i32,
    first_instance: u32,
    frame: u32,
    emitted: u32,
    ordinary_births: u32,
    total_spawn_request: u32,
    run: u32,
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
@group(1) @binding(6) var<storage, read> draw_particles: array<Particle>;
@group(1) @binding(7) var<storage, read> draw_alive: array<u32>;
@group(0) @binding(8) var froxel_lut: texture_storage_3d<rgba16float, read>;
@group(0) @binding(9) var terrain_field: texture_2d<f32>;
@group(0) @binding(10) var hydrology_field: texture_2d<f32>;
@group(0) @binding(11) var accumulation_field: texture_2d_array<f32>;
@group(0) @binding(12) var wind_field: texture_2d<f32>;
@group(0) @binding(13) var wind_sampler: sampler;
@group(1) @binding(14) var atlas_image: texture_2d<f32>;
@group(1) @binding(15) var atlas_sampler: sampler;

@compute @workgroup_size(1)
fn cs_begin() {
    let initialized = args.initialized != 0u;
    args.run = u32(!initialized || args.frame != p.counts.w);
    if args.run == 0u { return; }
    // Fresh storage inherits committed consumption. Resizes copy the exact GPU cursor
    // before this pass and supply a zero CPU baseline.
    if !initialized && args.emitted == 0u { args.emitted = p.counts.z; }
    let delta = p.counts.y - args.emitted;
    let births = select(0u, delta, delta <= 0x7fffffffu);
    args.ordinary_births = min(births, p.counts.x);
    args.total_spawn_request = args.ordinary_births;
    outgoing.capacity = p.stream.w;
    outgoing.stream_generation = p.stream.x;
    args.frame = p.counts.w;
    args.emitted = p.counts.y;
    args.initialized = 1u;
}

struct Interactor { a: vec4f, b: vec4f, c: vec4f, kind: vec4u }
struct Contact { hit: u32, kind: u32, normal: vec3f, position: vec3f, impact_speed: f32 }
struct Event { high: vec4f, low: vec4f, normal_speed: vec4f, info: vec4u }
struct EventQueue { count: atomic<u32>, dropped: atomic<u32>, capacity: u32, stream_generation: u32, events: array<Event> }
struct EventInput { count: u32, dropped: u32, capacity: u32, stream_generation: u32, events: array<Event> }
@group(0) @binding(16) var<storage, read> interactors: array<Interactor>;
@group(0) @binding(17) var<storage, read> incoming: EventInput;
@group(0) @binding(18) var<storage, read_write> outgoing: EventQueue;
@group(0) @binding(19) var sdf_volume: texture_3d<f32>;
@group(0) @binding(20) var sdf_sampler: sampler;

fn send_event(particle: Particle, trigger: u32, contact: Contact) -> f32 {
    let depth = particle.lineage_flags & 15u;
    if depth >= p.interaction.z { return 0.0; }
    var cooldown = 0.0;
    for (var i = 0u; i < p.interaction.y; i++) {
        let rule = p.rules[i];
        if rule.x != trigger || rule.z == 0u { continue; }
        let index = atomicAdd(&outgoing.count, 1u);
        if index >= outgoing.capacity { atomicAdd(&outgoing.dropped, 1u); continue; }
        let lineage = (depth + 1u) | (i << 4u);
        // Error-free two-sum keeps the residual small across successive generations.
        let a = particle.birth_high.xyz;
        let b = particle.birth_low.xyz + particle.offset_age.xyz;
        let high = a + b;
        let rounded = high - a;
        let low = (a - (high - rounded)) + (b - rounded);
        outgoing.events[index] = Event(vec4f(high, 0.0), vec4f(low, 0.0),
            vec4f(contact.normal, contact.impact_speed), vec4u(rule.y, rule.z, lineage, particle.generation));
        cooldown = max(cooldown, bitcast<f32>(rule.w));
    }
    return cooldown;
}

const PREFIX_GROUP_SIZE: u32 = 256u;
var<workgroup> prefix_scan: array<u32, PREFIX_GROUP_SIZE>;
var<workgroup> prefix_carry: u32;
var<workgroup> event_base: u32;

// Exclusive per-emitter expansion uses the tail of the rank allocation. Binary
// search at birth keeps the work bounded even for very large spawn counts.
fn event_count() -> u32 {
    return select(0u, min(incoming.count, incoming.capacity), incoming.stream_generation == p.stream.x);
}
@compute @workgroup_size(PREFIX_GROUP_SIZE)
fn cs_expand_events(@builtin(local_invocation_index) lane: u32) {
    if lane == 0u {
        prefix_carry = select(0u, event_count(), args.run != 0u);
        event_base = args.ordinary_births;
    }
    let count = workgroupUniformLoad(&prefix_carry);
    if count == 0u { return; }
    var total = min(event_base, p.counts.x);
    for (var base = 0u; base < count; base += PREFIX_GROUP_SIZE) {
        let i = base + lane;
        let rem = p.counts.x - total;
        var spawn = 0u;
        if i < count {
            let e = incoming.events[i];
            if e.info.x == p.stream.z {
                spawn = min(e.info.y, rem);
            }
        }
        prefix_scan[lane] = spawn;
        for (var stride = 1u; stride < PREFIX_GROUP_SIZE; stride <<= 1u) {
            workgroupBarrier();
            var add = 0u;
            if lane >= stride { add = prefix_scan[lane - stride]; }
            workgroupBarrier();
            let current = prefix_scan[lane];
            prefix_scan[lane] = current + min(add, rem - current);
        }
        workgroupBarrier();
        let inclusive = prefix_scan[lane];
        let tile_total = prefix_scan[PREFIX_GROUP_SIZE - 1u];
        if i < count {
            ranks[p.counts.x + p.control.z + i] = total + inclusive;
        }
        total += tile_total;
        workgroupBarrier();
    }
    if lane == 0u {
        args.total_spawn_request = total;
    }
}
fn event_for(rank: u32) -> Event {
    var lo = 0u;
    var hi = event_count();
    while lo < hi {
        let mid = (lo + hi) / 2u;
        if ranks[p.counts.x + p.control.z + mid] <= rank { lo = mid + 1u; } else { hi = mid; }
    }
    return incoming.events[lo];
}

var<workgroup> spawning: u32;

// Rank expired slots in index order. A fixed ordering keeps birth positions and random seeds
// independent of workgroup execution order, even when the pool is almost full.
@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_rank_dead(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32,
                @builtin(workgroup_id) group: vec3u) {
    if lane == 0u { spawning = args.total_spawn_request * args.run; }
    if workgroupUniformLoad(&spawning) == 0u { return; }
    var dead = 0u;
    if id.x < p.counts.x {
        let particle = particles[id.x];
        dead = u32(expired(particle, p.time_wind.x));
    }
    rank_slot(id.x, lane, group.x, dead);
}

fn rank_slot(slot: u32, lane: u32, group: u32, counted: u32) {
    let inclusive = particle_prefix_sum(lane, counted);
    if slot < p.counts.x { ranks[slot] = inclusive - counted; }
    if lane == PARTICLE_GROUP_SIZE - 1u { ranks[p.counts.x + group] = inclusive; }
}

@compute @workgroup_size(PREFIX_GROUP_SIZE)
fn cs_prefix_dead(@builtin(local_invocation_index) lane: u32) {
    if lane == 0u { prefix_carry = u32(args.run != 0u && args.total_spawn_request != 0u); }
    if workgroupUniformLoad(&prefix_carry) == 0u { return; }
    _ = prefix_groups(p.control.z, lane);
}

fn prefix_groups(groups: u32, lane: u32) -> u32 {
    var offset = 0u;
    for (var base = 0u; base < groups; base += PREFIX_GROUP_SIZE) {
        let group = base + lane;
        let index = p.counts.x + group;
        var count = 0u;
        if group < groups {
            count = ranks[index];
        }
        prefix_scan[lane] = count;
        for (var stride = 1u; stride < PREFIX_GROUP_SIZE; stride <<= 1u) {
            workgroupBarrier();
            var add = 0u;
            if lane >= stride { add = prefix_scan[lane - stride]; }
            workgroupBarrier();
            prefix_scan[lane] += add;
        }
        workgroupBarrier();
        let inclusive = prefix_scan[lane];
        let tile_total = prefix_scan[PREFIX_GROUP_SIZE - 1u];
        if group < groups {
            ranks[index] = offset + inclusive - count;
        }
        offset += tile_total;
        workgroupBarrier();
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
        case 4u: { offset = ring * p.shape.x * sqrt(b); }
        case 3u: { offset = ring * sqrt(mix(p.shape.x * p.shape.x, p.shape.y * p.shape.y, b)); }
        default: {}
    }
    var local_velocity = p.initial_velocity.xyz + p.spread.xyz *
        (vec3f(particle_random(&seed), particle_random(&seed), particle_random(&seed)) * 2.0 - 1.0);
    if p.control.x == 4u {
        let tilt = p.shape.y * sqrt(b);
        local_velocity = (ring * sin(tilt) + vec3f(0., cos(tilt), 0.)) * local_velocity.y;
    }
    let velocity = rotate(p.rotation, local_velocity);
    let lifetime = mix(p.life_size.x, p.life_size.y, particle_random(&seed));
    let angular = mix(p.angular_min.xyz, p.angular_max.xyz,
        vec3f(particle_random(&seed), particle_random(&seed), particle_random(&seed)));
    var particle = Particle(vec4f(0.0), vec4f(velocity, lifetime), p.emitter[3], p.emitter_low,
        p.rotation, angular, AIRBORNE, 0.0, seed, 1u, 0u);
    particle.birth_high.w = 0.0;
    particle.birth_low.w = 0.0;
    translate_particle(&particle, (p.emitter * vec4f(offset, 0.0)).xyz);
    return particle;
}

fn birth_relative_to(particle: Particle, high: vec3f, low: vec3f) -> vec3f {
    return relative_translation(particle.birth_high.xyz, high, particle.birth_low.xyz - low);
}

fn center_relative_to(particle: Particle, high: vec3f, low: vec3f) -> vec3f {
    return birth_relative_to(particle, high, low) + particle.offset_age.xyz;
}

fn relative_center(particle: Particle) -> vec3f {
    return center_relative_to(particle, p.camera_high.xyz, p.camera_low.xyz);
}

fn project(relative: vec3f) -> vec4f { return p.view_proj * vec4f(relative, 1.0); }

fn unproject(pixel: vec2f, depth: f32) -> vec3f {
    let uv = (pixel - vec4f(p.region.active_rect).xy) / vec4f(p.region.active_rect).zw;
    let relative = p.inv_view_proj * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), depth, 1.0);
    return relative.xyz / relative.w;
}

fn sample_pixel(clip: vec4f) -> vec2f {
    return vec4f(p.region.active_rect).xy + (clip.xy / clip.w * vec2f(0.5, -0.5) + 0.5) * vec4f(p.region.active_rect).zw;
}

fn depth_normal(pixel: vec2i, depth: f32, point: vec3f, fallback: vec3f) -> vec3f {
    let lo = vec2i(vec4f(p.region.active_rect).xy);
    let hi = lo + vec2i(vec4f(p.region.active_rect).zw) - 1;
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

fn collide_point(old: vec3f, step: vec3f, velocity: ptr<function, vec3f>, contact: ptr<function, Contact>) -> vec3f {
    let probe_pos = old + step;
    let clip = project(probe_pos);
    if clip.w <= 0.0 { return step; }
    let uv = clip.xy / clip.w;
    if any(abs(uv) >= vec2f(1.0)) { return step; }
    let lo = vec2i(vec4f(p.region.active_rect).xy);
    let hi = max(lo + vec2i(vec4f(p.region.active_rect).zw) - 1, lo);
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
    *contact = Contact(1u, 1u, normal, probe_pos, -impact);
    return step + normal * (0.002 - next_distance);
}

fn collide(particle: Particle, step: vec3f, velocity: ptr<function, vec3f>, contact: ptr<function, Contact>) -> vec3f {
    let old = relative_center(particle);

    let mid_result = collide_point(old, step * 0.5, velocity, contact);
    if (*contact).hit != 0u { return mid_result; }
    return collide_point(old, step, velocity, contact);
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

fn safe_direction(v: vec3f) -> vec3f {
    return select(vec3f(0.0, 1.0, 0.0), v * inverseSqrt(max(dot(v,v), 1e-16)), dot(v,v) > 1e-16);
}
fn attraction(relative: vec3f) -> vec3f {
    var force = vec3f(0.0);
    for (var i = 0u; i < p.interaction.x; i++) {
        let item = interactors[i];
        if item.kind.x < 4u { continue; }
        if item.kind.x == 5u { force += item.a.xyz * item.b.w; continue; }
        let delta = relative_translation(item.a.xyz, p.emitter_minus_anchor.xyz, -relative);
        let weight = max(0.0, 1.0 - length(delta) / max(item.a.w, 1e-6));
        let axis = select(delta, cross(item.b.xyz, -delta), item.kind.x == 6u);
        force += axis * inverseSqrt(max(dot(axis,axis), 1e-12)) * (weight * item.b.w);
    }
    return force;
}
fn sdf(uv: vec3f) -> f32 { return textureSampleLevel(sdf_volume, sdf_sampler, uv, 0.0).x; }
fn analytic_contact(relative: vec3f, velocity: vec3f) -> Contact {
    var result = Contact();
    var best = p.emitter_minus_anchor.w;
    if (p.interaction.w & 2u) != 0u { return result; }
    for (var i = 0u; i < p.interaction.x; i++) {
        let item = interactors[i];
        if item.kind.x >= 4u { continue; }
        var delta = relative_translation(p.emitter_minus_anchor.xyz, item.a.xyz, relative);
        if item.kind.x == 3u {
            let line = item.b.xyz - item.a.xyz;
            delta -= line * clamp(dot(delta,line) / max(dot(line,line), 1e-12), 0.0, 1.0);
        }
        var d = length(delta) - item.a.w;
        var n = safe_direction(delta);
        if item.kind.x == 1u {
            n = item.a.xyz;
            let e = p.emitter_minus_anchor.xyz;
            if all(abs(e) < vec3f(4194304.0)) && abs(item.a.w) < 4194304.0 {
                let e_mod = modf(e);
                let e_whole = vec3i(e_mod.whole);
                let e_hi_k = e_whole / vec3i(1024);
                let e_mid_i = e_whole - e_hi_k * vec3i(1024);
                let n_hi_q = vec3i(round(item.b.xyz * 4096.0));
                let s_hi_q = i32(round(item.a.w * 4.0));
                let q_diff = n_hi_q.x * e_hi_k.x + n_hi_q.y * e_hi_k.y + n_hi_q.z * e_hi_k.z - s_hi_q;
                let e_hi = vec3f(e_hi_k) * 1024.0;
                let e_mid = vec3f(e_mid_i);
                d = f32(q_diff) * 0.25
                    + (dot(item.b.xyz, e_mid) + dot(item.c.xyz, e_hi) + dot(item.c.xyz, e_mid) + dot(n, e_mod.fract) - item.b.w)
                    + dot(n, relative);
            } else {
                d = dot(n, relative) - (item.a.w + item.b.w - dot(n, e));
            }
        }
        if item.kind.x == 2u {
            let q = abs(delta) - item.b.xyz;
            let outside = max(q, vec3f(0.0));
            let inside = max(q.x, max(q.y,q.z));
            d = length(outside) + min(inside, 0.0);
            var axis = vec3f(0.,0.,1.);
            if q.x == inside { axis = vec3f(1.,0.,0.); } else if q.y == inside { axis = vec3f(0.,1.,0.); }
            n = select(axis, safe_direction(outside), inside > 0.0) * select(vec3f(1.),vec3f(-1.),delta < vec3f(0.));
        }
        if d < best {
            best = d;
            result = Contact(1u, 2u, n, relative + n * (p.emitter_minus_anchor.w - d), max(0.0,-dot(velocity,n)));
        }
    }
    if (p.interaction.w & 1u) != 0u {
        let m = p.sdf_from_relative;
        let uv = (m * vec4f(relative,1.)).xyz;
        if all(uv >= vec3f(0.)) && all(uv <= vec3f(1.)) {
            let h = 1.0 / vec3f(textureDimensions(sdf_volume));
            let x = vec3f(h.x,0.,0.); let y = vec3f(0.,h.y,0.); let z = vec3f(0.,0.,h.z);
            let gradient = vec3f(sdf(uv+x)-sdf(uv-x),sdf(uv+y)-sdf(uv-y),sdf(uv+z)-sdf(uv-z)) / (2.0*h);
            let world_gradient = transpose(mat3x3f(m[0].xyz,m[1].xyz,m[2].xyz)) * gradient;
            let d = sdf(uv) / max(length(world_gradient),1e-6);
            if d < best && length(world_gradient)>1e-6 {
                let n = normalize(world_gradient);
                result = Contact(1u,3u,n,relative+n*(p.emitter_minus_anchor.w-d),max(0.0,-dot(velocity,n)));
            }
        }
    }
    return result;
}
fn advance_air(particle: ptr<function, Particle>, relative: vec3f, dt: f32) -> vec3f {
    let spin = (*particle).angular_velocity;
    let q = (*particle).orientation;
    if any(spin != vec3f(0.0)) {
        (*particle).orientation = normalize(q + 0.5 * dt * quaternion_product(vec4f(spin, 0.0), q));
    }
    let wind = wind_at(relative);
    var acceleration = p.gravity_drag.xyz + wind + attraction(relative);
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

fn collision_ready(flags: u32, now: f32, deadline: f32) -> bool {
    return (flags & 256u) == 0u && now >= deadline;
}

fn advance_particle(particle: ptr<function, Particle>, dt: f32) {
    let world_fields = p.terrain_uv.z > 0.0 || p.hydrology_uv.z > 0.0;
    let old = center_relative_to(*particle, p.emitter[3].xyz, p.emitter_low.xyz);
    var contact = Contact();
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

    if world_fields {
        let next = old + step;
        let surface = sample_surface(next);

        // Existing contacts follow changes in the same surface's elevation.
        if surface.state != AIRBORNE && (next.y <= surface.height + 0.002 ||
            previous == surface.state) {
            contact = Contact(1u,4u,surface.normal,next,max(0.0,-dot(velocity,surface.normal)));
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
    if contact.hit == 0u {
        contact = analytic_contact(old + step, velocity);
        if contact.hit != 0u {
            step = contact.position - old;
            let n = contact.normal;
            let normal_speed = dot(velocity,n);
            if normal_speed < 0.0 {
                velocity = (velocity - n*normal_speed)*(1.0-p.collision.z) - n*normal_speed*p.collision.y;
            }
        } else if p.collision.x > 0.0 && previous == AIRBORNE {
            step = collide(*particle, step, &velocity, &contact);
        }
    }
    translate_particle(particle, step);
    let flags = (*particle).lineage_flags;
    (*particle).birth_high.w += dt;
    let now = (*particle).birth_high.w;
    if contact.hit != 0u && collision_ready(flags, now, (*particle).birth_low.w) {
        (*particle).birth_low.w = now + send_event(*particle, 0u, contact);
    }
    (*particle).lineage_flags = (flags & 255u) | (contact.hit << 8u);
    (*particle).velocity_life = vec4f(velocity, (*particle).velocity_life.w);
    (*particle).state_flags = state;
    if !is_settled(state) { (*particle).offset_age.w += dt * age_rate; }
}

fn integrate(particle: ptr<function, Particle>, duration: f32) {
    if duration <= 0.0 { return; }
    let steps = clamp(u32(ceil(duration / 0.0333333)), 1u, 16u);
    let dt = duration / f32(steps);
    for (var s = 0u; s < steps; s += 1u) {
        advance_particle(particle, dt);
        if expired(*particle, 0.0) { break; }
    }
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_simulate(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if id.x >= p.counts.x || args.run == 0u { return; }
    var particle = particles[id.x];
    let total_dt = p.time_wind.x;
    if expired(particle, total_dt) {
        let was_alive = particle.generation != 0u && particle.velocity_life.w > 0.0;
        if was_alive {
            let remaining = select(particle.velocity_life.w - particle.offset_age.w,
                p.rest.x - particle.rest_timer, is_settled(particle.state_flags));
            integrate(&particle, clamp(remaining, 0.0, total_dt));
            _ = send_event(particle, 1u, Contact());
        }
        let rank = ranks[id.x] + ranks[p.counts.x + group.x];
        if args.total_spawn_request == 0u || rank >= args.total_spawn_request {
            particles[id.x].velocity_life.w = 0.0;
            return;
        }
        let generation = max(1u, particle.generation + 1u);
        particle = spawn(id.x);
        particle.generation = generation;
        if rank >= args.ordinary_births {
            let e = event_for(rank);
            particle.birth_high = vec4f(e.high.xyz, 0.0);
            particle.birth_low = e.low;
            particle.lineage_flags = e.info.z;
        }
    } else {
        integrate(&particle, total_dt);
        if expired(particle, 0.0) {
            _ = send_event(particle, 1u, Contact());
            particle.velocity_life.w = 0.0;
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

@compute @workgroup_size(PREFIX_GROUP_SIZE)
fn cs_prefix_alive(@builtin(local_invocation_index) lane: u32) {
    if lane == 0u { prefix_carry = args.run; }
    if workgroupUniformLoad(&prefix_carry) == 0u { return; }
    let total = prefix_groups(p.control.z, lane);
    if lane == 0u { args.instance_count = total; }
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_scatter_alive(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if args.run == 0u || id.x >= p.counts.x || !is_alive(id.x) { return; }
    alive[ranks[id.x] + ranks[p.counts.x + group.x]] = id.x;
}

@group(1) @binding(0) var<uniform> raster: Params;
@group(1) @binding(5) var draw_depth: texture_depth_2d;
// Trail points store offsets from the immutable particle birth basis, never
// camera-relative positions. A recycled slot invalidates its entire ring.
struct TrailHeader { identity: vec3u, head: u32, count: u32, segment_count: u32, reserved: vec2u }
struct Segment { identity: vec3u, first: u32 }
struct TrailIndirect { vertices: u32, instances: atomic<u32>, first: u32, base: u32 }
@group(0) @binding(6) var<storage, read> trail_particles: array<Particle>;
@group(0) @binding(23) var<storage, read_write> headers: array<TrailHeader>;
@group(0) @binding(24) var<storage, read_write> points: array<vec4f>;
@group(0) @binding(25) var<storage, read_write> segments: array<Segment>;
@group(0) @binding(26) var<storage, read_write> trail_args: TrailIndirect;
@group(1) @binding(27) var<storage, read> draw_points: array<vec4f>;
@group(1) @binding(28) var<storage, read> draw_segments: array<Segment>;

fn trail_age(particle: Particle) -> f32 {
    return particle.offset_age.w + particle.rest_timer;
}

fn valid_trail(stream: u32, identity: vec3u, slot: u32, particle: Particle) -> bool {
    return particle.velocity_life.w > 0.0 && particle.generation != 0u &&
        all(identity == vec3u(stream, slot, particle.generation));
}

fn update_trail(slot: u32) {
    // The bounded pool covers the first max_trails slots. Alive ranks move on every death.
    let particle = trail_particles[slot];
    if particle.velocity_life.w <= 0.0 { headers[slot].count = 0u; return; }
    let n = p.trail_counts.y;
    let base = slot * n;
    var header = headers[slot];
    if !valid_trail(p.stream.x,header.identity, slot, particle) {
        header.identity = vec3u(p.stream.x, slot, particle.generation);
        header.head = 0u;
        header.count = 0u;
    }
    let latest = points[base + header.head];
    let sample = vec4f(particle.offset_age.xyz, trail_age(particle));
    let moved = distance(latest.xyz, sample.xyz);
    if header.count == 0u || (moved > 0.0 && moved >= p.trail.z) || sample.w - latest.w >= p.trail.x {
        header.head = (header.head + 1u) % n;
        header.count = min(n, header.count + 1u);
        points[base + header.head] = sample;
    }
    headers[slot] = header;
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_trail_update(@builtin(global_invocation_id) id: vec3u) {
    if id.x == 0u {
        trail_args.vertices = 6u;
        atomicStore(&trail_args.instances, 0u);
    }
    if id.x < p.trail_counts.x { update_trail(id.x); }
}

fn trail_first(slot: u32, head: u32, j: u32) -> u32 {
    let n = p.trail_counts.y;
    return slot * n + (head + n - j) % n;
}

fn append_segment(segment: Segment) -> bool {
    let max_segments = arrayLength(&segments);
    // A full pool has room for every ring. Only a shortened binding needs a bounded reservation.
    if max_segments >= p.trail_counts.x * (p.trail_counts.y - 1u) {
        let index = atomicAdd(&trail_args.instances, 1u);
        segments[index] = segment;
        return true;
    }
    var index = atomicLoad(&trail_args.instances);
    while index < max_segments {
        let result = atomicCompareExchangeWeak(&trail_args.instances, index, index + 1u);
        if result.exchanged {
            segments[index] = segment;
            return true;
        }
        index = result.old_value;
    }
    return false;
}

// Ring samples are newest first. Only additive blending can append in execution order.
fn trail_segments(slot: u32, append: bool) -> u32 {
    let header = headers[slot];
    let particle = trail_particles[slot];
    if !valid_trail(p.stream.x, header.identity, slot, particle) { return 0u; }
    var count = 0u;
    for (var j = 1u; j < header.count; j++) {
        let first = trail_first(slot, header.head, j);
        if trail_age(particle) - points[first].w >= p.trail.x { break; }
        if append {
            if !append_segment(Segment(header.identity, first)) { break; }
        }
        count++;
    }
    return count;
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_trail_compact(@builtin(global_invocation_id) id: vec3u) {
    if id.x < p.trail_counts.x { _ = trail_segments(id.x, true); }
}

// Alive scatter has finished, so the emitter's rank allocation is free for the trail scan.
// All lanes participate, including the zero-count tail of the last workgroup.
@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_trail_rank(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32,
                 @builtin(workgroup_id) group: vec3u) {
    var count = 0u;
    if id.x < p.trail_counts.x {
        update_trail(id.x);
        count = trail_segments(id.x, false);
        headers[id.x].segment_count = count;
    }
    rank_slot(id.x, lane, group.x, count);
}

@compute @workgroup_size(PREFIX_GROUP_SIZE)
fn cs_trail_prefix(@builtin(local_invocation_index) lane: u32) {
    let total = prefix_groups(p.trail_counts.z, lane);
    if lane == 0u {
        trail_args.vertices = 6u;
        atomicStore(&trail_args.instances, min(total, arrayLength(&segments)));
    }
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_trail_scatter(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    let slot = id.x;
    if slot >= p.trail_counts.x { return; }
    let offset = ranks[slot] + ranks[p.counts.x + group.x];
    let max_segments = arrayLength(&segments);
    if offset >= max_segments { return; }
    let header = headers[slot];
    let count = min(header.segment_count, max_segments - offset);
    for (var j = 0u; j < count; j++) {
        segments[offset + j] = Segment(header.identity, trail_first(slot, header.head, j + 1u));
    }
}

fn raster_unproject(pixel: vec2f, depth: f32) -> vec3f {
    let uv = (pixel - vec4f(raster.region.active_rect).xy) / vec4f(raster.region.active_rect).zw;
    let relative = raster.inv_view_proj * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), depth, 1.0);
    return relative.xyz / relative.w;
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
    var color = mix(raster.start_color, raster.end_color, life);
    if is_settled(particle.state_flags) {
        color.a *= 1.0 - smoothstep(0.75, 1.0, particle.rest_timer / max(raster.rest.x, 1.0e-6));
    }
    return color;
}

fn quad_vertex(index: u32, particle: Particle) -> Vertex {
    let corners = array(vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
        vec2f(-1.0, -1.0), vec2f(1.0, 1.0), vec2f(-1.0, 1.0));
    let life = life_fraction(particle);
    let uv = corners[index];
    let size = 0.5 * mix(raster.life_size.z, raster.life_size.w, life);
    let center = center_relative_to(particle,raster.camera_high.xyz,raster.camera_low.xyz);
    let offset = (raster.right.xyz * uv.x + raster.up.xyz * uv.y) * size;
    let clip = (raster.view_proj * vec4f(center,1.)) + raster.view_proj * vec4f(offset, 0.0);
    return Vertex(clip, uv, particle_tint(particle, life), center + offset, vec3f(0.0), u32(is_settled(particle.state_flags)) << 31u);
}

@vertex fn vs_quad(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    return quad_vertex(index, draw_particles[draw_alive[instance]]);
}

@vertex fn vs_atlas(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    let particle = draw_particles[draw_alive[instance]];
    var quad = quad_vertex(index, particle);
    let grid = raster.atlas.xy;
    let frames = grid.x * grid.y;
    let start = select(0u, particle.frame_seed % frames, raster.atlas.z != 0u);
    let advance = u32(floor(particle.offset_age.w * bitcast<f32>(raster.atlas.w)) % f32(frames));
    quad.frame = ((start + advance) % frames) | (u32(is_settled(particle.state_flags)) << 31u);
    return quad;
}

@vertex fn vs_mesh(@location(0) position: vec3f, @location(1) normal: vec3f,
                   @location(5) tint: vec4f, @builtin(instance_index) instance: u32) -> Vertex {
    let particle = draw_particles[draw_alive[instance]];
    let life = life_fraction(particle);
    let size = mix(raster.life_size.z, raster.life_size.w, life);
    let scale = raster.mesh_scale.xyz;
    let offset = rotate(particle.orientation, position * scale * size);
    let center = center_relative_to(particle,raster.camera_high.xyz,raster.camera_low.xyz);
    let clip = (raster.view_proj * vec4f(center,1.)) + raster.view_proj * vec4f(offset, 0.0);
    let surface_normal = rotate(particle.orientation, normal / scale);
    return Vertex(clip, vec2f(0.0), tint * particle_tint(particle, life), center + offset, surface_normal, u32(is_settled(particle.state_flags)) << 31u);
}

fn soft_fade(input: Vertex, opaque: f32) -> f32 {
    if (input.frame & 0x80000000u) != 0u {
        return 1.0;
    }
    // A nearer resolved depth can belong to other MSAA samples at a silhouette.
    if raster.collision.w > 0.0 && opaque > 0.0 && input.position.z >= opaque {
        let surface = raster_unproject(input.position.xy, opaque);
        return clamp(distance(surface, input.relative) / raster.collision.w, 0.0, 1.0);
    }
    return 1.0;
}

fn particle_froxel_boundary_weighted(low: vec2i, high: vec2i, w: vec4f, slice: i32) -> vec4f {
    return textureLoad(froxel_lut, vec3i(low, slice)) * w.x
        + textureLoad(froxel_lut, vec3i(high.x, low.y, slice)) * w.y
        + textureLoad(froxel_lut, vec3i(low.x, high.y, slice)) * w.z
        + textureLoad(froxel_lut, vec3i(high, slice)) * w.w;
}

fn particle_sample_froxel_fog(uv: vec2f, depth: f32, range: vec4f) -> nara_surface_Medium {
    if nara_surface_skip_froxel(range, depth) { return nara_surface_vacuum(); }
    let medium = raster.atmosphere;
    let size = nara_surface_grid(textureDimensions(froxel_lut), medium);
    if size.z == 0u { return nara_surface_vacuum(); }
    let coords = nara_surface_froxel_coords(size, uv, depth, range);
    let fx = coords.frac.x;
    let fy = coords.frac.y;
    var weights = vec4f((1.0 - fx) * (1.0 - fy), fx * (1.0 - fy), (1.0 - fx) * fy, fx * fy);
    var pixel_medium = medium;
    var is_dry_straddle = false;
    if medium.horizon.w > 1.5 {
        let ext_slice = i32(size.z) + 1;
        let e00 = textureLoad(froxel_lut, vec3i(coords.low, ext_slice));
        let e10 = textureLoad(froxel_lut, vec3i(coords.high.x, coords.low.y, ext_slice));
        let e01 = textureLoad(froxel_lut, vec3i(coords.low.x, coords.high.y, ext_slice));
        let e11 = textureLoad(froxel_lut, vec3i(coords.high, ext_slice));
        let pick_x = fx >= 0.5;
        let pick_y = fy >= 0.5;
        let col_ext = select(select(e00, e10, pick_x), select(e01, e11, pick_x), pick_y);
        let target_wet = col_ext.a > 0.5;
        let match_mask = vec4f(
            select(0.0, 1.0, (e00.a > 0.5) == target_wet),
            select(0.0, 1.0, (e10.a > 0.5) == target_wet),
            select(0.0, 1.0, (e01.a > 0.5) == target_wet),
            select(0.0, 1.0, (e11.a > 0.5) == target_wet),
        );
        let masked = weights * match_mask;
        let total = masked.x + masked.y + masked.z + masked.w;
        let fallback = vec4f(
            select(0.0, 1.0, !pick_x && !pick_y),
            select(0.0, 1.0, pick_x && !pick_y),
            select(0.0, 1.0, !pick_x && pick_y),
            select(0.0, 1.0, pick_x && pick_y),
        );
        weights = select(fallback, masked / max(total, 1e-6), total > 1e-5);
        pixel_medium = nara_surface_column_medium(medium, col_ext);
        is_dry_straddle = !target_wet;
    }
    let back = particle_froxel_boundary_weighted(coords.low, coords.high, weights, coords.slice);
    var source = vec4f(0.0);
    if medium.horizon.w > 0.0 {
        source = particle_froxel_boundary_weighted(coords.low, coords.high, weights, i32(size.z));
    }
    if is_dry_straddle && source.a <= 1e-5 {
        pixel_medium.horizon.w = 0.0;
        source = vec4f(0.0);
    }
    var front = vec4f(0.0);
    if coords.slice > 0 && depth < range.y {
        front = particle_froxel_boundary_weighted(coords.low, coords.high, weights, coords.slice - 1);
    }
    return nara_surface_aerial_extend(pixel_medium, depth, coords, front, back, source, false);
}

fn shade_particle(input: Vertex, rgb: vec3f, alpha: f32) -> vec4f {
    let uv = (input.position.xy - vec4f(raster.region.active_rect).xy) / vec4f(raster.region.active_rect).zw;
    let distance = dot(input.relative, raster.depth_axis.xyz);
    let fog = particle_sample_froxel_fog(uv, distance, raster.atmosphere.range);
    // Additive particles contribute only light attenuated along their own path.
    let scatter = select(fog.scatter, vec3f(0.0), raster.control.w != 0u);
    return vec4f((rgb * fog.transmission + scatter) * (alpha * raster.time_wind.w), alpha);
}

@vertex fn vs_ribbon(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    let segment = draw_segments[instance];
    let slot = segment.identity.y;
    if slot >= raster.counts.x { return Vertex(); }
    let particle = draw_particles[slot];
    if !valid_trail(raster.stream.x,segment.identity,slot,particle) { return Vertex(); }
    let n = raster.trail_counts.y;
    let a = draw_points[segment.first];
    let b = draw_points[segment.first / n * n + (segment.first + 1u) % n];
    let along = select(0.0,1.0,index == 2u || index == 3u || index == 5u);
    let sign = select(-1.0,1.0,index == 1u || index >= 4u);
    let axis = safe_direction(cross(b.xyz-a.xyz,cross(raster.right.xyz,raster.up.xyz)));
    let sample = mix(a,b,along);
    let age = clamp((trail_age(particle) - sample.w) / max(1e-6,raster.trail.x),0.,1.);
    let offset = sample.xyz + axis * (0.5 * sign * raster.trail.y * (1.0-age));
    let center = birth_relative_to(particle, raster.camera_high.xyz, raster.camera_low.xyz) + offset;
    var tint = particle_tint(particle,life_fraction(particle));
    tint.a *= 1.0 - age;
    return Vertex((raster.view_proj * vec4f(center,1.)),vec2f(sign,age),tint,center,cross(raster.right.xyz,raster.up.xyz),0u);
}

// Color and reactive coverage must sample the same atlas cell and depth.
fn visible_alpha(input: Vertex, alpha: f32) -> f32 {
    if alpha <= 0.0 { discard; }
    let opaque = textureLoad(draw_depth, vec2i(input.position.xy), 0);
    return alpha * soft_fade(input, opaque);
}

fn billboard_alpha(input: Vertex) -> f32 {
    let coverage = 1.0 - smoothstep(0.6, 1.0, length(input.uv));
    return visible_alpha(input, input.color.a * coverage);
}

fn atlas_color(input: Vertex) -> vec4f {
    let grid = raster.atlas.xy;
    let frame = input.frame & 0x7fffffffu;
    let cell = vec2u(frame % grid.x, frame / grid.x);
    let size = textureDimensions(atlas_image);
    let first = vec2f(cell * size / grid) + 0.5;
    let last = vec2f((cell + 1u) * size / grid) - 0.5;
    let uv = mix(first, last, input.uv * vec2f(0.5, -0.5) + 0.5) / vec2f(size);
    let color = input.color * textureSampleLevel(atlas_image, atlas_sampler, uv, 0.0);
    return vec4f(color.rgb, visible_alpha(input, color.a));
}

fn mesh_normal(input: Vertex, front: bool) -> vec3f {
    let geometric = cross(dpdy(input.relative), dpdx(input.relative));
    if dot(input.normal, input.normal) > 1.0e-20 {
        return normalize(input.normal) * select(-1.0, 1.0, front);
    }
    return geometric * inverseSqrt(max(dot(geometric, geometric), 1.0e-20));
}

fn mesh_alpha(input: Vertex) -> f32 {
    var alpha = input.color.a;
    if raster.collision.w > 0.0 {
        alpha *= soft_fade(input, textureLoad(draw_depth, vec2i(input.position.xy), 0));
    }
    if alpha <= 0.0 { discard; }
    return min(alpha, 1.0);
}

fn shade_lit_particle(input: Vertex, normal: vec3f, rgb: vec3f, alpha: f32) -> vec4f {
    let shaded = lit_vfx(input.position.xy, input.relative, normal, rgb, raster.control.w != 0u);
    return vec4f(shaded * (alpha * raster.time_wind.w), alpha);
}

@fragment fn fs_billboard(input: Vertex) -> @location(0) vec4f {
    return shade_particle(input, input.color.rgb, billboard_alpha(input));
}
@fragment fn fs_lit_billboard(input: Vertex) -> @location(0) vec4f {
    let normal = cross(raster.right.xyz, raster.up.xyz);
    return shade_lit_particle(input, normal, input.color.rgb, billboard_alpha(input));
}
@fragment fn fs_mask_billboard(input: Vertex) -> @location(0) vec4f {
    return vec4f(billboard_alpha(input));
}

@fragment fn fs_atlas(input: Vertex) -> @location(0) vec4f {
    let color = atlas_color(input);
    return shade_particle(input, color.rgb, color.a);
}
@fragment fn fs_lit_atlas(input: Vertex) -> @location(0) vec4f {
    let color = atlas_color(input);
    return shade_lit_particle(input, cross(raster.right.xyz, raster.up.xyz), color.rgb, color.a);
}
@fragment fn fs_mask_atlas(input: Vertex) -> @location(0) vec4f {
    return vec4f(atlas_color(input).a);
}

@fragment fn fs_mesh(input: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    let toward_sun = dot(mesh_normal(input, front), -raster.sun_direction.xyz);
    let diffuse = max(toward_sun, 0.0);
    let transmitted = 0.45 * max(-toward_sun, 0.0);
    let light = raster.ambient.rgb + raster.sun_radiance.rgb * (diffuse + transmitted);
    return shade_particle(input, input.color.rgb * light, mesh_alpha(input));
}
@fragment fn fs_lit_mesh(input: Vertex, @builtin(front_facing) front: bool) -> @location(0) vec4f {
    return shade_lit_particle(input, mesh_normal(input, front), input.color.rgb, mesh_alpha(input));
}
@fragment fn fs_mask_mesh(input: Vertex) -> @location(0) vec4f {
    return vec4f(mesh_alpha(input));
}

@fragment fn fs_ribbon(input: Vertex) -> @location(0) vec4f {
    return shade_particle(input, input.color.rgb, visible_alpha(input, input.color.a));
}
@fragment fn fs_lit_ribbon(input: Vertex) -> @location(0) vec4f {
    return shade_lit_particle(input, input.normal, input.color.rgb, visible_alpha(input, input.color.a));
}
@fragment fn fs_mask_ribbon(input: Vertex) -> @location(0) vec4f {
    return vec4f(visible_alpha(input, input.color.a));
}
