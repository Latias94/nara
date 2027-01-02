use super::*;
use super::{
    chain::{CachedChainPose, ResolvedChain},
    space::{
        EPS, is_anisotropic_scale, perpendicular, pole_in_parent_space, target_in_parent_space,
    },
};
use afterpose::{
    Radians, Transform as AfterTransform,
    ik::{SoftenCurve, TwoBoneIkParams, apply_end_effector_rotation, apply_two_bone_ik},
};

pub(super) struct BendFrame {
    normal: Vec3,
    pub(super) chain: std::sync::Arc<ResolvedChain>,
    stretch: [f32; 2],
    pole_mode: Option<std::mem::Discriminant<IkPole3d>>,
}

pub(super) struct ResolvedTwoBone {
    pub(super) chain: std::sync::Arc<ResolvedChain>,
    pub(super) root: Entity,
    pub(super) mid: Entity,
    pub(super) tip: Entity,
    pub(super) target_entity: Option<Entity>,
    pub(super) pole_entity: Option<Entity>,
    pub(super) align_tip: bool,
    cache: Option<Box<CachedChainPose>>,
}

impl ResolvedTwoBone {
    pub(super) fn resolve(
        world: &World,
        owner: Entity,
        solver: TwoBoneIk3d,
    ) -> Result<Self, PoseConstraintStatus> {
        let root = solver
            .root
            .resolve(world, owner)
            .ok_or(PoseConstraintStatus::MissingJoint)?;
        let mid = solver
            .mid
            .resolve(world, owner)
            .ok_or(PoseConstraintStatus::MissingJoint)?;
        let tip = solver
            .tip
            .resolve(world, owner)
            .ok_or(PoseConstraintStatus::MissingJoint)?;
        let target_entity = match solver.target_entity {
            Some(entity) => Some(
                entity
                    .resolve(world, owner)
                    .ok_or(PoseConstraintStatus::UnresolvedTarget)?,
            ),
            None => None,
        };
        let pole_entity = match solver.pole {
            Some(IkPole3d::Entity(entity)) => entity.resolve(world, owner),
            _ => None,
        };
        if [root, mid, tip].into_iter().any(|e| {
            world.get::<Transform>(e).is_none() || world.get::<GlobalTransform>(e).is_none()
        }) {
            return Err(PoseConstraintStatus::MissingJoint);
        }
        let chain = ResolvedChain::resolve(world, &[root, mid, tip], false)?;
        Ok(Self {
            chain: chain.into(),
            root,
            mid,
            tip,
            target_entity,
            pole_entity,
            align_tip: solver.align_tip_rotation.is_some(),
            cache: None,
        })
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    owner: Entity,
    solver: &mut ResolvedTwoBone,
) -> Result<(), BevyError> {
    let Some(&live) = world.get::<TwoBoneIk3d>(owner) else {
        return Ok(());
    };
    let Some((root_local, _)) = joint(world, solver.root) else {
        return Ok(());
    };
    let Some((_, _)) = joint(world, solver.mid) else {
        return Ok(());
    };
    let Some((tip_local, tip_global)) = joint(world, solver.tip) else {
        return Ok(());
    };
    let Some(parent) = parent_affine_in_slice(world, solver.chain.parents()) else {
        return Ok(());
    };
    if !socket::invertible(parent)
        || !live.min_stretch.is_finite()
        || !live.max_stretch.is_finite()
        || !live.weight.is_finite()
        || !live.target_offset.is_finite()
        || (solver.target_entity.is_none() && !live.target.is_finite())
    {
        return Ok(());
    }
    let parent_f64 = socket::affine_in_path(world, solver.chain.parents());
    if !parent_f64.is_finite() || parent_f64.matrix3.determinant() == 0.0 {
        return Ok(());
    }
    let mid_idx = solver.chain.indices[1];
    let tip_idx = solver.chain.indices[2];
    let Some(cached) = CachedChainPose::sync_from_world(
        &mut solver.cache,
        world,
        &solver.chain.nodes,
        Affine3A::IDENTITY,
    ) else {
        return Ok(());
    };
    let skeleton = &cached.skeleton;
    let pose = &mut cached.pose;
    let ids = &cached.ids;
    let path_scratch = &mut cached.path_scratch;
    let start_bone = ids[0];
    let mid_bone = ids[mid_idx];
    let end_bone = ids[tip_idx];

    let Some(raw_target) = target_in_parent_space(
        world,
        solver.root,
        solver.target_entity,
        live.target,
        live.target_offset,
        parent_f64,
        path_scratch,
    ) else {
        return Ok(());
    };

    // Measure segment vectors in parent space (f32 from our origin-shifted pose).
    pose.refresh_all(skeleton);
    let start_pos = Vec3::from(pose.model_lazy(skeleton, start_bone).translation);
    let mid_model = pose.model_lazy(skeleton, mid_bone);
    let end_model = pose.model_lazy(skeleton, end_bone);
    let mid_pos = Vec3::from(mid_model.translation);
    let end_pos = Vec3::from(end_model.translation);
    let upper_vec = mid_pos - start_pos;
    let lower_vec = end_pos - mid_pos;
    let l1 = upper_vec.length();
    let l2 = lower_vec.length();
    if l1 <= EPS || l2 <= EPS || !l1.is_finite() || !l2.is_finite() {
        return Ok(());
    }

    let anisotropic = is_anisotropic_scale(root_local.scale);
    let pole_vec = pole_in_parent_space(
        world,
        owner,
        solver.root,
        root_local,
        live.pole,
        solver.pole_entity,
        parent_f64,
        path_scratch,
    );

    let raw_dir = raw_target
        .as_dvec3()
        .try_normalize()
        .map(|d| d.as_vec3())
        .unwrap_or_else(|| upper_vec.normalize());
    let upper_dir = upper_vec.normalize();

    // Determine a continuous bend plane normal in parent space so straightening chains
    // or collinear poles never jump across frames.
    let stretch = [live.min_stretch, live.max_stretch];
    let pole_mode = live.pole.as_ref().map(std::mem::discriminant);
    let prev_normal = state
        .bends
        .get(&owner)
        .filter(|frame| {
            frame.chain == solver.chain && frame.stretch == stretch && frame.pole_mode == pole_mode
        })
        .map(|frame| frame.normal);
    let authored_bend = upper_vec.cross(lower_vec);
    let authored_normal = (authored_bend.length_squared() > 1e-6 * l1 * l1 * l2 * l2)
        .then(|| authored_bend.normalize());

    let pole_normal = pole_vec
        .and_then(|pole| {
            let perp = pole - raw_dir * pole.dot(raw_dir);
            (perp.length_squared() > 1e-10).then(|| perp.normalize())
        })
        .map(|pole_perp| pole_perp.cross(raw_dir).normalize());

    let mut desired_normal = if let Some(pn) = pole_normal {
        pn
    } else if let Some(an) = authored_normal {
        // Keep sign consistent with previous bend if available.
        if let Some(prev) = prev_normal {
            if an.dot(prev) < 0.0 { -an } else { an }
        } else {
            an
        }
    } else if let Some(prev) = prev_normal {
        let proj = prev - upper_dir * prev.dot(upper_dir);
        proj.try_normalize()
            .unwrap_or_else(|| perpendicular(upper_dir))
    } else if anisotropic {
        // Sweep toward the largest stretched axis orthogonal to upper_dir.
        let s = root_local.scale.abs();
        let preferred_axis = [(s.x, Vec3::X), (s.y, Vec3::Y), (s.z, Vec3::Z)]
            .into_iter()
            .filter(|&(_, a)| a.cross(upper_dir).length_squared() > 1e-4)
            .max_by(|l, r| l.0.total_cmp(&r.0))
            .map_or_else(|| perpendicular(upper_dir), |(_, a)| a);
        preferred_axis.cross(upper_dir).normalize()
    } else {
        perpendicular(upper_dir)
    };

    if !desired_normal.is_finite() || desired_normal.length_squared() < 1e-8 {
        desired_normal = perpendicular(upper_dir);
    }
    desired_normal = desired_normal.normalize();
    state.bends.insert(
        owner,
        BendFrame {
            normal: desired_normal,
            chain: solver.chain.clone(),
            stretch,
            pole_mode,
        },
    );

    // Pull `desired_normal` into `mid`'s unscaled frame (matching afterpose::ik::two_bone).
    let start_local = pose.local(start_bone);
    let start_frame =
        AfterTransform::new(start_local.translation, start_local.rotation, Vec3::ONE).to_affine3a();
    let mid_parent_model = pose.model_lazy(skeleton, ids[mid_idx - 1]);
    let mid_local = pose.local(mid_bone);
    let mid_frame = mid_parent_model
        * AfterTransform::new(mid_local.translation, mid_local.rotation, Vec3::ONE).to_affine3a();
    let mid_inv = mid_frame.matrix3.inverse();
    let mut mid_axis = (mid_inv * desired_normal)
        .try_normalize()
        .unwrap_or(Vec3::Z);
    if !mid_axis.is_finite() {
        mid_axis = Vec3::Z;
    }

    let clamped_target = if anisotropic {
        // Compute the exact reachable radius interval [inner, outer] swept by afterpose's
        // scaled elbow half-ellipse in `start_frame`, then enforce `min_stretch` / `max_stretch`.
        let start_inv = start_frame.matrix3.inverse();
        let in_start = |v: Vec3| start_inv * v;
        let to_mid = |v: Vec3| mid_inv * v;
        let u_s = in_start(upper_vec).as_dvec3();
        let axis = to_mid(upper_vec).try_normalize().unwrap_or(Vec3::X);
        let local_lower_len = to_mid(lower_vec).length();
        let side = mid_axis
            .cross(axis)
            .try_normalize()
            .unwrap_or_else(|| perpendicular(axis));
        let along = in_start(mid_frame.matrix3 * (axis * local_lower_len)).as_dvec3();
        let across = in_start(mid_frame.matrix3 * (side * local_lower_len)).as_dvec3();

        let radius_at = |theta: f64| -> f64 {
            let (s, c) = theta.sin_cos();
            (u_s + along * c + across * s).length()
        };
        const SAMPLES: usize = 32;
        let step = std::f64::consts::PI / SAMPLES as f64;
        let mut min_t = 0.0_f64;
        let mut max_t = 0.0_f64;
        let mut inner = f64::INFINITY;
        let mut outer = 0.0_f64;
        for i in 0..=SAMPLES {
            let t = i as f64 * step;
            let r = radius_at(t);
            if r < inner {
                inner = r;
                min_t = t;
            }
            if r > outer {
                outer = r;
                max_t = t;
            }
        }
        let refine = |center: f64, find_max: bool| -> f64 {
            const PHI: f64 = 0.618_033_988_749_894_9;
            let mut lo = (center - step).max(0.0);
            let mut hi = (center + step).min(std::f64::consts::PI);
            for _ in 0..24 {
                let m1 = hi - PHI * (hi - lo);
                let m2 = lo + PHI * (hi - lo);
                let r1 = radius_at(m1);
                let r2 = radius_at(m2);
                if (find_max && r1 < r2) || (!find_max && r1 > r2) {
                    lo = m1;
                } else {
                    hi = m2;
                }
            }
            radius_at(0.5 * (lo + hi))
        };
        inner = inner.min(refine(min_t, false));
        outer = outer.max(refine(max_t, true));
        if !inner.is_finite() || !outer.is_finite() || outer <= 1e-9 {
            return Ok(());
        }
        let min_reach = (outer * f64::from(live.min_stretch.clamp(0.0, 1.0)))
            .max(inner)
            .max(outer * 1e-9);
        let max_reach = (outer * f64::from(live.max_stretch.clamp(0.0, 1.0)))
            .max(inner)
            .max(outer * 1e-9);
        let near = min_reach.min(max_reach);
        let dist = raw_target.as_dvec3().length();
        let clamped = if dist.is_finite() {
            dist.clamp(near, max_reach)
        } else {
            max_reach
        };
        raw_dir * (clamped as f32)
    } else {
        let outer = l1 + l2;
        let inner = (l1 - l2).abs();
        let min_reach = (outer * live.min_stretch.clamp(0.0, 1.0)).max(inner);
        let max_reach = (outer * live.max_stretch.clamp(0.0, 1.0)).max(min_reach);
        let dist = raw_target.as_dvec3().length();
        if !dist.is_finite() {
            return Ok(());
        }
        let dir = if dist > 1e-12 {
            (raw_target.as_dvec3() / dist).as_vec3()
        } else {
            upper_vec.normalize()
        };
        let clamped = (dist as f32).clamp(min_reach, max_reach);
        dir * clamped
    };

    let target_dir = clamped_target
        .try_normalize()
        .unwrap_or_else(|| upper_vec.normalize());
    // Choose `pole_vector` in parent space matching `desired_normal` (cross(pole, target) ~ normal).
    let effective_pole = pole_vec
        .filter(|p| {
            let perp = *p - target_dir * p.dot(target_dir);
            perp.length_squared() > 1e-10
        })
        .unwrap_or_else(|| {
            let bend_side = target_dir.cross(desired_normal);
            bend_side
                .try_normalize()
                .unwrap_or_else(|| perpendicular(target_dir))
        });

    let weight = live.weight.clamp(0.0, 1.0);
    let params = TwoBoneIkParams {
        start: start_bone,
        mid: mid_bone,
        end: end_bone,
        target: clamped_target,
        pole_vector: effective_pole,
        mid_axis,
        soften: 1.0,
        twist_angle: Radians::ZERO,
        weight,
        soften_curve: SoftenCurve::Rational,
    };

    let _ = apply_two_bone_ik(skeleton, pose, &params);

    let new_root_rot = pose.local(start_bone).rotation.normalize();
    let new_mid_rot = pose.local(mid_bone).rotation.normalize();
    if !new_root_rot.is_finite() || !new_mid_rot.is_finite() {
        return Ok(());
    }

    let mut changed_root = false;
    state.remember_rotation(solver.root, root_local.rotation, new_root_rot);
    if root_local.rotation != new_root_rot {
        set_rotation(world, solver.root, new_root_rot);
        changed_root = true;
    }
    state.remember_rotation(solver.mid, mid_local.rotation, new_mid_rot);
    if mid_local.rotation != new_mid_rot {
        set_rotation(world, solver.mid, new_mid_rot);
        changed_root = true;
    }

    if let Some(desired_world_rot) = live.align_tip_rotation
        && desired_world_rot.is_finite()
        && desired_world_rot.length_squared() > 0.0
    {
        let pre_ik_world_rot = socket::extract_rotation(tip_global).unwrap_or(Quat::IDENTITY);
        let blended_world_rot = pre_ik_world_rot
            .normalize()
            .slerp(desired_world_rot.normalize(), weight);
        let mut parent_no_trans = parent;
        parent_no_trans.translation = Vec3::ZERO.into();
        pose.set_root(parent_no_trans);
        pose.refresh_all(skeleton);
        if apply_end_effector_rotation(skeleton, pose, end_bone, blended_world_rot, 1.0) {
            let new_tip_rot = pose.local(end_bone).rotation.normalize();
            if new_tip_rot.is_finite() {
                state.remember_rotation(solver.tip, tip_local.rotation, new_tip_rot);
                if tip_local.rotation != new_tip_rot {
                    set_rotation(world, solver.tip, new_tip_rot);
                    changed_root = true;
                }
            }
        }
    }

    if changed_root {
        propagate_pose(world, state, solver.root)?;
    }
    Ok(())
}
