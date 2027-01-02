// Standalone 2D Shallow-Water Equation (Arakawa C-grid) vessel wake solver with toroidal
// i64-indexed scrolling, implicit absorbing PML sponge, and filtered readout packing.

struct WakeParams {
    grid: vec4u,         // (N, readout_N, vessel_count, pml_texels)
    origin_delta: vec4i, // (origin_x_mod, origin_z_mod, delta_x, delta_z)
    physics: vec4f,      // (dx, dt_sub, c2, damping)
    limits: vec4f,       // (viscosity, max_disp, substep_t0, substep_t1)
    flags: vec4u,        // (clear_all, substep_idx, substep_count, readout_layer)
}

struct GpuWakeVessel {
    prev_pos_radius: vec4f, // (prev_x, prev_z, draft_immersion, wake_strength)
    curr_pos_speed: vec4f,  // (curr_x, curr_z, speed_u, prop_wash)
    forward_length: vec4f,  // (fwd_x, fwd_z, half_length, half_beam)
    hull_shape: vec4f,      // (bow_power, stern_power, transom_ratio, contact_weight)
    impulse_flags: vec4f,   // (vert_vel_or_plunge, kind (0=Hull,1=Capsule,2=Plunge), radius, extra)
    vel_xz_pad: vec4f,      // (vel_x, vel_z, 0, 0)
}

@group(0) @binding(0) var<uniform> wake: WakeParams;
@group(0) @binding(1) var<storage, read> vessels: array<GpuWakeVessel>;
@group(0) @binding(2) var state_in: texture_2d<f32>;
@group(0) @binding(3) var state_out: texture_storage_2d<rgba32float, write>;
@group(0) @binding(4) var readout_out: texture_storage_2d_array<rgba16float, write>;

fn wrap_coord(logical: vec2i, n: i32) -> vec2i {
    let shifted = logical + wake.origin_delta.xy;
    return ((shifted % n) + vec2i(n)) % n;
}

fn load_logical(logical: vec2i, n: i32) -> vec4f {
    let clamped = clamp(logical, vec2i(0), vec2i(n - 1));
    return textureLoad(state_in, wrap_coord(clamped, n), 0);
}

fn pml_sigma(logical: vec2i, n: i32) -> f32 {
    let pml = max(i32(wake.grid.w), 4);
    let dist_edge = min(min(logical.x, n - 1 - logical.x), min(logical.y, n - 1 - logical.y));
    if dist_edge >= pml {
        return 0.0;
    }
    let m = f32(pml - dist_edge) / f32(pml);
    let c = sqrt(max(wake.physics.z, 0.01));
    let sigma_max = 4.0 * c / max(f32(pml) * wake.physics.x, 0.05);
    return sigma_max * m * m * m;
}

fn hull_planform(u: f32, bow_power: f32, stern_power: f32, transom: f32) -> f32 {
    if u >= 0.0 {
        return max(1.0 - pow(clamp(u, 0.0, 1.0), clamp(bow_power, 0.25, 12.0)), 0.0);
    }
    let s = clamp(-u, 0.0, 1.0);
    return transom + (1.0 - transom) * max(1.0 - pow(s, clamp(stern_power, 0.25, 12.0)), 0.0);
}

