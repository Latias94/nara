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
    wind_phase: vec4f,
}

struct Particle {
    offset_age: vec4f,
    velocity_life: vec4f,
    birth_high: vec4f,
    birth_low: vec4f,
    wind_phase: vec4f,
}

struct Indirect {
    vertex_count: u32,
    instance_count: u32,
    first_vertex: u32,
    first_instance: u32,
    frame: u32,
    emitted: u32,
    spawn_count: u32,
    run: u32,
    last_elapsed: f32,
    sim_dt: f32,
}

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read_write> particles: array<Particle>;
@group(0) @binding(2) var<storage, read_write> alive: array<u32>;
@group(0) @binding(3) var<storage, read_write> args: Indirect;
@group(0) @binding(4) var<storage, read_write> ranks: array<u32>;
@group(0) @binding(5) var opaque_depth: texture_depth_2d;
@group(0) @binding(6) var<storage, read> draw_particles: array<Particle>;
@group(0) @binding(7) var<storage, read> draw_alive: array<u32>;
@group(0) @binding(8) var froxel_lut: texture_storage_3d<rgba16float, read>;

@compute @workgroup_size(1)
fn cs_begin() {
    let initialized = args.vertex_count == 6u;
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
    args.vertex_count = 6u;
}

var<workgroup> scan: array<u32, 64>;
var<workgroup> spawning: u32;

// Rank expired slots in index order. A fixed ordering keeps birth positions and random seeds
// independent of workgroup execution order, even when the pool is almost full.
@compute @workgroup_size(64)
fn cs_rank_dead(@builtin(global_invocation_id) id: vec3u, @builtin(local_invocation_index) lane: u32,
                @builtin(workgroup_id) group: vec3u) {
    if lane == 0u { spawning = args.spawn_count * args.run; }
    if workgroupUniformLoad(&spawning) == 0u { return; }
    var dead = 0u;
    if id.x < p.counts.x {
        let particle = particles[id.x];
        dead = u32(particle.offset_age.w + args.sim_dt >= particle.velocity_life.w);
    }
    rank_slot(id.x, lane, group.x, dead);
}

