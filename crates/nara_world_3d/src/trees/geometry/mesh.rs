use super::*;
use nara_asset::model::{AuxVertexStream3d, MeshAsset, MeshAttributes, MeshAuxVertex};
use nara_core::Vec4;
use nara_geometry_gen::{EllipsoidNormalProxy3d, MeshBuilder3d};

pub(in crate::trees) fn build(
    params: &TreeParams,
    skeleton: &BranchSkeleton,
    detail: Detail,
) -> Result<(MeshAsset, MeshBuilder3d), TreeGenerationError> {
    let mut tree = TreeBuilder {
        detail,
        bark: MeshBuilder::default(),
        height: params.height,
    };
    let branch_uv_phases = compute_branch_uv_phases(&skeleton.branches);
    // Growth emits primary limbs bottom to top, interleaved with their descendants.
    // Sample evenly between the first and last limb, including both endpoints.
    let budget = if params.species.is_needle() { 28 } else { 11 };
    let count = params.branch_count.min(budget);
    let intervals = (count - 1).max(1);
    let mut selected = (0..count)
        .map(|i| (i * (params.branch_count - 1) + intervals / 2) / intervals)
        .peekable();
    let mut primary = 0;
    for (branch_idx, &branch) in skeleton.branches.iter().enumerate() {
        if let Some(parent) = branch.parent {
            match detail.branches {
                BranchDetail::Full => {}
                BranchDetail::StrongForks => {
                    if parent != 0
                        && (skeleton.branches[parent].parent != Some(0)
                            || branch.radii.x < params.trunk_radius * 0.12)
                    {
                        continue;
                    }
                }
                BranchDetail::Primary => {
                    if parent != 0 {
                        continue;
                    }
                    let index = primary;
                    primary += 1;
                    if selected.next_if_eq(&index).is_none() {
                        continue;
                    }
                }
                BranchDetail::Trunk => continue,
            }
        }
        tree.tube(
            branch,
            branch.parent.is_none(),
            DeterministicRng::from_seed(branch.seed),
            branch_uv_phases[branch_idx],
        );
    }
    let bark = MeshBuilder3d::from_mesh(&tree.bark.finish()?)?.build()?;
    let mut canopy = MeshBuilder3d::new();
    let aspect = Crown::for_species(params.species).frond_aspect;
    let crown = fit_crown_ellipsoid(skeleton, params.height);
    for cluster in canopy_groups(skeleton, detail.groups).iter() {
        let mut part = MeshBuilder::default();
        part.cluster(cluster, detail.fronds, aspect, params.height, crown);
        let part = part.finish()?;
        let mut proxy = MeshBuilder3d::from_mesh(&part)?;
        proxy.transfer_normals_from_ellipsoids(
            &[
                crown,
                EllipsoidNormalProxy3d {
                    center: cluster.center,
                    radii: Vec3::splat(cluster.radius.max(0.05)),
                },
            ],
            0.88,
        )?;
        let proxy = proxy.build()?;
        let mut attributes = part.attributes().clone();
        let mut aux = part
            .aux()
            .expect("generated canopy auxiliary data")
            .to_vec();
        for (vertex, &normal) in aux
            .iter_mut()
            .zip(proxy.attributes().normals.as_ref().unwrap())
        {
            // Apply sky-dome lift strictly on the upper hemisphere (normal.y > 0.0) so no
            // lower-crown underside normal ever flips across zero or gains non-zero snow weight.
            let sky_bias = if normal.y > 0.0 {
                0.20 * smoothstep(0.0, 0.55, normal.y)
            } else {
                0.0
            };
            let lifted = (normal + Vec3::Y * sky_bias).normalize_or(normal);
            vertex.geo_normal = lifted.to_array();
            vertex.accumulation_weight = lifted.y.max(0.0);
        }
        // The shared fragment coverage hook reads UV1 in color, depth, and shadow passes.
        attributes.tex_coords_1 = Some(aux.iter().map(coverage_payload).collect());
        let mesh = MeshAsset::from_streams(
            part.positions().to_vec(),
            part.indices().clone(),
            attributes,
            part.topology(),
            part.submeshes().to_vec(),
        )?
        .with_aux(Some(aux))?;
        canopy.add_mesh(&mesh, nara_core::Affine3A::IDENTITY, cluster.part_flags)?;
    }
    Ok((bark, canopy))
}

