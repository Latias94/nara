import package::core::particle_math::{PARTICLE_GROUP_SIZE, particle_prefix_sum, particle_random};
import package::render2d::atlas::atlas_texel_centers;

override nara_alpha_masked: bool = false;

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
    instance_count: u32,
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

const ORIGIN_DIGIT_BITS: u32 = 24u;
const ORIGIN_DIGIT_MASK: i32 = 0xffffff;

fn add_origin_term(digits: ptr<function, array<i32, 12>>, bits: u32) {
    let exponent = (bits >> 23u) & 255u;
    let mantissa = (bits & 0x7fffffu) | select(0u, 0x800000u, exponent != 0u);
    let shift = max(exponent, 1u) - 1u;
    let index = shift / ORIGIN_DIGIT_BITS;
    let offset = shift % ORIGIN_DIGIT_BITS;
    let direction = select(1, -1, (bits >> 31u) != 0u);
    (*digits)[index] += direction * i32((mantissa << offset) & u32(ORIGIN_DIGIT_MASK));
    (*digits)[index + 1u] += direction * i32(mantissa >> (ORIGIN_DIGIT_BITS - offset));
}

fn shift_origin_axis(origin: f32, high: f32, low: f32) -> f32 {
    let bits = bitcast<vec3u>(vec3f(origin, high, low));
    if (bits.z & 0x7fffffffu) == 0u { return origin + high; }
    if any((bits & vec3u(0x7f800000u)) == vec3u(0x7f800000u)) {
        return origin + high + low;
    }

    // Sum signed significands in units of 2^-149 to keep halfway cases exact on the GPU.
    var digits: array<i32, 12>;
    add_origin_term(&digits, bits.x);
    add_origin_term(&digits, bits.y);
    add_origin_term(&digits, bits.z);
    var carry = 0;
    for (var index = 0u; index < 12u; index += 1u) {
        let value = digits[index] + carry;
        digits[index] = value & ORIGIN_DIGIT_MASK;
        carry = value >> ORIGIN_DIGIT_BITS;
    }
    let sign_bit = select(0u, 0x80000000u, carry < 0);
    if sign_bit != 0u {
        carry = 1;
        for (var index = 0u; index < 12u; index += 1u) {
            let value = ORIGIN_DIGIT_MASK - digits[index] + carry;
            digits[index] = value & ORIGIN_DIGIT_MASK;
            carry = value >> ORIGIN_DIGIT_BITS;
        }
    }

    var leading = 11u;
    while leading > 0u && digits[leading] == 0 { leading -= 1u; }
    if digits[leading] == 0 { return 0.0; }
    let leading_bit = leading * ORIGIN_DIGIT_BITS + firstLeadingBit(u32(digits[leading]));
    let shift = max(leading_bit, 23u) - 23u;
    let index = shift / ORIGIN_DIGIT_BITS;
    let offset = shift % ORIGIN_DIGIT_BITS;
    var mantissa = (u32(digits[index]) >> offset) | (u32(digits[index + 1u]) << (ORIGIN_DIGIT_BITS - offset));
    mantissa &= u32(ORIGIN_DIGIT_MASK);
    if shift > 0u {
        let guard_index = (shift - 1u) / ORIGIN_DIGIT_BITS;
        let guard_mask = 1u << ((shift - 1u) % ORIGIN_DIGIT_BITS);
        let guard_digit = u32(digits[guard_index]);
        var round_up = (guard_digit & (guard_mask - 1u)) != 0u || (mantissa & 1u) != 0u;
        for (var lower = 0u; lower < guard_index && !round_up; lower += 1u) {
            round_up = digits[lower] != 0;
        }
        mantissa += u32((guard_digit & guard_mask) != 0u && round_up);
    }
    return bitcast<f32>(sign_bit | min((shift << 23u) + mantissa, 0x7f800000u));
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_advance(
    @builtin(global_invocation_id) id: vec3u,
    @builtin(workgroup_id) group: vec3u,
    @builtin(local_invocation_index) lane: u32,
) {
    if sim.modes.w == 1u {
        if id.x < arrayLength(&particles) && particles[id.x].age < particles[id.x].lifetime {
            let origin = particles[id.x].birth_origin;
            particles[id.x].birth_origin = vec2f(
                shift_origin_axis(origin.x, sim.origin_shape.x, sim.emission.y),
                shift_origin_axis(origin.y, sim.origin_shape.y, sim.emission.z),
            );
        }
        return;
    }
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
    let inclusive = particle_prefix_sum(lane, dead);
    if id.x < sim.counts.x { dead_ranks[id.x] = inclusive - dead; }
    if lane == PARTICLE_GROUP_SIZE - 1u { dead_ranks[sim.counts.x + group.x] = inclusive; }
}

@compute @workgroup_size(1)
fn cs_plan() {
    if sim.modes.w == 1u { return; }
    var free = 0u;
    for (var group = 0u; group < sim.counts.y; group += 1u) {
        let index = sim.counts.x + group;
        let count = dead_ranks[index];
        dead_ranks[index] = free;
        free += count;
    }
    var wanted = 0u;
    if sim.modes.w == 0u {
        wanted = sim.modes.z + select(0u, sim.counts.w, args.started == 0u);
        if sim.modes.y == 0u {
            let emissions = sim.emission.x * sim.gravity_drag_dt.w + args.remainder;
            args.remainder = fract(emissions);
            wanted += u32(min(emissions, f32(sim.counts.x)));
        }
        args.started = 1u;
    }
    args.births = min(wanted, free);
    args.next_birth += args.births;
    args.vertex_count = 6u;
    args.instance_count = sim.counts.x - free + args.births;
}

fn spawn(birth: u32) -> Particle {
    var seed = sim.counts.z ^ (birth * 277803737u);
    let a = particle_random(&seed);
    let b = particle_random(&seed);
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
    let angle = sim.direction_forces.x + (particle_random(&seed) - 0.5) * sim.direction_forces.y;
    let speed = mix(sim.speed_lifetime.x, sim.speed_lifetime.y, particle_random(&seed));
    let lifetime = clamp(
        mix(sim.speed_lifetime.z, sim.speed_lifetime.w, particle_random(&seed)),
        sim.speed_lifetime.z, sim.speed_lifetime.w,
    );
    let axes = mat2x2f(sim.spawn_axes.xy, sim.spawn_axes.zw);
    let origin = sim.origin_shape.xy;
    return Particle(axes * offset, axes * (vec2f(cos(angle), sin(angle)) * speed), origin, 0.0, lifetime);
}

@compute @workgroup_size(PARTICLE_GROUP_SIZE)
fn cs_compact(@builtin(global_invocation_id) id: vec3u, @builtin(workgroup_id) group: vec3u) {
    if sim.modes.w == 1u || id.x >= sim.counts.x { return; }
    let dead_before = dead_ranks[sim.counts.x + group.x] + dead_ranks[id.x];
    if particles[id.x].age >= particles[id.x].lifetime {
        if dead_before >= args.births { return; }
        particles[id.x] = spawn(args.next_birth - args.births + dead_before);
    }
    // Retain slot order for overlapping blended particles. The planner already computed the count.
    let dropped_before = dead_before - min(dead_before, args.births);
    alive[id.x - dropped_before] = id.x;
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
    @location(7) @interpolate(flat) cutoff: f32,
};

@group(0) @binding(0) var particle_texture: texture_2d<f32>;
@group(0) @binding(1) var particle_sampler: sampler;
@group(1) @binding(0) var<storage, read> draw_particles: array<Particle>;
@group(1) @binding(1) var<storage, read> draw_alive: array<u32>;
@group(2) @binding(0) var<uniform> particle_view: ParticleView;

fn birth_relative_to(birth: vec2f, origin: vec2f) -> vec2f {
    // Finish the large subtraction before adding sub-ULP motion. Metal fast math
    // can otherwise reassociate the offset with the absolute birth position.
    let delta = birth - origin;
    return select(delta, vec2f(0.0), birth == origin);
}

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
    let relative_center = birth_relative_to(particle.birth_origin, particle_view.camera_origin.xy) + particle.displacement;
    let clip = mat2x2f(particle_view.clip_axes.xy, particle_view.clip_axes.zw);
    let clip_center = particle_view.clip_origin_sizes.xy + clip * relative_center;
    var output: ParticleOutput;
    output.position = vec4f(clip_center + clip * (corner * half_size), 0.0, 1.0);
    output.color = mix(particle_view.start_color, particle_view.end_color, progress);
    let uv_rect = particle_view.uv_rect;
    let local_uv = vec2f(corner.x + 1.0, 1.0 - corner.y) * 0.5;
    output.uv = mix(uv_rect.xy, uv_rect.zw, local_uv);
    output.uv_rect = uv_rect;
    output.cutoff = particle_view.camera_origin.z;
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
    if nara_alpha_masked {
        if color.a < input.cutoff {
            discard;
        }
        return vec4f(color.rgb, 1.0);
    }
    return color;
}
