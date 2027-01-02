use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::Arc,
};

use nara_asset::Heightfield3dAsset;
use nara_core::{Affine3A, Mat3, Vec2, Vec3};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    HydrologyShallowWater3d, ShallowWaterBoundary3d, ShallowWaterDomain3d,
    ShallowWaterInitialFill3d, WaterExclusion3d, kp_velocity_from_momentum,
};

pub(crate) const BED_BARRIER_HEIGHT: f32 = 1.0e5;
pub(crate) const MAX_SWE_VELOCITY: f32 = 30.0;

#[derive(Clone, Copy, Debug)]
pub struct SweSourceCpu {
    pub local_xz: Vec2,
    pub radius: f32,
    pub flow_rate_m3_s: f32,
    pub velocity_hint: Vec2,
    pub foam_injection: f32,
}

/// Floating-origin-invariant cache key for conservative 4x4 terrain bed baking.
/// Keyed strictly on relative affine transforms (`domain_inv * terrain_world`) so world rebases
/// never trigger spurious re-bakes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BedBakeKey {
    pub resolution: u32,
    pub size_bits: [u32; 2],
    pub terrain_hash: u64,
    pub barrier_hash: u64,
}

/// Absolute `f64`-translated affine transform for floating-origin-invariant relative bed keys.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AbsAffineF64 {
    pub matrix3: Mat3,
    pub translation: [f64; 3],
}

impl AbsAffineF64 {
    #[cfg(test)]
    pub(crate) const IDENTITY: Self = Self {
        matrix3: Mat3::IDENTITY,
        translation: [0.0; 3],
    };

    #[must_use]
    pub(crate) fn relative_to(self, domain: Self) -> (Mat3, [f64; 3]) {
        let dom_inv = domain.matrix3.inverse();
        let rel_m = dom_inv * self.matrix3;
        let dt = [
            self.translation[0] - domain.translation[0],
            self.translation[1] - domain.translation[1],
            self.translation[2] - domain.translation[2],
        ];
        // Multiply dom_inv * dt in f64 to avoid catastrophic cancellation at large coordinates.
        let c0 = dom_inv.x_axis;
        let c1 = dom_inv.y_axis;
        let c2 = dom_inv.z_axis;
        let rel_t = [
            f64::from(c0.x) * dt[0] + f64::from(c1.x) * dt[1] + f64::from(c2.x) * dt[2],
            f64::from(c0.y) * dt[0] + f64::from(c1.y) * dt[1] + f64::from(c2.y) * dt[2],
            f64::from(c0.z) * dt[0] + f64::from(c1.z) * dt[1] + f64::from(c2.z) * dt[2],
        ];
        (rel_m, rel_t)
    }
}

fn quantize_relative_f64(rel_m: Mat3, rel_t: [f64; 3]) -> ([i64; 9], [i64; 3]) {
    // Quantize linear basis at 1e-4 and translation at 1e-2 (1 cm) to absorb f32 rebase ULP
    // (~5e-4 at 4096 m) while still catching real terrain/barrier motion (P1-7).
    let m = rel_m.to_cols_array().map(|v| {
        if v.is_finite() {
            (f64::from(v) * 1.0e4).round() as i64
        } else {
            0
        }
    });
    let t = rel_t.map(|v| {
        if v.is_finite() {
            (v * 1.0e2).round() as i64
        } else {
            0
        }
    });
    (m, t)
}

/// Constructs an absolute `f64` transform from a local `Affine3A` and its entity's world origin offset.
#[must_use]
pub(crate) fn affine_with_origin_f64(
    local_world: Affine3A,
    origin_offset: [f64; 3],
) -> AbsAffineF64 {
    AbsAffineF64 {
        matrix3: Mat3::from(local_world.matrix3),
        translation: [
            origin_offset[0] + f64::from(local_world.translation.x),
            origin_offset[1] + f64::from(local_world.translation.y),
            origin_offset[2] + f64::from(local_world.translation.z),
        ],
    }
}

pub(crate) fn compute_bed_bake_key(
    size: Vec2,
    resolution: u32,
    domain_abs_from_local: AbsAffineF64,
    terrains: &[(u64, u64, AbsAffineF64)],
    barriers: &[(WaterExclusion3d, AbsAffineF64)],
) -> BedBakeKey {
    // Sort per-item quantized keys before hashing so ECS iteration order never causes spurious
    // cache invalidation or non-deterministic hashes.
    let mut sorted_terrains: Vec<(u64, u64, [i64; 9], [i64; 3])> = terrains
        .iter()
        .map(|&(asset_id, asset_gen, terrain_abs)| {
            let (rel_m, rel_t) = terrain_abs.relative_to(domain_abs_from_local);
            let (qm, qt) = quantize_relative_f64(rel_m, rel_t);
            (asset_id, asset_gen, qm, qt)
        })
        .collect();
    sorted_terrains.sort_unstable();
    let mut th = DefaultHasher::new();
    sorted_terrains.len().hash(&mut th);
    for entry in &sorted_terrains {
        entry.hash(&mut th);
    }

    let mut sorted_barriers: Vec<(u64, [i64; 9], [i64; 3])> = barriers
        .iter()
        .map(|&(volume, barrier_abs)| {
            let mut sh = DefaultHasher::new();
            crate::hydrology::hash_exclusion_shape(&volume.shape, &mut sh);
            let (rel_m, rel_t) = barrier_abs.relative_to(domain_abs_from_local);
            let (qm, qt) = quantize_relative_f64(rel_m, rel_t);
            (sh.finish(), qm, qt)
        })
        .collect();
    sorted_barriers.sort_unstable();
    let mut bh = DefaultHasher::new();
    sorted_barriers.len().hash(&mut bh);
    for entry in &sorted_barriers {
        entry.hash(&mut bh);
    }
    BedBakeKey {
        resolution,
        size_bits: size.to_array().map(f32::to_bits),
        terrain_hash: th.finish(),
        barrier_hash: bh.finish(),
    }
}

/// Computes exact discrete source disk normalization `(eff_xz, eff_radius, inv_weight_area)` over
/// valid non-obstacle cells (`bed <= 1e4`), guaranteeing nominal volumetric discharge `flow_rate_m3_s`
/// is conserved to floating-point precision and sub-texel radii hit at least the nearest valid cell (P1-6).
#[must_use]
pub(crate) fn compute_source_kernel_norm(
    bed: &[f32],
    resolution: u32,
    size: Vec2,
    local_xz: Vec2,
    radius: f32,
) -> (Vec2, f32, f32) {
    let n = resolution as usize;
    if n == 0 || bed.len() != n * n || !local_xz.is_finite() || !radius.is_finite() || radius <= 0.0
    {
        return (local_xz, 0.0, 0.0);
    }
    let dx = size.x / n as f32;
    let dz = size.y / n as f32;
    let cell_area = dx * dz;
    if cell_area <= 0.0 {
        return (local_xz, 0.0, 0.0);
    }
    let r = radius.max(1.0e-4);
    let r2 = r * r;
    let half_r2 = 0.5 * r2;
    let ix_min = (((local_xz.x - r + 0.5 * size.x) / dx).floor() as isize).clamp(0, n as isize - 1);
    let ix_max = (((local_xz.x + r + 0.5 * size.x) / dx).ceil() as isize).clamp(0, n as isize - 1);
    let iz_min = (((local_xz.y - r + 0.5 * size.y) / dz).floor() as isize).clamp(0, n as isize - 1);
    let iz_max = (((local_xz.y + r + 0.5 * size.y) / dz).ceil() as isize).clamp(0, n as isize - 1);
    let mut sum_w = 0.0_f64;
    for iz in iz_min..=iz_max {
        let cz = ((iz as f32 + 0.5) / n as f32 - 0.5) * size.y;
        let dz_c = cz - local_xz.y;
        for ix in ix_min..=ix_max {
            let idx = iz as usize * n + ix as usize;
            if bed[idx] > 1.0e4 {
                continue;
            }
            let cx = ((ix as f32 + 0.5) / n as f32 - 0.5) * size.x;
            let dx_c = cx - local_xz.x;
            let d2 = dx_c * dx_c + dz_c * dz_c;
            if d2 <= r2 {
                let t = ((d2 - half_r2) / half_r2.max(1.0e-12)).clamp(0.0, 1.0);
                let w = 1.0 - t * t * (3.0 - 2.0 * t);
                sum_w += f64::from(w);
            }
        }
    }
    if sum_w > 1.0e-6 {
        let inv = (1.0 / (sum_w * f64::from(cell_area))) as f32;
        return (local_xz, r, inv);
    }
    // Sub-texel radius fallback: snap to nearest valid non-obstacle cell within 1.5 cell pitches.
    let cx_idx = (((local_xz.x + 0.5 * size.x) / dx).floor() as isize).clamp(0, n as isize - 1);
    let cz_idx = (((local_xz.y + 0.5 * size.y) / dz).floor() as isize).clamp(0, n as isize - 1);
    let mut best: Option<(f32, Vec2)> = None;
    for oz in -1isize..=1 {
        let iz = cz_idx + oz;
        if iz < 0 || iz >= n as isize {
            continue;
        }
        for ox in -1isize..=1 {
            let ix = cx_idx + ox;
            if ix < 0 || ix >= n as isize {
                continue;
            }
            let idx = iz as usize * n + ix as usize;
            if bed[idx] > 1.0e4 {
                continue;
            }
            let p = Vec2::new(
                ((ix as f32 + 0.5) / n as f32 - 0.5) * size.x,
                ((iz as f32 + 0.5) / n as f32 - 0.5) * size.y,
            );
            let dist2 = p.distance_squared(local_xz);
            if best.is_none_or(|(bd2, _)| dist2 < bd2) {
                best = Some((dist2, p));
            }
        }
    }
    if let Some((dist2, center)) = best {
        let max_snap = 1.5 * dx.max(dz) + r;
        if dist2 <= max_snap * max_snap {
            // Radius strictly smaller than half cell spacing hits only this single cell with w=1.0.
            let snap_r = 0.40 * dx.min(dz).max(1.0e-4);
            return (center, snap_r, 1.0 / cell_area);
        }
    }
    (local_xz, 0.0, 0.0)
}

