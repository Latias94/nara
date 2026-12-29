use super::*;
use super::{
    chain::{MAX_NODES, ResolvedChain},
    space::{
        is_anisotropic_scale, perpendicular, pole_in_parent_space, smoothstep_f64,
        target_in_parent_space,
    },
};
use crate::skeletal_clip::nara_to_afterpose_transform;
use afterpose::{
    BoneId, CoordSystem, JointLimit, Pose, Radians, SkeletonBuilder, SolverScratch,
    ik::{
        ChainIkConfig, ChainIkInitMode, ChainIkJointConfig, SoftenCurve, TwoBoneIkParams,
        apply_fabrik, apply_two_bone_ik,
    },
};
use std::f32::consts::PI;

#[derive(Default)]
pub(super) struct FabrikScratch {
    pub(super) solver: SolverScratch,
}

pub(super) struct ResolvedFabrik {
    chain: ResolvedChain,
    pub(super) joints: Vec<Entity>,
    pub(super) target: Vec3,
    pub(super) target_entity: Option<Entity>,
    pub(super) target_offset: Vec3,
    pub(super) pole: Option<IkPole3d>,
    pub(super) pole_entity: Option<Entity>,
    pub(super) swing_limits: Vec<Option<f32>>,
    pub(super) weight: f32,
    pub(super) max_iterations: u32,
    pub(super) epsilon: f32,
}

impl ResolvedFabrik {
    pub(super) fn rotating_joints(&self) -> &[Entity] {
        &self.joints[..self.joints.len().saturating_sub(1)]
    }