#[derive(Clone, Copy)]
struct BranchUvPhase {
    v_start: f32,
    initial_ref: Vec3,
}

fn compute_branch_uv_phases(branches: &[TreeBranch]) -> Vec<BranchUvPhase> {
    let mut phases = Vec::with_capacity(branches.len());
    for &branch in branches {
        let axis0 = branch.velocity(0.0).normalize_or(branch.span.normalize());
        let phase = match branch.parent {
            None => BranchUvPhase {
                v_start: DeterministicRng::from_seed(branch.seed).next_f32_unit(),
                initial_ref: perpendicular(axis0),
            },
            Some(parent_idx) => {
                let parent = branches[parent_idx];
                let parent_phase: BranchUvPhase = phases[parent_idx];
                let t_attach = closest_branch_t(parent, branch.base);
                let parent_arc = branch_arc_length(parent, t_attach);
                let parent_axis = parent
                    .velocity(t_attach)
                    .normalize_or(parent.span.normalize());
                let projected = parent_axis - axis0 * parent_axis.dot(axis0);
                let initial_ref = if projected.length_squared() > 1e-6 {
                    projected.normalize()
                } else {
                    (parent_phase.initial_ref - axis0 * parent_phase.initial_ref.dot(axis0))
                        .normalize_or(perpendicular(axis0))
                };
                BranchUvPhase {
                    v_start: parent_phase.v_start + parent_arc / BARK_UV_TILE_METERS,
                    initial_ref,
                }
            }
        };
        phases.push(phase);
    }
    phases
}

fn closest_branch_t(branch: TreeBranch, target: Vec3) -> f32 {
    let samples = 32usize;
    let mut best_t = 0.0_f32;
    let mut best_d2 = f32::INFINITY;
    for i in 0..=samples {
        let t = i as f32 / samples as f32;
        let d2 = branch.point(t).distance_squared(target);
        if d2 < best_d2 {
            best_d2 = d2;
            best_t = t;
        }
    }
    let step = 1.0 / samples as f32;
    let mut lo = (best_t - step).max(0.0);
    let mut hi = (best_t + step).min(1.0);
    const INV_PHI: f32 = 0.618_034;
    for _ in 0..16 {
        let m1 = hi - INV_PHI * (hi - lo);
        let m2 = lo + INV_PHI * (hi - lo);
        if branch.point(m1).distance_squared(target) <= branch.point(m2).distance_squared(target) {
            hi = m2;
        } else {
            lo = m1;
        }
    }
    0.5 * (lo + hi)
}

fn branch_arc_length(branch: TreeBranch, t_end: f32) -> f32 {
    let t_end = t_end.clamp(0.0, 1.0);
    if t_end <= 0.0 {
        return 0.0;
    }
    let steps = 16usize;
    let mut len = 0.0_f32;
    let mut prev = branch.point(0.0);
    for i in 1..=steps {
        let t = t_end * (i as f32 / steps as f32);
        let cur = branch.point(t);
        len += cur.distance(prev);
        prev = cur;
    }
    len
}

fn transport_frame_step(prev_axis: Vec3, axis: Vec3, prev_tx: Vec3) -> (Vec3, Vec3) {
    let dot = prev_axis.dot(axis).clamp(-1.0, 1.0);
    let tx = if dot > 0.999_999 {
        prev_tx
    } else if dot < -0.999_999 {
        -prev_tx
    } else {
        let v = prev_axis.cross(axis);
        let vx_p = v.cross(prev_tx);
        prev_tx + vx_p + v.cross(vx_p) / (1.0 + dot)
    };
    let tx = (tx - axis * tx.dot(axis)).normalize_or(perpendicular(axis));
    let ty = axis.cross(tx).normalize();
    (tx, ty)
}

fn transport_frame_substepped(
    branch: TreeBranch,
    t0: f32,
    t1: f32,
    mut prev_axis: Vec3,
    mut tx: Vec3,
) -> (Vec3, Vec3, Vec3) {
    const SUBSTEPS: u32 = 4;
    let fallback = branch.span.normalize();
    let mut ty = prev_axis.cross(tx).normalize();
    for s in 1..=SUBSTEPS {
        let frac = s as f32 / SUBSTEPS as f32;
        let t = t0 + (t1 - t0) * frac;
        let axis = branch.velocity(t).normalize_or(fallback);
        (tx, ty) = transport_frame_step(prev_axis, axis, tx);
        prev_axis = axis;
    }
    (prev_axis, tx, ty)
}

