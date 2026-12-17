public const PARTICLE_GROUP_SIZE: u32 = 64u;

var<workgroup> scan: array<u32, PARTICLE_GROUP_SIZE>;

// Every lane participates, including unused lanes in a partial workgroup.
public fn particle_prefix_sum(lane: u32, count: u32) -> u32 {
    scan[lane] = count;
    for (var stride = 1u; stride < PARTICLE_GROUP_SIZE; stride <<= 1u) {
        workgroupBarrier();
        var add = 0u;
        if lane >= stride { add = scan[lane - stride]; }
        workgroupBarrier();
        scan[lane] += add;
    }
    return scan[lane];
}

// PCG RXS-M-XS with 24 bits of precision, in [0, 1).
public fn particle_random(seed: ptr<function, u32>) -> f32 {
    *seed = *seed * 747796405u + 2891336453u;
    let word = ((*seed >> ((*seed >> 28u) + 4u)) ^ *seed) * 277803737u;
    return f32(((word >> 22u) ^ word) >> 8u) * (1.0 / 16777216.0);
}
