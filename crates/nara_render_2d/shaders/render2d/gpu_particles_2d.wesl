import package::render2d::atlas::atlas_texel_centers;

override nara_alpha_cutoff: f32 = -1.0;

struct Particle {
    displacement: vec2f,
    velocity: vec2f,
    birth_origin: vec2f,
    age: f32,
    lifetime: f32,
};

struct Simulation {
    spawn_axes: vec4f,
    origin_shape: vec4f,
    speed_lifetime: vec4f,
    direction_forces: vec4f,
    gravity_drag_dt: vec4f,
    emission: vec4f,
    counts: vec4u,
    modes: vec4u,
};

struct DrawIndirectArgs {
    vertex_count: u32,
    instance_count: atomic<u32>,
    first_vertex: u32,
    first_instance: u32,
    started: u32,
    next_birth: u32,
    births: u32,
    remainder: f32,
};

@group(0) @binding(0) var<uniform> sim: Simulation;
@group(0) @binding(1) var<storage, read_write> particles: array<Particle>;
@group(0) @binding(2) var<storage, read_write> alive: array<u32>;
@group(0) @binding(3) var<storage, read_write> args: DrawIndirectArgs;
@group(0) @binding(4) var<storage, read_write> dead_ranks: array<u32>;

var<workgroup> scan: array<u32, 64>;

@compute @workgroup_size(64)
fn cs_advance(
    @builtin(global_invocation_id) id: vec3u,
    @builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    let dt = sim.gravity_drag_dt.w;
    var dead = 0u;
    if id.x < sim.counts.x {
        var particle = particles[id.x];
        particle.age += dt;
        dead = u32(particle.age >= particle.lifetime);
        if dead == 0u {
            let offset = particle.displacement;
            let scale = max(abs(offset.x), abs(offset.y));
            var radial = vec2f(0.0);
            if scale > 0.0 { radial = normalize(offset / scale); }
            let tangent = vec2f(-radial.y, radial.x);
            let acceleration = sim.gravity_drag_dt.xy + radial * sim.direction_forces.z + tangent * sim.direction_forces.w;
            particle.velocity = (particle.velocity + acceleration * dt) / (1.0 + sim.gravity_drag_dt.z * dt);
            particle.displacement += particle.velocity * dt;
        }
        particles[id.x] = particle;
    }

    // Rank expired slots in index order so scheduling cannot change which slots respawn.
    scan[lane] = dead;
    for (var stride = 1u; stride < 64u; stride <<= 1u) {
        workgroupBarrier();
        var previous = 0u;
        if lane >= stride { previous = scan[lane - stride]; }
        workgroupBarrier();
        scan[lane] += previous;
    }
    if id.x < sim.counts.x { dead_ranks[id.x] = scan[lane] - dead; }
    if lane == 63u { dead_ranks[sim.counts.x + group.x] = scan[lane]; }
}

@compute @workgroup_size(1)
fn cs_plan() {
    var free = 0u;
    for (var group = 0u; group < sim.counts.y; group += 1u) {
        let index = sim.counts.x + group;
        let count = dead_ranks[index];
        dead_ranks[index] = free;
        free += count;
    }
    var wanted = sim.modes.z + select(0u, sim.counts.w, args.started == 0u);
    if sim.modes.y == 0u {
        let emissions = sim.emission.x * sim.gravity_drag_dt.w + args.remainder;
        args.remainder = fract(emissions);
        wanted += u32(min(emissions, f32(sim.counts.x)));
    }
    args.started = 1u;
    args.births = min(wanted, free);
    args.next_birth += args.births;
    args.vertex_count = 6u;
    atomicStore(&args.instance_count, 0u);
}

fn random(seed: ptr<function, u32>) -> f32 {
    *seed = *seed * 747796405u + 2891336453u;
    let word = ((*seed >> ((*seed >> 28u) + 4u)) ^ *seed) * 277803737u;
    return f32(((word >> 22u) ^ word) >> 8u) * (1.0 / 16777216.0);
}