/// Smoothly caps the effective tube radius below `MAX_CURVATURE_RADIUS_PRODUCT / kappa` so high-
/// curvature limbs (e.g. tight weeping willow hairpins) never fold inward or invert normals.
const MAX_CURVATURE_RADIUS_PRODUCT: f32 = 0.68;

fn smooth_cap_radius(r_raw: f32, kappa: f32) -> f32 {
    if kappa <= 1e-6 || r_raw <= 0.0 {
        return r_raw.max(0.0);
    }
    let ratio = (r_raw * kappa) / MAX_CURVATURE_RADIUS_PRODUCT;
    let r2 = ratio * ratio;
    r_raw / (1.0 + r2 * r2).sqrt().sqrt()
}

fn fit_crown_ellipsoid(skeleton: &BranchSkeleton, height: f32) -> EllipsoidNormalProxy3d {
    let (lo, hi) = skeleton.clusters.iter().fold(
        (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
        |(lo, hi), cluster| {
            let pad = Vec3::splat(cluster.radius.max(0.15));
            (lo.min(cluster.center - pad), hi.max(cluster.center + pad))
        },
    );
    if lo.x.is_finite() {
        let center = (lo + hi) * 0.5;
        let radii = ((hi - lo) * 0.5).max(Vec3::splat((height * 0.12).max(0.25)));
        EllipsoidNormalProxy3d { center, radii }
    } else {
        EllipsoidNormalProxy3d {
            center: Vec3::Y * height * 0.74,
            radii: Vec3::new(0.38, 0.43, 0.38) * height,
        }
    }
}

fn smoothstep(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

const UV1_Y_BIAS: f32 = 0.0625;
const UV1_Y_ACCUM_SCALE: f32 = 0.75;
const BARK_UV_TILE_METERS: f32 = 1.35;

fn coverage_payload(aux: &MeshAuxVertex) -> Vec2 {
    // The cluster is constant on each triangle; the fractional thickness can interpolate.
    // Bias uv1.y strictly inside [part + 0.0625, part + 0.8125] so perspective-correct
    // interpolation on lower-crown cards (accumulation_weight == 0) never underflows
    // across an integer part_flags boundary or wraps fract(uv1.y) to ~1.0.
    let cluster = (aux.cluster_id >> 20) as f32;
    Vec2::new(
        cluster + 0.25 + aux.thickness * 0.5,
        aux.part_flags as f32 + UV1_Y_BIAS + aux.accumulation_weight * UV1_Y_ACCUM_SCALE,
    )
}

struct TreeBuilder {
    detail: Detail,
    bark: MeshBuilder,
    height: f32,
}

impl TreeBuilder {
    fn tube(
        &mut self,
        branch: TreeBranch,
        trunk: bool,
        mut rng: DeterministicRng,
        uv_phase: BranchUvPhase,
    ) {
        let sides = self.detail.tube_sides;
        let steps = if trunk {
            self.detail.trunk_steps
        } else {
            self.detail.limb_steps
        };
        let first = self.bark.positions.len() as u32;
        let seed_turn = rng.next_f32_unit();
        let u_tiles = ((TAU * branch.radii.x) / BARK_UV_TILE_METERS)
            .round()
            .clamp(1.0, 4.0);
        let lobe_count = 4 + (branch.seed & 1) as usize;
        let mut lobe_turns = [0.0_f32; 5];
        let mut lobe_amps = [0.0_f32; 5];
        for k in 0..lobe_count {
            let base = (k as f32 + 0.5) / lobe_count as f32;
            lobe_turns[k] = (seed_turn + base + rng.range_f32(-0.045, 0.045)).rem_euclid(1.0);
            lobe_amps[k] = rng.range_f32(0.18, 0.30);
        }

        // Pure scalar surface radius evaluator (including curvature safety cap) so analytic
        // partial derivatives stay accurate at arbitrary heights and curvatures.
        let eval_radius = |u_wrap: f32, t: f32| -> (f32, f32, f32, f32, f32) {
            let vel = branch.velocity(t);
            let vel_len = vel.length().max(1e-5);
            let axis = vel / vel_len;
            let d_axis_dt = (branch.bend * 2.0 - axis * (branch.bend * 2.0).dot(axis)) / vel_len;
            let kappa = d_axis_dt.length() / vel_len;

            let (bell, buttress_env) = if trunk {
                let bell_base = (1.0 - smoothstep(0.0, 0.28, t)).max(0.0);
                let but_base = (1.0 - smoothstep(0.0, 0.25, t)).max(0.0);
                (0.36 * bell_base.powf(1.75), but_base.powf(1.5))
            } else {
                (0.0, 0.0)
            };

            let mut lobe_sum = 0.0_f32;
            if trunk && buttress_env > 0.0 {
                for k in 0..lobe_count {
                    let (_, ck) = sin_cos_turns((u_wrap - lobe_turns[k]).rem_euclid(1.0));
                    let w = (0.5 + 0.5 * ck).max(0.0);
                    if w > 1e-6 {
                        lobe_sum += lobe_amps[k] * w.powf(4.5);
                    }
                }
            }

            let (sf1, _) = sin_cos_turns(u_wrap * 3.0 + seed_turn + t * 0.35);
            let (sf2, _) = sin_cos_turns(u_wrap * 5.0 - seed_turn * 1.7 + t * 0.22);
            let flute = 0.045 * sf1 + 0.025 * sf2;
            let m = (1.0 + bell + buttress_env * lobe_sum + flute).max(0.25);
            let r_raw = branch.radius(t) * m;
            let r_eff = smooth_cap_radius(r_raw, kappa);
            (r_eff, buttress_env, lobe_sum, sf1, sf2)
        };

        let mut arc_length = 0.0_f32;
        let mut prev_center = branch.point(0.0);
        let mut prev_t = 0.0_f32;
        let mut axis = branch.velocity(0.0).normalize_or(branch.span.normalize());
        let mut tangent_x = (uv_phase.initial_ref - axis * uv_phase.initial_ref.dot(axis))
            .normalize_or(perpendicular(axis));
        let mut tangent_y = axis.cross(tangent_x).normalize();

        for row in 0..=steps {
            let s = row as f32 / steps as f32;
            let t = if trunk && steps >= 5 { s.powf(1.28) } else { s };
            let velocity = branch.velocity(t);
            let vel_len = velocity.length().max(1e-5);
            if row > 0 {
                (axis, tangent_x, tangent_y) =
                    transport_frame_substepped(branch, prev_t, t, axis, tangent_x);
                prev_t = t;
            }
            let center = branch.point(t);
            if row > 0 {
                arc_length += center.distance(prev_center);
                prev_center = center;
            }
            let v = uv_phase.v_start + arc_length / BARK_UV_TILE_METERS;
            let d_axis_dt = (branch.bend * 2.0 - axis * (branch.bend * 2.0).dot(axis)) / vel_len;
            let collar = if trunk {
                1.0 - smoothstep(0.0, 0.16, t)
            } else {
                0.0
            };

            const EPS_U: f32 = 1e-4;
            const EPS_T: f32 = 1e-4;
            let t_lo = (t - EPS_T).max(0.0);
            let t_hi = (t + EPS_T).min(1.0);
            let dt_span = (t_hi - t_lo).max(1e-6);

            for side in 0..=sides {
                let u = side as f32 / sides as f32;
                let u_wrap = u.rem_euclid(1.0);
                let (sin, cos) = sin_cos_turns(u_wrap);
                let outward = tangent_x * cos + tangent_y * sin;
                let t_phi = tangent_y * cos - tangent_x * sin;

                let (radius, buttress_env, lobe_sum, sf1, sf2) = eval_radius(u_wrap, t);
                let r_u_hi = eval_radius((u_wrap + EPS_U).rem_euclid(1.0), t).0;
                let r_u_lo = eval_radius((u_wrap - EPS_U).rem_euclid(1.0), t).0;
                let dr_du_over_tau = (r_u_hi - r_u_lo) / (2.0 * EPS_U * TAU);

                let r_t_hi = eval_radius(u_wrap, t_hi).0;
                let r_t_lo = eval_radius(u_wrap, t_lo).0;
                let dr_dt = (r_t_hi - r_t_lo) / dt_span;

                // Exact Bishop-frame parametric partial derivatives:
                // dP/du / TAU = (dr/du / TAU) * outward + radius * t_phi
                // dP/dt       = velocity + dr/dt * outward - (outward · dA/dt) * radius * axis
                let v_u = outward * dr_du_over_tau + t_phi * radius;
                let d_outward_dt = -axis * outward.dot(d_axis_dt);
                let v_t = velocity + outward * dr_dt + d_outward_dt * radius;

                let normal = v_u.cross(v_t).normalize_or(outward);
                let tangent = (v_u - normal * v_u.dot(normal)).normalize_or(perpendicular(normal));

                // Subtle flute shading + buttress crevice depth + earthy umber soil-collar grounding AO.
                let ridge_shade = 0.94 + 0.06 * (sf1 * 0.7 + sf2 * 0.3);
                let crevice = if trunk {
                    1.0 - 0.10 * buttress_env * (1.0 - (lobe_sum * 2.5).clamp(0.0, 1.0))
                } else {
                    1.0
                };
                let collar_tint = Vec3::ONE.lerp(Vec3::new(0.68, 0.64, 0.58), collar);
                let color = (collar_tint * (ridge_shade * crevice))
                    .clamp(Vec3::splat(0.30), Vec3::ONE)
                    .extend(1.0);

                self.bark.vertex(
                    center + outward * radius,
                    normal,
                    tangent.extend(1.0),
                    Vec2::new(u * u_tiles, v),
                    color,
                );
                self.bark.bark_aux(branch, normal, self.height, t);
            }
        }
        for row in 0..steps {
            for side in 0..sides {
                let a = first + row * (sides + 1) + side;
                let b = a + sides + 1;
                self.bark.indices.extend([[a, a + 1, b], [a + 1, b + 1, b]]);
            }
        }
        self.cap(branch, first + steps * (sides + 1), tangent_x, 1.0);
        if trunk {
            self.cap(branch, first, uv_phase.initial_ref, 0.0);
        }
    }

    fn cap(&mut self, branch: TreeBranch, rim: u32, reference: Vec3, t: f32) {
        let sides = self.detail.tube_sides;
        let axis = branch.velocity(t).normalize_or(branch.span.normalize());
        let tip = t > 0.0;
        let normal = if tip { axis } else { -axis };
        let center = self.bark.positions.len() as u32;
        let position = branch.point(t);
        let tangent = (reference - axis * reference.dot(axis)).normalize_or(perpendicular(axis));
        self.bark.vertex(
            position,
            normal,
            tangent.extend(1.0),
            Vec2::splat(0.5),
            Vec3::splat(0.85).extend(1.0),
        );
        self.bark.bark_aux(branch, normal, self.height, t);
        for side in 0..sides {
            let (sin, cos) = sin_cos_turns(side as f32 / sides as f32);
            let index = (rim + side) as usize;
            self.bark.vertex(
                self.bark.positions[index],
                normal,
                tangent.extend(1.0),
                Vec2::new(cos, if tip { sin } else { -sin }) * 0.5 + 0.5,
                self.bark.colors[index],
            );
            self.bark.bark_aux(branch, normal, self.height, t);
            let a = center + 1 + side;
            let b = center + 1 + (side + 1) % sides;
            self.bark
                .indices
                .push(if tip { [center, a, b] } else { [center, b, a] });
        }
    }
}

impl MeshBuilder {
    fn cluster(
        &mut self,
        cluster: &CanopyCluster,
        fronds: u32,
        aspect: f32,
        height: f32,
        crown: EllipsoidNormalProxy3d,
    ) {
        let &CanopyCluster {
            center,
            outward,
            radius,
            seed,
            ..
        } = cluster;
        let mut rng = DeterministicRng::from_seed(seed);
        let start = rng.next_f32_unit();
        for frond in 0..fronds {
            // Spread successive cards over the high 12 coverage bits. Card zero keeps the
            // parent ID and shared cards keep their thresholds across LODs and shadow proxies.
            let frond_cluster_id = cluster.cluster_id ^ frond.reverse_bits();
            let mut rng = rng.fork_u64(u64::from(frond));
            let card_tone = rng.range_f32(0.95, 1.04);
            // Flat, crossed cards keep the outer crown filled at grazing angles for LOD 2 / shadow.
            if fronds <= 3 {
                let horizontal = radial(start + frond as f32 * (0.5 / fronds as f32));
                self.frond(
                    Frond {
                        cluster_id: frond_cluster_id,
                        center: center + horizontal * (radius * 0.1),
                        outward: Vec3::Y,
                        normal: (horizontal + Vec3::Y * if frond == 0 { 1.1 } else { 0.18 })
                            .normalize(),
                        radius: radius * 1.13,
                        aspect: aspect.sqrt(),
                        card_tone,
                    },
                    cluster,
                    height,
                    crown,
                    true,
                );
                continue;
            }
            // Golden-angle Fibonacci spherical shell gives lush 3D volumetric puffs from every view
            // without edge-on razor slits or extra triangles.
            let y_fib = 1.0 - 2.0 * ((frond as f32 + 0.5) / fronds as f32);
            let r_xz = (1.0 - y_fib * y_fib).max(0.0).sqrt();
            let az = start + frond as f32 * 0.381_966_02 + rng.range_f32(-0.04, 0.04);
            let (sin_a, cos_a) = sin_cos_turns(az);
            let fib_dir = Vec3::new(cos_a * r_xz, y_fib, sin_a * r_xz);
            let spread = (fib_dir + outward * 0.32).normalize_or(fib_dir);
            let side_jitter =
                spread.cross(Vec3::Y).normalize_or(Vec3::X) * rng.range_f32(-0.28, 0.28);
            let normal = (spread * 1.12 + Vec3::Y * 0.36 + side_jitter).normalize_or(spread);
            let shell_dist = radius * rng.range_f32(0.20, 0.68);
            self.frond(
                Frond {
                    cluster_id: frond_cluster_id,
                    center: center + spread * shell_dist,
                    outward: spread,
                    normal,
                    radius: radius * rng.range_f32(0.76, 1.08),
                    aspect,
                    card_tone,
                },
                cluster,
                height,
                crown,
                false,
            );
        }
    }
}

struct Frond {
    cluster_id: u32,
    center: Vec3,
    outward: Vec3,
    normal: Vec3,
    radius: f32,
    aspect: f32,
    card_tone: f32,
}

#[derive(Default)]
struct MeshBuilder {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    tangents: Vec<Vec4>,
    uv: Vec<Vec2>,
    secondary_uv: Vec<Vec2>,
    aux: AuxVertexStream3d,
    colors: Vec<Vec4>,
    indices: Vec<[u32; 3]>,
}

impl MeshBuilder {
    fn vertex(&mut self, position: Vec3, normal: Vec3, tangent: Vec4, uv: Vec2, color: Vec4) {
        self.positions.push(position);
        self.normals.push(normal);
        self.tangents.push(tangent);
        self.uv.push(uv);
        self.colors.push(color.clamp(Vec4::ZERO, Vec4::ONE));
    }

    fn bark_aux(&mut self, branch: TreeBranch, normal: Vec3, height: f32, t: f32) {
        let position = self.positions.last().unwrap();
        let accumulation = normal.y.max(0.0);
        let aux = MeshAuxVertex {
            geo_normal: normal.to_array(),
            wind_bend_weight: (position.y / height).clamp(0.0, 1.0).powi(2),
            wind_tip_weight: if branch.parent.is_some() { t * t } else { 0.0 },
            wind_phase: (branch.cluster_id >> 8) as f32 * (1.0 / 16_777_216.0),
            accumulation_weight: accumulation,
            cluster_id: branch.cluster_id,
            part_flags: PART_BARK,
            ..Default::default()
        };
        self.secondary_uv.push(coverage_payload(&aux));
        self.aux.push(aux);
    }

    fn frond(
        &mut self,
        leaf: Frond,
        cluster: &CanopyCluster,
        height: f32,
        crown: EllipsoidNormalProxy3d,
        flat: bool,
    ) {
        let wind_phase = (cluster.cluster_id >> 8) as f32 * (1.0 / 16_777_216.0);
        let down = (leaf.outward * -1.0 + leaf.normal * leaf.outward.dot(leaf.normal))
            .normalize_or(perpendicular(leaf.normal));
        let across = down.cross(leaf.normal);
        let first = self.positions.len() as u32;
        let edges: &[f32] = if flat { &[-1., 1.] } else { &[-1., 0., 1.] };
        let inv_radii = Vec3::ONE / crown.radii.max(Vec3::splat(0.1));
        for &edge in edges {
            for length in [-1.0_f32, 1.0] {
                let dome = if flat {
                    0.0
                } else if edge == 0.0 {
                    0.30
                } else {
                    -0.08
                };
                let normal = if flat {
                    (leaf.normal + across * (edge * 0.24)).normalize_or(leaf.normal)
                } else {
                    (leaf.normal + across * (edge * 0.34) + down * (length * 0.22))
                        .normalize_or(leaf.normal)
                };
                let raw_tangent = down.cross(normal);
                let tangent = (raw_tangent - normal * raw_tangent.dot(normal))
                    .normalize_or(perpendicular(normal));
                let displacement =
                    across * (edge * leaf.aspect) + down * length + leaf.normal * dome;
                let position = leaf.center + displacement * leaf.radius;

                // Multi-scale volumetric AO: local cluster radial depth + whole-crown shell/height.
                let cluster_r =
                    (position.distance(cluster.center) / cluster.radius.max(0.05)).clamp(0.0, 1.4);
                let cluster_ao = 0.72 + 0.28 * smoothstep(0.12, 1.15, cluster_r);
                let rel_crown = (position - crown.center) * inv_radii;
                let crown_radial = rel_crown.length().clamp(0.0, 1.4);
                let crown_h = ((rel_crown.y + 1.0) * 0.5).clamp(0.0, 1.0);
                let radial_ao = 0.66 + 0.34 * smoothstep(0.15, 1.05, crown_radial);
                let height_ao = 0.64 + 0.36 * smoothstep(0.0, 0.95, crown_h);
                let vol_ao = (cluster_ao * (0.48 * radial_ao + 0.52 * height_ao)).clamp(0.42, 0.95);
                let warmth = smoothstep(0.46, 0.92, vol_ao);
                let chroma = Vec3::new(0.93, 0.97, 1.07).lerp(Vec3::new(1.06, 1.02, 0.93), warmth);
                let color = (chroma * (vol_ao * leaf.card_tone))
                    .clamp(Vec3::splat(0.32), Vec3::ONE)
                    .extend(1.0);

                self.vertex(
                    position,
                    normal,
                    tangent.extend(1.0),
                    Vec2::new(edge, length) * 0.5 + 0.5,
                    color,
                );
                let accumulation = normal.y.max(0.0);
                let shell_openness = smoothstep(0.28, 1.05, crown_radial * 0.65 + crown_h * 0.35);
                let thickness =
                    (0.72 - 0.38 * shell_openness - 0.20 * edge.abs()).clamp(0.10, 0.85);
                self.aux.push(MeshAuxVertex {
                    geo_normal: normal.to_array(),
                    thickness,
                    wind_bend_weight: (leaf.center.y / height).clamp(0.0, 1.0).powi(2),
                    wind_tip_weight: if flat && length > 0.0 {
                        0.45
                    } else {
                        0.45 + 0.55 * edge.abs()
                    },
                    wind_phase,
                    accumulation_weight: accumulation,
                    cluster_id: leaf.cluster_id,
                    part_flags: cluster.part_flags,
                });
            }
        }
        for panel in 0..(edges.len() as u32 - 1) {
            let a = first + 2 * panel;
            self.indices
                .extend([[a, a + 2, a + 1], [a + 1, a + 2, a + 3]]);
        }
    }

    fn finish(mut self) -> Result<MeshAsset, TreeGenerationError> {
        // Thin twig radii can disappear when added to the final f32 vertex positions.
        self.indices.retain(|triangle| {
            let [a, b, c] = triangle.map(|index| self.positions[index as usize]);
            (b - a).cross(c - a).length_squared() > 0.0
        });
        Ok(MeshAsset::new(
            self.positions,
            self.indices.into_flattened(),
            MeshAttributes {
                normals: Some(self.normals),
                tangents: Some(self.tangents),
                tex_coords_0: Some(self.uv),
                tex_coords_1: (!self.secondary_uv.is_empty()).then_some(self.secondary_uv),
                colors: Some(self.colors),
                ..Default::default()
            },
        )?
        .with_aux(Some(self.aux))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bishop_analytic_normal_matches_central_difference_surface_normal() {
        // Non-axis-aligned curved branch (including twisting 3D bend) plus Willow hairpin.
        let cases = [
            TreeBranch {
                parent: Some(0),
                cluster_id: 7,
                base: Vec3::new(0.2, 3.0, -0.4),
                span: Vec3::new(1.8, 2.2, 1.3),
                bend: Vec3::new(-0.9, -1.7, 0.8),
                radii: Vec2::new(0.18, 0.03),
                seed: 12345,
            },
            TreeBranch {
                parent: Some(0),
                cluster_id: 9,
                base: Vec3::new(0.0, 5.0, 0.0),
                span: Vec3::new(0.25, 2.8, 0.15),
                bend: Vec3::new(0.05, -2.3, -0.04),
                radii: Vec2::new(0.14, 0.025),
                seed: 42,
            },
        ];

        for branch in cases {
            let mut rng = DeterministicRng::from_seed(branch.seed);
            let seed_turn = rng.next_f32_unit();
            let axis0 = branch.velocity(0.0).normalize();
            let ref0 = perpendicular(axis0);

            let eval_frame = |t: f32| -> (Vec3, Vec3, Vec3) {
                let mut ax = axis0;
                let mut tx = ref0;
                let mut ty = ax.cross(tx).normalize();
                if t > 0.0 {
                    let steps = 64u32;
                    for s in 1..=steps {
                        let ts = t * (s as f32 / steps as f32);
                        let next_ax = branch.velocity(ts).normalize();
                        (tx, ty) = transport_frame_step(ax, next_ax, tx);
                        ax = next_ax;
                    }
                }
                (ax, tx, ty)
            };

            let eval_r = |u: f32, t: f32| -> f32 {
                let vel = branch.velocity(t);
                let vel_len = vel.length().max(1e-5);
                let ax = vel / vel_len;
                let d_ax = (branch.bend * 2.0 - ax * (branch.bend * 2.0).dot(ax)) / vel_len;
                let kappa = d_ax.length() / vel_len;
                let (sf1, _) = sin_cos_turns(u * 3.0 + seed_turn + t * 0.35);
                let (sf2, _) = sin_cos_turns(u * 5.0 - seed_turn * 1.7 + t * 0.22);
                let m = (1.0 + 0.045 * sf1 + 0.025 * sf2).max(0.25);
                smooth_cap_radius(branch.radius(t) * m, kappa)
            };

            let eval_pos = |u: f32, t: f32| -> Vec3 {
                let (_, tx, ty) = eval_frame(t);
                let (sin, cos) = sin_cos_turns(u.rem_euclid(1.0));
                let outward = tx * cos + ty * sin;
                branch.point(t) + outward * eval_r(u.rem_euclid(1.0), t)
            };

            const EPS: f32 = 1e-4;
            for ti in 1..=5 {
                let t = ti as f32 / 6.0;
                let vel = branch.velocity(t);
                let vel_len = vel.length();
                let (ax, tx, ty) = eval_frame(t);
                let d_ax = (branch.bend * 2.0 - ax * (branch.bend * 2.0).dot(ax)) / vel_len;
                for si in 0..8 {
                    let u = si as f32 / 8.0;
                    let (sin, cos) = sin_cos_turns(u);
                    let outward = tx * cos + ty * sin;
                    let t_phi = ty * cos - tx * sin;
                    let r = eval_r(u, t);
                    let dr_du_over_tau = (eval_r((u + EPS).rem_euclid(1.0), t)
                        - eval_r((u - EPS).rem_euclid(1.0), t))
                        / (2.0 * EPS * TAU);
                    let dr_dt = (eval_r(u, t + EPS) - eval_r(u, t - EPS)) / (2.0 * EPS);
                    let v_u = outward * dr_du_over_tau + t_phi * r;
                    let v_t = vel + outward * dr_dt + (-ax * outward.dot(d_ax)) * r;
                    let analytic = v_u.cross(v_t).normalize();

                    let fd_u = eval_pos(u + EPS, t) - eval_pos(u - EPS, t);
                    let fd_t = eval_pos(u, t + EPS) - eval_pos(u, t - EPS);
                    let central_diff = fd_u.cross(fd_t).normalize();

                    let agreement = analytic.dot(central_diff);
                    assert!(
                        agreement > 0.998,
                        "seed={} t={t:.2} u={u:.2}: analytic vs central-diff normal dot={agreement:.6}",
                        branch.seed
                    );
                    assert!(
                        analytic.dot(outward) > 0.0,
                        "seed={} t={t:.2} u={u:.2}: normal inverted dot={:.6}",
                        branch.seed,
                        analytic.dot(outward)
                    );
                }
            }
        }
    }
}
