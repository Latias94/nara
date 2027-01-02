// Localized 2D Shallow-Water Equation compute solver:
// Audusse hydrostatic reconstruction + Rusanov flux + Kurganov-Petrova velocity desingularization
// + implicit Manning friction + zero-stall GPU CFL reduction to even {2, 4, 6, 8} indirect substeps.

struct SweParams {
    grid: vec4u,      // (N, source_count, boundary_mode (0=Wall,1=Outflow,2=Stage), init_mode)
    spacing: vec4f,   // (dx, dz, gravity, manning_n)
    timing: vec4f,    // (dt_frame, dry_eps, boundary_stage, max_vel)
    init_a: vec4f,    // (param_a, param_b, split_local, split_axis_x)
    cfl_hint: vec4f,  // (min_speed_floor from ConstantStage & active sources, 0, 0, 0)
}

struct SweSource {
    pos_radius: vec4f,   // (local_x, local_z, radius, flow_rate_m3_s)
    vel_foam: vec4f,     // (vx, vz, foam_injection, inv_weight_area)
}

struct SweCflState {
    dt_sub: f32,
    substeps: u32,
    max_speed: f32,
    _pad: u32,
}

@group(0) @binding(0) var<uniform> params: SweParams;
@group(0) @binding(1) var<storage, read> sources: array<SweSource>;
@group(0) @binding(2) var bed_tex: texture_2d<f32>;
@group(0) @binding(3) var state_in: texture_2d<f32>;
@group(0) @binding(4) var state_out: texture_storage_2d<rgba32float, write>;
@group(0) @binding(5) var<storage, read_write> cfl_state: SweCflState;
@group(0) @binding(6) var<storage, read_write> indirect_args: array<u32>;
@group(0) @binding(7) var<storage, read> cfl_read: SweCflState;
@group(0) @binding(8) var theta_out: texture_storage_2d<r32float, write>;
@group(0) @binding(9) var theta_in: texture_2d<f32>;

var<workgroup> wg_max_speed: array<f32, 256>;

fn desingularize_vel(h: f32, q: vec2f, eps: f32) -> vec2f {
    if h <= eps {
        return vec2f(0.0);
    }
    let h2 = h * h;
    let h4 = h2 * h2;
    let eps4 = eps * eps * eps * eps;
    let denom = sqrt(h4 + max(h4, eps4));
    let scale = 1.41421356 * h / max(denom, 1e-12);
    let v = q * scale;
    let speed = length(v);
    let max_v = params.timing.w;
    if speed > max_v {
        return v * (max_v / speed);
    }
    return v;
}

@compute @workgroup_size(8, 8)
fn init_fill(@builtin(global_invocation_id) id: vec3u) {
    let n = params.grid.x;
    if any(id.xy >= vec2u(n)) {
        return;
    }
    let bed = textureLoad(bed_tex, vec2i(id.xy), 0).x;
    var h = 0.0;
    let mode = params.grid.w;
    if mode == 1u {
        // UniformStage: init_a.x = stage_y
        h = max(params.init_a.x - bed, 0.0);
    } else if mode == 2u {
        // UniformDepth: init_a.x = depth
        h = select(max(params.init_a.x, 0.0), 0.0, bed > 1.0e4);
    } else if mode == 3u {
        // DamSplit: init_a.x = low_stage, init_a.y = high_stage, init_a.z = split_local, init_a.w = axis_x
        let uv = (vec2f(id.xy) + 0.5) / f32(n) - 0.5;
        let local_xz = uv * vec2f(params.spacing.x, params.spacing.y) * f32(n);
        let coord = select(local_xz.y, local_xz.x, params.init_a.w > 0.5);
        let stage = select(params.init_a.x, params.init_a.y, coord < params.init_a.z);
        h = max(stage - bed, 0.0);
    }
    if bed > 1.0e4 {
        h = 0.0;
    }
    textureStore(state_out, vec2i(id.xy), vec4f(h, 0.0, 0.0, 0.0));
}