fn rank_slot(slot: u32, lane: u32, group: u32, counted: u32) {
    scan[lane] = counted;
    for (var stride = 1u; stride < 64u; stride <<= 1u) {
        workgroupBarrier();
        var add = 0u;
        if lane >= stride { add = scan[lane - stride]; }
        workgroupBarrier();
        scan[lane] += add;
    }
    if slot < p.counts.x { ranks[slot] = scan[lane] - counted; }
    if lane == 63u { ranks[p.counts.x + group] = scan[lane]; }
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

fn random(seed: ptr<function, u32>) -> f32 {
    *seed = *seed * 747796405u + 2891336453u;
    let word = ((*seed >> ((*seed >> 28u) + 4u)) ^ *seed) * 277803737u;
    return f32(((word >> 22u) ^ word) >> 8u) * (1.0 / 16777216.0);
}

fn translate_particle(particle: ptr<function, Particle>, step: vec3f) {
    (*particle).offset_age += vec4f(step, 0.0);
    let phase = (*particle).wind_phase.xyz + step.zxy * 0.61;
    (*particle).wind_phase = vec4f(phase % vec3f(6.283185307), 0.0);
}

fn spawn(index: u32) -> Particle {
    var seed = p.control.y ^ (index * 277803737u) ^ (p.counts.w * 2891336453u);
    let a = random(&seed);
    let b = random(&seed);
    let c = random(&seed);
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
        (vec3f(random(&seed), random(&seed), random(&seed)) * 2.0 - 1.0);
    let axis_cross = 2.0 * cross(p.rotation.xyz, local_velocity);
    let velocity = local_velocity + p.rotation.w * axis_cross + cross(p.rotation.xyz, axis_cross);
    let lifetime = mix(p.life_size.x, p.life_size.y, random(&seed));
    var particle = Particle(vec4f(0.0), vec4f(velocity, lifetime), p.emitter[3], p.emitter_low, p.wind_phase);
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

@compute @workgroup_size(64)
fn cs_simulate(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if id.x >= p.counts.x || args.run == 0u { return; }
    var particle = particles[id.x];
    let total_dt = args.sim_dt;
    let age = particle.offset_age.w + total_dt;
    if age >= particle.velocity_life.w {
        if args.spawn_count == 0u || ranks[id.x] + ranks[p.counts.x + group.x] >= args.spawn_count {
            particles[id.x].velocity_life.w = 0.0;
            return;
        }
        particle = spawn(id.x);
    } else {
        let steps = clamp(u32(ceil(total_dt / 0.0333333)), 1u, 16u);
        let dt = total_dt / f32(steps);
        for (var s = 0u; s < steps; s += 1u) {
            let wind = sin(particle.wind_phase.xyz + vec3f(p.time_wind.y) * vec3f(0.81, 1.13, 0.94));
            var velocity = (particle.velocity_life.xyz + (p.gravity_drag.xyz + wind * p.time_wind.z) * dt) * exp(-p.gravity_drag.w * dt);
            var step = velocity * dt;
            if p.collision.x > 0.0 { step = collide(particle, step, &velocity); }
            translate_particle(&particle, step);
            particle.velocity_life = vec4f(velocity, particle.velocity_life.w);
        }
        particle.offset_age = vec4f(particle.offset_age.xyz, age);
    }
    particles[id.x] = particle;
}

fn is_alive(slot: u32) -> bool {
    return particles[slot].velocity_life.w > 0.0;
}

// Compact in slot order so overlapping transparent particles blend consistently.
@compute @workgroup_size(64)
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

@compute @workgroup_size(64)
fn cs_scatter_alive(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if args.run == 0u || id.x >= p.counts.x || !is_alive(id.x) { return; }
    alive[ranks[id.x] + ranks[p.counts.x + group.x]] = id.x;
}

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
    @location(2) relative: vec3f,
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    let corners = array(vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
        vec2f(-1.0, -1.0), vec2f(1.0, 1.0), vec2f(-1.0, 1.0));
    let particle = draw_particles[draw_alive[instance]];
    let life = clamp(particle.offset_age.w / particle.velocity_life.w, 0.0, 1.0);
    let uv = corners[index];
    let size = 0.5 * mix(p.life_size.z, p.life_size.w, life);
    let center = relative_center(particle);
    let offset = (p.right.xyz * uv.x + p.up.xyz * uv.y) * size;
    let clip = project(center) + p.view_proj * vec4f(offset, 0.0);
    return Vertex(clip, uv, mix(p.start_color, p.end_color, life), center + offset);
}

@fragment fn fs_main(input: Vertex) -> @location(0) vec4f {
    let texel = vec2i(input.position.xy);
    let opaque = textureLoad(opaque_depth, texel, 0);
    var fade = 1.0;
    if opaque > 0.0 {
        if input.position.z < opaque { discard; }
        if p.collision.w > 0.0 {
            let surface = unproject(input.position.xy, opaque);
            fade = clamp(distance(surface, input.relative) / p.collision.w, 0.0, 1.0);
        }
    }
    let coverage = 1.0 - smoothstep(0.6, 1.0, length(input.uv));
    let alpha = input.color.a * coverage * fade;
    let uv = (input.position.xy - p.viewport.xy) / p.viewport.zw;
    let distance = dot(input.relative, p.depth_axis.xyz);
    let fog = nara_surface_sample_fog(froxel_lut, uv, distance, p.froxel_range);
    // Additive particles contribute only light attenuated along their own path.
    let scatter = select(fog.rgb, vec3f(0.0), p.control.w != 0u);
    return vec4f((input.color.rgb * fog.a + scatter) * (alpha * p.time_wind.w), alpha);
}
