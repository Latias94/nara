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
    camera_origin: vec4f,
    depth_axis: vec4f,
    origin_high: vec4f,
    origin_low: vec4f,
    wind_phase: vec4f,
}

struct Particle {
    position_age: vec4f,
    velocity_life: vec4f,
}

struct Indirect {
    vertex_count: u32,
    instance_count: atomic<u32>,
    first_vertex: u32,
    first_instance: u32,
    frame: u32,
    emitted: u32,
    spawn_count: u32,
    run: u32,
    last_elapsed: f32,
    sim_dt: f32,
    _pad0: u32,
    _pad1: u32,
    origin_high: vec4f,
    origin_low: vec4f,
    rebase_delta: vec4f,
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
    // The basis lives with the particle storage. Multiple views see the same commit, and
    // an encoder discarded before submission leaves both particles and their basis intact.
    args.rebase_delta = (p.origin_high - args.origin_high) + (p.origin_low - args.origin_low);
    args.origin_high = p.origin_high;
    args.origin_low = p.origin_low;
    args.run = u32(!initialized || args.frame != p.counts.w);
    if args.run == 0u { return; }
    // On first initialization consume total accumulated emissions (preserving pre-render bursts).
    args.spawn_count = min(select(p.counts.y, p.counts.y - args.emitted, initialized), p.counts.x);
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
    atomicStore(&args.instance_count, 0u);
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
        dead = u32(particle.position_age.w + args.sim_dt >= particle.velocity_life.w);
    }
    scan[lane] = dead;
    for (var stride = 1u; stride < 64u; stride <<= 1u) {
        workgroupBarrier();
        var add = 0u;
        if lane >= stride { add = scan[lane - stride]; }
        workgroupBarrier();
        scan[lane] += add;
    }
    if id.x < p.counts.x { ranks[id.x] = scan[lane] - dead; }
    if lane == 63u { ranks[p.counts.x + group.x] = scan[lane]; }
}

@compute @workgroup_size(1)
fn cs_prefix_dead() {
    if args.run == 0u || args.spawn_count == 0u { return; }
    var offset = 0u;
    for (var group = 0u; group < p.control.z; group += 1u) {
        let index = p.counts.x + group;
        let count = ranks[index];
        ranks[index] = offset;
        offset += count;
    }
}

fn random(seed: ptr<function, u32>) -> f32 {
    *seed = *seed * 747796405u + 2891336453u;
    let word = ((*seed >> ((*seed >> 28u) + 4u)) ^ *seed) * 277803737u;
    return f32(((word >> 22u) ^ word) >> 8u) * (1.0 / 16777216.0);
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
    return Particle(vec4f((p.emitter * vec4f(offset, 1.0)).xyz, 0.0), vec4f(velocity, lifetime));
}

fn project(world: vec3f) -> vec4f { return p.view_proj * vec4f(world - p.camera_origin.xyz, 1.0); }

fn unproject(pixel: vec2f, depth: f32) -> vec3f {
    let uv = (pixel - p.viewport.xy) / p.viewport.zw;
    let world = p.inv_view_proj * vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), depth, 1.0);
    return world.xyz / world.w + p.camera_origin.xyz;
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

fn collide_point(old: vec3f, probe_pos: vec3f, particle: Particle, hit: ptr<function, bool>) -> Particle {
    let clip = project(probe_pos);
    if clip.w <= 0.0 { return particle; }
    let uv = clip.xy / clip.w;
    if any(abs(uv) >= vec2f(1.0)) { return particle; }
    let lo = vec2i(p.viewport.xy);
    let hi = max(lo + vec2i(p.viewport.zw) - 1, lo);
    let pixel = clamp(vec2i(sample_pixel(clip)), lo, hi);
    let depth = textureLoad(opaque_depth, pixel, 0);
    if depth <= 0.0 || clip.z / clip.w >= depth { return particle; }
    let surface = unproject(vec2f(pixel) + 0.5, depth);
    let toward_camera = normalize(cross(p.right.xyz, p.up.xyz));
    let normal = depth_normal(pixel, depth, surface, toward_camera);
    let old_distance = dot(old - surface, normal);
    let impact = dot(particle.velocity_life.xyz, normal);
    if old_distance < -0.002 || impact >= 0.0 { return particle; }
    let next_distance = dot(probe_pos - surface, normal);
    let corrected = probe_pos + normal * (0.002 - next_distance);
    let tangent = particle.velocity_life.xyz - normal * impact;
    let bounce = tangent * (1.0 - p.collision.z) - normal * impact * p.collision.y;
    *hit = true;
    return Particle(vec4f(corrected, particle.position_age.w), vec4f(bounce, particle.velocity_life.w));
}