@compute @workgroup_size(16, 16)
fn reduce_cfl(@builtin(local_invocation_id) lid: vec3u, @builtin(local_invocation_index) lane: u32) {
    let n = params.grid.x;
    let g = params.spacing.z;
    let eps = params.timing.y;
    var local_max = 0.0;
    for (var y = lid.y; y < n; y += 16u) {
        for (var x = lid.x; x < n; x += 16u) {
            let s = textureLoad(state_in, vec2i(i32(x), i32(y)), 0);
            if s.x > eps {
                let u = desingularize_vel(s.x, s.yz, eps);
                let c = sqrt(g * s.x);
                local_max = max(local_max, max(abs(u.x), abs(u.y)) + c);
            }
        }
    }
    wg_max_speed[lane] = local_max;
    workgroupBarrier();
    for (var stride = 128u; stride > 0u; stride >>= 1u) {
        if lane < stride {
            wg_max_speed[lane] = max(wg_max_speed[lane], wg_max_speed[lane + stride]);
        }
        workgroupBarrier();
    }
    if lane == 0u {
        // P1-3: include ConstantStage perimeter wave speed and active source speeds from cfl_hint,
        // enforce 2D CFL (factor 2.0 for X+Z operator sum), round substeps UP to even {2,4,6,8},
        // and clamp dt_sub <= dt_cfl so even capped substeps never violate positivity.
        let max_speed = max(wg_max_speed[0], params.cfl_hint.x);
        let dt_frame = params.timing.x;
        let min_dx = min(params.spacing.x, params.spacing.y);
        let dt_cfl = 0.40 * min_dx / (2.0 * max(max_speed, 0.25));
        let raw_s = clamp(u32(ceil(dt_frame / max(dt_cfl, 1e-6))), 1u, 8u);
        // Round UP to even {2, 4, 6, 8} so ping-pong ALWAYS lands in state_a.
        let s_even = select(clamp((raw_s + 1u) & ~1u, 2u, 8u), 0u, dt_frame <= 0.0);
        let dt_even = dt_frame / f32(max(s_even, 1u));
        cfl_state.dt_sub = select(min(dt_even, dt_cfl), 0.0, s_even == 0u);
        cfl_state.substeps = s_even;
        cfl_state.max_speed = max_speed;
        let wg = (n + 7u) / 8u;
        for (var k = 0u; k < 8u; k += 1u) {
            let run_step = k < s_even;
            indirect_args[k * 3u + 0u] = select(0u, wg, run_step);
            indirect_args[k * 3u + 1u] = select(0u, wg, run_step);
            indirect_args[k * 3u + 2u] = select(0u, 1u, run_step);
        }
    }
}

struct CellSample {
    h: f32,
    q: vec2f,
    foam: f32,
    bed: f32,
}

fn load_cell_or_ghost(coord: vec2i, inside: vec2i, axis_x: bool) -> CellSample {
    let n = i32(params.grid.x);
    if all(coord >= vec2i(0)) && all(coord < vec2i(n)) {
        let s = textureLoad(state_in, coord, 0);
        let b = textureLoad(bed_tex, coord, 0).x;
        return CellSample(s.x, s.yz, s.w, b);
    }
    let s = textureLoad(state_in, inside, 0);
    let b = textureLoad(bed_tex, inside, 0).x;
    let mode = params.grid.z;
    if mode == 0u {
        // ClosedWall: reflective normal velocity.
        let q = select(vec2f(s.y, -s.z), vec2f(-s.y, s.z), axis_x);
        return CellSample(s.x, q, s.w, b);
    }
    if mode == 2u {
        // ConstantStage: fixed stage elevation at boundary.
        let h_stage = max(params.timing.z - b, 0.0);
        return CellSample(h_stage, s.yz, s.w, b);
    }
    // OpenOutflow: zero-gradient transmissive.
    return CellSample(s.x, s.yz, s.w, b);
}