/// Computes conservative CFL wave/flow speed floor from `ConstantStage` perimeter ghost cells
/// and active volumetric sources (shared by CPU `step` and GPU `SweParams.cfl_hint`).
#[must_use]
pub(crate) fn compute_cfl_speed_floor(
    bed: &[f32],
    resolution: u32,
    boundary: ShallowWaterBoundary3d,
    gravity: f32,
    dt_frame: f32,
    sources: &[(f32, Vec2, f32)], // (flow_rate_m3_s, velocity_hint, inv_weight_area)
) -> f32 {
    let n = resolution as usize;
    let g = gravity.max(0.1);
    let mut floor_speed = 0.0_f32;
    if let ShallowWaterBoundary3d::ConstantStage { stage_y } = boundary
        && stage_y.is_finite()
        && n > 0
        && bed.len() == n * n
    {
        for i in 0..n {
            for &idx in &[i, (n - 1) * n + i, i * n, i * n + (n - 1)] {
                let b = bed[idx];
                if b <= 1.0e4 && b.is_finite() {
                    let h = (stage_y - b).max(0.0);
                    floor_speed = floor_speed.max((g * h).sqrt());
                }
            }
        }
    }
    let dt = dt_frame.clamp(0.0, 0.1);
    for &(flow, vel, inv_w_area) in sources {
        if inv_w_area <= 0.0 || !flow.is_finite() || !vel.is_finite() {
            continue;
        }
        let dh = (flow.abs() * inv_w_area * dt).min(100.0);
        let speed = vel.x.abs().max(vel.y.abs()).min(MAX_SWE_VELOCITY) + (g * dh).sqrt();
        floor_speed = floor_speed.max(speed);
    }
    floor_speed
}

fn sample_heightfield_local(asset: &Heightfield3dAsset, local_xz: Vec2) -> Option<f32> {
    let size = asset.size();
    let cols = asset.columns();
    let rows = asset.rows();
    if cols < 2 || rows < 2 || size.x <= 0.0 || size.y <= 0.0 {
        return None;
    }
    let u = local_xz.x / size.x + 0.5;
    let v = local_xz.y / size.y + 0.5;
    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
        return None;
    }
    let gx = (u * (cols - 1) as f32).clamp(0.0, (cols - 1) as f32);
    let gz = (v * (rows - 1) as f32).clamp(0.0, (rows - 1) as f32);
    let x0 = (gx.floor() as usize).min(cols - 1);
    let z0 = (gz.floor() as usize).min(rows - 1);
    let x1 = (x0 + 1).min(cols - 1);
    let z1 = (z0 + 1).min(rows - 1);
    let tx = gx - x0 as f32;
    let tz = gz - z0 as f32;
    let heights = asset.heights();
    let scale = asset.height_scale();
    let h00 = heights[z0 * cols + x0] * scale;
    let h10 = heights[z0 * cols + x1] * scale;
    let h01 = heights[z1 * cols + x0] * scale;
    let h11 = heights[z1 * cols + x1] * scale;
    let hx0 = h00 + (h10 - h00) * tx;
    let hx1 = h01 + (h11 - h01) * tx;
    Some(hx0 + (hx1 - hx0) * tz)
}

/// Conservative 4x4 stratified quadrature bed elevation bake over intersecting `Terrain3d`
/// heightfields and solid `WaterExclusion3d` barriers.
pub(crate) fn bake_bed_4x4(
    size: Vec2,
    resolution: u32,
    domain_world: Affine3A,
    terrains: &[(Affine3A, &Heightfield3dAsset)],
    barriers: &[(WaterExclusion3d, Affine3A)],
) -> Vec<f32> {
    let n = resolution as usize;
    let mut bed = vec![0.0_f32; n * n];
    let domain_inv = domain_world.inverse();
    let prepared_terrains: Vec<_> = terrains
        .iter()
        .filter_map(|&(t_world, asset)| {
            let t_inv = t_world.inverse();
            t_inv.is_finite().then_some((t_world, t_inv, asset))
        })
        .collect();
    let prepared_barriers: Vec<_> = barriers
        .iter()
        .filter_map(|&(vol, b_world)| {
            let b_inv = b_world.inverse();
            b_inv.is_finite().then_some((vol, b_inv))
        })
        .collect();
    let dx = size.x / n as f32;
    let dz = size.y / n as f32;
    let half = size * 0.5;

    for iz in 0..n {
        for ix in 0..n {
            let cell_min_x = -half.x + ix as f32 * dx;
            let cell_min_z = -half.y + iz as f32 * dz;
            let mut sum_y = 0.0_f32;
            let mut hit_count = 0u32;
            for qz in 0..4 {
                let lz = cell_min_z + (qz as f32 + 0.5) * 0.25 * dz;
                for qx in 0..4 {
                    let lx = cell_min_x + (qx as f32 + 0.5) * 0.25 * dx;
                    let world_p = domain_world.transform_point3(Vec3::new(lx, 0.0, lz));
                    let mut best_local_y = f32::NEG_INFINITY;
                    for &(t_world, t_inv, asset) in &prepared_terrains {
                        let t_local = t_inv.transform_point3(world_p);
                        if let Some(h) =
                            sample_heightfield_local(asset, Vec2::new(t_local.x, t_local.z))
                        {
                            let hit_world =
                                t_world.transform_point3(Vec3::new(t_local.x, h, t_local.z));
                            let hit_domain = domain_inv.transform_point3(hit_world);
                            best_local_y = best_local_y.max(hit_domain.y);
                        }
                    }
                    if best_local_y.is_finite() {
                        sum_y += best_local_y;
                        hit_count += 1;
                    }
                }
            }
            let mean_y = if hit_count > 0 {
                sum_y / hit_count as f32
            } else {
                0.0
            };
            let cell_center_world = domain_world.transform_point3(Vec3::new(
                cell_min_x + 0.5 * dx,
                mean_y + 0.05,
                cell_min_z + 0.5 * dz,
            ));
            let blocked = prepared_barriers
                .iter()
                .any(|&(vol, b_inv)| vol.contains_world_point(cell_center_world, b_inv));
            bed[iz * n + ix] = if blocked { BED_BARRIER_HEIGHT } else { mean_y };
        }
    }
    bed
}