fn collide(old: vec3f, particle: Particle) -> Particle {
    var hit = false;
    let mid = mix(old, particle.position_age.xyz, 0.5);
    let mid_result = collide_point(old, mid, particle, &hit);
    if hit { return mid_result; }
    return collide_point(old, particle.position_age.xyz, particle, &hit);
}

@compute @workgroup_size(64)
fn cs_simulate(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if id.x >= p.counts.x { return; }
    if args.run == 0u {
        if any(args.rebase_delta.xyz != vec3f(0.0)) && id.x < atomicLoad(&args.instance_count) {
            let index = alive[id.x];
            particles[index].position_age -= vec4f(args.rebase_delta.xyz, 0.0);
        }
        return;
    }
    var particle = particles[id.x];
    let total_dt = args.sim_dt;
    let age = particle.position_age.w + total_dt;
    if age >= particle.velocity_life.w {
        if args.spawn_count == 0u || ranks[id.x] + ranks[p.counts.x + group.x] >= args.spawn_count {
            particles[id.x].velocity_life.w = 0.0;
            return;
        }
        particle = spawn(id.x);
    } else {
        particle.position_age -= vec4f(args.rebase_delta.xyz, 0.0);
        let steps = clamp(u32(ceil(total_dt / 0.0333333)), 1u, 16u);
        let dt = total_dt / f32(steps);
        var cur_age = particle.position_age.w;
        for (var s = 0u; s < steps; s += 1u) {
            let old = particle.position_age.xyz;
            cur_age += dt;
            let wind = sin(old.zxy * 0.61 + p.wind_phase.xyz + vec3f(p.time_wind.y) * vec3f(0.81, 1.13, 0.94));
            let velocity = (particle.velocity_life.xyz + (p.gravity_drag.xyz + wind * p.time_wind.z) * dt) * exp(-p.gravity_drag.w * dt);
            particle = Particle(vec4f(old + velocity * dt, cur_age), vec4f(velocity, particle.velocity_life.w));
            if p.collision.x > 0.0 { particle = collide(old, particle); }
        }
    }
    particles[id.x] = particle;
    let slot = atomicAdd(&args.instance_count, 1u);
    alive[slot] = id.x;
}

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
    @location(2) world: vec3f,
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Vertex {
    let corners = array(vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
        vec2f(-1.0, -1.0), vec2f(1.0, 1.0), vec2f(-1.0, 1.0));
    let particle = draw_particles[draw_alive[instance]];
    let life = clamp(particle.position_age.w / particle.velocity_life.w, 0.0, 1.0);
    let uv = corners[index];
    let size = 0.5 * mix(p.life_size.z, p.life_size.w, life);
    let world = particle.position_age.xyz + (p.right.xyz * uv.x + p.up.xyz * uv.y) * size;
    return Vertex(project(world), uv, mix(p.start_color, p.end_color, life), world);
}

@fragment fn fs_main(input: Vertex) -> @location(0) vec4f {
    let texel = vec2i(input.position.xy);
    let opaque = textureLoad(opaque_depth, texel, 0);
    var fade = 1.0;
    if opaque > 0.0 {
        if input.position.z < opaque { discard; }
        if p.collision.w > 0.0 {
            let surface = unproject(input.position.xy, opaque);
            fade = clamp(distance(surface, input.world) / p.collision.w, 0.0, 1.0);
        }
    }
    let coverage = 1.0 - smoothstep(0.6, 1.0, length(input.uv));
    let alpha = input.color.a * coverage * fade;
    let uv = (input.position.xy - p.viewport.xy) / p.viewport.zw;
    let distance = dot(input.world - p.camera_origin.xyz, p.depth_axis.xyz);
    let fog = nara_surface_sample_fog(froxel_lut, uv, distance, p.froxel_range);
    // Additive particles contribute only light attenuated along their own path.
    let scatter = select(fog.rgb, vec3f(0.0), p.control.w != 0u);
    return vec4f((input.color.rgb * fog.a + scatter) * (alpha * p.time_wind.w), alpha);
}