// Audusse hydrostatic reconstruction + Rusanov flux across a 1D interface.
// Returns (flux_h, flux_qn, flux_qt, flux_foam, h_star_L, h_star_R) via two vec4f.
struct FaceFlux {
    f_h: f32,
    f_qn: f32,
    f_qt: f32,
    f_foam: f32,
    h_star_l: f32,
    h_star_r: f32,
}

fn rusanov_interface(
    h_l: f32, qn_l: f32, qt_l: f32, foam_l: f32, b_l: f32,
    h_r: f32, qn_r: f32, qt_r: f32, foam_r: f32, b_r: f32,
) -> FaceFlux {
    let g = params.spacing.z;
    let eps = params.timing.y;
    let b_star = max(b_l, b_r);
    let h_sl = max(h_l + b_l - b_star, 0.0);
    let h_sr = max(h_r + b_r - b_star, 0.0);

    let v_l = desingularize_vel(h_l, vec2f(qn_l, qt_l), eps);
    let v_r = desingularize_vel(h_r, vec2f(qn_r, qt_r), eps);

    let qn_sl = h_sl * v_l.x;
    let qt_sl = h_sl * v_l.y;
    let qn_sr = h_sr * v_r.x;
    let qt_sr = h_sr * v_r.y;

    let a_l = abs(v_l.x) + sqrt(g * h_sl);
    let a_r = abs(v_r.x) + sqrt(g * h_sr);
    let a = max(a_l, a_r);

    let f_h = 0.5 * (qn_sl + qn_sr) - 0.5 * a * (h_sr - h_sl);
    let p_l = 0.5 * g * h_sl * h_sl;
    let p_r = 0.5 * g * h_sr * h_sr;
    let f_qn = 0.5 * (qn_sl * v_l.x + p_l + qn_sr * v_r.x + p_r) - 0.5 * a * (qn_sr - qn_sl);
    let f_qt = 0.5 * (qt_sl * v_l.x + qt_sr * v_r.x) - 0.5 * a * (qt_sr - qt_sl);
    let f_foam = select(foam_r * f_h, foam_l * f_h, f_h >= 0.0);
    return FaceFlux(f_h, f_qn, f_qt, f_foam, h_sl, h_sr);
}

fn load_theta_or_one(coord: vec2i) -> f32 {
    let n = i32(params.grid.x);
    if all(coord >= vec2i(0)) && all(coord < vec2i(n)) {
        return textureLoad(theta_in, coord, 0).x;
    }
    return 1.0;
}

@compute @workgroup_size(8, 8)
fn compute_theta(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= vec2u(params.grid.xx)) {
        return;
    }
    let coord = vec2i(id.xy);
    let dt = cfl_read.dt_sub;
    let c = load_cell_or_ghost(coord, coord, true);
    if c.bed > 1.0e4 {
        textureStore(theta_out, coord, vec4f(0.0, 0.0, 0.0, 0.0));
        return;
    }
    if dt <= 0.0 {
        textureStore(theta_out, coord, vec4f(1.0, 0.0, 0.0, 0.0));
        return;
    }
    let w = load_cell_or_ghost(coord + vec2i(-1, 0), coord, true);
    let e = load_cell_or_ghost(coord + vec2i(1, 0), coord, true);
    let s = load_cell_or_ghost(coord + vec2i(0, -1), coord, false);
    let nn = load_cell_or_ghost(coord + vec2i(0, 1), coord, false);

    let fx_e = rusanov_interface(c.h, c.q.x, c.q.y, c.foam, c.bed, e.h, e.q.x, e.q.y, e.foam, e.bed);
    let fx_w = rusanov_interface(w.h, w.q.x, w.q.y, w.foam, w.bed, c.h, c.q.x, c.q.y, c.foam, c.bed);
    let fz_n = rusanov_interface(c.h, c.q.y, c.q.x, c.foam, c.bed, nn.h, nn.q.y, nn.q.x, nn.foam, nn.bed);
    let fz_s = rusanov_interface(s.h, s.q.y, s.q.x, s.foam, s.bed, c.h, c.q.y, c.q.x, c.foam, c.bed);

    let inv_dx = dt / params.spacing.x;
    let inv_dz = dt / params.spacing.y;
    let h = max(c.h, 0.0);
    let out_mass = inv_dx * (max(fx_e.f_h, 0.0) + max(-fx_w.f_h, 0.0))
        + inv_dz * (max(fz_n.f_h, 0.0) + max(-fz_s.f_h, 0.0));
    let theta = select(1.0, clamp(h / max(out_mass, 1e-12), 0.0, 1.0), out_mass > h);
    textureStore(theta_out, coord, vec4f(theta, 0.0, 0.0, 0.0));
}