    pub(super) fn prepare(
        world: &World,
        owner: Entity,
        settings: &FabrikIk3d,
    ) -> Result<(Self, usize, Vec<Entity>), PoseConstraintStatus> {
        use PoseConstraintStatus::*;
        if !settings.enabled || settings.weight <= 0.0 {
            return Err(Disabled);
        }
        if !settings.weight.is_finite()
            || !settings.epsilon.is_finite()
            || !settings.target_offset.is_finite()
            || (settings.target_entity.is_none() && !settings.target.is_finite())
            || settings.joints.len() > MAX_NODES
            || settings.joints.len() < 2
        {
            return Err(InvalidChain);
        }
        let mut joints = Vec::with_capacity(settings.joints.len());
        for joint_ref in &settings.joints {
            let entity = joint_ref.resolve(world, owner).ok_or(MissingJoint)?;
            if world.get::<Transform>(entity).is_none()
                || world.get::<GlobalTransform>(entity).is_none()
            {
                return Err(MissingJoint);
            }
            joints.push(entity);
        }
        let chain = ResolvedChain::resolve(world, &joints, true)?;
        let inputs = chain.path.clone();
        let target_entity = match settings.target_entity {
            Some(entity) => Some(entity.resolve(world, owner).ok_or(UnresolvedTarget)?),
            None => None,
        };
        let pole_entity = match settings.pole {
            Some(IkPole3d::Entity(entity)) => entity.resolve(world, owner),
            _ => None,
        };
        let depth = chain.depth();
        Ok((
            Self {
                chain,
                joints,
                target: settings.target,
                target_entity,
                target_offset: settings.target_offset,
                pole: settings.pole,
                pole_entity,
                swing_limits: settings
                    .swing_limits
                    .iter()
                    .take(settings.joints.len())
                    .copied()
                    .collect(),
                weight: settings.weight,
                max_iterations: settings.max_iterations.min(128),
                epsilon: settings.epsilon.max(1e-6),
            },
            depth,
            inputs,
        ))
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    owner: Entity,
    solver: &ResolvedFabrik,
) -> Result<(), BevyError> {
    let root = solver.joints[0];
    let Some((root_local, _)) = joint(world, root) else {
        return Ok(());
    };
    let parent_f64 = socket::affine_in_path(world, solver.chain.parents());
    if !parent_f64.is_finite() || parent_f64.matrix3.determinant() == 0.0 {
        return Ok(());
    }

    // Gather rotating joints + tip, preserving intermediate fixed relay linear transforms
    // (both rotation AND scale). Relays with non-zero offsets are inserted as fixed (weight=0)
    // bones in `afterpose::Skeleton` so exact ECS FK is preserved; zero-offset relays fold
    // their full affine TRS into the following bone to avoid zero-length segments.
    let mut chain_locals = Vec::with_capacity(solver.joints.len());
    let mut relay_rots = Vec::with_capacity(solver.joints.len());
    let mut joint_indices = Vec::with_capacity(solver.joints.len());
    let mut root_clean = root_local;
    root_clean.translation = Vec3::ZERO;
    chain_locals.push(root_clean);
    relay_rots.push(Quat::IDENTITY);
    joint_indices.push(0usize);
    for (pair, indices) in solver
        .joints
        .windows(2)
        .zip(solver.chain.indices.windows(2))
    {
        let segment = &solver.chain.nodes[indices[0] + 1..=indices[1]];
        let mut pending_relay = Affine3A::IDENTITY;
        for &node in &segment[..segment.len() - 1] {
            if let Some(&tf) = world.get::<Transform>(node) {
                let composed = pending_relay * tf.affine();
                if Vec3::from(composed.translation).length_squared() > 1e-12 {
                    let Some(relay_tf) = Transform::try_from_affine(composed) else {
                        return Ok(());
                    };
                    chain_locals.push(relay_tf);
                    pending_relay = Affine3A::IDENTITY;
                } else {
                    pending_relay = composed;
                }
            }
        }
        let child_local = *world.get::<Transform>(pair[1]).unwrap();
        let composed_affine = pending_relay * child_local.affine();
        let relay_rot = socket::extract_rotation(pending_relay).unwrap_or(Quat::IDENTITY);
        let combined_local = Transform::try_from_affine(composed_affine).unwrap_or(Transform {
            translation: Vec3::from(composed_affine.translation),
            rotation: (relay_rot * child_local.orientation()).normalize(),
            scale: child_local.scale,
        });
        if !combined_local.affine().is_finite() {
            return Ok(());
        }
        joint_indices.push(chain_locals.len());
        chain_locals.push(combined_local);
        relay_rots.push(relay_rot);
    }

    let Some(target) = target_in_parent_space(
        world,
        root,
        solver.target_entity,
        solver.target,
        solver.target_offset,
        parent_f64,
    ) else {
        return Ok(());
    };

    let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
    for (idx, &local) in chain_locals.iter().enumerate() {
        let parent = idx.checked_sub(1).map(|p| p as u16);
        builder.add_bone(parent, nara_to_afterpose_transform(local));
    }
    let Ok((skeleton, remap)) = builder.build() else {
        return Ok(());
    };
    let mut pose = Pose::from_rest(&skeleton);
    let ids: Vec<BoneId> = (0..chain_locals.len())
        .map(|i| remap.old_to_new[i])
        .collect();
    let base_locals: Vec<Quat> = ids.iter().map(|&b| pose.local(b).rotation).collect();

    // Build ChainIkJointConfig: authored rotating joints get weight 1.0 unless locked at 0
    // limit; intermediate fixed relays, locked joints, and tip get weight 0.0.
    let mut joint_configs = Vec::with_capacity(ids.len());
    let tip_skel_idx = *joint_indices.last().unwrap();
    let mut authored = joint_indices.iter().copied().enumerate().peekable();
    for (skel_idx, &bone) in ids.iter().enumerate() {
        let authored_pos = authored
            .next_if(|&(_, index)| index == skel_idx)
            .map(|(i, _)| i);
        let (weight, limit) = match authored_pos {
            Some(i) if skel_idx < tip_skel_idx => {
                match solver.swing_limits.get(i).copied().flatten() {
                    Some(angle) if angle.is_finite() && angle <= 0.0 => (0.0, JointLimit::None),
                    Some(angle) => {
                        let angle = if angle.is_finite() {
                            angle.clamp(0.0, PI)
                        } else {
                            PI
                        };
                        (
                            1.0,
                            JointLimit::Cone {
                                max_angle: Radians(angle),
                                local_frame: Quat::IDENTITY,
                            },
                        )
                    }
                    None => (1.0, JointLimit::None),
                }
            }
            _ => (0.0, JointLimit::None),
        };
        joint_configs.push(ChainIkJointConfig {
            bone,
            limit,
            weight,
        });
    }

    let pole_vec = pole_in_parent_space(world, owner, root, root_local, solver.pole, parent_f64);

    let cfg = ChainIkConfig {
        joints: joint_configs.into_boxed_slice(),
        extend_end_bone: None,
        max_iterations: solver.max_iterations,
        tolerance: solver.epsilon,
        max_angular_delta: None,
        init_mode: ChainIkInitMode::Deterministic,
    };

    // Pre-seed a tiny bend toward the pole (or an orthogonal axis) when the chain is straight
    // and the target lies strictly closer than total reach on the same line, so FABRIK
    // folds cleanly into the pole plane on the first sweep.
    pose.refresh_all(&skeleton);
    let tip_bone = *ids.last().unwrap();
    let initial_tip = Vec3::from(pose.model_lazy(&skeleton, tip_bone).translation);
    let target_dist = target.length();
    let chain_len: f32 = ids
        .windows(2)
        .map(|w| {
            Vec3::from(pose.model_lazy(&skeleton, w[1]).translation)
                .distance(Vec3::from(pose.model_lazy(&skeleton, w[0]).translation))
        })
        .sum();

    let has_locked_root = cfg.joints[0].weight == 0.0
        || matches!(
            cfg.joints[0].limit,
            JointLimit::Cone { max_angle, .. } if max_angle.get() <= 0.0
        );
    if !has_locked_root && target_dist < chain_len - 1e-4 && ids.len() >= 3 {
        let line = initial_tip.try_normalize().unwrap_or(Vec3::X);
        let max_off_line = ids[1..ids.len() - 1]
            .iter()
            .map(|&b| {
                let p = Vec3::from(pose.model_lazy(&skeleton, b).translation);
                (p - line * p.dot(line)).length()
            })
            .fold(0.0_f32, f32::max);
        if max_off_line < 1e-4 * chain_len {
            let bend_dir = pole_vec
                .and_then(|p| (p - line * p.dot(line)).try_normalize())
                .unwrap_or_else(|| perpendicular(line));
            let axis = line.cross(bend_dir).try_normalize().unwrap_or(Vec3::Z);
            let nudge = Quat::from_axis_angle(axis, 0.05);
            pose.set_local_rotation(&skeleton, ids[0], (nudge * base_locals[0]).normalize());
            pose.refresh_all(&skeleton);
        }
    }

    let result = apply_fabrik(&skeleton, &mut pose, &cfg, target, &mut state.fabrik.solver);

    // Anisotropic root scale fallback for 3-joint chains (e.g., scale (1, 4, 1) reaching 3*X):
    // afterpose::ik::apply_two_bone_ik uses scaled_bend() natively.
    if result.final_distance > solver.epsilon
        && solver.joints.len() == 3
        && is_anisotropic_scale(root_local.scale)
        && solver.swing_limits.iter().all(|l| l.is_none())
    {
        let mut tb_pose = Pose::from_rest(&skeleton);
        let mid_bone = ids[joint_indices[1]];
        let upper = Vec3::from(tb_pose.model_lazy(&skeleton, mid_bone).translation);
        let upper_dir = upper.try_normalize().unwrap_or(Vec3::X);
        let s = root_local.scale.abs();
        let pref = pole_vec
            .and_then(|p| (p - upper_dir * p.dot(upper_dir)).try_normalize())
            .unwrap_or_else(|| {
                [(s.x, Vec3::X), (s.y, Vec3::Y), (s.z, Vec3::Z)]
                    .into_iter()
                    .filter(|&(_, a)| a.cross(upper_dir).length_squared() > 1e-4)
                    .max_by(|l, r| l.0.total_cmp(&r.0))
                    .map_or_else(|| perpendicular(upper_dir), |(_, a)| a)
            });
        let normal = pref.cross(upper_dir).try_normalize().unwrap_or(Vec3::Z);
        let mid_inv = tb_pose.model_lazy(&skeleton, mid_bone).matrix3.inverse();
        let mid_axis = (mid_inv * normal).try_normalize().unwrap_or(Vec3::Z);
        let params = TwoBoneIkParams {
            start: ids[0],
            mid: mid_bone,
            end: tip_bone,
            target,
            pole_vector: pref,
            mid_axis,
            soften: 1.0,
            twist_angle: Radians::ZERO,
            weight: 1.0,
            soften_curve: SoftenCurve::Rational,
        };
        apply_two_bone_ik(&skeleton, &mut tb_pose, &params);
        tb_pose.refresh_all(&skeleton);
        let tb_tip = Vec3::from(tb_pose.model_lazy(&skeleton, tip_bone).translation);
        if tb_tip.distance(target) < result.final_distance {
            pose.copy_from(&tb_pose);
        }
    }

    // Pole plane alignment: rotate the solved chain around the `root -> tip` axis toward
    // `pole_vec` with smoothstep fade as the pole approaches collinearity.
    if let Some(pole) = pole_vec
        && !has_locked_root
        && matches!(cfg.joints[0].limit, JointLimit::None)
        && !is_anisotropic_scale(root_local.scale)
    {
        pose.refresh_all(&skeleton);
        let solved_tip = Vec3::from(pose.model_lazy(&skeleton, tip_bone).translation);
        if let Some(axis) = solved_tip.try_normalize() {
            let pole_perp = pole - axis * pole.dot(axis);
            let pole_len = pole.length();
            if pole_len > 1e-6 {
                let sin_pole = (pole_perp.length() / pole_len).clamp(0.0, 1.0);
                let fade = smoothstep_f64(f64::from((sin_pole - 1e-4) / (1e-2 - 1e-4))) as f32;
                if fade > 0.0
                    && let Some(target_plane) = pole_perp.try_normalize()
                {
                    // Find the most offset interior joint to measure current bend plane.
                    let mut current_bend = Vec3::ZERO;
                    let mut best_sq = 0.0_f32;
                    for &idx in &joint_indices[1..joint_indices.len() - 1] {
                        let p = Vec3::from(pose.model_lazy(&skeleton, ids[idx]).translation);
                        let perp = p - axis * p.dot(axis);
                        let sq = perp.length_squared();
                        if sq > best_sq {
                            best_sq = sq;
                            current_bend = perp;
                        }
                    }
                    if let Some(cur_plane) = current_bend.try_normalize() {
                        let sin_a = axis.dot(cur_plane.cross(target_plane));
                        let cos_a = cur_plane.dot(target_plane).clamp(-1.0, 1.0);
                        let angle = sin_a.atan2(cos_a) * fade;
                        if angle.is_finite() && angle.abs() > 1e-7 {
                            let twist = Quat::from_axis_angle(axis, angle);
                            let new_root = (twist * pose.local(ids[0]).rotation).normalize();
                            pose.set_local_rotation(&skeleton, ids[0], new_root);
                        }
                    }
                }
            }
        }
    }

    // Blend from base rotations by `solver.weight` and write back to ECS.
    let weight = solver.weight.clamp(0.0, 1.0);
    let mut changed = false;
    for i in 0..solver.joints.len() - 1 {
        let skel_idx = joint_indices[i];
        let entity = solver.joints[i];
        let relay_inv = relay_rots[i].conjugate();
        let base = (relay_inv * base_locals[skel_idx]).normalize();
        let solved = (relay_inv * pose.local(ids[skel_idx]).rotation).normalize();
        let final_rot = if cfg.joints[skel_idx].weight == 0.0 {
            world.get::<Transform>(entity).map_or(base, |t| t.rotation)
        } else if weight >= 1.0 {
            solved
        } else {
            base.slerp(solved, weight).normalize()
        };
        let current_rot = world.get::<Transform>(entity).map_or(base, |t| t.rotation);
        if final_rot.is_finite() {
            state.remember_rotation(entity, current_rot, final_rot);
            if current_rot != final_rot {
                set_rotation(world, entity, final_rot);
                changed = true;
            }
        }
    }
    if changed {
        propagate_pose(world, state, root)?;
    }
    Ok(())
}