// Evaluates swept hull forcing at domain-local XZ cell position `p`.
// Returns vec4f(dh_dt, dqx_dt, dqz_dt, foam_rate).
fn eval_vessel_forcing(v: GpuWakeVessel, p: vec2f) -> vec4f {
    let strength = v.prev_pos_radius.w * v.hull_shape.w;
    if strength <= 1e-4 {
        return vec4f(0.0);
    }
    // P2-3: evaluate closest point on the substep's swept segment [t0, t1] so fast boats
    // never leave disconnected islands across substeps.
    let seg_a = mix(v.prev_pos_radius.xy, v.curr_pos_speed.xy, wake.limits.z);
    let seg_b = mix(v.prev_pos_radius.xy, v.curr_pos_speed.xy, wake.limits.w);
    let seg = seg_b - seg_a;
    let seg_len2 = dot(seg, seg);
    let proj = select(0.5, clamp(dot(p - seg_a, seg) / max(seg_len2, 1e-6), 0.0, 1.0), seg_len2 > 1e-6);
    let center = seg_a + seg * proj;
    let delta = p - center;
    let kind = u32(v.impulse_flags.y + 0.5);

    if kind == 2u {
        // Ballistic waterfall plunge-pool impulse.
        let r = max(v.impulse_flags.z, 0.35);
        let d2 = dot(delta, delta);
        if d2 > 9.0 * r * r {
            return vec4f(0.0);
        }
        let g = exp(-d2 / (r * r));
        let radial = select(vec2f(0.0), delta / sqrt(max(d2, 1e-6)), d2 > 1e-6);
        let plunge_vel = max(abs(v.impulse_flags.x), 1.0);
        let push = radial * (0.42 * strength * min(plunge_vel, 18.0) * g);
        let ripple = -0.35 * strength * min(plunge_vel * 0.12, 1.5) * g * (1.0 - d2 / (r * r));
        let foam = saturate(strength * g * 1.4);
        return vec4f(ripple, push.x, push.y, foam);
    }

    let fwd = v.forward_length.xy;
    let side = vec2f(-fwd.y, fwd.x);
    let half_len = max(v.forward_length.z, 0.25);
    let half_beam = max(v.forward_length.w, 0.20);
    let along = dot(delta, fwd);
    let across = dot(delta, side);
    let margin = max(wake.physics.x * 2.5, 0.5);
    if abs(along) > half_len + margin * 2.0 || abs(across) > half_beam + margin * 2.0 {
        return vec4f(0.0);
    }

    let speed = v.curr_pos_speed.z;
    let vel_xz = v.vel_xz_pad.xy;
    let forward_speed = dot(vel_xz, fwd);
    let sway_speed = dot(vel_xz, side);
    let draft = max(v.prev_pos_radius.z, 0.15);
    let u = clamp(along / half_len, -1.25, 1.25);
    let plan = hull_planform(
        clamp(u, -1.0, 1.0),
        v.hull_shape.x,
        v.hull_shape.y,
        clamp(v.hull_shape.z, 0.0, 1.0),
    );
    let local_beam = max(half_beam * plan, 0.15 * wake.physics.x);
    let nx = abs(across) / max(local_beam + 0.5 * wake.physics.x, 0.15);
    let nz = max(abs(u) - 1.0, 0.0) * half_len / max(margin, 0.2);
    let hull_mask = exp(-0.85 * nx * nx - 2.0 * nz * nz);
    if hull_mask <= 1e-4 {
        return vec4f(0.0);
    }

    // Bow wave source (+u), midship Bernoulli trough, stern convergence (-u).
    let bow_zone = smoothstep(0.15, 0.95, u);
    let stern_zone = smoothstep(-0.15, -0.95, u);
    let mid_trough = max(1.0 - 2.2 * u * u, 0.0);
    let speed_factor = clamp(speed / 6.0, 0.0, 2.2);
    let fwd_sign = select(-1.0, 1.0, forward_speed >= -0.05);
    let vert_splash = clamp(abs(v.impulse_flags.x) * 0.25, 0.0, 1.5);

    let dh = strength * hull_mask * (
        0.55 * speed_factor * draft * (fwd_sign * (bow_zone - 0.35 * stern_zone) - 0.55 * mid_trough)
        - 0.35 * vert_splash
    );
    let lateral_sign = select(-1.0, 1.0, across >= 0.0);
    let lateral_push = side * (
        lateral_sign * 0.72 * abs(forward_speed) * (bow_zone - 0.3 * stern_zone)
        + 0.45 * sway_speed
    );
    let prop_jet = -fwd * (v.curr_pos_speed.w * max(speed, 1.0) * stern_zone * exp(-1.5 * nx * nx));
    let momentum = strength * hull_mask * (lateral_push + prop_jet);
    let foam = saturate(
        strength * hull_mask * (
            0.55 * speed_factor * (bow_zone + 0.85 * stern_zone)
            + 0.75 * v.curr_pos_speed.w * stern_zone
            + 0.50 * vert_splash
        )
    );
    return vec4f(dh, momentum.x, momentum.y, foam);
}

