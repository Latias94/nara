struct Lattice {
    first_probe_spacing: vec4f,
    counts: vec4u,
    scroll: vec4i, // xyz: toroidal offset, w: 8-bit RT layer mask
    shift: vec4i,  // xyz: cell delta, w: frame index as raw u32 bits
    oct_phase_valid: vec4u,
    blending: vec4f,
}

fn wrap_index(index: vec3i, counts: vec3u) -> vec3u {
    let span = vec3i(counts);
    return vec3u((index % span + span) % span);
}

fn tile_origin(slot: vec3u, counts: vec3u, oct: u32) -> vec2u {
    return vec2u(slot.x, slot.y + counts.y * slot.z) * (oct + 2u);
}

fn sign_nonzero(v: vec2f) -> vec2f {
    return select(vec2f(-1.0), vec2f(1.0), v >= vec2f(0.0));
}

fn oct_direction(pixel: vec2u, oct: u32) -> vec3f {
    let p = (vec2f(pixel) + 0.5) * (2.0 / f32(oct)) - 1.0;
    let z = 1.0 - abs(p.x) - abs(p.y);
    let xy = select((1.0 - abs(p.yx)) * sign_nonzero(p), p, z >= 0.0);
    return normalize(vec3f(xy, z));
}

fn oct_uv(direction: vec3f) -> vec2f {
    let p = direction / max(dot(abs(direction), vec3f(1.0)), 1e-8);
    let xy = select((1.0 - abs(p.yx)) * sign_nonzero(p.xy), p.xy, p.z >= 0.0);
    return xy * 0.5 + 0.5;
}
