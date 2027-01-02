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
    BoneId, CoordSystem, JointLimit, Pose, Radians, Skeleton, SkeletonBuilder, SolverScratch,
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

struct CompiledFabrik {
    skeleton: Skeleton,
    pose: Pose,
    tb_pose: Option<Pose>,
    ids: Vec<BoneId>,
    new_to_old: Vec<usize>,
    cfg: ChainIkConfig,
}

#[derive(Default)]
struct FabrikSolveCache {
    chain_locals: Vec<Transform>,
    relay_rots: Vec<Quat>,
    joint_indices: Vec<usize>,
    base_locals: Vec<Quat>,
    path_scratch: Vec<Entity>,
    compiled: Option<CompiledFabrik>,
}

pub(super) struct ResolvedFabrik {
    chain: ResolvedChain,
    pub(super) joints: Vec<Entity>,
    pub(super) target_entity: Option<Entity>,
    pub(super) pole_entity: Option<Entity>,
    cache: Option<Box<FabrikSolveCache>>,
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
                target_entity,
                pole_entity,
                cache: None,
            },
            depth,
            inputs,
        ))
    }
}

fn build_chain_skeleton(chain_locals: &[Transform]) -> Option<(Skeleton, Vec<BoneId>, Vec<usize>)> {
    let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
    for (idx, &local) in chain_locals.iter().enumerate() {
        let parent = idx.checked_sub(1).map(|p| p as u16);
        builder.add_bone(parent, nara_to_afterpose_transform(local));
    }
    let (skeleton, remap) = builder.build().ok()?;
    let ids = (0..chain_locals.len())
        .map(|i| remap.old_to_new[i])
        .collect();
    let new_to_old = (0..chain_locals.len())
        .map(|i| remap.new_to_old[i] as usize)
        .collect();
    Some((skeleton, ids, new_to_old))
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    owner: Entity,
    solver: &mut ResolvedFabrik,
) -> Result<(), BevyError> {
    let root = solver.joints[0];
    let Some((root_local, _)) = joint(world, root) else {
        return Ok(());
    };
    let parent_f64 = socket::affine_in_path(world, solver.chain.parents());
    if !parent_f64.is_finite() || parent_f64.matrix3.determinant() == 0.0 {
        return Ok(());
    }

    let cache = solver
        .cache
        .get_or_insert_with(|| Box::new(FabrikSolveCache::default()));

    // Borrow `FabrikIk3d` immutably across gather + solve, then drop before ECS writeback.
    let weight = {
        let Some(live) = world.get::<FabrikIk3d>(owner) else {
            return Ok(());
        };
        let max_iterations = live.max_iterations.min(128);
        let epsilon = live.epsilon.max(1e-6);

        // Gather rotating joints + tip, preserving intermediate fixed relay linear transforms
        // (both rotation AND scale). Relays with non-zero offsets are inserted as fixed (weight=0)
        // bones in `afterpose::Skeleton` so exact ECS FK is preserved; zero-offset relays fold
        // their full affine TRS into the following bone to avoid zero-length segments.
        cache.chain_locals.clear();
        cache.relay_rots.clear();
        cache.joint_indices.clear();
        let mut root_clean = root_local;
        root_clean.translation = Vec3::ZERO;
        cache.chain_locals.push(root_clean);
        cache.relay_rots.push(Quat::IDENTITY);
        cache.joint_indices.push(0usize);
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
                        cache.chain_locals.push(relay_tf);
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
            cache.joint_indices.push(cache.chain_locals.len());
            cache.chain_locals.push(combined_local);
            cache.relay_rots.push(relay_rot);
        }

        let Some(target) = target_in_parent_space(
            world,
            root,
            solver.target_entity,
            live.target,
            live.target_offset,
            parent_f64,
            &mut cache.path_scratch,
        ) else {
            return Ok(());
        };

        let chain_len_bones = cache.chain_locals.len();
        let tip_skel_idx = *cache.joint_indices.last().unwrap();

        // Check whether the cached skeleton can be reused directly. `afterpose::ik::apply_fabrik`
        // reads `skeleton.rest_local(bone).rotation` for cone swing limits, collinear `seed_bend`
        // bend axes, and per-joint direction reprojection, so rebuild the lightweight chain
        // skeleton whenever bone count changes or any active rotating joint's incoming base
        // rotation differs from the cached rest rotation.
        let needs_full_rebuild = cache
            .compiled
            .as_ref()
            .is_none_or(|c| c.ids.len() != chain_len_bones);
        if needs_full_rebuild {
            let Some((skeleton, ids, new_to_old)) = build_chain_skeleton(&cache.chain_locals)
            else {
                return Ok(());
            };
            let pose = Pose::from_rest(&skeleton);
            let joints_cfg = ids
                .iter()
                .map(|&bone| ChainIkJointConfig {
                    bone,
                    limit: JointLimit::None,
                    weight: 0.0,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice();
            let cfg = ChainIkConfig {
                joints: joints_cfg,
                extend_end_bone: None,
                max_iterations,
                tolerance: epsilon,
                max_angular_delta: None,
                init_mode: ChainIkInitMode::Deterministic,
            };
            cache.compiled = Some(CompiledFabrik {
                skeleton,
                pose,
                tb_pose: None,
                ids,
                new_to_old,
                cfg,
            });
        } else if let Some(compiled) = cache.compiled.as_mut() {
            let needs_rest_refresh =
                cache
                    .joint_indices
                    .iter()
                    .enumerate()
                    .any(|(i, &skel_idx)| {
                        let locked = matches!(
                            live.swing_limits.get(i).copied().flatten(),
                            Some(angle) if angle.is_finite() && angle <= 0.0
                        );
                        skel_idx < tip_skel_idx
                            && !locked
                            && compiled
                                .skeleton
                                .rest_local(compiled.ids[skel_idx])
                                .rotation
                                != nara_to_afterpose_transform(cache.chain_locals[skel_idx])
                                    .rotation
                    });
            if needs_rest_refresh {
                let Some((skeleton, ids, new_to_old)) = build_chain_skeleton(&cache.chain_locals)
                else {
                    return Ok(());
                };
                compiled.skeleton = skeleton;
                compiled.ids = ids;
                compiled.new_to_old = new_to_old;
            }
            let chain_locals = &cache.chain_locals;
            let new_to_old = &compiled.new_to_old;
            compiled.pose.reset_from_fn(Affine3A::IDENTITY, |bone| {
                nara_to_afterpose_transform(chain_locals[new_to_old[bone.index()]])
            });
        }

        let compiled = cache.compiled.as_mut().unwrap();
        let skeleton = &compiled.skeleton;
        let pose = &mut compiled.pose;
        let ids = &compiled.ids;

        cache.base_locals.clear();
        cache
            .base_locals
            .extend(ids.iter().map(|&b| pose.local(b).rotation));

        // Update ChainIkJointConfig in-place: authored rotating joints get weight 1.0 unless
        // locked at 0 limit; intermediate fixed relays, locked joints, and tip get weight 0.0.
        compiled.cfg.max_iterations = max_iterations;
        compiled.cfg.tolerance = epsilon;
        let mut authored = cache.joint_indices.iter().copied().enumerate().peekable();
        for (skel_idx, (&bone, joint_cfg)) in
            ids.iter().zip(compiled.cfg.joints.iter_mut()).enumerate()
        {
            let authored_pos = authored
                .next_if(|&(_, index)| index == skel_idx)
                .map(|(i, _)| i);
            let (weight, limit) = match authored_pos {
                Some(i) if skel_idx < tip_skel_idx => {
                    match live.swing_limits.get(i).copied().flatten() {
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
            *joint_cfg = ChainIkJointConfig {
                bone,
                limit,
                weight,
            };
        }

        let pole_vec = pole_in_parent_space(
            world,
            owner,
            root,
            root_local,
            live.pole,
            solver.pole_entity,
            parent_f64,
            &mut cache.path_scratch,
        );

        let cfg = &compiled.cfg;

        // Pre-seed a tiny bend toward the pole (or an orthogonal axis) when the chain is straight
        // and the target lies strictly closer than total reach on the same line, so FABRIK
        // folds cleanly into the pole plane on the first sweep.
        pose.refresh_all(skeleton);
        let tip_bone = *ids.last().unwrap();
        let initial_tip = Vec3::from(pose.model_lazy(skeleton, tip_bone).translation);
        let target_dist = target.length();
        let chain_len: f32 = ids
            .windows(2)
            .map(|w| {
                Vec3::from(pose.model_lazy(skeleton, w[1]).translation)
                    .distance(Vec3::from(pose.model_lazy(skeleton, w[0]).translation))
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
                    let p = Vec3::from(pose.model_lazy(skeleton, b).translation);
                    (p - line * p.dot(line)).length()
                })
                .fold(0.0_f32, f32::max);
            if max_off_line < 1e-4 * chain_len {
                let bend_dir = pole_vec
                    .and_then(|p| (p - line * p.dot(line)).try_normalize())
                    .unwrap_or_else(|| perpendicular(line));
                let axis = line.cross(bend_dir).try_normalize().unwrap_or(Vec3::Z);
                let nudge = Quat::from_axis_angle(axis, 0.05);
                pose.set_local_rotation(
                    skeleton,
                    ids[0],
                    (nudge * cache.base_locals[0]).normalize(),
                );
                pose.refresh_all(skeleton);
            }
        }

        let result = apply_fabrik(skeleton, pose, cfg, target, &mut state.fabrik.solver);

        // Anisotropic root scale fallback for 3-joint chains (e.g., scale (1, 4, 1) reaching 3*X):
        // afterpose::ik::apply_two_bone_ik uses scaled_bend() natively.
        if result.final_distance > epsilon
            && solver.joints.len() == 3
            && is_anisotropic_scale(root_local.scale)
            && live
                .swing_limits
                .iter()
                .take(solver.joints.len())
                .all(|l| l.is_none())
        {
            let tb_pose = compiled
                .tb_pose
                .get_or_insert_with(|| Pose::from_rest(skeleton));
            if tb_pose.len() != skeleton.len() {
                *tb_pose = Pose::from_rest(skeleton);
            } else {
                let chain_locals = &cache.chain_locals;
                let new_to_old = &compiled.new_to_old;
                tb_pose.reset_from_fn(Affine3A::IDENTITY, |bone| {
                    nara_to_afterpose_transform(chain_locals[new_to_old[bone.index()]])
                });
            }
            let mid_bone = ids[cache.joint_indices[1]];
            let upper = Vec3::from(tb_pose.model_lazy(skeleton, mid_bone).translation);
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
            let mid_inv = tb_pose.model_lazy(skeleton, mid_bone).matrix3.inverse();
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
            apply_two_bone_ik(skeleton, tb_pose, &params);
            tb_pose.refresh_all(skeleton);
            let tb_tip = Vec3::from(tb_pose.model_lazy(skeleton, tip_bone).translation);
            if tb_tip.distance(target) < result.final_distance {
                pose.copy_from(tb_pose);
            }
        }

        // Pole plane alignment: rotate the solved chain around the `root -> tip` axis toward
        // `pole_vec` with smoothstep fade as the pole approaches collinearity.
        if let Some(pole) = pole_vec
            && !has_locked_root
            && matches!(cfg.joints[0].limit, JointLimit::None)
            && !is_anisotropic_scale(root_local.scale)
        {
            pose.refresh_all(skeleton);
            let solved_tip = Vec3::from(pose.model_lazy(skeleton, tip_bone).translation);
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
                        for &idx in &cache.joint_indices[1..cache.joint_indices.len() - 1] {
                            let p = Vec3::from(pose.model_lazy(skeleton, ids[idx]).translation);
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
                                pose.set_local_rotation(skeleton, ids[0], new_root);
                            }
                        }
                    }
                }
            }
        }

        live.weight.clamp(0.0, 1.0)
    };

    // Blend from base rotations by `weight` and write back to ECS.
    let compiled = cache.compiled.as_ref().unwrap();
    let ids = &compiled.ids;
    let pose = &compiled.pose;
    let cfg = &compiled.cfg;
    let mut changed = false;
    for i in 0..solver.joints.len() - 1 {
        let skel_idx = cache.joint_indices[i];
        let entity = solver.joints[i];
        let relay_inv = cache.relay_rots[i].conjugate();
        let base = (relay_inv * cache.base_locals[skel_idx]).normalize();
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