#[inline]
fn desingularize_vel(h: f32, q: Vec2, eps: f32) -> Vec2 {
    let v = kp_velocity_from_momentum(h, q.x, q.y, eps);
    let speed = v.length();
    if speed > MAX_SWE_VELOCITY {
        v * (MAX_SWE_VELOCITY / speed)
    } else {
        v
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FaceFlux {
    f_h: f32,
    f_qn: f32,
    f_qt: f32,
    f_foam: f32,
    h_star_l: f32,
    h_star_r: f32,
}

#[inline]
fn rusanov_interface(
    l: [f32; 5], // h, qn, qt, foam, bed
    r: [f32; 5],
    g: f32,
    eps: f32,
) -> FaceFlux {
    let b_star = l[4].max(r[4]);
    let h_sl = (l[0] + l[4] - b_star).max(0.0);
    let h_sr = (r[0] + r[4] - b_star).max(0.0);

    let v_l = desingularize_vel(l[0], Vec2::new(l[1], l[2]), eps);
    let v_r = desingularize_vel(r[0], Vec2::new(r[1], r[2]), eps);

    let qn_sl = h_sl * v_l.x;
    let qt_sl = h_sl * v_l.y;
    let qn_sr = h_sr * v_r.x;
    let qt_sr = h_sr * v_r.y;

    let a_l = v_l.x.abs() + (g * h_sl).sqrt();
    let a_r = v_r.x.abs() + (g * h_sr).sqrt();
    let a = a_l.max(a_r);

    let f_h = 0.5 * (qn_sl + qn_sr) - 0.5 * a * (h_sr - h_sl);
    let p_l = 0.5 * g * h_sl * h_sl;
    let p_r = 0.5 * g * h_sr * h_sr;
    let f_qn = 0.5 * (qn_sl * v_l.x + p_l + qn_sr * v_r.x + p_r) - 0.5 * a * (qn_sr - qn_sl);
    let f_qt = 0.5 * (qt_sl * v_l.x + qt_sr * v_r.x) - 0.5 * a * (qt_sr - qt_sl);
    let f_foam = if f_h >= 0.0 { l[3] * f_h } else { r[3] * f_h };
    FaceFlux {
        f_h,
        f_qn,
        f_qt,
        f_foam,
        h_star_l: h_sl,
        h_star_r: h_sr,
    }
}

#[inline]
fn load_cell_or_ghost_slice(
    state: &[[f32; 4]],
    bed: &[f32],
    resolution: u32,
    boundary_mode: ShallowWaterBoundary3d,
    (ix, iz): (isize, isize),
    inside: (usize, usize),
    axis_x: bool,
) -> [f32; 5] {
    let n = resolution as isize;
    if ix >= 0 && ix < n && iz >= 0 && iz < n {
        let idx = iz as usize * resolution as usize + ix as usize;
        let s = state[idx];
        return [s[0], s[1], s[2], s[3], bed[idx]];
    }
    let idx = inside.1 * resolution as usize + inside.0;
    let s = state[idx];
    let b = bed[idx];
    match boundary_mode {
        ShallowWaterBoundary3d::ClosedWall => {
            if axis_x {
                [s[0], -s[1], s[2], s[3], b]
            } else {
                [s[0], s[1], -s[2], s[3], b]
            }
        }
        ShallowWaterBoundary3d::OpenOutflow => [s[0], s[1], s[2], s[3], b],
        ShallowWaterBoundary3d::ConstantStage { stage_y } => {
            [(stage_y - b).max(0.0), s[1], s[2], s[3], b]
        }
    }
}

/// Authoritative CPU mirror of `shallow_water_swe.wesl` (Audusse hydrostatic reconstruction +
/// Rusanov flux + Kurganov-Petrova desingularization + implicit Manning friction).
#[derive(Debug)]
pub struct ShallowWaterCpuSolver {
    pub size: Vec2,
    pub resolution: u32,
    pub gravity: f32,
    pub manning_n: f32,
    pub dry_epsilon: f32,
    pub boundary_mode: ShallowWaterBoundary3d,
    bed_arc: Arc<[f32]>,
    pub state: Vec<[f32; 4]>,
    scratch: Vec<[f32; 4]>,
    fx_faces: Vec<FaceFlux>,
    fz_faces: Vec<FaceFlux>,
    theta: Vec<f32>,
}

impl Clone for ShallowWaterCpuSolver {
    fn clone(&self) -> Self {
        Self {
            size: self.size,
            resolution: self.resolution,
            gravity: self.gravity,
            manning_n: self.manning_n,
            dry_epsilon: self.dry_epsilon,
            boundary_mode: self.boundary_mode,
            bed_arc: Arc::clone(&self.bed_arc),
            state: self.state.clone(),
            // Scratch buffers are lazily resized on demand so checkpoint cloning stays lean.
            scratch: Vec::new(),
            fx_faces: Vec::new(),
            fz_faces: Vec::new(),
            theta: Vec::new(),
        }
    }
}

impl ShallowWaterCpuSolver {
    #[must_use]
    pub fn new(domain: &ShallowWaterDomain3d, resolution: u32, bed: Vec<f32>) -> Self {
        let sanitized = domain.sanitized();
        let n = resolution as usize;
        assert_eq!(bed.len(), n * n);
        let bed_arc = Arc::from(bed);
        let mut solver = Self {
            size: sanitized.size,
            resolution,
            gravity: sanitized.gravity,
            manning_n: sanitized.manning_n,
            dry_epsilon: sanitized.dry_epsilon,
            boundary_mode: sanitized.boundary_mode,
            bed_arc,
            state: vec![[0.0; 4]; n * n],
            scratch: vec![[0.0; 4]; n * n],
            fx_faces: vec![FaceFlux::default(); n * (n + 1)],
            fz_faces: vec![FaceFlux::default(); (n + 1) * n],
            theta: vec![1.0; n * n],
        };
        solver.init_fill(sanitized.initial_fill);
        solver
    }

    /// Returns the authoritative baked bed elevation slice shared with [`Self::snapshot`].
    #[must_use]
    pub fn bed(&self) -> &[f32] {
        &self.bed_arc
    }

    /// Replaces the baked bed elevation atomically, keeping snapshots and solver state in sync.
    pub fn set_bed(&mut self, new_bed: Vec<f32>) {
        assert_eq!(new_bed.len(), self.bed_arc.len());
        self.bed_arc = Arc::from(new_bed);
    }

    /// Synchronizes mutable solver parameters (`gravity`, `manning_n`, `dry_epsilon`,
    /// `boundary_mode`) from `domain` without resetting live water state (P2-8).
    pub fn sync_params(&mut self, domain: &ShallowWaterDomain3d) {
        let sanitized = domain.sanitized();
        self.gravity = sanitized.gravity;
        self.manning_n = sanitized.manning_n;
        self.dry_epsilon = sanitized.dry_epsilon;
        self.boundary_mode = sanitized.boundary_mode;
    }

    /// Replaces the baked bed elevation while preserving live water depths and momenta (P1-7).
    /// Only newly covered solid obstacle cells (`> 1e4`) are cleared.
    pub fn update_bed_preserving_state(&mut self, new_bed: Vec<f32>) {
        assert_eq!(new_bed.len(), self.bed_arc.len());
        for (idx, &b) in new_bed.iter().enumerate() {
            if b > 1.0e4 {
                self.state[idx] = [0.0; 4];
            }
        }
        self.bed_arc = Arc::from(new_bed);
    }

    pub fn init_fill(&mut self, fill: ShallowWaterInitialFill3d) {
        let n = self.resolution as usize;
        let dx = self.size.x / n as f32;
        let dz = self.size.y / n as f32;
        for iz in 0..n {
            for ix in 0..n {
                let idx = iz * n + ix;
                let b = self.bed_arc[idx];
                let h = if b > 1.0e4 {
                    0.0
                } else {
                    match fill {
                        ShallowWaterInitialFill3d::Dry => 0.0,
                        ShallowWaterInitialFill3d::UniformStage { stage_y } => {
                            (stage_y - b).max(0.0)
                        }
                        ShallowWaterInitialFill3d::UniformDepth { depth } => depth.max(0.0),
                        ShallowWaterInitialFill3d::DamSplit {
                            split_axis_x,
                            split_local,
                            low_stage_y,
                            high_stage_y,
                        } => {
                            let lx = ((ix as f32 + 0.5) / n as f32 - 0.5) * dx * n as f32;
                            let lz = ((iz as f32 + 0.5) / n as f32 - 0.5) * dz * n as f32;
                            let coord = if split_axis_x { lx } else { lz };
                            let stage = if coord < split_local {
                                high_stage_y
                            } else {
                                low_stage_y
                            };
                            (stage - b).max(0.0)
                        }
                    }
                };
                self.state[idx] = [h, 0.0, 0.0, 0.0];
            }
        }
    }

    /// Computes 2D CFL-safe substep count in `1..=8` (clamping `dt_sub <= dt_cfl` when capped)
    /// and advances the simulation with positivity-preserving conservative fluxes (P1-3 / P1-6).
    pub fn step(&mut self, dt_frame: f32, sources: &[SweSourceCpu]) -> u32 {
        if !dt_frame.is_finite() || dt_frame <= 0.0 {
            return 0;
        }
        let dt_clamped = dt_frame.min(0.1);
        let n = self.resolution as usize;
        let dx = self.size.x / n as f32;
        let dz = self.size.y / n as f32;
        let g = self.gravity;
        let eps = self.dry_epsilon;

        let prepared_sources: Vec<(Vec2, f32, f32, Vec2, f32, f32)> = sources
            .iter()
            .filter_map(|src| {
                if !src.local_xz.is_finite()
                    || !src.radius.is_finite()
                    || !src.flow_rate_m3_s.is_finite()
                    || !src.velocity_hint.is_finite()
                    || !src.foam_injection.is_finite()
                    || src.radius <= 0.0
                    || src.flow_rate_m3_s.abs() <= 1.0e-6
                {
                    return None;
                }
                let (eff_xz, eff_r, inv_w_area) = compute_source_kernel_norm(
                    &self.bed_arc,
                    self.resolution,
                    self.size,
                    src.local_xz,
                    src.radius,
                );
                if inv_w_area <= 0.0 {
                    return None;
                }
                let vel = {
                    let s = src.velocity_hint.length();
                    if s > MAX_SWE_VELOCITY {
                        src.velocity_hint * (MAX_SWE_VELOCITY / s)
                    } else {
                        src.velocity_hint
                    }
                };
                Some((
                    eff_xz,
                    eff_r,
                    src.flow_rate_m3_s.clamp(-2_000.0, 2_000.0),
                    vel,
                    src.foam_injection.clamp(0.0, 4.0),
                    inv_w_area,
                ))
            })
            .collect();

        let source_hints: Vec<(f32, Vec2, f32)> = prepared_sources
            .iter()
            .map(|&(_, _, flow, vel, _, inv)| (flow, vel, inv))
            .collect();
        let mut max_speed = compute_cfl_speed_floor(
            &self.bed_arc,
            self.resolution,
            self.boundary_mode,
            g,
            dt_clamped,
            &source_hints,
        );
        for &s in &self.state {
            if s[0] > eps && s[0].is_finite() {
                let u = desingularize_vel(s[0], Vec2::new(s[1], s[2]), eps);
                let c = (g * s[0]).sqrt();
                max_speed = max_speed.max(u.x.abs().max(u.y.abs()) + c);
            }
        }
        // P1-3: 2D CFL (factor 2.0 for X + Z operator sum) and strict dt_sub <= dt_cfl clamp.
        let dt_cfl = 0.40 * dx.min(dz) / (2.0 * max_speed.max(0.25));
        let substeps = ((dt_clamped / dt_cfl.max(1.0e-6)).ceil() as u32).clamp(1, 8);
        let dt = (dt_clamped / substeps as f32).min(dt_cfl);
        for _ in 0..substeps {
            self.step_substep_prepared(dt, &prepared_sources);
        }
        substeps
    }

    /// Executes a single Audusse/Rusanov substep of duration `dt` with face-conservative
    /// positivity flux limiting and exact discrete-normalized source injection.
    pub fn step_substep(&mut self, dt: f32, sources: &[SweSourceCpu]) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let prepared: Vec<(Vec2, f32, f32, Vec2, f32, f32)> = sources
            .iter()
            .filter_map(|src| {
                if !src.local_xz.is_finite()
                    || !src.radius.is_finite()
                    || !src.flow_rate_m3_s.is_finite()
                    || !src.velocity_hint.is_finite()
                    || !src.foam_injection.is_finite()
                    || src.radius <= 0.0
                    || src.flow_rate_m3_s.abs() <= 1.0e-6
                {
                    return None;
                }
                let (eff_xz, eff_r, inv_w_area) = compute_source_kernel_norm(
                    &self.bed_arc,
                    self.resolution,
                    self.size,
                    src.local_xz,
                    src.radius,
                );
                (inv_w_area > 0.0).then_some((
                    eff_xz,
                    eff_r,
                    src.flow_rate_m3_s.clamp(-2_000.0, 2_000.0),
                    src.velocity_hint,
                    src.foam_injection.clamp(0.0, 4.0),
                    inv_w_area,
                ))
            })
            .collect();
        self.step_substep_prepared(dt, &prepared);
    }

    fn step_substep_prepared(&mut self, dt: f32, sources: &[(Vec2, f32, f32, Vec2, f32, f32)]) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let n = self.resolution as usize;
        let dx = self.size.x / n as f32;
        let dz = self.size.y / n as f32;
        let inv_dx = dt / dx;
        let inv_dz = dt / dz;
        let g = self.gravity;
        let eps = self.dry_epsilon;
        let manning = self.manning_n;
        let resolution = self.resolution;
        let boundary_mode = self.boundary_mode;

        // Reuse resident scratch buffers across substeps and frames (zero per-substep heap churn).
        if self.scratch.len() != n * n {
            self.scratch.resize(n * n, [0.0; 4]);
        }
        if self.fx_faces.len() != n * (n + 1) {
            self.fx_faces.resize(n * (n + 1), FaceFlux::default());
        }
        if self.fz_faces.len() != (n + 1) * n {
            self.fz_faces.resize((n + 1) * n, FaceFlux::default());
        }
        if self.theta.len() != n * n {
            self.theta.resize(n * n, 1.0);
        }

        // Precompute all interface fluxes once so face-symmetric positivity scaling is strictly
        // mass-conserving (exact same flux leaves cell L and enters cell R) (P1-3).
        let state = &self.state;
        let bed = self.bed_arc.as_ref();
        let fx_faces = &mut self.fx_faces;
        let fz_faces = &mut self.fz_faces;
        let theta = &mut self.theta;

        for iz in 0..n {
            for ix in 0..=n {
                let l = if ix == 0 {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (-1, iz as isize),
                        (0, iz),
                        true,
                    )
                } else {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (ix as isize - 1, iz as isize),
                        (ix - 1, iz),
                        true,
                    )
                };
                let r = if ix == n {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (n as isize, iz as isize),
                        (n - 1, iz),
                        true,
                    )
                } else {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (ix as isize, iz as isize),
                        (ix, iz),
                        true,
                    )
                };
                fx_faces[iz * (n + 1) + ix] = rusanov_interface(l, r, g, eps);
            }
        }
        for iz in 0..=n {
            for ix in 0..n {
                let s = if iz == 0 {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (ix as isize, -1),
                        (ix, 0),
                        false,
                    )
                } else {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (ix as isize, iz as isize - 1),
                        (ix, iz - 1),
                        false,
                    )
                };
                let nn = if iz == n {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (ix as isize, n as isize),
                        (ix, n - 1),
                        false,
                    )
                } else {
                    load_cell_or_ghost_slice(
                        state,
                        bed,
                        resolution,
                        boundary_mode,
                        (ix as isize, iz as isize),
                        (ix, iz),
                        false,
                    )
                };
                let s_z = [s[0], s[2], s[1], s[3], s[4]];
                let n_z = [nn[0], nn[2], nn[1], nn[3], nn[4]];
                fz_faces[iz * n + ix] = rusanov_interface(s_z, n_z, g, eps);
            }
        }

        // Compute cell-level positivity scaling theta_i in [0, 1] ensuring h_new >= 0 strictly.
        for iz in 0..n {
            for ix in 0..n {
                let idx = iz * n + ix;
                if bed[idx] > 1.0e4 {
                    theta[idx] = 0.0;
                    continue;
                }
                let h = state[idx][0].max(0.0);
                let fx_w = fx_faces[iz * (n + 1) + ix].f_h;
                let fx_e = fx_faces[iz * (n + 1) + ix + 1].f_h;
                let fz_s = fz_faces[iz * n + ix].f_h;
                let fz_n = fz_faces[(iz + 1) * n + ix].f_h;
                let out_mass = inv_dx * (fx_e.max(0.0) + (-fx_w).max(0.0))
                    + inv_dz * (fz_n.max(0.0) + (-fz_s).max(0.0));
                theta[idx] = if out_mass > h {
                    (h / out_mass.max(1.0e-12)).clamp(0.0, 1.0)
                } else {
                    1.0
                };
            }
        }
        // Apply conservative face-donor scaling so outgoing flux == neighbor incoming flux.
        for iz in 0..n {
            for ix in 0..=n {
                let f = &mut fx_faces[iz * (n + 1) + ix];
                let scale = if f.f_h >= 0.0 {
                    if ix > 0 {
                        theta[iz * n + (ix - 1)]
                    } else {
                        1.0
                    }
                } else if ix < n {
                    theta[iz * n + ix]
                } else {
                    1.0
                };
                f.f_h *= scale;
                f.f_foam *= scale;
            }
        }
        for iz in 0..=n {
            for ix in 0..n {
                let f = &mut fz_faces[iz * n + ix];
                let scale = if f.f_h >= 0.0 {
                    if iz > 0 {
                        theta[(iz - 1) * n + ix]
                    } else {
                        1.0
                    }
                } else if iz < n {
                    theta[iz * n + ix]
                } else {
                    1.0
                };
                f.f_h *= scale;
                f.f_foam *= scale;
            }
        }

        let scratch = &mut self.scratch;
        for iz in 0..n {
            for ix in 0..n {
                let idx = iz * n + ix;
                if bed[idx] > 1.0e4 {
                    scratch[idx] = [0.0; 4];
                    continue;
                }
                let c = state[idx];
                let fx_w = fx_faces[iz * (n + 1) + ix];
                let fx_e = fx_faces[iz * (n + 1) + ix + 1];
                let fz_s = fz_faces[iz * n + ix];
                let fz_n = fz_faces[(iz + 1) * n + ix];

                let mut h_new =
                    (c[0] - inv_dx * (fx_e.f_h - fx_w.f_h) - inv_dz * (fz_n.f_h - fz_s.f_h))
                        .max(0.0);
                let src_x =
                    0.5 * g * (fx_e.h_star_l * fx_e.h_star_l - fx_w.h_star_r * fx_w.h_star_r);
                let src_z =
                    0.5 * g * (fz_n.h_star_l * fz_n.h_star_l - fz_s.h_star_r * fz_s.h_star_r);
                let mut qx_new = c[1]
                    - inv_dx * (fx_e.f_qn - fx_w.f_qn - src_x)
                    - inv_dz * (fz_n.f_qt - fz_s.f_qt);
                let mut qz_new = c[2]
                    - inv_dx * (fx_e.f_qt - fx_w.f_qt)
                    - inv_dz * (fz_n.f_qn - fz_s.f_qn - src_z);

                let mut foam_src = 0.0_f32;
                if !sources.is_empty() {
                    let local_xz = Vec2::new(
                        ((ix as f32 + 0.5) / n as f32 - 0.5) * self.size.x,
                        ((iz as f32 + 0.5) / n as f32 - 0.5) * self.size.y,
                    );
                    for &(src_xz, r, flow_rate, vel_hint, foam_inj, inv_w_area) in sources {
                        let r2 = r * r;
                        let d2 = local_xz.distance_squared(src_xz);
                        if d2 <= r2 {
                            let t = ((d2 - 0.5 * r2) / (0.5 * r2).max(1.0e-12)).clamp(0.0, 1.0);
                            let weight = 1.0 - t * t * (3.0 - 2.0 * t);
                            let applied_dh = flow_rate * inv_w_area * weight * dt;
                            h_new = (h_new + applied_dh).max(0.0);
                            if applied_dh > 0.0 {
                                qx_new += applied_dh * vel_hint.x;
                                qz_new += applied_dh * vel_hint.y;
                                foam_src = foam_src.max(foam_inj * weight);
                            }
                        }
                    }
                }

                if h_new <= eps {
                    scratch[idx] = [h_new.max(0.0), 0.0, 0.0, 0.0];
                    continue;
                }

                let v_new = desingularize_vel(h_new, Vec2::new(qx_new, qz_new), eps);
                let speed = v_new.length();
                let cf = g * manning * manning / h_new.powf(4.0 / 3.0).max(1.0e-4);
                let fric_inv = 1.0 / (1.0 + dt * cf * speed);
                qx_new *= fric_inv;
                qz_new *= fric_inv;

                let v_final = desingularize_vel(h_new, Vec2::new(qx_new, qz_new), eps);
                qx_new = h_new * v_final.x;
                qz_new = h_new * v_final.y;

                let froude = v_final.length() / (g * h_new).sqrt().max(0.05);
                let t = ((froude - 0.85) / 0.80).clamp(0.0, 1.0);
                let jump_foam = t * t * (3.0 - 2.0 * t) * 0.85;
                let foam_h = c[3] * c[0]
                    - inv_dx * (fx_e.f_foam - fx_w.f_foam)
                    - inv_dz * (fz_n.f_foam - fz_s.f_foam);
                let advected_foam = (foam_h / h_new.max(eps)).clamp(0.0, 1.0) * (-dt * 0.65).exp();
                let foam_new = advected_foam.max(jump_foam).max(foam_src).clamp(0.0, 1.0);

                scratch[idx] = [h_new, qx_new, qz_new, foam_new];
            }
        }
        std::mem::swap(&mut self.state, &mut self.scratch);
    }

    #[must_use]
    pub fn total_volume(&self) -> f64 {
        let cell_area = f64::from(self.size.x / self.resolution as f32)
            * f64::from(self.size.y / self.resolution as f32);
        self.state
            .iter()
            .map(|s| f64::from(s[0].max(0.0)))
            .sum::<f64>()
            * cell_area
    }

    #[must_use]
    pub fn snapshot(
        &self,
        world_from_local: Affine3A,
        origin_offset: [f64; 3],
        render_layers: RenderLayers,
    ) -> HydrologyShallowWater3d {
        HydrologyShallowWater3d {
            world_from_local,
            local_from_world: world_from_local.inverse(),
            origin_offset,
            size: self.size,
            resolution: self.resolution,
            dry_epsilon: self.dry_epsilon,
            render_layers,
            bed: Arc::clone(&self.bed_arc),
            state: Arc::from(self.state.as_slice()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audusse_lake_at_rest_over_steep_bump_and_dry_island_is_exact() {
        let n = 48u32;
        let mut bed = vec![0.0_f32; (n * n) as usize];
        // Steep submerged hill + dry island rising above the stage y = 1.5 m.
        for iz in 0..n as usize {
            for ix in 0..n as usize {
                let x = (ix as f32 + 0.5) / n as f32 - 0.5;
                let z = (iz as f32 + 0.5) / n as f32 - 0.5;
                let r1 = (x + 0.18).hypot(z);
                let r2 = (x - 0.22).hypot(z - 0.1);
                let submerged_hill = 1.1 * (-r1 * r1 * 45.0).exp();
                let dry_island = 2.4 * (-r2 * r2 * 60.0).exp();
                bed[iz * n as usize + ix] = submerged_hill + dry_island;
            }
        }
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(24.0),
            resolution: n,
            initial_fill: ShallowWaterInitialFill3d::UniformStage { stage_y: 1.5 },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, bed);
        for _ in 0..500 {
            solver.step_substep(0.015, &[]);
        }
        let mut max_stage_err = 0.0_f32;
        let mut max_vel = 0.0_f32;
        for (idx, &s) in solver.state.iter().enumerate() {
            assert!(s.iter().all(|v| v.is_finite()), "non-finite cell {idx}");
            if s[0] > domain.dry_epsilon {
                let stage = solver.bed()[idx] + s[0];
                max_stage_err = max_stage_err.max((stage - 1.5).abs());
                let v = Vec2::new(s[1] / s[0], s[2] / s[0]).length();
                max_vel = max_vel.max(v);
            }
        }
        assert!(
            max_stage_err < 1.0e-5,
            "lake-at-rest stage drift too high: {max_stage_err}"
        );
        assert!(
            max_vel < 1.0e-5,
            "lake-at-rest spurious velocity: {max_vel}"
        );
    }

    #[test]
    fn swe_closed_basin_conserves_mass_over_1000_steps() {
        let n = 32u32;
        let bed = vec![0.0_f32; (n * n) as usize];
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(16.0),
            resolution: n,
            initial_fill: ShallowWaterInitialFill3d::DamSplit {
                split_axis_x: true,
                split_local: 0.0,
                low_stage_y: 0.4,
                high_stage_y: 2.2,
            },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, bed);
        let initial_vol = solver.total_volume();
        assert!(initial_vol > 100.0);
        for _ in 0..1000 {
            solver.step_substep(0.01, &[]);
        }
        let final_vol = solver.total_volume();
        let rel_err = (final_vol - initial_vol).abs() / initial_vol;
        assert!(
            rel_err < 1.0e-5,
            "mass conservation drifted: initial={initial_vol} final={final_vol} rel_err={rel_err}"
        );
    }

    #[test]
    fn swe_cfl_high_velocity_remains_finite_and_positive() {
        let n = 32u32;
        let mut bed = vec![0.0_f32; (n * n) as usize];
        for iz in 0..n as usize {
            for ix in 0..n as usize {
                bed[iz * n as usize + ix] = 0.4 * (ix as f32 * 0.4).sin() * (iz as f32 * 0.3).cos();
            }
        }
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(16.0),
            resolution: n,
            initial_fill: ShallowWaterInitialFill3d::DamSplit {
                split_axis_x: true,
                split_local: -2.0,
                low_stage_y: 0.0,
                high_stage_y: 12.0,
            },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, bed);
        for _ in 0..120 {
            let steps = solver.step(1.0 / 30.0, &[]);
            assert!((1..=8).contains(&steps));
        }
        for &s in &solver.state {
            assert!(s.iter().all(|v| v.is_finite()));
            assert!(s[0] >= 0.0);
        }
    }

    #[test]
    fn bed_bake_key_is_invariant_across_floating_origin_rebase() {
        // P1-7: non-integer coordinates (0.1 and 1.33456) shifted by -4096 with origin += 4096
        // must produce bit-identical f64 relative BedBakeKey (never wiping live waves!).
        let domain_pos = Vec3::new(0.1, 2.0, -50.25);
        let terrain_pos = Vec3::new(1.33456, 0.0, -60.75);
        let d_abs_before = affine_with_origin_f64(Affine3A::from_translation(domain_pos), [0.0; 3]);
        let t_abs_before =
            affine_with_origin_f64(Affine3A::from_translation(terrain_pos), [0.0; 3]);
        let key_before = compute_bed_bake_key(
            Vec2::splat(32.0),
            128,
            d_abs_before,
            &[(7, 1, t_abs_before)],
            &[],
        );
        // Shift both domain and terrain by a huge floating-origin rebase delta (with f64 origin update).
        let delta = [4096.0_f64, -128.0, 8192.0];
        let d_after_local = Vec3::new(
            (0.1_f64 - delta[0]) as f32,
            (2.0_f64 - delta[1]) as f32,
            (-50.25_f64 - delta[2]) as f32,
        );
        let t_after_local = Vec3::new(
            (1.33456_f64 - delta[0]) as f32,
            (0.0_f64 - delta[1]) as f32,
            (-60.75_f64 - delta[2]) as f32,
        );
        let d_abs_after = affine_with_origin_f64(Affine3A::from_translation(d_after_local), delta);
        let t_abs_after = affine_with_origin_f64(Affine3A::from_translation(t_after_local), delta);
        let key_after = compute_bed_bake_key(
            Vec2::splat(32.0),
            128,
            d_abs_after,
            &[(7, 1, t_abs_after)],
            &[],
        );
        assert_eq!(key_before, key_after);

        // P2-10: changing Hull wall_inset must change BedBakeKey!
        let mut h1 = nara_render_data_3d::HullProfile3d::default();
        let mut h2 = h1;
        h2.wall_inset = 0.45;
        let k1 = compute_bed_bake_key(
            Vec2::splat(32.0),
            128,
            d_abs_before,
            &[],
            &[(h1.as_exclusion(), AbsAffineF64::IDENTITY)],
        );
        let k2 = compute_bed_bake_key(
            Vec2::splat(32.0),
            128,
            d_abs_before,
            &[],
            &[(h2.as_exclusion(), AbsAffineF64::IDENTITY)],
        );
        assert_ne!(k1, k2, "Hull wall_inset change must invalidate BedBakeKey");
        h1.bow_power = 5.0;
        let k3 = compute_bed_bake_key(
            Vec2::splat(32.0),
            128,
            d_abs_before,
            &[],
            &[(h1.as_exclusion(), AbsAffineF64::IDENTITY)],
        );
        assert_ne!(k1, k3, "Hull bow_power change must invalidate BedBakeKey");
    }

    #[test]
    fn p1_3_small_domain_dam_break_preserves_positivity_and_exact_mass() {
        // Exact audit counterexample: flat bed, 0.5m x 0.5m, res=128, DamSplit h=2m vs dry, dt=1/60.
        let n = 128u32;
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(0.5),
            resolution: n,
            manning_n: 0.0,
            initial_fill: ShallowWaterInitialFill3d::DamSplit {
                split_axis_x: true,
                split_local: 0.0,
                low_stage_y: 0.0,
                high_stage_y: 2.0,
            },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, vec![0.0; (n * n) as usize]);
        let v0 = solver.total_volume();
        for _ in 0..20 {
            let steps = solver.step(1.0 / 60.0, &[]);
            assert!((1..=8).contains(&steps));
            for &s in &solver.state {
                assert!(s.iter().all(|v| v.is_finite()), "non-finite cell {s:?}");
                assert!(s[0] >= 0.0, "negative water depth: {}", s[0]);
            }
        }
        let v1 = solver.total_volume();
        let rel_err = (v1 - v0).abs() / v0.max(1e-9);
        assert!(
            rel_err < 1.0e-5,
            "spurious mass creation in closed small dam break: v0={v0} v1={v1} rel={rel_err}"
        );
    }

    #[test]
    fn p1_6_volume_and_drain_sources_conserve_exact_nominal_discharge() {
        // Audit counterexample: 32m domain, 128^2 grid, r=1.5m, nominal 2.0 m^3/s inflow & drain.
        let n = 128u32;
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(32.0),
            resolution: n,
            manning_n: 0.02,
            initial_fill: ShallowWaterInitialFill3d::UniformDepth { depth: 1.0 },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, vec![0.0; (n * n) as usize]);
        let v0 = solver.total_volume();
        let inflow = SweSourceCpu {
            local_xz: Vec2::ZERO,
            radius: 1.5,
            flow_rate_m3_s: 2.0,
            velocity_hint: Vec2::ZERO,
            foam_injection: 0.5,
        };
        let dt = 1.0 / 60.0;
        let frames = 30usize;
        for _ in 0..frames {
            solver.step(dt, &[inflow]);
        }
        let v_in = solver.total_volume();
        let expected_in = 2.0 * f64::from(dt) * frames as f64;
        let actual_in = v_in - v0;
        assert!(
            (actual_in - expected_in).abs() / expected_in < 1.0e-3,
            "inflow non-conservative: actual={actual_in} expected={expected_in}"
        );

        // Drain exact same amount back out.
        let drain = SweSourceCpu {
            flow_rate_m3_s: -2.0,
            ..inflow
        };
        for _ in 0..frames {
            solver.step(dt, &[drain]);
        }
        let v_out = solver.total_volume();
        assert!(
            (v_out - v0).abs() / expected_in < 1.0e-3,
            "drain non-conservative: v0={v0} v_out={v_out}"
        );

        // Sub-texel radius (0.05m << dx=0.25m) must snap to nearest valid cell and inject exact volume!
        let tiny = SweSourceCpu {
            local_xz: Vec2::new(0.125, 0.125),
            radius: 0.05,
            flow_rate_m3_s: 1.0,
            velocity_hint: Vec2::ZERO,
            foam_injection: 0.2,
        };
        let v_pre_tiny = solver.total_volume();
        for _ in 0..10 {
            solver.step(dt, &[tiny]);
        }
        let expected_tiny = 1.0 * f64::from(dt) * 10.0;
        let actual_tiny = solver.total_volume() - v_pre_tiny;
        assert!(
            (actual_tiny - expected_tiny).abs() / expected_tiny < 1.0e-2,
            "sub-texel source missed grid: actual={actual_tiny} expected={expected_tiny}"
        );
    }

    #[test]
    fn p2_8_and_p2_9_live_param_sync_bed_preservation_and_nan_rejection() {
        let n = 32u32;
        let mut domain = ShallowWaterDomain3d {
            size: Vec2::splat(16.0),
            resolution: n,
            initial_fill: ShallowWaterInitialFill3d::UniformDepth {
                depth: f32::INFINITY,
            },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        // P2-9: infinite UniformDepth sanitizes cleanly to Dry (zero NaN/Inf).
        let solver = ShallowWaterCpuSolver::new(&domain, n, vec![0.0; (n * n) as usize]);
        assert!(solver.state.iter().all(|s| s.iter().all(|v| v.is_finite())));
        assert_eq!(solver.total_volume(), 0.0);

        // Inject a wave, update bed & mutable params without resetting live water!
        domain.initial_fill = ShallowWaterInitialFill3d::UniformDepth { depth: 1.0 };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, vec![0.0; (n * n) as usize]);
        let bad_src = SweSourceCpu {
            local_xz: Vec2::ZERO,
            radius: 1.0,
            flow_rate_m3_s: 2.0,
            velocity_hint: Vec2::new(f32::NAN, 0.0),
            foam_injection: 0.5,
        };
        solver.step(1.0 / 30.0, &[bad_src]);
        assert!(solver.state.iter().all(|s| s.iter().all(|v| v.is_finite())));
        let vol_before = solver.total_volume();

        // P2-8 + P1-7: sync boundary & gravity and update bed without losing water volume.
        domain.boundary_mode = ShallowWaterBoundary3d::OpenOutflow;
        domain.gravity = 15.0;
        solver.sync_params(&domain);
        assert_eq!(solver.boundary_mode, ShallowWaterBoundary3d::OpenOutflow);
        assert_eq!(solver.gravity, 15.0);
        let mut new_bed = vec![0.05_f32; (n * n) as usize];
        new_bed[0] = BED_BARRIER_HEIGHT;
        solver.update_bed_preserving_state(new_bed);
        assert_eq!(solver.state[0][0], 0.0);
        assert!(solver.total_volume() > vol_before * 0.95);
    }

    #[test]
    fn spillway_domain_transports_floater_downstream_through_hydrology_field() {
        use nara_render_data_3d::{HydrologyField3d, WaterSurfaceQuery};

        let n = 32u32;
        let mut bed = vec![0.0_f32; (n * n) as usize];
        // Sloped spillway descending along +X (2.0 m drop across 16 m).
        for iz in 0..n as usize {
            for ix in 0..n as usize {
                let frac = ix as f32 / (n - 1) as f32;
                bed[iz * n as usize + ix] = 2.0 * (1.0 - frac);
            }
        }
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(16.0),
            resolution: n,
            manning_n: 0.015,
            initial_fill: ShallowWaterInitialFill3d::UniformDepth { depth: 0.8 },
            boundary_mode: ShallowWaterBoundary3d::OpenOutflow,
            cpu_simulation: true,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, bed);
        let inflow = SweSourceCpu {
            local_xz: Vec2::new(-6.0, 0.0),
            radius: 2.0,
            flow_rate_m3_s: 12.0,
            velocity_hint: Vec2::new(3.0, 0.0),
            foam_injection: 0.5,
        };
        for _ in 0..60 {
            solver.step(1.0 / 30.0, &[inflow]);
        }
        let mut field = HydrologyField3d::default();
        field.set_shallow_domains([solver.snapshot(
            Affine3A::IDENTITY,
            [0.0; 3],
            RenderLayers::DEFAULT,
        )]);
        // Integrate a buoyant tracer particle advected by HydrologyField3d::sample_water.
        let mut pos = [-3.0_f64, 1.5, 0.0];
        let start_x = pos[0];
        for _ in 0..60 {
            let sample = field.sample_water(pos).expect("wet spillway");
            assert!(
                sample.velocity.x > 0.5,
                "expected positive downstream velocity, got {:?}",
                sample.velocity
            );
            pos[0] += f64::from(sample.velocity.x) * (1.0 / 30.0);
            pos[1] = sample.surface_y;
        }
        assert!(
            pos[0] > start_x + 2.0,
            "floater failed to transport downstream: start={start_x} end={}",
            pos[0]
        );
    }

    #[test]
    fn dt_zero_preserves_fluid_state_and_gpu_two_pass_theta_conserves_mass() {
        // 10B-1: Verify dt == 0.0 preserves fluid state untouched on CPU and in exact CPU mirror
        // of shallow_water_swe.wesl's two-pass (compute_theta -> step_swe) conservative limiter.
        let n = 16usize;
        let mut bed = vec![0.0_f32; n * n];
        // Include a solid sentinel obstacle cell (> 1e4).
        bed[0] = BED_BARRIER_HEIGHT;
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(0.5),
            resolution: n as u32,
            manning_n: 0.0,
            initial_fill: ShallowWaterInitialFill3d::DamSplit {
                split_axis_x: true,
                split_local: 0.0,
                low_stage_y: 0.0,
                high_stage_y: 2.0,
            },
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n as u32, bed.clone());
        // Seed non-zero foam on the wet side to verify foam flux scaling parity.
        for s in &mut solver.state {
            if s[0] > 0.0 {
                s[3] = 0.75;
            }
        }
        solver.step_substep(0.002, &[]);
        let before_zero = solver.state.clone();
        assert_eq!(solver.step(0.0, &[]), 0);
        assert_eq!(solver.state, before_zero, "step(0.0) must preserve state");
        solver.step_substep(0.0, &[]);
        assert_eq!(
            solver.state, before_zero,
            "step_substep(0.0) must preserve state"
        );

        // Exact mirror of shallow_water_swe.wesl::compute_theta + step_swe using an oversized dt
        // that deliberately triggers theta < 1.0 on wet-dry shock cells.
        let dx = domain.size.x / n as f32;
        let dz = domain.size.y / n as f32;
        let dt = 0.015_f32; // Deliberately aggressive to trigger theta < 1.0!
        let inv_dx = dt / dx;
        let inv_dz = dt / dz;
        let g = solver.gravity;
        let eps = solver.dry_epsilon;

        let gpu_step = |state: &[[f32; 4]], dt_sub: f32| -> (Vec<[f32; 4]>, f32) {
            let mut theta_tex = vec![1.0_f32; n * n];
            let mut min_theta = 1.0_f32;
            // Pass 1: compute_theta
            for iz in 0..n {
                for ix in 0..n {
                    let idx = iz * n + ix;
                    let c = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize, iz as isize),
                        (ix, iz),
                        true,
                    );
                    if c[4] > 1.0e4 {
                        theta_tex[idx] = 0.0;
                        continue;
                    }
                    if dt_sub <= 0.0 {
                        theta_tex[idx] = 1.0;
                        continue;
                    }
                    let w = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize - 1, iz as isize),
                        (ix, iz),
                        true,
                    );
                    let e = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize + 1, iz as isize),
                        (ix, iz),
                        true,
                    );
                    let s = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize, iz as isize - 1),
                        (ix, iz),
                        false,
                    );
                    let nn = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize, iz as isize + 1),
                        (ix, iz),
                        false,
                    );
                    let fx_e = rusanov_interface(c, e, g, eps);
                    let fx_w = rusanov_interface(w, c, g, eps);
                    let fz_n = rusanov_interface(
                        [c[0], c[2], c[1], c[3], c[4]],
                        [nn[0], nn[2], nn[1], nn[3], nn[4]],
                        g,
                        eps,
                    );
                    let fz_s = rusanov_interface(
                        [s[0], s[2], s[1], s[3], s[4]],
                        [c[0], c[2], c[1], c[3], c[4]],
                        g,
                        eps,
                    );
                    let out_mass = (dt_sub / dx) * (fx_e.f_h.max(0.0) + (-fx_w.f_h).max(0.0))
                        + (dt_sub / dz) * (fz_n.f_h.max(0.0) + (-fz_s.f_h).max(0.0));
                    let h = c[0].max(0.0);
                    let th = if out_mass > h {
                        (h / out_mass.max(1.0e-12)).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    theta_tex[idx] = th;
                    min_theta = min_theta.min(th);
                }
            }
            // Pass 2: step_swe
            let load_theta = |ix: isize, iz: isize| -> f32 {
                if ix >= 0 && ix < n as isize && iz >= 0 && iz < n as isize {
                    theta_tex[iz as usize * n + ix as usize]
                } else {
                    1.0
                }
            };
            let mut out = vec![[0.0_f32; 4]; n * n];
            for iz in 0..n {
                for ix in 0..n {
                    let idx = iz * n + ix;
                    let c = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize, iz as isize),
                        (ix, iz),
                        true,
                    );
                    if c[4] > 1.0e4 {
                        out[idx] = [0.0; 4];
                        continue;
                    }
                    if dt_sub <= 0.0 {
                        out[idx] = [c[0], c[1], c[2], c[3]];
                        continue;
                    }
                    let w = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize - 1, iz as isize),
                        (ix, iz),
                        true,
                    );
                    let e = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize + 1, iz as isize),
                        (ix, iz),
                        true,
                    );
                    let s = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize, iz as isize - 1),
                        (ix, iz),
                        false,
                    );
                    let nn = load_cell_or_ghost_slice(
                        state,
                        &bed,
                        n as u32,
                        domain.boundary_mode,
                        (ix as isize, iz as isize + 1),
                        (ix, iz),
                        false,
                    );
                    let fx_e = rusanov_interface(c, e, g, eps);
                    let fx_w = rusanov_interface(w, c, g, eps);
                    let fz_n = rusanov_interface(
                        [c[0], c[2], c[1], c[3], c[4]],
                        [nn[0], nn[2], nn[1], nn[3], nn[4]],
                        g,
                        eps,
                    );
                    let fz_s = rusanov_interface(
                        [s[0], s[2], s[1], s[3], s[4]],
                        [c[0], c[2], c[1], c[3], c[4]],
                        g,
                        eps,
                    );
                    let tc = load_theta(ix as isize, iz as isize);
                    let tw = load_theta(ix as isize - 1, iz as isize);
                    let te = load_theta(ix as isize + 1, iz as isize);
                    let ts = load_theta(ix as isize, iz as isize - 1);
                    let tn = load_theta(ix as isize, iz as isize + 1);
                    let se = if fx_e.f_h >= 0.0 { tc } else { te };
                    let sw = if fx_w.f_h >= 0.0 { tw } else { tc };
                    let sn = if fz_n.f_h >= 0.0 { tc } else { tn };
                    let ss = if fz_s.f_h >= 0.0 { ts } else { tc };
                    let h_new = (c[0]
                        - inv_dx * (fx_e.f_h * se - fx_w.f_h * sw)
                        - inv_dz * (fz_n.f_h * sn - fz_s.f_h * ss))
                        .max(0.0);
                    let foam_h = c[3] * c[0]
                        - inv_dx * (fx_e.f_foam * se - fx_w.f_foam * sw)
                        - inv_dz * (fz_n.f_foam * sn - fz_s.f_foam * ss);
                    let foam_new = if h_new <= eps {
                        0.0
                    } else {
                        (foam_h / h_new.max(eps)).clamp(0.0, 1.0) * (-dt_sub * 0.65).exp()
                    };
                    out[idx] = [h_new, c[1], c[2], foam_new];
                }
            }
            (out, min_theta)
        };

        // dt == 0.0 must preserve every non-obstacle cell bit-for-bit and keep obstacle at 0.
        let (paused, _) = gpu_step(&solver.state, 0.0);
        assert_eq!(paused[0], [0.0; 4]);
        assert_eq!(&paused[1..], &solver.state[1..]);

        // Aggressive dt triggers theta < 1.0 yet strictly conserves total mass and matches solver_cpu.
        let mass_before: f64 = solver.state.iter().map(|c| f64::from(c[0])).sum();
        let (gpu_next, min_theta) = gpu_step(&solver.state, dt);
        assert!(
            min_theta < 0.9,
            "test must exercise limiter (theta < 1.0), got min_theta={min_theta}"
        );
        let mass_after: f64 = gpu_next.iter().map(|c| f64::from(c[0])).sum();
        let rel_err = (mass_after - mass_before).abs() / mass_before.max(1e-9);
        assert!(
            rel_err < 1.0e-5,
            "symmetric donor-cell theta must conserve mass: before={mass_before} after={mass_after} rel={rel_err}"
        );
        solver.step_substep(dt, &[]);
        for idx in 0..(n * n) {
            assert!(
                (gpu_next[idx][0] - solver.state[idx][0]).abs() < 1.0e-5,
                "GPU two-pass theta depth diverged from CPU at cell {idx}: gpu={} cpu={}",
                gpu_next[idx][0],
                solver.state[idx][0]
            );
        }
    }

    #[test]
    fn solver_reuses_scratch_buffers_and_cached_bed_arc() {
        let n = 32u32;
        let domain = ShallowWaterDomain3d {
            size: Vec2::splat(16.0),
            resolution: n,
            initial_fill: ShallowWaterInitialFill3d::UniformDepth { depth: 1.0 },
            ..Default::default()
        };
        let mut solver = ShallowWaterCpuSolver::new(&domain, n, vec![0.0; (n * n) as usize]);
        let fx_ptr = solver.fx_faces.as_ptr();
        let fz_ptr = solver.fz_faces.as_ptr();
        let theta_ptr = solver.theta.as_ptr();
        for _ in 0..10 {
            solver.step_substep(0.01, &[]);
        }
        assert_eq!(solver.fx_faces.as_ptr(), fx_ptr);
        assert_eq!(solver.fz_faces.as_ptr(), fz_ptr);
        assert_eq!(solver.theta.as_ptr(), theta_ptr);

        let snap_a = solver.snapshot(Affine3A::IDENTITY, [0.0; 3], RenderLayers::DEFAULT);
        let snap_b = solver.snapshot(Affine3A::IDENTITY, [0.0; 3], RenderLayers::DEFAULT);
        assert!(
            Arc::ptr_eq(&snap_a.bed, &snap_b.bed),
            "unchanged bed must reuse cached Arc<[f32]>"
        );
        solver.update_bed_preserving_state(vec![0.1; (n * n) as usize]);
        let snap_c = solver.snapshot(Affine3A::IDENTITY, [0.0; 3], RenderLayers::DEFAULT);
        assert!(!Arc::ptr_eq(&snap_a.bed, &snap_c.bed));

        // set_bed keeps bed() and snapshot().bed atomically synchronized.
        solver.set_bed(vec![0.25; (n * n) as usize]);
        assert!((solver.bed()[0] - 0.25).abs() < 1e-6);
        let snap_d = solver.snapshot(Affine3A::IDENTITY, [0.0; 3], RenderLayers::DEFAULT);
        assert!((snap_d.bed[0] - 0.25).abs() < 1e-6);
        assert!(!Arc::ptr_eq(&snap_c.bed, &snap_d.bed));
    }

    #[test]
    fn compute_bed_bake_key_is_order_independent_for_terrains_and_barriers() {
        use nara_render_data_3d::WaterExclusionShape3d;

        let dom_abs = AbsAffineF64::IDENTITY;
        let t1 = (
            11u64,
            1u64,
            AbsAffineF64 {
                matrix3: Mat3::IDENTITY,
                translation: [3.0, 0.0, -4.0],
            },
        );
        let t2 = (
            22u64,
            2u64,
            AbsAffineF64 {
                matrix3: Mat3::IDENTITY,
                translation: [-5.0, 1.0, 2.0],
            },
        );
        let b1 = (
            WaterExclusion3d {
                shape: WaterExclusionShape3d::Box {
                    half_extents: Vec3::new(1.0, 2.0, 3.0),
                },
                ..Default::default()
            },
            AbsAffineF64 {
                matrix3: Mat3::IDENTITY,
                translation: [1.0, 0.0, 2.0],
            },
        );
        let b2 = (
            WaterExclusion3d {
                shape: WaterExclusionShape3d::Cylinder {
                    radius: 1.5,
                    half_height: 2.0,
                },
                ..Default::default()
            },
            AbsAffineF64 {
                matrix3: Mat3::IDENTITY,
                translation: [-2.0, 0.5, 4.0],
            },
        );
        let k_ab = compute_bed_bake_key(Vec2::splat(16.0), 32, dom_abs, &[t1, t2], &[b1, b2]);
        let k_ba = compute_bed_bake_key(Vec2::splat(16.0), 32, dom_abs, &[t2, t1], &[b2, b1]);
        assert_eq!(k_ab, k_ba);
    }
}