@compute @workgroup_size(8, 8)
fn wake_clear_strips(@builtin(global_invocation_id) id: vec3u) {
    let n = i32(wake.grid.x);
    if any(id.xy >= vec2u(wake.grid.xx)) {
        return;
    }
    let logical = vec2i(id.xy);
    let phys = wrap_coord(logical, n);
    let dx_shift = wake.origin_delta.z;
    let dz_shift = wake.origin_delta.w;
    var clear = wake.flags.x != 0u;
    if !clear {
        if dx_shift > 0 && logical.x >= n - dx_shift { clear = true; }
        if dx_shift < 0 && logical.x < -dx_shift { clear = true; }
        if dz_shift > 0 && logical.y >= n - dz_shift { clear = true; }
        if dz_shift < 0 && logical.y < -dz_shift { clear = true; }
    }
    let val = select(textureLoad(state_in, phys, 0), vec4f(0.0), clear);
    textureStore(state_out, phys, val);
}

@compute @workgroup_size(8, 8)
fn wake_swe_flux(@builtin(global_invocation_id) id: vec3u) {
    let n = i32(wake.grid.x);
    if any(id.xy >= vec2u(wake.grid.xx)) {
        return;
    }
    let logical = vec2i(id.xy);
    let phys = wrap_coord(logical, n);
    let c = load_logical(logical, n);
    let e = load_logical(logical + vec2i(1, 0), n);
    let w = load_logical(logical + vec2i(-1, 0), n);
    let s = load_logical(logical + vec2i(0, 1), n);
    let nn = load_logical(logical + vec2i(0, -1), n);

    let dx = wake.physics.x;
    let dt = wake.physics.y;
    let c2 = wake.physics.z;
    let mu = wake.physics.w;
    let visc = wake.limits.x;

    // Staggered C-grid pressure gradients at east (i+1/2, j) and south (i, j+1/2) faces.
    let d_eta_dx = (e.x - c.x) / dx;
    let d_eta_dz = (s.x - c.x) / dx;

    // Eddy viscosity diffusion on staggered fluxes.
    let lap_qx = (e.y + w.y + s.y + nn.y - 4.0 * c.y) / (dx * dx);
    let lap_qz = (e.z + w.z + s.z + nn.z - 4.0 * c.z) / (dx * dx);

    let cell_p = (vec2f(logical) + 0.5) * dx;
    var force_qx = 0.0;
    var force_qz = 0.0;
    for (var vi = 0u; vi < wake.grid.z; vi += 1u) {
        let f = eval_vessel_forcing(vessels[vi], cell_p);
        force_qx += f.y;
        force_qz += f.z;
    }

    let sigma = pml_sigma(logical, n);
    let damp_inv = 1.0 / (1.0 + dt * (mu + sigma));
    var qx = (c.y + dt * (-c2 * d_eta_dx + visc * lap_qx + force_qx)) * damp_inv;
    var qz = (c.z + dt * (-c2 * d_eta_dz + visc * lap_qz + force_qz)) * damp_inv;
    let q_max = wake.limits.y * sqrt(max(c2, 1.0)) * 3.0;
    qx = clamp(qx, -q_max, q_max);
    qz = clamp(qz, -q_max, q_max);

    textureStore(state_out, phys, vec4f(c.x, qx, qz, c.w));
}

@compute @workgroup_size(8, 8)
fn wake_swe_height(@builtin(global_invocation_id) id: vec3u) {
    let n = i32(wake.grid.x);
    if any(id.xy >= vec2u(wake.grid.xx)) {
        return;
    }
    let logical = vec2i(id.xy);
    let phys = wrap_coord(logical, n);
    let c = load_logical(logical, n);
    let w = load_logical(logical + vec2i(-1, 0), n);
    let nn = load_logical(logical + vec2i(0, -1), n);

    let dx = wake.physics.x;
    let dt = wake.physics.y;
    let mu = wake.physics.w;
    let max_d = wake.limits.y;

    // Symplectic staggered divergence update.
    let div_q = (c.y - w.y + c.z - nn.z) / dx;

    let cell_p = (vec2f(logical) + 0.5) * dx;
    var force_h = 0.0;
    var foam_src = 0.0;
    for (var vi = 0u; vi < wake.grid.z; vi += 1u) {
        let f = eval_vessel_forcing(vessels[vi], cell_p);
        force_h += f.x;
        foam_src = max(foam_src, f.w);
    }

    let sigma = pml_sigma(logical, n);
    let damp_inv = 1.0 / (1.0 + dt * (0.35 * mu + sigma));
    let eta = clamp((c.x + dt * (-div_q + force_h)) * damp_inv, -max_d, max_d);
    let foam_decay = exp(-dt * (0.45 + 0.5 * sigma));
    let foam = clamp(max(c.w * foam_decay, foam_src), 0.0, 1.0);

    textureStore(state_out, phys, vec4f(eta, c.y, c.z, foam));
}