@compute @workgroup_size(8, 8)
fn step_swe(@builtin(global_invocation_id) id: vec3u) {
    let n = i32(params.grid.x);
    if any(id.xy >= vec2u(params.grid.xx)) {
        return;
    }
    let coord = vec2i(id.xy);
    let dt = cfl_read.dt_sub;
    let c = load_cell_or_ghost(coord, coord, true);
    if c.bed > 1.0e4 {
        textureStore(state_out, coord, vec4f(0.0));
        return;
    }
    if dt <= 0.0 {
        textureStore(state_out, coord, vec4f(c.h, c.q.x, c.q.y, c.foam));
        return;
    }
    let w = load_cell_or_ghost(coord + vec2i(-1, 0), coord, true);
    let e = load_cell_or_ghost(coord + vec2i(1, 0), coord, true);
    let s = load_cell_or_ghost(coord + vec2i(0, -1), coord, false);
    let nn = load_cell_or_ghost(coord + vec2i(0, 1), coord, false);

    let dx = params.spacing.x;
    let dz = params.spacing.y;
    let g = params.spacing.z;
    let eps = params.timing.y;

    let fx_e = rusanov_interface(c.h, c.q.x, c.q.y, c.foam, c.bed, e.h, e.q.x, e.q.y, e.foam, e.bed);
    let fx_w = rusanov_interface(w.h, w.q.x, w.q.y, w.foam, w.bed, c.h, c.q.x, c.q.y, c.foam, c.bed);
    let fz_n = rusanov_interface(c.h, c.q.y, c.q.x, c.foam, c.bed, nn.h, nn.q.y, nn.q.x, nn.foam, nn.bed);
    let fz_s = rusanov_interface(s.h, s.q.y, s.q.x, s.foam, s.bed, c.h, c.q.y, c.q.x, c.foam, c.bed);

    let inv_dx = dt / dx;
    let inv_dz = dt / dz;

    // Conservative donor-cell positivity limiter matching solver_cpu.rs: both sides of every
    // face scale f_h and f_foam by the exact same donor-cell theta[donor] in [0, 1].
    let theta_c = load_theta_or_one(coord);
    let theta_w = load_theta_or_one(coord + vec2i(-1, 0));
    let theta_e = load_theta_or_one(coord + vec2i(1, 0));
    let theta_s = load_theta_or_one(coord + vec2i(0, -1));
    let theta_n = load_theta_or_one(coord + vec2i(0, 1));

    let scale_e = select(theta_e, theta_c, fx_e.f_h >= 0.0);
    let scale_w = select(theta_c, theta_w, fx_w.f_h >= 0.0);
    let scale_n = select(theta_n, theta_c, fz_n.f_h >= 0.0);
    let scale_s = select(theta_c, theta_s, fz_s.f_h >= 0.0);

    let fh_e = fx_e.f_h * scale_e;
    let fh_w = fx_w.f_h * scale_w;
    let fh_n = fz_n.f_h * scale_n;
    let fh_s = fz_s.f_h * scale_s;

    let ffoam_e = fx_e.f_foam * scale_e;
    let ffoam_w = fx_w.f_foam * scale_w;
    let ffoam_n = fz_n.f_foam * scale_n;
    let ffoam_s = fz_s.f_foam * scale_s;

    var h_new = max(c.h - inv_dx * (fh_e - fh_w) - inv_dz * (fh_n - fh_s), 0.0);
    // Well-balanced Audusse centered bed-slope source term.
    let src_x = 0.5 * g * (fx_e.h_star_l * fx_e.h_star_l - fx_w.h_star_r * fx_w.h_star_r);
    let src_z = 0.5 * g * (fz_n.h_star_l * fz_n.h_star_l - fz_s.h_star_r * fz_s.h_star_r);
    var qx_new = c.q.x - inv_dx * (fx_e.f_qn - fx_w.f_qn - src_x) - inv_dz * (fz_n.f_qt - fz_s.f_qt);
    var qz_new = c.q.y - inv_dx * (fx_e.f_qt - fx_w.f_qt) - inv_dz * (fz_n.f_qn - fz_s.f_qn - src_z);

    // P1-6: exact discrete-normalized volumetric inflow / drain sources (including waterfall plunges).
    let local_xz = ((vec2f(coord) + 0.5) / f32(n) - 0.5) * vec2f(dx, dz) * f32(n);
    var foam_src = 0.0;
    for (var si = 0u; si < params.grid.y; si += 1u) {
        let src = sources[si];
        let r = max(src.pos_radius.z, 1e-4);
        let inv_w_area = src.vel_foam.w;
        if inv_w_area <= 0.0 {
            continue;
        }
        let d2 = dot(local_xz - src.pos_radius.xy, local_xz - src.pos_radius.xy);
        if d2 <= r * r {
            let weight = 1.0 - smoothstep(0.5 * r * r, r * r, d2);
            let applied_dh = src.pos_radius.w * inv_w_area * weight * dt;
            h_new = max(h_new + applied_dh, 0.0);
            if applied_dh > 0.0 {
                qx_new += applied_dh * src.vel_foam.x;
                qz_new += applied_dh * src.vel_foam.y;
                foam_src = max(foam_src, src.vel_foam.z * weight);
            }
        }
    }

    if h_new <= eps {
        textureStore(state_out, coord, vec4f(max(h_new, 0.0), 0.0, 0.0, 0.0));
        return;
    }

    // Implicit Manning bed friction.
    let v_new = desingularize_vel(h_new, vec2f(qx_new, qz_new), eps);
    let speed = length(v_new);
    let manning = max(params.spacing.w, 0.0);
    let cf = g * manning * manning / max(pow(h_new, 1.3333334), 1e-4);
    let fric_inv = 1.0 / (1.0 + dt * cf * speed);
    qx_new *= fric_inv;
    qz_new *= fric_inv;

    // Velocity firewall & hydraulic-jump foam generation + advection.
    let v_final = desingularize_vel(h_new, vec2f(qx_new, qz_new), eps);
    qx_new = h_new * v_final.x;
    qz_new = h_new * v_final.y;

    let froude = length(v_final) / max(sqrt(g * h_new), 0.05);
    let jump_foam = smoothstep(0.85, 1.65, froude) * 0.85;
    let foam_h = c.foam * c.h - inv_dx * (ffoam_e - ffoam_w) - inv_dz * (ffoam_n - ffoam_s);
    let advected_foam = clamp(foam_h / max(h_new, eps), 0.0, 1.0) * exp(-dt * 0.65);
    let foam_new = clamp(max(max(advected_foam, jump_foam), foam_src), 0.0, 1.0);

    textureStore(state_out, coord, vec4f(h_new, qx_new, qz_new, foam_new));
}