fn spawn(birth: u32) -> Particle {
    var seed = sim.counts.z ^ (birth * 277803737u);
    let a = random(&seed);
    let b = random(&seed);
    let extents = sim.origin_shape.zw;
    var offset = vec2f(0.0);
    switch sim.modes.x {
        case 1u, 2u: {
            let angle = a * 6.283185307;
            let radius = extents.x * select(sqrt(b), 1.0, sim.modes.x == 2u);
            offset = vec2f(cos(angle), sin(angle)) * radius;
        }
        case 3u: { offset = (vec2f(a, b) * 2.0 - 1.0) * extents; }
        case 4u: { offset.x = (a * 2.0 - 1.0) * extents.x; }
        default: {}
    }
    let angle = sim.direction_forces.x + (random(&seed) - 0.5) * sim.direction_forces.y;
    let speed = mix(sim.speed_lifetime.x, sim.speed_lifetime.y, random(&seed));
    let lifetime = clamp(
        mix(sim.speed_lifetime.z, sim.speed_lifetime.w, random(&seed)),
        sim.speed_lifetime.z, sim.speed_lifetime.w,
    );
    let axes = mat2x2f(sim.spawn_axes.xy, sim.spawn_axes.zw);
    let origin = sim.origin_shape.xy;
    return Particle(axes * offset, axes * (vec2f(cos(angle), sin(angle)) * speed), origin, 0.0, lifetime);
}

@compute @workgroup_size(64)
fn cs_compact(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if id.x >= sim.counts.x { return; }
    let dead_before = dead_ranks[sim.counts.x + group.x] + dead_ranks[id.x];
    if particles[id.x].age >= particles[id.x].lifetime {
        if dead_before >= args.births { return; }
        particles[id.x] = spawn(args.next_birth - args.births + dead_before);
    }
    // Retain slot order for overlapping blended particles. Only the count needs an atomic.
    let dropped_before = dead_before - min(dead_before, args.births);
    alive[id.x - dropped_before] = id.x;
    atomicAdd(&args.instance_count, 1u);
}

struct ParticleView {
    clip_axes: vec4f,
    clip_origin_sizes: vec4f,
    camera_origin: vec4f,
    start_color: vec4f,
    end_color: vec4f,
    uv_rect: vec4f,
};

struct ParticleOutput {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
    @location(1) uv: vec2f,
    @location(2) @interpolate(flat) uv_rect: vec4f,
};

@group(0) @binding(0) var particle_texture: texture_2d<f32>;
@group(0) @binding(1) var particle_sampler: sampler;
@group(1) @binding(0) var<storage, read> draw_particles: array<Particle>;
@group(1) @binding(1) var<storage, read> draw_alive: array<u32>;
@group(2) @binding(0) var<uniform> particle_view: ParticleView;

@vertex
fn vs_particle(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> ParticleOutput {
    let corners = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    let corner = corners[vertex];
    let particle = draw_particles[draw_alive[instance]];
    let progress = clamp(particle.age / particle.lifetime, 0.0, 1.0);
    let half_size = 0.5 * mix(particle_view.clip_origin_sizes.z, particle_view.clip_origin_sizes.w, progress);
    let relative_center = (particle.birth_origin - particle_view.camera_origin.xy) + particle.displacement;
    let clip = mat2x2f(particle_view.clip_axes.xy, particle_view.clip_axes.zw);
    let clip_center = particle_view.clip_origin_sizes.xy + clip * relative_center;
    var output: ParticleOutput;
    output.position = vec4f(clip_center + clip * (corner * half_size), 0.0, 1.0);
    output.color = mix(particle_view.start_color, particle_view.end_color, progress);
    let uv_rect = particle_view.uv_rect;
    let local_uv = vec2f(corner.x + 1.0, 1.0 - corner.y) * 0.5;
    output.uv = mix(uv_rect.xy, uv_rect.zw, local_uv);
    output.uv_rect = uv_rect;
    return output;
}

fn sample_particle(input: ParticleOutput) -> vec4f {
    let dx = dpdx(input.uv);
    let dy = dpdy(input.uv);
    if any(input.uv_rect != vec4f(0.0, 0.0, 1.0, 1.0)) {
        let extent = vec2f(textureDimensions(particle_texture));
        let centers = atlas_texel_centers(input.uv_rect, extent);
        let position = clamp(input.uv * extent - 0.5, centers.xy, centers.zw);
        return textureSampleLevel(particle_texture, particle_sampler, (position + 0.5) / extent, 0.0);
    }
    return textureSampleGrad(particle_texture, particle_sampler, input.uv, dx, dy);
}

@fragment
fn fs_opaque(input: ParticleOutput) -> @location(0) vec4f {
    return vec4f(sample_particle(input).rgb * input.color.rgb, 1.0);
}

@fragment
fn fs_main(input: ParticleOutput) -> @location(0) vec4f {
    let color = sample_particle(input) * input.color;
    if nara_alpha_cutoff >= 0.0 {
        if color.a < nara_alpha_cutoff {
            discard;
        }
        return vec4f(color.rgb, 1.0);
    }
    return color;
}