@compute @workgroup_size(8, 8)
fn wake_pack_readout(@builtin(global_invocation_id) id: vec3u) {
    let out_n = wake.grid.y;
    if any(id.xy >= vec2u(out_n)) {
        return;
    }
    let sim_n = i32(wake.grid.x);
    let dx = wake.physics.x;
    let uv = (vec2f(id.xy) + 0.5) / f32(out_n);

    var out_eta = 0.0;
    var out_dx = 0.0;
    var out_dz = 0.0;
    var out_foam = 0.0;

    if sim_n < i32(out_n) {
        // P1-2: upsample (e.g. 64->256 or 128->256) with manual 2x2 bilinear interpolation
        // anchored at normalized output texel centers.
        let sim_p = uv * f32(sim_n) - vec2f(0.5);
        let base = vec2i(floor(sim_p));
        let frac = fract(sim_p);
        for (var oy = 0; oy <= 1; oy += 1) {
            let wy = select(1.0 - frac.y, frac.y, oy == 1);
            for (var ox = 0; ox <= 1; ox += 1) {
                let wx = select(1.0 - frac.x, frac.x, ox == 1);
                let w_bi = wx * wy;
                let p = base + vec2i(ox, oy);
                let c = load_logical(p, sim_n);
                let e = load_logical(p + vec2i(1, 0), sim_n);
                let w = load_logical(p + vec2i(-1, 0), sim_n);
                let s = load_logical(p + vec2i(0, 1), sim_n);
                let nn = load_logical(p + vec2i(0, -1), sim_n);
                out_eta += w_bi * c.x;
                out_dx += w_bi * ((e.x - w.x) / (2.0 * dx));
                out_dz += w_bi * ((s.x - nn.x) / (2.0 * dx));
                out_foam += w_bi * c.w;
            }
        }
    } else {
        // Equal-resolution or downsampling (e.g. 256->256 or 512->256): box area average.
        let scale = max(sim_n / i32(out_n), 1);
        let base = vec2i(id.xy) * scale;
        let inv = 1.0 / f32(scale * scale);
        for (var oy = 0; oy < scale; oy += 1) {
            for (var ox = 0; ox < scale; ox += 1) {
                let p = base + vec2i(ox, oy);
                let c = load_logical(p, sim_n);
                let e = load_logical(p + vec2i(1, 0), sim_n);
                let w = load_logical(p + vec2i(-1, 0), sim_n);
                let s = load_logical(p + vec2i(0, 1), sim_n);
                let nn = load_logical(p + vec2i(0, -1), sim_n);
                out_eta += c.x;
                out_dx += (e.x - w.x) / (2.0 * dx);
                out_dz += (s.x - nn.x) / (2.0 * dx);
                out_foam += c.w;
            }
        }
        out_eta *= inv;
        out_dx *= inv;
        out_dz *= inv;
        out_foam *= inv;
    }

    let pml_frac = clamp(f32(wake.grid.w) / f32(sim_n), 0.04, 0.25);
    let edge = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
    let fade = smoothstep(0.0, pml_frac, edge);

    let out_val = vec4f(
        clamp(out_eta * fade, -16.0, 16.0),
        clamp(out_dx * fade, -8.0, 8.0),
        clamp(out_dz * fade, -8.0, 8.0),
        clamp(out_foam * fade, 0.0, 1.0),
    );
    textureStore(readout_out, id.xy, wake.flags.w, out_val);
}
