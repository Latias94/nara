//! Bridge delegating Nara 3D procedural pose constraints and secondary motion to
//! `afterpose 0.4.0`'s deterministic solvers while preserving Nara's ECS component
//! contracts, f64 sub-ULP precision, and zero-allocation steady-state spring loop.

use std::collections::BTreeSet;
use std::f32::consts::{FRAC_PI_2, PI, TAU};

use afterpose::{
    BoneAxis, BoneId, CoordSystem, JointLimit, NoopDebugSink, Pose, Radians, Skeleton,
    SkeletonBuilder, SolverScratch, Transform as AfterTransform,
    angular_limit::{AngularVelocityConfig, AngularVelocityState, step_angular_velocity_limit},
    constraint::{NodeConstraint, NodeConstraintPlan, apply_node_constraints},
    hit_reaction::{
        HitImpulse, HitReactionConfig, HitReactionState, apply_hit_impulse, step_hit_reaction,
    },
    ik::{
        ChainIkConfig, ChainIkInitMode, ChainIkJointConfig, LookAtConfig, LookAtState, SoftenCurve,
        TwoBoneIkParams, apply_end_effector_rotation, apply_fabrik, apply_look_at,
        apply_two_bone_ik,
    },
    spring_bone::{
        ColliderShape, ExternalForceInput, ExternalSpringCollider, ResolvedCollider, SimSpace,
        SpringChainConfig, SpringColliderConfig, SpringNodeConfig, SpringRigBuilder,
        SpringRigConfig, SpringRigState, StiffnessModel, SubstepConfig, TargetPoseSource,
        step_spring_bones,
    },
    warping::{
        OrientationWarpConfig, OrientationWarpInput, solve_orientation_warp, warp_root_transform,
    },
};
use nara_app::{SpatialDiscontinuity, VirtualTime};
use nara_core::{Affine3A, Mat3, Quat, Vec2, Vec3};
use nara_ecs::{
    Disabled, Entity, Local, QueryState, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponentReader},
    error::BevyError,
};
use nara_scene::WorldWind3d;
use nara_scene::spatial::{ChildOf, GlobalTransform, OriginExempt, Transform};

use super::{
    PoseConstraintStatus, PoseState, hierarchy_into, hierarchy_path, joint, parent_affine,
    propagate_pose, set_rotation, socket,
};
use crate::skeletal_clip::nara_to_afterpose_transform;
use crate::{
    FabrikIk3d, HitReaction3d, IkPole3d, LookAtIk3d, MotionWarp3d, NodeConstraint3d, SpringBone3d,
    SpringCollider3d, TwoBoneIk3d,
};

const EPS: f32 = 1e-6;

macro_rules! dvec3 {
    ($x:expr, $y:expr, $z:expr) => {
        Vec3::ZERO.as_dvec3().with_x($x).with_y($y).with_z($z)
    };
}

macro_rules! dquat_rot_x {
    ($a:expr) => {{
        let (s, c) = (($a) * 0.5_f64).sin_cos();
        let mut q = Quat::IDENTITY.as_dquat();
        q.x = s;
        q.w = c;
        q
    }};
}

macro_rules! dquat_rot_y {
    ($a:expr) => {{
        let (s, c) = (($a) * 0.5_f64).sin_cos();
        let mut q = Quat::IDENTITY.as_dquat();
        q.y = s;
        q.w = c;
        q
    }};
}

macro_rules! dquat_rot_z {
    ($a:expr) => {{
        let (s, c) = (($a) * 0.5_f64).sin_cos();
        let mut q = Quat::IDENTITY.as_dquat();
        q.z = s;
        q.w = c;
        q
    }};
}
const MAX_CHAIN_HOPS: usize = 1024;

#[inline]
fn smoothstep_f64(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn perpendicular(axis: Vec3) -> Vec3 {
    let reference = if axis.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
    axis.cross(reference).try_normalize().unwrap_or(Vec3::Z)
}

#[inline]
fn maximum_stretch(matrix: Mat3) -> f64 {
    let a = matrix.as_dmat3();
    let cols = [a.x_axis, a.y_axis, a.z_axis];
    // Spectral norm upper bound / power-iteration exact singular value for 3x3.
    let g = a.transpose() * a;
    let mut v = cols
        .into_iter()
        .max_by(|l, r| l.length_squared().total_cmp(&r.length_squared()))
        .unwrap_or_else(|| Vec3::X.as_dvec3());
    let max_col_sq = v.length_squared();
    if max_col_sq <= 0.0 || !max_col_sq.is_finite() {
        return 0.0;
    }
    // Start in domain space from largest column index.
    let idx = cols
        .iter()
        .enumerate()
        .max_by(|(_, l), (_, r)| l.length_squared().total_cmp(&r.length_squared()))
        .map_or(0, |(i, _)| i);
    v = match idx {
        0 => Vec3::X.as_dvec3(),
        1 => Vec3::Y.as_dvec3(),
        _ => Vec3::Z.as_dvec3(),
    };
    for _ in 0..8 {
        let next = g * v;
        let len = next.length();
        if len <= 1e-30 || !len.is_finite() {
            break;
        }
        v = next / len;
    }
    (a * v).length()
}

/// Collects every entity on the strict ancestor chain `(parent, child]`, rejecting sockets
/// and broken or cyclic hierarchies. Returns entities in parent-to-child order (excluding
/// `parent`, including `child`).
fn collect_segment_nodes(
    world: &World,
    parent: Entity,
    child: Entity,
    reject_sockets: bool,
) -> Option<Vec<Entity>> {
    if parent == child {
        return None;
    }
    let mut path = Vec::new();
    let mut current = child;
    for _ in 0..MAX_CHAIN_HOPS {
        if reject_sockets && socket::owns_pose(world, current) {
            return None;
        }
        if let Some(local) = world.get::<Transform>(current) {
            if !local.rotation.is_finite() || !local.affine().is_finite() {
                return None;
            }
            path.push(current);
        }
        let next = world.get::<ChildOf>(current)?.parent();
        if next == parent {
            path.reverse();
            return (!path.is_empty()).then_some(path);
        }
        current = next;
    }
    None
}

/// Checks whether a `Transform` has non-uniform scale magnitudes.
#[inline]
fn is_anisotropic_scale(scale: Vec3) -> bool {
    let s = scale.abs();
    let max_s = s.max_element().max(1.0);
    (s.x - s.y).abs() > 1e-5 * max_s || (s.y - s.z).abs() > 1e-5 * max_s
}

/// Computes the exact relative vector `target - origin` in `root`'s parent affine space
/// using `f64` hierarchy composition to preserve sub-ULP offsets at `1e8`.
fn target_in_parent_space(
    world: &World,
    owner: Entity,
    root: Entity,
    target_entity: Option<Entity>,
    target_world: Vec3,
    target_offset: Vec3,
    parent_affine_f64: nara_scene::spatial::DAffine3,
) -> Option<Vec3> {
    let _ = owner;
    let mut path = Vec::new();
    let origin = socket::precise_point(world, root, Vec3::ZERO, &mut path)?;
    let target = match target_entity {
        Some(target) => {
            world.get::<GlobalTransform>(target)?;
            socket::precise_point(world, target, target_offset, &mut path)?
        }
        None => target_world.as_dvec3().to_array(),
    };
    let delta = dvec3!(
        target[0] - origin[0],
        target[1] - origin[1],
        target[2] - origin[2]
    );
    if !delta.is_finite() {
        return None;
    }
    let inv = parent_affine_f64.inverse();
    let local = inv.transform_vector3(delta);
    local.is_finite().then_some(local.as_vec3())
}

fn pole_in_parent_space(
    world: &World,
    owner: Entity,
    root: Entity,
    root_local: Transform,
    pole: Option<IkPole3d>,
    parent_affine_f64: nara_scene::spatial::DAffine3,
) -> Option<Vec3> {
    let pole = pole?;
    match pole {
        IkPole3d::WorldPosition(pos) => {
            if !pos.is_finite() {
                return None;
            }
            let mut path = Vec::new();
            let origin = socket::precise_point(world, root, Vec3::ZERO, &mut path)?;
            let delta = dvec3!(
                f64::from(pos.x) - origin[0],
                f64::from(pos.y) - origin[1],
                f64::from(pos.z) - origin[2]
            );
            let dir = parent_affine_f64.inverse().transform_vector3(delta);
            dir.is_finite().then_some(dir.as_vec3())
        }
        IkPole3d::Entity(entity) => {
            let entity = entity.resolve(world, owner)?;
            world.get::<GlobalTransform>(entity)?;
            let mut path = Vec::new();
            let origin = socket::precise_point(world, root, Vec3::ZERO, &mut path)?;
            let point = socket::precise_point(world, entity, Vec3::ZERO, &mut path)?;
            let delta = dvec3!(
                point[0] - origin[0],
                point[1] - origin[1],
                point[2] - origin[2]
            );
            let dir = parent_affine_f64.inverse().transform_vector3(delta);
            dir.is_finite().then_some(dir.as_vec3())
        }
        IkPole3d::LocalHint(hint) => {
            if !hint.is_finite() {
                return None;
            }
            // Apply full linear transform (orientation + scale/mirror) so mirrored and
            // non-uniformly scaled roots preserve the authored local bend plane.
            let dir = root_local.affine().matrix3 * hint;
            let len_sq = dir.length_squared();
            (dir.is_finite() && len_sq > 1e-12).then(|| dir / len_sq.sqrt())
        }
    }
}

/// Builds a tiny single-chain `afterpose::Skeleton` and `Pose` rooted at `root`'s parent
/// frame (with `root`'s local translation zeroed so `root` sits at the local origin).
fn build_chain_skeleton(
    world: &World,
    entities: &[Entity],
) -> Option<(Skeleton, Pose, Vec<BoneId>)> {
    let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
    for (idx, &entity) in entities.iter().enumerate() {
        let mut local = *world.get::<Transform>(entity)?;
        if !local.rotation.is_finite() || !local.affine().is_finite() {
            return None;
        }
        if idx == 0 {
            local.translation = Vec3::ZERO;
        }
        let parent = idx.checked_sub(1).map(|p| p as u16);
        builder.add_bone(parent, nara_to_afterpose_transform(local));
    }
    let (skeleton, remap) = builder.build().ok()?;
    let pose = Pose::from_rest(&skeleton);
    let ids = (0..entities.len()).map(|i| remap.old_to_new[i]).collect();
    Some((skeleton, pose, ids))
}

// ============================================================================
// Two-Bone IK (delegates to afterpose::ik::apply_two_bone_ik)
// ============================================================================

pub(super) mod two_bone {
    use super::*;

    #[derive(Clone, Copy)]
    pub(in crate::pose) struct BendFrame {
        pub(super) normal: Vec3,
    }

    pub(in crate::pose) struct ResolvedTwoBone {
        pub(in crate::pose) root: Entity,
        pub(in crate::pose) mid: Entity,
        pub(in crate::pose) tip: Entity,
        pub(in crate::pose) target: Vec3,
        pub(in crate::pose) target_entity: Option<Entity>,
        pub(in crate::pose) target_offset: Vec3,
        pub(in crate::pose) pole: Option<IkPole3d>,
        pub(in crate::pose) weight: f32,
        pub(in crate::pose) max_stretch: f32,
        pub(in crate::pose) min_stretch: f32,
        pub(in crate::pose) align_tip_rotation: Option<Quat>,
    }

    impl ResolvedTwoBone {
        pub(in crate::pose) fn resolve(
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
            Ok(Self {
                root,
                mid,
                tip,
                target: solver.target,
                target_entity,
                target_offset: solver.target_offset,
                pole: solver.pole,
                weight: solver.weight,
                max_stretch: solver.max_stretch,
                min_stretch: solver.min_stretch,
                align_tip_rotation: solver.align_tip_rotation,
            })
        }
    }

    pub(in crate::pose) fn validate_chain(
        world: &World,
        solver: &ResolvedTwoBone,
    ) -> Option<(usize, Vec<Entity>)> {
        if solver.root == solver.mid || solver.mid == solver.tip || solver.root == solver.tip {
            return None;
        }
        let root_path = hierarchy_path(world, solver.root)?;
        let mid_path = hierarchy_path(world, solver.mid)?;
        let tip_path = hierarchy_path(world, solver.tip)?;
        if !mid_path.contains(&solver.root) || !tip_path.contains(&solver.mid) {
            return None;
        }
        if joint(world, solver.root).is_none()
            || joint(world, solver.mid).is_none()
            || joint(world, solver.tip).is_none()
        {
            return None;
        }
        let mut inputs = tip_path;
        inputs.extend(mid_path);
        inputs.extend(root_path.iter().copied());
        Some((root_path.len(), inputs))
    }

    pub(in crate::pose) fn solve(
        world: &mut World,
        state: &mut PoseState,
        owner: Entity,
        solver: &ResolvedTwoBone,
    ) -> Result<(), BevyError> {
        let Some((root_local, _)) = joint(world, solver.root) else {
            return Ok(());
        };
        let Some((_, _)) = joint(world, solver.mid) else {
            return Ok(());
        };
        let Some((tip_local, tip_global)) = joint(world, solver.tip) else {
            return Ok(());
        };
        let Some(parent) = parent_affine(world, solver.root) else {
            return Ok(());
        };
        if !socket::invertible(parent)
            || !solver.min_stretch.is_finite()
            || !solver.max_stretch.is_finite()
            || !solver.weight.is_finite()
            || !solver.target_offset.is_finite()
            || (solver.target_entity.is_none() && !solver.target.is_finite())
        {
            return Ok(());
        }
        let mut root_path = Vec::new();
        if !hierarchy_into(world, solver.root, &mut root_path) {
            return Ok(());
        }
        let parent_f64 = socket::affine_in_path(world, &root_path[1..]);
        if !parent_f64.is_finite() || parent_f64.matrix3.determinant() == 0.0 {
            return Ok(());
        }
        let Some(upper_nodes) = collect_segment_nodes(world, solver.root, solver.mid, false) else {
            return Ok(());
        };
        let Some(lower_nodes) = collect_segment_nodes(world, solver.mid, solver.tip, false) else {
            return Ok(());
        };
        let mut chain_entities = Vec::with_capacity(1 + upper_nodes.len() + lower_nodes.len());
        chain_entities.push(solver.root);
        chain_entities.extend(upper_nodes);
        let mid_idx = chain_entities.len() - 1;
        chain_entities.extend(lower_nodes);
        let tip_idx = chain_entities.len() - 1;

        let Some((skeleton, mut pose, ids)) = build_chain_skeleton(world, &chain_entities) else {
            return Ok(());
        };
        let start_bone = ids[0];
        let mid_bone = ids[mid_idx];
        let end_bone = ids[tip_idx];

        let Some(raw_target) = target_in_parent_space(
            world,
            owner,
            solver.root,
            solver.target_entity,
            solver.target,
            solver.target_offset,
            parent_f64,
        ) else {
            return Ok(());
        };

        // Measure segment vectors in parent space (f32 from our origin-shifted pose).
        pose.refresh_all(&skeleton);
        let start_pos = Vec3::from(pose.model_lazy(&skeleton, start_bone).translation);
        let mid_model = pose.model_lazy(&skeleton, mid_bone);
        let end_model = pose.model_lazy(&skeleton, end_bone);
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
            solver.pole,
            parent_f64,
        );

        let raw_dir = raw_target
            .as_dvec3()
            .try_normalize()
            .map(|d| d.as_vec3())
            .unwrap_or_else(|| upper_vec.normalize());
        let upper_dir = upper_vec.normalize();

        // Determine a continuous bend plane normal in parent space so straightening chains
        // or collinear poles never jump across frames.
        let prev_normal = state.bends.get(&owner).map(|frame| frame.normal);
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
            },
        );

        // Pull `desired_normal` into `mid`'s unscaled frame (matching afterpose::ik::two_bone).
        let start_local = pose.local(start_bone);
        let start_frame =
            AfterTransform::new(start_local.translation, start_local.rotation, Vec3::ONE)
                .to_affine3a();
        let mid_parent_model = pose.model_lazy(&skeleton, ids[mid_idx - 1]);
        let mid_local = pose.local(mid_bone);
        let mid_frame = mid_parent_model
            * AfterTransform::new(mid_local.translation, mid_local.rotation, Vec3::ONE)
                .to_affine3a();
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
            let min_reach = (outer * f64::from(solver.min_stretch.clamp(0.0, 1.0)))
                .max(inner)
                .max(outer * 1e-9);
            let max_reach = (outer * f64::from(solver.max_stretch.clamp(0.0, 1.0)))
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
            let min_reach = (outer * solver.min_stretch.clamp(0.0, 1.0)).max(inner);
            let max_reach = (outer * solver.max_stretch.clamp(0.0, 1.0)).max(min_reach);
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

        let weight = solver.weight.clamp(0.0, 1.0);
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

        let _ = apply_two_bone_ik(&skeleton, &mut pose, &params);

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

        if let Some(desired_world_rot) = solver.align_tip_rotation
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
            pose.refresh_all(&skeleton);
            if apply_end_effector_rotation(&skeleton, &mut pose, end_bone, blended_world_rot, 1.0) {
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
}

// ============================================================================
// FABRIK Chain IK (delegates to afterpose::ik::apply_fabrik)
// ============================================================================

pub(super) mod fabrik {
    use super::*;

    #[derive(Default)]
    pub(in crate::pose) struct FabrikScratch {
        pub(super) solver: SolverScratch,
    }

    pub(in crate::pose) struct ResolvedFabrik {
        pub(in crate::pose) joints: Vec<Entity>,
        pub(in crate::pose) target: Vec3,
        pub(in crate::pose) target_entity: Option<Entity>,
        pub(in crate::pose) target_offset: Vec3,
        pub(in crate::pose) pole: Option<IkPole3d>,
        pub(in crate::pose) pole_entity: Option<Entity>,
        pub(in crate::pose) swing_limits: Vec<Option<f32>>,
        pub(in crate::pose) weight: f32,
        pub(in crate::pose) max_iterations: u32,
        pub(in crate::pose) epsilon: f32,
    }

    impl ResolvedFabrik {
        pub(in crate::pose) fn rotating_joints(&self) -> &[Entity] {
            &self.joints[..self.joints.len().saturating_sub(1)]
        }

        pub(in crate::pose) fn prepare(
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
                || settings.joints.len() < 2
            {
                return Err(InvalidChain);
            }
            let mut joints = Vec::with_capacity(settings.joints.len());
            let mut seen = BTreeSet::new();
            for joint_ref in &settings.joints {
                let entity = joint_ref.resolve(world, owner).ok_or(MissingJoint)?;
                if !seen.insert(entity) {
                    return Err(InvalidChain);
                }
                if world.get::<Transform>(entity).is_none()
                    || world.get::<GlobalTransform>(entity).is_none()
                {
                    return Err(MissingJoint);
                }
                if joint(world, entity).is_none() {
                    return Err(InvalidChain);
                }
                joints.push(entity);
            }
            let root_path = hierarchy_path(world, joints[0]).ok_or(InvalidChain)?;
            let mut inputs = root_path.clone();
            for pair in joints.windows(2) {
                let child_path = hierarchy_path(world, pair[1]).ok_or(InvalidChain)?;
                if !child_path.contains(&pair[0]) {
                    return Err(InvalidChain);
                }
                inputs.extend(child_path);
            }
            let target_entity = match settings.target_entity {
                Some(entity) => Some(entity.resolve(world, owner).ok_or(UnresolvedTarget)?),
                None => None,
            };
            let pole_entity = match settings.pole {
                Some(IkPole3d::Entity(entity)) => entity.resolve(world, owner),
                _ => None,
            };
            let depth = root_path.len();
            Ok((
                Self {
                    joints,
                    target: settings.target,
                    target_entity,
                    target_offset: settings.target_offset,
                    pole: settings.pole,
                    pole_entity,
                    swing_limits: settings.swing_limits.clone(),
                    weight: settings.weight,
                    max_iterations: settings.max_iterations.min(128),
                    epsilon: settings.epsilon.max(1e-6),
                },
                depth,
                inputs,
            ))
        }
    }

    pub(in crate::pose) fn solve(
        world: &mut World,
        state: &mut PoseState,
        owner: Entity,
        solver: &ResolvedFabrik,
    ) -> Result<(), BevyError> {
        let root = solver.joints[0];
        let Some((root_local, _)) = joint(world, root) else {
            return Ok(());
        };
        let mut root_path = Vec::new();
        if !hierarchy_into(world, root, &mut root_path) {
            return Ok(());
        }
        let parent_f64 = socket::affine_in_path(world, &root_path[1..]);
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
        for pair in solver.joints.windows(2) {
            let Some(segment) = collect_segment_nodes(world, pair[0], pair[1], true) else {
                return Ok(());
            };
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
            owner,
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
        for (skel_idx, &bone) in ids.iter().enumerate() {
            let authored_pos = joint_indices.binary_search(&skel_idx).ok();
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

        let pole_vec =
            pole_in_parent_space(world, owner, root, root_local, solver.pole, parent_f64);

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
}

// ============================================================================
// Look-At IK (delegates to afterpose::ik::apply_look_at + angular_limit)
// ============================================================================

pub(super) mod look_at {
    use super::*;

    pub(in crate::pose) struct ReferencePose {
        parent: Option<Entity>,
        orientation: Quat,
        look_state: LookAtState,
        vel_state: AngularVelocityState,
        heading: f64,
        previous: Option<Quat>,
    }

    impl ReferencePose {
        fn new(parent: Option<Entity>, orientation: Quat) -> Self {
            let mut b = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
            b.add_bone(None, AfterTransform::from_rotation(orientation));
            let (sk, _) = b.build().expect("single-bone look-at skeleton");
            Self {
                parent,
                orientation,
                look_state: LookAtState::default(),
                vel_state: AngularVelocityState::new(&sk),
                heading: 0.0,
                previous: None,
            }
        }

        pub(in crate::pose) fn reset_damping(&mut self) {
            self.look_state.reset();
            self.vel_state.reset();
            self.heading = 0.0;
            self.previous = None;
        }
    }

    pub(in crate::pose) fn capture_references(world: &mut World, state: &mut PoseState) {
        if let Some(component) = world.component_id::<LookAtIk3d>()
            && let Some(removed) = world.removed_components().get(component)
        {
            if state.removed_look_at.missed_messages(removed) != 0 {
                state.look_at.clear();
            }
            for removal in state.removed_look_at.read(removed).cloned() {
                state.look_at.remove(&Entity::from(removal));
            }
        }
        state.look_at.retain(|&entity, _| {
            world.get::<Disabled>(entity).is_none()
                && world.get::<LookAtIk3d>(entity).is_some()
                && world.get::<Transform>(entity).is_some()
        });
        for (entity, _, local, parent) in world
            .query::<(Entity, &LookAtIk3d, &Transform, Option<&ChildOf>)>()
            .iter(world)
        {
            let parent = parent.map(ChildOf::parent);
            if local.rotation.is_finite()
                && state
                    .look_at
                    .get(&entity)
                    .is_none_or(|reference| reference.parent != parent)
            {
                state
                    .look_at
                    .insert(entity, ReferencePose::new(parent, local.orientation()));
            }
        }
    }

    pub(in crate::pose) fn solve(
        world: &mut World,
        state: &mut PoseState,
        entity: Entity,
        solver: &LookAtIk3d,
    ) -> Result<(), BevyError> {
        let Some(reference) = state.look_at.get_mut(&entity) else {
            return Ok(());
        };
        let Some((base, rotation)) = solve_one(world, entity, solver, reference) else {
            reference.reset_damping();
            return Ok(());
        };
        state.remember_rotation(entity, base, rotation);
        if base != rotation {
            set_rotation(world, entity, rotation);
            propagate_pose(world, state, entity)?;
        }
        Ok(())
    }

    fn solve_one(
        world: &World,
        entity: Entity,
        solver: &LookAtIk3d,
        reference: &mut ReferencePose,
    ) -> Option<(Quat, Quat)> {
        let (local, _) = joint(world, entity)?;
        let parent = parent_affine(world, entity)?;
        if !socket::invertible(parent)
            || !solver.max_yaw_rad.is_finite()
            || !solver.max_pitch_rad.is_finite()
            || !solver.weight.is_finite()
            || !solver.forward_axis.is_finite()
            || !solver.up_axis.is_finite()
        {
            return None;
        }
        let mut path = Vec::new();
        let origin = socket::precise_point(world, entity, Vec3::ZERO, &mut path)?;
        let target_pt = match solver.target_entity {
            Some(target) => {
                let target = target.resolve(world, entity)?;
                world.get::<GlobalTransform>(target)?;
                socket::precise_point(world, target, solver.target_offset, &mut path)?
            }
            None => solver.target.as_dvec3().to_array(),
        };
        let delta_ws = dvec3!(
            target_pt[0] - origin[0],
            target_pt[1] - origin[1],
            target_pt[2] - origin[2]
        );
        if !delta_ws.is_finite() || delta_ws.length() < 1e-5 {
            return None;
        }

        // Build orthonormal basis in bone-local frame (accounting for non-uniform local scale).
        let fwd = (solver.forward_axis.as_dvec3() * local.scale.as_dvec3()).try_normalize()?;
        let up_hint = (solver.up_axis.as_dvec3() * local.scale.as_dvec3()).try_normalize()?;
        let right = fwd.cross(up_hint);
        if right.length_squared() < 1e-12 {
            return None;
        }
        let right = right.normalize();
        let up = right.cross(fwd).normalize();
        // Basis quaternion mapping canonical (X=right, Y=up, -Z=fwd) -> bone-local frame.
        let basis_quat = Quat::from_mat3(&Mat3::from_cols(
            right.as_vec3(),
            up.as_vec3(),
            (-fwd).as_vec3(),
        ))
        .normalize();

        // Pull target direction into parent space in f64 (eliminating parent scale/shear and
        // preserving sub-ULP directions at 16_777_216.0).
        let dir_parent = parent
            .as_daffine3()
            .inverse()
            .transform_vector3(delta_ws)
            .try_normalize()?;

        // Check zenith/nadir proximity in reference basis to smoothly carry heading across poles.
        let ref_basis = (reference.orientation * basis_quat).as_dquat().normalize();
        let dir_ref = ref_basis.conjugate() * dir_parent;
        let lateral = dir_ref.x;
        let forward_comp = -dir_ref.z;
        let horizontal = lateral.hypot(forward_comp);
        let yaw_limit = f64::from(solver.max_yaw_rad.clamp(0.0, PI));
        let pitch_limit = f64::from(solver.max_pitch_rad.clamp(0.0, FRAC_PI_2));

        let raw_yaw = lateral.atan2(forward_comp);
        let clamped_target_yaw = raw_yaw.clamp(-yaw_limit, yaw_limit);
        let prev_yaw = reference.heading.clamp(-yaw_limit, yaw_limit);
        let confidence = smoothstep_f64((horizontal - 1e-5) / (1e-3 - 1e-5));
        let smooth_yaw = prev_yaw + (clamped_target_yaw - prev_yaw) * confidence;
        let next_heading = if confidence == 1.0 {
            clamped_target_yaw
        } else {
            prev_yaw
        };

        // Construct the target direction in parent space after pole-heading smoothing so
        // afterpose::ik::apply_look_at evaluates with exact yaw/pitch clamping & rest-hemisphere slerp.
        let effective_dir_parent = if confidence < 1.0 {
            let pitch = dir_ref.y.atan2(horizontal);
            let (sy, cy) = smooth_yaw.sin_cos();
            let (sp, cp) = pitch.sin_cos();
            let smoothed_ref = dvec3!(cp * sy, sp, -cp * cy);
            (ref_basis * smoothed_ref).as_vec3()
        } else {
            dir_parent.as_vec3()
        };

        // Build 1-bone afterpose skeleton in basis-aligned space (`rest = reference * basis_quat`).
        let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
        let rest_aligned = (reference.orientation * basis_quat).normalize();
        builder.add_bone(None, AfterTransform::from_rotation(rest_aligned));
        let (skeleton, _) = builder.build().ok()?;
        let mut pose = Pose::from_rest(&skeleton);
        let base_aligned = (local.orientation() * basis_quat).normalize();
        pose.set_local_rotation(&skeleton, BoneId(0), base_aligned);

        let cfg = LookAtConfig {
            bone: BoneId(0),
            forward_axis: BoneAxis::NegZ,
            primary_axis: BoneAxis::PosY,
            origin_offset: Vec3::ZERO,
            primary_pos: Radians(yaw_limit as f32),
            primary_neg: Radians(yaw_limit as f32),
            secondary_pos: Radians(pitch_limit as f32),
            secondary_neg: Radians(pitch_limit as f32),
            damp_threshold: 1.0,
            transition_duration: 0.0,
            weight: solver.weight.clamp(0.0, 1.0),
        };

        // Evaluate afterpose Look-At. Note afterpose's yaw convention uses side = cross(u, f) = -X,
        // which has the opposite sign from lateral (+X) heading.
        let mut eval_state = LookAtState {
            previous_yaw: Radians(-(next_heading as f32)),
            initialized: reference.previous.is_some(),
            ..LookAtState::default()
        };
        if !apply_look_at(
            &skeleton,
            &mut pose,
            &cfg,
            &mut eval_state,
            effective_dir_parent,
            0.0,
        ) {
            return None;
        }
        reference.look_state = eval_state;

        let mut solved_aligned = pose.local(BoneId(0)).rotation.normalize();

        // Apply optional angular speed limit using afterpose::angular_limit::step_angular_velocity_limit,
        // routing around the forbidden rear seam through 0 yaw when yaw limits prevent crossing +/-PI.
        if let Some(speed) = solver.max_angular_speed_rad_per_sec {
            if !speed.is_finite() {
                return None;
            }
            let dt = world
                .get_resource::<VirtualTime>()
                .map_or(0.0, |time| time.delta.as_secs_f32());
            let prev_aligned = reference
                .previous
                .map_or(base_aligned, |q| (q * basis_quat).normalize());

            // Measure yaw of prev_aligned and solved_aligned in the reference basis.
            let measure_ypr = |q_aligned: Quat| -> (f64, f64, f64) {
                let rel = ref_basis.conjugate() * q_aligned.as_dquat().normalize();
                let aim = rel * Vec3::NEG_Z.as_dvec3();
                let h = aim.x.hypot(-aim.z);
                let y = if h < 1e-6 {
                    next_heading
                } else {
                    aim.x.atan2(-aim.z)
                };
                let p = aim.y.atan2(h);
                let no_roll = (dquat_rot_y!(-y) * dquat_rot_x!(p)).normalize();
                let twist = no_roll.conjugate() * rel;
                let r = 2.0 * (-twist.z).atan2(twist.w);
                let pi = std::f64::consts::PI;
                let r = (r + pi).rem_euclid(std::f64::consts::TAU) - pi;
                (y, p, r)
            };

            let (py, pp, pr) = measure_ypr(prev_aligned);
            let (ty, tp, tr) = measure_ypr(solved_aligned);
            let dy = ty - py;
            if yaw_limit < std::f64::consts::PI - 1e-5 && dy.abs() > std::f64::consts::PI - 1e-4 {
                // Step strictly inside [-yaw_limit, +yaw_limit] instead of crossing the rear seam.
                let dp = tp - pp;
                let pi = std::f64::consts::PI;
                let dr = (tr - pr + pi).rem_euclid(std::f64::consts::TAU) - pi;
                let travel = dy.hypot(dp) + dr.abs();
                let limit = f64::from(speed.max(0.0)) * f64::from(dt.max(0.0));
                if travel > limit {
                    let frac = limit / travel;
                    let ny = py + dy * frac;
                    let np = pp + dp * frac;
                    let nr = pr + dr * frac;
                    solved_aligned =
                        (ref_basis * dquat_rot_y!(-ny) * dquat_rot_x!(np) * dquat_rot_z!(-nr))
                            .normalize()
                            .as_quat();
                }
                // Keep vel_state synced with the in-range step.
                pose.set_local_rotation(&skeleton, BoneId(0), solved_aligned);
                reference.vel_state.reset();
                let sync_cfg = AngularVelocityConfig {
                    max_angular_velocity: f32::MAX,
                    ..Default::default()
                };
                step_angular_velocity_limit(
                    &skeleton,
                    &mut pose,
                    &sync_cfg,
                    &mut reference.vel_state,
                    0.0,
                );
            } else {
                // Seed vel_state on first frame from `prev_aligned`, then run afterpose limiter.
                if reference.previous.is_none() {
                    let mut seed_pose = Pose::from_rest(&skeleton);
                    seed_pose.set_local_rotation(&skeleton, BoneId(0), prev_aligned);
                    let seed_cfg = AngularVelocityConfig {
                        max_angular_velocity: f32::MAX,
                        ..Default::default()
                    };
                    reference.vel_state.reset();
                    step_angular_velocity_limit(
                        &skeleton,
                        &mut seed_pose,
                        &seed_cfg,
                        &mut reference.vel_state,
                        0.0,
                    );
                }
                let vel_cfg = AngularVelocityConfig {
                    max_angular_velocity: speed.max(0.0),
                    ..Default::default()
                };
                step_angular_velocity_limit(
                    &skeleton,
                    &mut pose,
                    &vel_cfg,
                    &mut reference.vel_state,
                    dt.max(0.0),
                );
                solved_aligned = pose.local(BoneId(0)).rotation.normalize();
            }
        }

        let final_rot = (solved_aligned * basis_quat.conjugate()).normalize();
        if !final_rot.is_finite() {
            return None;
        }
        reference.previous = Some(final_rot);
        reference.heading = next_heading;
        Some((local.rotation, final_rot))
    }
}

// ============================================================================
// VRM 1.0 Node Constraints (delegates to afterpose::constraint)
// ============================================================================

pub(super) mod node_constraint {
    use super::*;

    pub(in crate::pose) struct ResolvedNodeConstraint {
        pub(in crate::pose) source: Entity,
        pub(in crate::pose) destination: Entity,
        pub(in crate::pose) kind: crate::NodeConstraintKind3d,
        pub(in crate::pose) weight: f32,
    }

    impl ResolvedNodeConstraint {
        pub(in crate::pose) fn prepare(
            world: &World,
            owner: Entity,
            constraint: NodeConstraint3d,
        ) -> Result<(Self, usize, Vec<Entity>), PoseConstraintStatus> {
            use PoseConstraintStatus::*;
            if !constraint.enabled || constraint.weight <= 0.0 {
                return Err(Disabled);
            }
            if !constraint.weight.is_finite() {
                return Err(InvalidChain);
            }
            let source = constraint
                .source
                .resolve(world, owner)
                .ok_or(UnresolvedTarget)?;
            let destination = constraint
                .destination
                .resolve(world, owner)
                .ok_or(MissingJoint)?;
            if source == destination {
                return Err(InvalidChain);
            }
            if world.get::<Transform>(source).is_none()
                || world.get::<GlobalTransform>(source).is_none()
                || world.get::<Transform>(destination).is_none()
                || world.get::<GlobalTransform>(destination).is_none()
            {
                return Err(MissingJoint);
            }
            let src_path = hierarchy_path(world, source).ok_or(InvalidChain)?;
            let dst_path = hierarchy_path(world, destination).ok_or(InvalidChain)?;
            let depth = dst_path.len();
            let mut inputs = dst_path;
            inputs.extend(src_path);
            Ok((
                Self {
                    source,
                    destination,
                    kind: constraint.kind,
                    weight: constraint.weight.clamp(0.0, 1.0),
                },
                depth,
                inputs,
            ))
        }
    }

    #[derive(Clone, Copy)]
    pub(in crate::pose) struct NodeConstraintRest {
        source: Entity,
        destination: Entity,
        src_parent: Option<Entity>,
        dst_parent: Option<Entity>,
        src_rest: Quat,
        dst_rest: Quat,
    }

    pub(in crate::pose) fn capture_references(world: &mut World, state: &mut PoseState) {
        if let Some(component) = world.component_id::<NodeConstraint3d>()
            && let Some(removed) = world.removed_components().get(component)
        {
            if state.removed_node_constraint.missed_messages(removed) != 0 {
                state.node_constraint_rests.clear();
            }
            for removal in state.removed_node_constraint.read(removed).cloned() {
                state.node_constraint_rests.remove(&Entity::from(removal));
            }
        }
        state.node_constraint_rests.retain(|&owner, _| {
            world.get::<Disabled>(owner).is_none() && world.get::<NodeConstraint3d>(owner).is_some()
        });
        let mut query = world.query::<(Entity, &NodeConstraint3d)>();
        let entries: Vec<_> = query
            .iter(world)
            .map(|(owner, constraint)| (owner, *constraint))
            .collect();
        for (owner, constraint) in entries {
            let Some(source) = constraint.source.resolve(world, owner) else {
                state.node_constraint_rests.remove(&owner);
                continue;
            };
            let Some(destination) = constraint.destination.resolve(world, owner) else {
                state.node_constraint_rests.remove(&owner);
                continue;
            };
            let src_parent = world.get::<ChildOf>(source).map(ChildOf::parent);
            let dst_parent = world.get::<ChildOf>(destination).map(ChildOf::parent);
            let unchanged = state.node_constraint_rests.get(&owner).is_some_and(|rest| {
                rest.source == source
                    && rest.destination == destination
                    && rest.src_parent == src_parent
                    && rest.dst_parent == dst_parent
            });
            if unchanged {
                continue;
            }
            if let (Some(src), Some(dst)) = (
                world.get::<Transform>(source),
                world.get::<Transform>(destination),
            ) {
                state.node_constraint_rests.insert(
                    owner,
                    NodeConstraintRest {
                        source,
                        destination,
                        src_parent,
                        dst_parent,
                        src_rest: src.orientation(),
                        dst_rest: dst.orientation(),
                    },
                );
            }
        }
    }

    pub(in crate::pose) fn solve(
        world: &mut World,
        state: &mut PoseState,
        owner: Entity,
        constraint: &ResolvedNodeConstraint,
    ) -> Result<(), BevyError> {
        let Some((src_local, _)) = joint(world, constraint.source) else {
            return Ok(());
        };
        let Some((dst_local, _)) = joint(world, constraint.destination) else {
            return Ok(());
        };
        let mut dst_path = Vec::new();
        if !hierarchy_into(world, constraint.destination, &mut dst_path) {
            return Ok(());
        }
        let dst_parent_f64 = socket::affine_in_path(world, &dst_path[1..]);
        if !dst_parent_f64.is_finite() || dst_parent_f64.matrix3.determinant() == 0.0 {
            return Ok(());
        }
        let src_parent = world.get::<ChildOf>(constraint.source).map(ChildOf::parent);
        let dst_parent = world
            .get::<ChildOf>(constraint.destination)
            .map(ChildOf::parent);
        let cached = state.node_constraint_rests.get(&owner).copied();
        let rest = match cached {
            Some(r)
                if r.source == constraint.source
                    && r.destination == constraint.destination
                    && r.src_parent == src_parent
                    && r.dst_parent == dst_parent =>
            {
                r
            }
            _ => {
                let fresh = NodeConstraintRest {
                    source: constraint.source,
                    destination: constraint.destination,
                    src_parent,
                    dst_parent,
                    src_rest: src_local.orientation(),
                    dst_rest: dst_local.orientation(),
                };
                state.node_constraint_rests.insert(owner, fresh);
                fresh
            }
        };

        // Compute source position in destination's parent frame in f64 so Aim stays accurate
        // at large world coordinates (~1e8) without f32 cancellation.
        let mut src_path = Vec::new();
        let Some(src_ws) =
            socket::precise_point(world, constraint.source, Vec3::ZERO, &mut src_path)
        else {
            return Ok(());
        };
        let src_rel_f64 = dst_parent_f64
            .inverse()
            .transform_point3(dvec3!(src_ws[0], src_ws[1], src_ws[2]));
        if !src_rel_f64.is_finite() {
            return Ok(());
        }
        let src_pos_rel = src_rel_f64.as_vec3();

        let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
        let src_idx = builder.add_bone(
            None,
            AfterTransform::new(src_pos_rel, rest.src_rest, Vec3::ONE),
        );
        let dst_idx = builder.add_bone(
            None,
            AfterTransform::new(dst_local.translation, rest.dst_rest, dst_local.scale),
        );
        let Ok((skeleton, remap)) = builder.build() else {
            return Ok(());
        };
        let src_bone = remap.old_to_new[src_idx as usize];
        let dst_bone = remap.old_to_new[dst_idx as usize];
        let Ok(plan) = NodeConstraintPlan::build(
            &skeleton,
            &[NodeConstraint {
                source: src_bone,
                destination: dst_bone,
                kind: constraint.kind.to_afterpose(),
                weight: constraint.weight,
            }],
        ) else {
            return Ok(());
        };
        let mut pose = Pose::from_rest(&skeleton);
        pose.set_local(
            &skeleton,
            src_bone,
            AfterTransform::new(src_pos_rel, src_local.orientation(), Vec3::ONE),
        );
        pose.set_local(&skeleton, dst_bone, nara_to_afterpose_transform(dst_local));
        apply_node_constraints(&skeleton, &mut pose, &plan);
        let solved = pose.local(dst_bone).rotation.normalize();
        if solved.is_finite() {
            state.remember_rotation(constraint.destination, dst_local.rotation, solved);
            if dst_local.rotation != solved {
                set_rotation(world, constraint.destination, solved);
                propagate_pose(world, state, constraint.destination)?;
            }
        }
        Ok(())
    }
}

// ============================================================================
// Motion Warping (delegates to afterpose::warping)
// ============================================================================

pub(super) mod motion_warp {
    use super::*;

    pub(in crate::pose) struct ResolvedMotionWarp {
        pub(in crate::pose) owner: Entity,
        pub(in crate::pose) pelvis: Option<Entity>,
        pub(in crate::pose) spine: Vec<Entity>,
        pub(in crate::pose) forward_ws: Vec3,
        pub(in crate::pose) velocity_ws: Vec3,
        pub(in crate::pose) max_yaw_rad: f32,
        pub(in crate::pose) orientation_alpha: f32,
        pub(in crate::pose) warp_root: bool,
        pub(in crate::pose) root_config: afterpose::warping::MotionWarpConfig,
        pub(in crate::pose) current_time: f32,
    }

    impl ResolvedMotionWarp {
        pub(in crate::pose) fn writes(&self) -> Vec<Entity> {
            let mut out = Vec::new();
            if self.warp_root {
                out.push(self.owner);
            }
            if let Some(pelvis) = self.pelvis {
                out.push(pelvis);
                out.extend(self.spine.iter().copied());
            }
            out
        }

        pub(in crate::pose) fn prepare(
            world: &World,
            owner: Entity,
            warp: &MotionWarp3d,
        ) -> Result<(Self, usize, Vec<Entity>), PoseConstraintStatus> {
            use PoseConstraintStatus::*;
            if !warp.enabled || (!warp.warp_root && warp.orientation_alpha <= 0.0) {
                return Err(Disabled);
            }
            let mut inputs = Vec::new();
            let mut depth = usize::MAX;
            if warp.warp_root {
                let path = hierarchy_path(world, owner).ok_or(MissingJoint)?;
                depth = depth.min(path.len());
                inputs.extend(path);
            }
            let mut pelvis = None;
            let mut spine = Vec::new();
            if warp.orientation_alpha > 0.0 && warp.pelvis.resolve(world, owner).is_some() {
                let p = warp.pelvis.resolve(world, owner).ok_or(MissingJoint)?;
                let p_path = hierarchy_path(world, p).ok_or(InvalidChain)?;
                depth = depth.min(p_path.len());
                inputs.extend(p_path);
                let mut prev = p;
                for s_ref in &warp.spine {
                    let s = s_ref.resolve(world, owner).ok_or(MissingJoint)?;
                    let s_path = hierarchy_path(world, s).ok_or(InvalidChain)?;
                    if !s_path.contains(&prev) || s == prev {
                        return Err(InvalidChain);
                    }
                    inputs.extend(s_path);
                    spine.push(s);
                    prev = s;
                }
                pelvis = Some(p);
            }
            if !warp.warp_root && pelvis.is_none() {
                return Err(Disabled);
            }
            Ok((
                Self {
                    owner,
                    pelvis,
                    spine,
                    forward_ws: warp.forward_ws,
                    velocity_ws: warp.velocity_ws,
                    max_yaw_rad: warp.max_yaw_rad,
                    orientation_alpha: warp.orientation_alpha,
                    warp_root: warp.warp_root,
                    root_config: warp.to_afterpose_root_config(),
                    current_time: warp.current_time,
                },
                depth,
                inputs,
            ))
        }
    }

    pub(in crate::pose) fn solve(
        world: &mut World,
        state: &mut PoseState,
        warp: &ResolvedMotionWarp,
    ) -> Result<(), BevyError> {
        // 1. Traversal root warp (operates in world space, pulls back through parent inverse,
        //    and records both base translation & rotation in PoseState so paused / URO /
        //    post-window frames never double-accumulate).
        if warp.warp_root
            && let Some((local, global)) = joint(world, warp.owner)
            && let Some(parent) = parent_affine(world, warp.owner)
            && socket::invertible(parent)
        {
            let world_rot = socket::extract_rotation(global).unwrap_or(local.orientation());
            let authored_ws =
                AfterTransform::new(Vec3::from(global.translation), world_rot, Vec3::ONE);
            if let Some(warped_ws) = warp_root_transform(
                CoordSystem::RH_Y_UP,
                &warp.root_config,
                warp.current_time,
                authored_ws,
            ) {
                let parent_inv = parent.inverse();
                let warped_local_t = parent_inv.transform_point3(warped_ws.translation);
                let parent_rot = socket::extract_rotation(parent).unwrap_or(Quat::IDENTITY);
                let warped_local_r = (parent_rot.conjugate() * warped_ws.rotation).normalize();
                if warped_local_t.is_finite() && warped_local_r.is_finite() {
                    let mut changed = false;
                    if let Some(mut tf) = world.get_mut::<Transform>(warp.owner) {
                        if tf.translation != warped_local_t {
                            state.remember_translation(
                                warp.owner,
                                local.translation,
                                warped_local_t,
                            );
                            tf.translation = warped_local_t;
                            changed = true;
                        }
                        if tf.rotation != warped_local_r {
                            state.remember_rotation(warp.owner, local.rotation, warped_local_r);
                            tf.rotation = warped_local_r;
                            changed = true;
                        }
                    }
                    if changed {
                        propagate_pose(world, state, warp.owner)?;
                    }
                }
            }
        }

        // 2. Orientation warp (turns pelvis toward travel velocity, counter-rotates spine).
        if let Some(pelvis) = warp.pelvis
            && warp.orientation_alpha > 0.0
        {
            let mut chain_entities = vec![pelvis];
            let mut spine_indices = Vec::with_capacity(warp.spine.len());
            let mut prev = pelvis;
            for &s in &warp.spine {
                let Some(seg) = collect_segment_nodes(world, prev, s, false) else {
                    return Ok(());
                };
                chain_entities.extend(seg);
                spine_indices.push(chain_entities.len() - 1);
                prev = s;
            }
            let Some(parent) = parent_affine(world, pelvis) else {
                return Ok(());
            };
            let Some((skeleton, mut pose, ids)) = build_chain_skeleton(world, &chain_entities)
            else {
                return Ok(());
            };
            pose.set_root(parent);
            pose.refresh_all(&skeleton);

            let spine_bones: Vec<BoneId> = spine_indices.iter().map(|&i| ids[i]).collect();
            let base_rots: Vec<Quat> = ids.iter().map(|&b| pose.local(b).rotation).collect();
            let cfg = OrientationWarpConfig {
                pelvis: ids[0],
                spine: &spine_bones,
                max_yaw: Radians::from_radians(warp.max_yaw_rad),
            };
            let input = OrientationWarpInput {
                forward_ws: warp.forward_ws,
                velocity_ws: warp.velocity_ws,
                alpha: warp.orientation_alpha,
            };
            let applied = solve_orientation_warp(&skeleton, &mut pose, &cfg, &input);
            if applied.get().abs() > 0.0 {
                let mut changed = false;
                for idx in std::iter::once(0).chain(spine_indices.iter().copied()) {
                    let entity = chain_entities[idx];
                    let base = base_rots[idx];
                    let rot = pose.local(ids[idx]).rotation.normalize();
                    if rot.is_finite() {
                        state.remember_rotation(entity, base, rot);
                        if base != rot {
                            set_rotation(world, entity, rot);
                            changed = true;
                        }
                    }
                }
                if changed {
                    propagate_pose(world, state, pelvis)?;
                }
            }
        }
        Ok(())
    }
}

// ============================================================================
// Hit Reaction (delegates to afterpose::hit_reaction)
// ============================================================================

pub(super) mod hit_reaction {
    use super::*;

    pub(in crate::pose) struct HitReactionEntry {
        joints: Vec<Entity>,
        parent_entities: Vec<Option<Entity>>,
        root_indices: Vec<usize>,
        joint_indices: EntityHashMap<usize>,
        is_root: Vec<bool>,
        skeleton: Skeleton,
        ids: Vec<BoneId>,
        state: HitReactionState,
    }

    pub(in crate::pose) fn solve_all(world: &mut World) -> Result<(), BevyError> {
        let dt = world
            .get_resource::<VirtualTime>()
            .map_or(0.0, |t| t.delta.as_secs_f32())
            .max(0.0);

        let owners: Vec<Entity> = world
            .query::<(Entity, &HitReaction3d)>()
            .iter(world)
            .map(|(e, _)| e)
            .collect();

        world.resource_scope(|world, mut pose_state: nara_ecs::Mut<PoseState>| {
            let pose_state = &mut *pose_state;
            if let Some(component) = world.component_id::<HitReaction3d>()
                && let Some(removed) = world.removed_components().get(component)
            {
                if pose_state.removed_hit_reaction.missed_messages(removed) != 0 {
                    pose_state.hit_reactions.clear();
                }
                for removal in pose_state.removed_hit_reaction.read(removed).cloned() {
                    pose_state.hit_reactions.remove(&Entity::from(removal));
                }
            }
            pose_state.hit_reactions.retain(|&owner, _| {
                world.get::<Disabled>(owner).is_none()
                    && world.get::<HitReaction3d>(owner).is_some()
            });

            for owner in owners {
                let Some(component) = world.get::<HitReaction3d>(owner).cloned() else {
                    continue;
                };
                if !component.enabled || component.joints.is_empty() {
                    if let Some(entry) = pose_state.hit_reactions.get_mut(&owner) {
                        entry.state.reset();
                    }
                    continue;
                }

                let mut resolved_joints = Vec::with_capacity(component.joints.len());
                let mut parent_entities = Vec::with_capacity(component.joints.len());
                let mut valid = true;
                for j in &component.joints {
                    if let Some(e) = j.resolve(world, owner)
                        && joint(world, e).is_some()
                    {
                        resolved_joints.push(e);
                        parent_entities.push(world.get::<ChildOf>(e).map(ChildOf::parent));
                    } else {
                        valid = false;
                        break;
                    }
                }
                if !valid || resolved_joints.is_empty() {
                    pose_state.hit_reactions.remove(&owner);
                    continue;
                }

                // Drain queued impulses from component.
                let pending = if !component.pending_impulses.is_empty() {
                    world
                        .get_mut::<HitReaction3d>(owner)
                        .map(|mut c| std::mem::take(&mut c.pending_impulses))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };

                // Rebuild cached skeleton if joint list OR ChildOf parent topology changed.
                let needs_rebuild = pose_state.hit_reactions.get(&owner).is_none_or(|entry| {
                    entry.joints != resolved_joints || entry.parent_entities != parent_entities
                });
                if needs_rebuild {
                    let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
                    let mut root_indices = Vec::new();
                    let mut joint_indices = EntityHashMap::with_capacity(resolved_joints.len());
                    let mut is_root = vec![false; resolved_joints.len()];
                    let mut topology_valid = true;
                    for (idx, &entity) in resolved_joints.iter().enumerate() {
                        // Walk ancestors so intermediate relays between listed joints are detected.
                        let mut parent_idx = None;
                        let mut cursor = parent_entities[idx];
                        let mut has_intermediate_relay = false;
                        while let Some(anc) = cursor {
                            if let Some(&pos) = joint_indices.get(&anc) {
                                parent_idx = Some(pos as u16);
                                break;
                            }
                            has_intermediate_relay = true;
                            cursor = world.get::<ChildOf>(anc).map(ChildOf::parent);
                        }
                        if parent_idx.is_some() && has_intermediate_relay {
                            topology_valid = false;
                            break;
                        }
                        if parent_idx.is_none() {
                            root_indices.push(idx);
                            is_root[idx] = true;
                        }
                        joint_indices.entry(entity).or_insert(idx);
                        let local = *world.get::<Transform>(entity).unwrap();
                        builder.add_bone(parent_idx, nara_to_afterpose_transform(local));
                    }
                    if !topology_valid {
                        pose_state.hit_reactions.remove(&owner);
                        continue;
                    }
                    let Ok((skeleton, remap)) = builder.build() else {
                        pose_state.hit_reactions.remove(&owner);
                        continue;
                    };
                    let ids: Vec<BoneId> = (0..resolved_joints.len())
                        .map(|i| remap.old_to_new[i])
                        .collect();
                    let state = HitReactionState::new(&skeleton);
                    pose_state.hit_reactions.insert(
                        owner,
                        HitReactionEntry {
                            joints: resolved_joints.clone(),
                            parent_entities: parent_entities.clone(),
                            root_indices,
                            joint_indices,
                            is_root,
                            skeleton,
                            ids,
                            state,
                        },
                    );
                }

                let Some(entry) = pose_state.hit_reactions.get_mut(&owner) else {
                    continue;
                };
                if pending.is_empty() && !entry.state.is_active() {
                    continue;
                }

                let root_parent =
                    parent_affine(world, resolved_joints[0]).unwrap_or(Affine3A::IDENTITY);
                let mut pose = Pose::from_rest(&entry.skeleton);
                pose.set_root(root_parent);
                let mut base_rots = Vec::with_capacity(resolved_joints.len());
                for (idx, (&entity, &bone)) in resolved_joints.iter().zip(&entry.ids).enumerate() {
                    let local = *world.get::<Transform>(entity).unwrap();
                    base_rots.push(local.rotation);
                    if idx > 0 && entry.is_root[idx] {
                        let own_parent = parent_affine(world, entity).unwrap_or(Affine3A::IDENTITY);
                        let rel = if socket::invertible(root_parent) {
                            root_parent.inverse() * own_parent * local.affine()
                        } else {
                            local.affine()
                        };
                        let tr = Transform::try_from_affine(rel).unwrap_or(local);
                        pose.set_local(&entry.skeleton, bone, nara_to_afterpose_transform(tr));
                    } else {
                        pose.set_local(&entry.skeleton, bone, nara_to_afterpose_transform(local));
                    }
                }
                pose.refresh_all(&entry.skeleton);

                let cfg = HitReactionConfig {
                    ancestor_weights: component.ancestor_weights.clone().into_boxed_slice(),
                    descendant_weights: component.descendant_weights.clone().into_boxed_slice(),
                    max_angle: Radians::from_radians(component.max_angle_rad),
                    halflife: component.halflife,
                };

                for impulse in pending {
                    if let Some(target_e) = impulse.bone.resolve(world, owner)
                        && let Some(&pos) = entry.joint_indices.get(&target_e)
                    {
                        apply_hit_impulse(
                            &entry.skeleton,
                            &mut pose,
                            &cfg,
                            &mut entry.state,
                            HitImpulse {
                                bone: entry.ids[pos],
                                angular_velocity_ws: impulse.angular_velocity_ws,
                            },
                        );
                    }
                }

                let roots_to_propagate = entry.root_indices.clone();
                if step_hit_reaction(&entry.skeleton, &mut pose, &cfg, &mut entry.state, dt) {
                    let mut changed = false;
                    let mut writeback = Vec::with_capacity(resolved_joints.len());
                    for (idx, ((&entity, &bone), base)) in resolved_joints
                        .iter()
                        .zip(&entry.ids)
                        .zip(base_rots)
                        .enumerate()
                    {
                        let mut solved = pose.local(bone).rotation.normalize();
                        if idx > 0
                            && entry.is_root[idx]
                            && let Some(own_parent) = parent_affine(world, entity)
                        {
                            let rp_rot =
                                socket::extract_rotation(root_parent).unwrap_or(Quat::IDENTITY);
                            let op_rot =
                                socket::extract_rotation(own_parent).unwrap_or(Quat::IDENTITY);
                            solved = (op_rot.conjugate() * rp_rot * solved).normalize();
                        }
                        if solved.is_finite() {
                            writeback.push((entity, base, solved));
                        }
                    }
                    for (entity, base, solved) in writeback {
                        pose_state.remember_rotation(entity, base, solved);
                        if base != solved {
                            set_rotation(world, entity, solved);
                            changed = true;
                        }
                    }
                    if changed {
                        for root_idx in roots_to_propagate {
                            propagate_pose(world, pose_state, resolved_joints[root_idx])?;
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

// ============================================================================
// Spring Bone Secondary Motion (delegates to afterpose::spring_bone)
// ============================================================================

pub(super) mod spring {
    use super::*;

    // Exact `Duration::from_secs_f64(1.0 / 120.0).as_secs_f32()` so a single 120 Hz frame
    // always executes one full substep without falling 1 ULP short of the accumulator step.
    const FIXED_DT: f32 = 0.008_333_333;
    const MAX_SUBSTEPS: u32 = 8;

    #[derive(Clone, Copy)]
    pub(super) struct ColliderWorld {
        origin: [f64; 3],
        shape: SpringCollider3d,
        affine_no_trans: Affine3A,
        max_stretch: f64,
        bounds: Bounds,
    }

    impl ColliderWorld {
        pub(super) fn from_world(
            origin: [f64; 3],
            shape: SpringCollider3d,
            global: &GlobalTransform,
        ) -> Option<Self> {
            let affine = global.affine();
            if !affine.is_finite() {
                return None;
            }
            let max_stretch = maximum_stretch(affine.matrix3.into());
            if !max_stretch.is_finite() {
                return None;
            }
            let affine_no_trans = Affine3A {
                matrix3: affine.matrix3,
                translation: Vec3::ZERO.into(),
            };
            let bounds = match shape {
                SpringCollider3d::Sphere { offset, radius } => {
                    if !offset.is_finite() || !radius.is_finite() || radius <= 0.0 {
                        return None;
                    }
                    let c = affine.transform_vector3(offset);
                    let r = f64::from(radius) * max_stretch;
                    let pad = r + 1e-5 * f64::from(c.abs().max_element());
                    Bounds {
                        min: std::array::from_fn(|i| origin[i] + f64::from(c[i]) - pad),
                        max: std::array::from_fn(|i| origin[i] + f64::from(c[i]) + pad),
                    }
                }
                SpringCollider3d::Capsule { start, end, radius } => {
                    if !start.is_finite()
                        || !end.is_finite()
                        || !radius.is_finite()
                        || radius <= 0.0
                    {
                        return None;
                    }
                    let a = affine.transform_vector3(start);
                    let b = affine.transform_vector3(end);
                    let r = f64::from(radius) * max_stretch;
                    let pad = r + 1e-5 * f64::from(a.abs().max(b.abs()).max_element());
                    Bounds {
                        min: std::array::from_fn(|i| origin[i] + f64::from(a[i].min(b[i])) - pad),
                        max: std::array::from_fn(|i| origin[i] + f64::from(a[i].max(b[i])) + pad),
                    }
                }
                SpringCollider3d::InsideSphere { offset, radius } => {
                    if !offset.is_finite() || !radius.is_finite() || radius <= 0.0 {
                        return None;
                    }
                    Bounds::INFINITE
                }
                SpringCollider3d::InsideCapsule { start, end, radius } => {
                    if !start.is_finite()
                        || !end.is_finite()
                        || !radius.is_finite()
                        || radius <= 0.0
                    {
                        return None;
                    }
                    Bounds::INFINITE
                }
                SpringCollider3d::Plane { offset, normal } => {
                    if !offset.is_finite()
                        || !normal.is_finite()
                        || normal.length_squared() <= 1e-12
                    {
                        return None;
                    }
                    Bounds::INFINITE
                }
            };
            Some(Self {
                origin,
                shape,
                affine_no_trans,
                max_stretch,
                bounds,
            })
        }

        fn to_external(self, anchor: [f64; 3]) -> ExternalSpringCollider {
            let rel_origin =
                Vec3::from_array(std::array::from_fn(|i| (self.origin[i] - anchor[i]) as f32));
            let world_transform = Affine3A {
                matrix3: self.affine_no_trans.matrix3,
                translation: rel_origin.into(),
            };
            // For sphere/capsule outside shapes, preserve exact maximum_stretch radius under
            // non-uniform collider parent scales matching afterpose's world-space resolution.
            let shape = match self.shape {
                SpringCollider3d::Sphere { offset, radius } => ColliderShape::Sphere {
                    offset: self.affine_no_trans.transform_vector3(offset),
                    radius: (f64::from(radius) * self.max_stretch) as f32,
                    inside: false,
                },
                SpringCollider3d::Capsule { start, end, radius } => ColliderShape::Capsule {
                    head: self.affine_no_trans.transform_vector3(start),
                    tail: self.affine_no_trans.transform_vector3(end),
                    radius: (f64::from(radius) * self.max_stretch) as f32,
                    inside: false,
                },
                _ => self.shape.to_afterpose_shape(),
            };
            let wt = match self.shape {
                SpringCollider3d::Sphere { .. } | SpringCollider3d::Capsule { .. } => {
                    Affine3A::from_translation(rel_origin)
                }
                _ => world_transform,
            };
            ExternalSpringCollider {
                shape,
                world_transform: wt,
            }
        }
    }

    #[derive(Clone, Copy)]
    pub(super) struct Bounds {
        min: [f64; 3],
        max: [f64; 3],
    }

    impl Bounds {
        const INFINITE: Self = Self {
            min: [f64::NEG_INFINITY; 3],
            max: [f64::INFINITY; 3],
        };

        fn intersects(self, other: Self) -> bool {
            (0..3).all(|i| self.min[i] <= other.max[i] && other.min[i] <= self.max[i])
        }

        fn chain(origin: [f64; 3], max_reach: f64, radius: f32) -> Self {
            let pad = max_reach + f64::from(radius.max(0.0)) + 1e-4;
            Self {
                min: std::array::from_fn(|i| origin[i] - pad),
                max: std::array::from_fn(|i| origin[i] + pad),
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    struct Anchor {
        parent: Option<Entity>,
        generation: u64,
        position: [f64; 3],
    }

    #[derive(Clone, PartialEq)]
    struct RigSignature {
        joints: Vec<Entity>,
        skeleton_entities: Vec<Entity>,
        offsets: Vec<[u32; 3]>,
        stiffness_bits: u32,
        drag_bits: u32,
        radius_bits: u32,
        max_angle_bits: u32,
        gravity_bits: [u32; 3],
    }

    pub(super) struct CachedSpring {
        signature: RigSignature,
        skeleton: Skeleton,
        joint_bone_ids: Vec<BoneId>,
        config: SpringRigConfig,
        state: SpringRigState,
        pose: Pose,
        anchor: Option<Anchor>,
        last_targets: Vec<Vec3>,
    }

    #[derive(Default)]
    pub(super) struct History {
        cached: Option<CachedSpring>,
    }

    #[derive(Clone, Copy)]
    pub(super) struct Frame<'a> {
        pub(super) dt: f32,
        pub(super) time: f64,
        pub(super) wind: Option<WorldWind3d>,
        pub(super) colliders: &'a [(Entity, ColliderWorld)],
    }

    #[derive(Default)]
    pub(super) struct ChainWork {
        pub(super) joints: Vec<Entity>,
        pub(super) path: Vec<Entity>,
        pub(super) offsets: Vec<Vec3>,
        pub(super) locals: Vec<Transform>,
        pub(super) relays: Vec<Affine3A>,
        pub(super) relay_scratch: Vec<Entity>,
        pub(super) skeleton_bones: Vec<(Entity, Transform)>,
        pub(super) joint_bone_ids: Vec<BoneId>,
        pub(super) targets: Vec<Vec3>,
        pub(super) colliders: Vec<ExternalSpringCollider>,
        pub(super) resolved_colliders: Vec<ResolvedCollider>,
        pub(super) rotations: Vec<Quat>,
    }

    #[derive(Default)]
    pub(in crate::pose) struct SpringWork {
        last_restore_generation: u64,
        time: f64,
        removed: RemovedComponentReader<SpringBone3d>,
        histories: EntityHashMap<History>,
        owners: Vec<(Entity, usize)>,
        colliders: Vec<(Entity, ColliderWorld)>,
        path: Vec<Entity>,
        chain: ChainWork,
    }

    pub(in crate::pose) type SpringOwners = QueryState<(Entity, &'static SpringBone3d)>;
    pub(in crate::pose) type SpringColliders =
        QueryState<(Entity, &'static SpringCollider3d, &'static GlobalTransform)>;
    pub(in crate::pose) type SceneWind = QueryState<(Entity, &'static WorldWind3d)>;

    pub(in crate::pose) fn collect_socket_dependencies(
        world: &mut World,
        sockets: &mut BTreeSet<Entity>,
    ) {
        let mut path = Vec::new();
        for (owner, spring) in world.query::<(Entity, &SpringBone3d)>().iter(world) {
            if !spring.enabled {
                continue;
            }
            if let Some(root) = spring.joints.first().and_then(|j| j.resolve(world, owner))
                && hierarchy_into(world, root, &mut path)
            {
                for &entity in &path {
                    if socket::owns_pose(world, entity) {
                        sockets.insert(entity);
                    }
                }
            }
            for collider_ref in &spring.colliders {
                if let Some(collider) = collider_ref.resolve(world, owner)
                    && hierarchy_into(world, collider, &mut path)
                {
                    for &entity in &path {
                        if socket::owns_pose(world, entity) {
                            sockets.insert(entity);
                        }
                    }
                }
            }
        }
        for (collider, _) in world.query::<(Entity, &SpringCollider3d)>().iter(world) {
            if hierarchy_into(world, collider, &mut path) {
                for &entity in &path {
                    if socket::owns_pose(world, entity) {
                        sockets.insert(entity);
                    }
                }
            }
        }
    }

    /// Samples Nara's `WorldWind3d` at exact f64 world coordinates with periodic spatial phase
    /// wrapping so springs at `1_000_000_000.0` match springs near the origin.
    fn sample_world_wind(wind: WorldWind3d, abs_pos: [f64; 3], time: f64) -> Vec3 {
        let dir2 = wind.direction.try_normalize().unwrap_or(Vec2::X);
        let dir = Vec3::new(dir2.x, 0.0, dir2.y);
        let side = Vec3::new(-dir2.y, 0.0, dir2.x);
        let base_speed = wind.speed.max(0.0);

        let scale = f64::from(wind.noise_scale.max(1e-3));
        let phase_x = ((abs_pos[0] / scale).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
        let phase_z = ((abs_pos[2] / scale).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
        let spatial = (phase_x + phase_z * 1.37).sin();

        let gust_freq = f64::from(wind.gust_frequency.max(0.0));
        let gust_phase = ((time * gust_freq).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
        let gust = wind.gust_strength * (0.5 + 0.5 * (gust_phase + spatial).sin());

        let turb = wind.turbulence * (phase_x * 1.7 - phase_z * 2.1 + (time as f32) * 2.3).cos();
        let speed = (base_speed * (1.0 + gust)).max(0.0);
        dir * speed + side * (speed * turb)
    }

    #[inline]
    fn has_nonzero_direction(v: Vec3) -> bool {
        if !v.is_finite() {
            return false;
        }
        let len_sq = v.length_squared();
        len_sq.is_infinite() || len_sq > EPS * EPS
    }

    fn is_valid_collider_shape(shape: &ColliderShape) -> bool {
        let radius_ok = |r: f32| r.is_finite() && r >= 0.0;
        match *shape {
            ColliderShape::Sphere { offset, radius, .. } => offset.is_finite() && radius_ok(radius),
            ColliderShape::Capsule {
                head, tail, radius, ..
            } => head.is_finite() && tail.is_finite() && radius_ok(radius),
            ColliderShape::TaperedCapsule {
                head,
                tail,
                radius0,
                radius1,
            } => head.is_finite() && tail.is_finite() && radius_ok(radius0) && radius_ok(radius1),
            ColliderShape::Obb {
                offset,
                rotation,
                half_extents,
            } => {
                let norm = rotation.length_squared();
                offset.is_finite()
                    && norm.is_finite()
                    && norm > EPS * EPS
                    && half_extents.is_finite()
                    && half_extents.min_element() >= 0.0
            }
            ColliderShape::HalfSpacePlane { offset, normal } => {
                offset.is_finite() && has_nonzero_direction(normal)
            }
        }
    }

    /// Resolves external colliders into world/simulation space using `afterpose 0.4.0`'s exact
    /// [`SpringColliderConfig::resolve`] geometry (minimum-stretch / Gershgorin scale for
    /// containment shapes and inverse-transpose normalized normals for oblique planes, cleanly
    /// skipping singular or non-finite transforms without producing NaN).
    fn resolve_external_colliders(
        external: &[ExternalSpringCollider],
        out: &mut Vec<ResolvedCollider>,
    ) {
        out.clear();
        for c in external {
            if !c.world_transform.is_finite() || !is_valid_collider_shape(&c.shape) {
                continue;
            }
            let resolved = SpringColliderConfig {
                bone: BoneId(0),
                shape: c.shape,
            }
            .resolve(c.world_transform);
            if is_valid_collider_shape(&resolved.shape) {
                out.push(resolved);
            }
        }
    }

    /// Evaluates the signed clearance from `point` (with `hit_radius`) to one resolved collider.
    #[inline]
    fn single_collider_clearance(point: Vec3, hit_radius: f32, collider: &ResolvedCollider) -> f32 {
        let hit = hit_radius.max(0.0);
        match collider.shape {
            ColliderShape::Sphere {
                offset,
                radius,
                inside,
            } => {
                let dist = point.distance(offset);
                if inside {
                    (radius - hit) - dist
                } else {
                    dist - (radius + hit)
                }
            }
            ColliderShape::Capsule {
                head,
                tail,
                radius,
                inside,
            } => {
                let ab = tail - head;
                let ab_len_sq = ab.length_squared();
                let t = if ab_len_sq > 1e-12 {
                    ((point - head).dot(ab) / ab_len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dist = point.distance(head + ab * t);
                if inside {
                    (radius - hit) - dist
                } else {
                    dist - (radius + hit)
                }
            }
            ColliderShape::HalfSpacePlane { offset, normal } => (point - offset).dot(normal) - hit,
            _ => {
                let pushed = collider.resolve_point(point, hit, Vec3::Y);
                let delta = pushed - point;
                let len = delta.length();
                if len > EPS { -len } else { 0.0 }
            }
        }
    }

    /// Evaluates the minimum signed clearance from `point` (with `hit_radius`) to all resolved
    /// colliders.
    fn min_collider_clearance(point: Vec3, hit_radius: f32, colliders: &[ResolvedCollider]) -> f32 {
        colliders
            .iter()
            .map(|c| single_collider_clearance(point, hit_radius, c))
            .fold(f32::INFINITY, f32::min)
    }

    /// Numerically stable angle in `[0, PI]` between two unit directions, avoiding cosine
    /// precision loss for zero and near-zero cone angles.
    #[inline]
    fn unit_angle_between(a: Vec3, b: Vec3) -> f32 {
        2.0 * (0.5 * (a - b).length()).clamp(0.0, 1.0).asin()
    }

    #[inline]
    fn clamp_to_cone(dir: Vec3, rest_dir: Vec3, max_angle: f32) -> Vec3 {
        if max_angle >= PI - 1e-4 {
            return dir;
        }
        if max_angle <= 1e-6 {
            return rest_dir;
        }
        if unit_angle_between(dir, rest_dir) <= max_angle {
            return dir;
        }
        let tangent = dir - rest_dir * dir.dot(rest_dir);
        let side = tangent
            .try_normalize()
            .unwrap_or_else(|| perpendicular(rest_dir));
        let (s, c) = max_angle.sin_cos();
        (rest_dir * c + side * s).normalize()
    }

    #[inline]
    fn is_better_candidate(
        cand_clear: f32,
        cand_align: f32,
        best_clear: f32,
        best_align: f32,
    ) -> bool {
        let cand_ok = cand_clear >= -1e-6;
        let best_ok = best_clear >= -1e-6;
        if cand_ok && !best_ok {
            true
        } else if !cand_ok && best_ok {
            false
        } else if cand_ok {
            cand_align > best_align + 1e-7
                || ((cand_align - best_align).abs() <= 1e-7 && cand_clear > best_clear)
        } else {
            cand_clear > best_clear + 1e-7
                || ((cand_clear - best_clear).abs() <= 1e-7 && cand_align > best_align)
        }
    }

    /// Moves `dir` on the parent-space length sphere to clear a single resolved collider using
    /// pulled-back gradient marching + bisection (matching `afterpose`'s `lock_contact`), with
    /// full 4-axis orthogonal tangent escape whenever the push normal is zero or collinear.
    #[allow(clippy::too_many_arguments)]
    fn lock_single_collider(
        dir: Vec3,
        tip_dir: Vec3,
        rest_dir: Vec3,
        max_angle: f32,
        joint_pivot: Affine3A,
        length: f32,
        hit_radius: f32,
        collider: &ResolvedCollider,
    ) -> Vec3 {
        let clearance = |d: Vec3| -> f32 {
            let p = joint_pivot.transform_point3(d * length);
            single_collider_clearance(p, hit_radius, collider)
        };
        let c0 = clearance(dir);
        if c0 >= -1e-6 {
            return dir;
        }
        let p = joint_pivot.transform_point3(dir * length);
        let fallback = joint_pivot.transform_vector3(dir);
        let push = collider.resolve_point(p, hit_radius, fallback) - p;
        let push_len = push.length();
        let gradient = if push_len > EPS {
            joint_pivot.matrix3.transpose() * (push / push_len)
        } else {
            Vec3::ZERO
        };
        let tangent = gradient - dir * dir.dot(gradient);
        let tangent_len = tangent.length();
        let has_gradient = tangent_len > EPS;
        let basis = if has_gradient {
            tangent / tangent_len
        } else {
            perpendicular(dir)
        };
        let cross = dir
            .cross(basis)
            .try_normalize()
            .unwrap_or_else(|| perpendicular(basis));
        let has_cone = max_angle < PI - 1e-4;
        let in_cone = |d: Vec3| !has_cone || unit_angle_between(d, rest_dir) <= max_angle + 1e-6;

        let mut best_dir = dir;
        let mut best_clear = c0;
        let mut best_in_cone = in_cone(dir);
        let mut best_align = dir.dot(tip_dir);

        let initial_hi = if has_gradient {
            (push_len / (length * tangent_len).max(EPS)).clamp(0.001, 0.25)
        } else {
            0.125
        };

        for (idx, axis) in [basis, cross, -basis, -cross].into_iter().enumerate() {
            let at = |theta: f32| -> Vec3 {
                let (s, c) = theta.sin_cos();
                (dir * c + axis * s).normalize()
            };
            let mut lo = 0.0_f32;
            let mut hi = initial_hi;
            let mut axis_best_dir = dir;
            let mut axis_best_clear = c0;
            let mut found_clear = false;
            loop {
                let trial = at(hi);
                let c = clearance(trial);
                if c >= -1e-6 {
                    let target = c.min(0.0);
                    for _ in 0..17 {
                        let mid = 0.5 * (lo + hi);
                        if clearance(at(mid)) >= target {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    axis_best_dir = at(hi);
                    axis_best_clear = clearance(axis_best_dir);
                    found_clear = true;
                    break;
                }
                if c > axis_best_clear {
                    axis_best_clear = c;
                    axis_best_dir = trial;
                }
                if hi >= PI {
                    break;
                }
                lo = hi;
                hi = (hi + hi.min(0.25)).min(PI);
            }
            if has_gradient && idx == 0 && found_clear {
                return axis_best_dir;
            }
            let cand_in_cone = in_cone(axis_best_dir);
            let cand_align = axis_best_dir.dot(tip_dir);
            let cand_ok = axis_best_clear >= -1e-6;
            let best_ok = best_clear >= -1e-6;
            let better = if cand_ok && !best_ok {
                true
            } else if !cand_ok && best_ok {
                false
            } else if cand_ok {
                (cand_in_cone && !best_in_cone)
                    || (cand_in_cone == best_in_cone && cand_align > best_align + 1e-7)
            } else {
                axis_best_clear > best_clear + 1e-7
            };
            if better {
                best_dir = axis_best_dir;
                best_clear = axis_best_clear;
                best_in_cone = cand_in_cone;
                best_align = cand_align;
            }
        }
        best_dir
    }

    /// Escapes a stalled/collinear multi-collider fixed point by searching all four orthogonal
    /// tangent great-circle directions on the length sphere against combined clearance.
    #[allow(clippy::too_many_arguments)]
    fn escape_stalled_direction(
        dir: Vec3,
        tip_dir: Vec3,
        rest_dir: Vec3,
        max_angle: f32,
        joint_pivot: Affine3A,
        length: f32,
        hit_radius: f32,
        colliders: &[ResolvedCollider],
    ) -> Vec3 {
        let has_cone = max_angle < PI - 1e-4;
        let eval = |d: Vec3| -> (Vec3, f32) {
            let clamped = if has_cone {
                clamp_to_cone(d, rest_dir, max_angle)
            } else {
                d
            };
            let p = joint_pivot.transform_point3(clamped * length);
            (clamped, min_collider_clearance(p, hit_radius, colliders))
        };
        let (mut best_dir, mut best_clear) = eval(dir);
        let mut best_align = best_dir.dot(tip_dir);
        let u = perpendicular(dir);
        let v = dir
            .cross(u)
            .try_normalize()
            .unwrap_or_else(|| perpendicular(u));
        for axis in [u, v, -u, -v] {
            let at = |theta: f32| -> Vec3 {
                let (s, c) = theta.sin_cos();
                (dir * c + axis * s).normalize()
            };
            let mut lo = 0.0_f32;
            let mut hi = 0.125_f32;
            loop {
                let (trial, c) = eval(at(hi));
                if c >= -1e-6 {
                    let target = c.min(0.0);
                    for _ in 0..17 {
                        let mid = 0.5 * (lo + hi);
                        if eval(at(mid)).1 >= target {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    let (refined, rc) = eval(at(hi));
                    let ralign = refined.dot(tip_dir);
                    if is_better_candidate(rc, ralign, best_clear, best_align) {
                        best_dir = refined;
                        best_clear = rc;
                        best_align = ralign;
                    }
                    break;
                }
                let align = trial.dot(tip_dir);
                if is_better_candidate(c, align, best_clear, best_align) {
                    best_dir = trial;
                    best_clear = c;
                    best_align = align;
                }
                if hi >= PI {
                    break;
                }
                lo = hi;
                hi = (hi + hi.min(0.25)).min(PI);
            }
        }
        best_dir
    }

    /// Resolves tip direction into the feasible intersection of the bone cone limit and
    /// resolved external sphere/capsule/plane contacts around the link's actual pivot
    /// `joint_pivot`.
    fn enforce_cone_and_contact(
        tip_dir: Vec3,
        rest_dir: Vec3,
        max_angle: f32,
        joint_pivot: Affine3A,
        length: f32,
        hit_radius: f32,
        colliders: &[ResolvedCollider],
    ) -> Vec3 {
        if max_angle <= 1e-6 {
            return rest_dir;
        }
        let has_cone = max_angle < PI - 1e-4;
        let min_clearance = |d: Vec3| -> f32 {
            if colliders.is_empty() {
                return f32::INFINITY;
            }
            let p = joint_pivot.transform_point3(d * length);
            min_collider_clearance(p, hit_radius, colliders)
        };

        let in_cone = !has_cone || unit_angle_between(tip_dir, rest_dir) <= max_angle + 1e-6;
        if in_cone && min_clearance(tip_dir) >= -1e-6 {
            return tip_dir;
        }

        // Start from the closest in-cone direction to `tip_dir`. If it is already clear of all
        // colliders, it is the globally optimal feasible direction.
        let start = clamp_to_cone(tip_dir, rest_dir, max_angle);
        if colliders.is_empty() {
            return start;
        }
        let mut best_dir = start;
        let mut best_clear = min_clearance(start);
        let mut best_align = start.dot(tip_dir);
        if best_clear >= -1e-6 {
            return start;
        }

        // Phase 1: Alternating length-sphere contact projections (exact tangent-angle bisection
        // per collider + cone projection), tracking the best in-cone interior candidate.
        let mut cur = start;
        for _ in 0..32 {
            let prev = cur;
            for collider in colliders {
                cur = lock_single_collider(
                    cur,
                    tip_dir,
                    rest_dir,
                    max_angle,
                    joint_pivot,
                    length,
                    hit_radius,
                    collider,
                );
            }
            if has_cone {
                cur = clamp_to_cone(cur, rest_dir, max_angle);
            }
            let c = min_clearance(cur);
            let align = cur.dot(tip_dir);
            if is_better_candidate(c, align, best_clear, best_align) {
                best_dir = cur;
                best_clear = c;
                best_align = align;
            }
            if c >= -1e-6 {
                break;
            }
            if (cur - prev).length_squared() <= 1e-12 {
                let escaped = escape_stalled_direction(
                    cur,
                    tip_dir,
                    rest_dir,
                    max_angle,
                    joint_pivot,
                    length,
                    hit_radius,
                    colliders,
                );
                let ec = min_clearance(escaped);
                let ealign = escaped.dot(tip_dir);
                if is_better_candidate(ec, ealign, best_clear, best_align) {
                    best_dir = escaped;
                    best_clear = ec;
                    best_align = ealign;
                }
                break;
            }
        }

        if !has_cone {
            return best_dir;
        }

        // Phase 2: Global cone-rim search (64 coarse samples + 16-step local ternary refinement).
        // Never overwrite a strictly better interior solution with a worse cone-rim direction.
        let (sin_lim, cos_lim) = max_angle.sin_cos();
        let u = perpendicular(rest_dir);
        let v = rest_dir.cross(u).normalize();
        let rim_dir = |theta: f32| -> Vec3 {
            let (s, c) = theta.sin_cos();
            (rest_dir * cos_lim + (u * c + v * s) * sin_lim).normalize()
        };
        let mut rim_best_dir = rim_dir(0.0);
        let mut rim_best_clear = f32::NEG_INFINITY;
        let mut rim_best_align = f32::NEG_INFINITY;
        let mut rim_best_angle = 0.0_f32;
        const SAMPLES: usize = 64;
        for i in 0..SAMPLES {
            let theta = TAU * (i as f32) / (SAMPLES as f32);
            let d = rim_dir(theta);
            let c = min_clearance(d);
            let align = d.dot(tip_dir);
            if is_better_candidate(c, align, rim_best_clear, rim_best_align) {
                rim_best_clear = c;
                rim_best_align = align;
                rim_best_dir = d;
                rim_best_angle = theta;
            }
        }
        let mut step = TAU / (SAMPLES as f32);
        let mut center_angle = rim_best_angle;
        for _ in 0..16 {
            let mut improved = false;
            for delta in [-step * 0.5, step * 0.5] {
                let theta = center_angle + delta;
                let d = rim_dir(theta);
                let c = min_clearance(d);
                let align = d.dot(tip_dir);
                if is_better_candidate(c, align, rim_best_clear, rim_best_align) {
                    rim_best_clear = c;
                    rim_best_align = align;
                    rim_best_dir = d;
                    center_angle = theta;
                    improved = true;
                }
            }
            if !improved {
                step *= 0.5;
            }
        }
        if is_better_candidate(rim_best_clear, rim_best_align, best_clear, best_align) {
            best_dir = rim_best_dir;
        }
        best_dir
    }

    pub(super) fn simulate(
        world: &World,
        owner: Entity,
        spring: &SpringBone3d,
        frame: Frame<'_>,
        history: &mut History,
        work: &mut ChainWork,
    ) -> Option<()> {
        if !spring.enabled
            || spring.joints.len() < 2
            || !spring.gravity.is_finite()
            || ![
                spring.stiffness,
                spring.drag,
                spring.radius,
                spring.wind_sensitivity,
                spring.max_angle,
                spring.teleport_distance,
            ]
            .into_iter()
            .all(f32::is_finite)
        {
            return None;
        }
        work.joints.clear();
        for joint_ref in &spring.joints {
            work.joints.push(joint_ref.resolve(world, owner)?);
        }
        let root = work.joints[0];
        if !hierarchy_into(world, root, &mut work.path) {
            return None;
        }

        let mut parent = socket::affine_in_path(world, &work.path[1..]);
        let position = socket::affine_in_path(world, &work.path).translation;
        if !position.is_finite() {
            return None;
        }
        let position = position.to_array();
        let origin_exempt = work
            .path
            .iter()
            .any(|&entity| world.get::<OriginExempt>(entity).is_some());
        let origin_offset = if origin_exempt {
            [0.0; 3]
        } else {
            world
                .get_resource::<nara_scene::WorldOriginOffset3d>()
                .copied()
                .unwrap_or_default()
                .accumulated_offset
        };
        let absolute_position = [
            position[0] + origin_offset[0],
            position[1] + origin_offset[1],
            position[2] + origin_offset[2],
        ];
        parent.translation = Vec3::ZERO.as_dvec3();
        let parent_a = parent.as_affine3a();
        if !socket::invertible(parent_a) {
            return None;
        }

        let link_count = work.joints.len() - 1;
        work.offsets.clear();
        work.locals.clear();
        work.relays.clear();
        work.skeleton_bones.clear();
        work.joint_bone_ids.clear();
        work.targets.clear();

        // Validate every link (reject socket-owned tips or relays without allocating in steady state).
        let mut animated_parent = parent_a;
        let mut max_chain_reach = 0.0_f64;
        for idx in 0..link_count {
            let p_ent = work.joints[idx];
            let c_ent = work.joints[idx + 1];
            if p_ent == c_ent {
                return None;
            }
            let p_local = *world.get::<Transform>(p_ent)?;
            if !p_local.rotation.is_finite() || !p_local.affine().is_finite() {
                return None;
            }
            // Walk from child up to parent without allocating, separating `c_ent`'s own
            // transform from strictly intermediate relay entities `(p_ent, c_ent)`.
            work.relay_scratch.clear();
            let mut cur = c_ent;
            if socket::owns_pose(world, cur) {
                return None;
            }
            let child_affine = if let Some(tf) = world.get::<Transform>(cur) {
                if !tf.rotation.is_finite() || !tf.affine().is_finite() {
                    return None;
                }
                tf.affine()
            } else {
                Affine3A::IDENTITY
            };
            let mut hops = 0usize;
            let mut tip_in_parent = Vec3::ZERO;
            let mut relay_affine = Affine3A::IDENTITY;
            let mut found = false;
            let mut next = world.get::<ChildOf>(cur)?.parent();
            while hops < MAX_CHAIN_HOPS {
                if next == p_ent {
                    tip_in_parent = Vec3::from((relay_affine * child_affine).translation);
                    found = true;
                    break;
                }
                cur = next;
                if socket::owns_pose(world, cur) {
                    return None;
                }
                if let Some(tf) = world.get::<Transform>(cur) {
                    if !tf.rotation.is_finite() || !tf.affine().is_finite() {
                        return None;
                    }
                    relay_affine = tf.affine() * relay_affine;
                    if idx + 1 < link_count {
                        work.relay_scratch.push(cur);
                    }
                }
                next = world.get::<ChildOf>(cur)?.parent();
                hops += 1;
            }
            if !found
                || !relay_affine.is_finite()
                || !tip_in_parent.is_finite()
                || tip_in_parent.length_squared() <= 1e-12
            {
                return None;
            }
            let mut local = p_local;
            if idx == 0 {
                local.translation = Vec3::ZERO;
            }
            let model = animated_parent * local.affine();
            let target_tip = model.transform_point3(tip_in_parent);
            if !target_tip.is_finite() {
                return None;
            }
            let seg_len = f64::from(Vec3::from(model.translation).distance(target_tip));
            max_chain_reach += seg_len;
            let bone_id = BoneId(u16::try_from(work.skeleton_bones.len()).ok()?);
            work.joint_bone_ids.push(bone_id);
            work.skeleton_bones.push((p_ent, local));
            for &relay_ent in work.relay_scratch.iter().rev() {
                if let Some(&tf) = world.get::<Transform>(relay_ent) {
                    let _ = u16::try_from(work.skeleton_bones.len()).ok()?;
                    work.skeleton_bones.push((relay_ent, tf));
                }
            }
            work.locals.push(local);
            work.offsets.push(tip_in_parent);
            work.relays.push(relay_affine);
            work.targets.push(target_tip);
            animated_parent = model * relay_affine;
        }

        // Check if cached afterpose rig matches current topology & parameters (ZERO alloc on match!).
        let gravity_bits = spring.gravity.to_array().map(f32::to_bits);
        let stiffness_bits = spring.stiffness.max(0.0).to_bits();
        let drag_bits = spring.drag.max(0.0).to_bits();
        let radius_bits = spring.radius.max(0.0).to_bits();
        let max_angle_bits = spring.max_angle.clamp(0.0, PI).to_bits();

        let matches_cache = history.cached.as_ref().is_some_and(|c| {
            c.signature.joints == work.joints
                && c.signature.skeleton_entities.len() == work.skeleton_bones.len()
                && c.signature
                    .skeleton_entities
                    .iter()
                    .zip(&work.skeleton_bones)
                    .all(|(a, (b, _))| a == b)
                && c.signature.stiffness_bits == stiffness_bits
                && c.signature.drag_bits == drag_bits
                && c.signature.radius_bits == radius_bits
                && c.signature.max_angle_bits == max_angle_bits
                && c.signature.gravity_bits == gravity_bits
                && c.signature.offsets.len() == work.offsets.len()
                && c.signature
                    .offsets
                    .iter()
                    .zip(&work.offsets)
                    .all(|(a, b)| *a == b.to_array().map(f32::to_bits))
        });

        if !matches_cache {
            let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
            for (bone_idx, &(_, local)) in work.skeleton_bones.iter().enumerate() {
                let p = bone_idx.checked_sub(1).map(|p| p as u16);
                builder.add_bone(p, nara_to_afterpose_transform(local));
            }
            let (skeleton, remap) = builder.build().ok()?;
            for (bone_idx, &mapped) in remap.old_to_new.iter().enumerate() {
                debug_assert_eq!(mapped, BoneId(bone_idx as u16));
            }
            let joint_bone_ids: Vec<BoneId> = work
                .joint_bone_ids
                .iter()
                .map(|b| remap.old_to_new[b.index()])
                .collect();
            let mut rig_builder = SpringRigBuilder::new(&skeleton);
            rig_builder.substep = SubstepConfig {
                fixed_dt: FIXED_DT,
                max_substeps: MAX_SUBSTEPS,
                constraint_iterations: 4,
                interpolate_output: false,
                max_angular_speed: None,
            };
            let step_drag = 1.0 - (-spring.drag.max(0.0) * FIXED_DT).exp();
            let g_len = spring.gravity.length();
            let g_dir = if g_len > EPS {
                spring.gravity / g_len
            } else {
                Vec3::NEG_Y
            };
            let max_angle = spring.max_angle.clamp(0.0, PI);
            let limit = if max_angle < PI - 1e-4 {
                JointLimit::Cone {
                    max_angle: Radians(max_angle),
                    local_frame: Quat::IDENTITY,
                }
            } else {
                JointLimit::None
            };
            let mut nodes = Vec::with_capacity(link_count);
            for (idx, &offset) in work.offsets.iter().enumerate().take(link_count) {
                let bone_id = joint_bone_ids[idx];
                let parent_node = idx
                    .checked_sub(1)
                    .filter(|&prev| skeleton.parent(bone_id) == Some(joint_bone_ids[prev]));
                let mut node = SpringNodeConfig::new(bone_id, parent_node, offset);
                node.drag = step_drag;
                node.force_response = 1.0;
                // Directional stiffness pulls along each link's rest axis (matching VRM 1.0 and
                // cantilever multi-link droop without pulling lower links artificially up to y=0).
                node.stiffness = StiffnessModel::VrmDirectional(spring.stiffness.max(0.0) / 60.0);
                node.hit_radius = spring.radius.max(0.0);
                node.gravity_dir = g_dir;
                node.gravity_accel = g_len;
                // Afterpose 0.4 projects each joint in its solved parent space.
                node.limit = limit;
                nodes.push(node);
            }
            let mut chain = SpringChainConfig::new(nodes);
            chain.sim_space = SimSpace::World;
            chain.target_pose = TargetPoseSource::AnimatedPose;
            rig_builder.add_chain(chain);
            let config = rig_builder.build().ok()?;
            let state = SpringRigState::new(&config);
            let pose = Pose::from_rest(&skeleton);
            let signature = RigSignature {
                joints: work.joints.clone(),
                skeleton_entities: work.skeleton_bones.iter().map(|&(e, _)| e).collect(),
                offsets: work
                    .offsets
                    .iter()
                    .map(|o| o.to_array().map(f32::to_bits))
                    .collect(),
                stiffness_bits,
                drag_bits,
                radius_bits,
                max_angle_bits,
                gravity_bits,
            };
            history.cached = Some(CachedSpring {
                signature,
                skeleton,
                joint_bone_ids,
                config,
                state,
                pose,
                anchor: None,
                last_targets: work.targets.clone(),
            });
        }

        let cached = history.cached.as_mut()?;

        // Check teleport / parent change / SpatialDiscontinuity.
        let anchor = Anchor {
            parent: world.get::<ChildOf>(root).map(ChildOf::parent),
            generation: work
                .path
                .iter()
                .filter_map(|&entity| world.get::<SpatialDiscontinuity>(entity))
                .fold(0, |stamp, marker| stamp.wrapping_add(marker.generation())),
            position: absolute_position,
        };
        let threshold = spring.teleport_distance.max(0.0);
        let frame_shift = cached.anchor.map_or(Vec3::ZERO, |previous| {
            let [x, y, z] = previous.position;
            Vec3::new(
                (x - absolute_position[0]) as f32,
                (y - absolute_position[1]) as f32,
                (z - absolute_position[2]) as f32,
            )
        });
        let teleported = cached.anchor.is_some_and(|previous| {
            previous.parent != anchor.parent
                || previous.generation != anchor.generation
                || frame_shift.length() > threshold
                || cached.last_targets.len() != work.targets.len()
                || cached
                    .last_targets
                    .iter()
                    .zip(&work.targets)
                    .any(|(&prev_t, &cur_t)| (prev_t + frame_shift).distance(cur_t) > threshold)
        });
        let first_frame = cached.anchor.is_none();
        if teleported {
            cached.state.reset();
        } else if !first_frame && frame_shift != Vec3::ZERO {
            // Translate particle history into the new anchor-relative origin preserving world inertia.
            cached.state.shift_origin(&cached.config, frame_shift);
        }
        cached.anchor = Some(anchor);
        cached.last_targets.clear();
        cached.last_targets.extend_from_slice(&work.targets);

        // Populate `cached.pose` with animated locals (including any intermediate relays) in
        // anchor-relative frame (zero alloc!).
        cached.pose.set_root(parent_a);
        for (bone_idx, &(_, local)) in work.skeleton_bones.iter().enumerate() {
            cached.pose.set_local(
                &cached.skeleton,
                BoneId(bone_idx as u16),
                nara_to_afterpose_transform(local),
            );
        }
        cached.pose.refresh_all(&cached.skeleton);

        // Broadphase collider filtering (reuses work.colliders buffer, ZERO heap allocation!).
        work.colliders.clear();
        if spring.colliders.is_empty() {
            if !frame.colliders.is_empty() {
                let reach = Bounds::chain(position, max_chain_reach * 2.0, spring.radius);
                for &(_, c) in frame.colliders {
                    if reach.intersects(c.bounds) {
                        work.colliders.push(c.to_external(position));
                    }
                }
            }
        } else {
            for collider_ref in &spring.colliders {
                if let Some(target_e) = collider_ref.resolve(world, owner)
                    && let Ok(idx) = frame.colliders.binary_search_by_key(&target_e, |c| c.0)
                {
                    work.colliders
                        .push(frame.colliders[idx].1.to_external(position));
                }
            }
        }

        let constant_wind = if let Some(wind) = frame.wind
            && spring.wind_sensitivity > 0.0
        {
            sample_world_wind(wind, absolute_position, frame.time) * spring.wind_sensitivity
        } else {
            Vec3::ZERO
        };

        let forces = ExternalForceInput {
            constant_wind,
            external_colliders: &work.colliders,
            ..Default::default()
        };
        // Seed freshly constructed springs at animated pose before advancing their first frame
        // so single-substep frames (`dt = 1/120`) immediately integrate gravity and contacts.
        // On teleports, run only the `dt = 0` reset pass so momentum is discarded cleanly.
        if first_frame && !teleported {
            step_spring_bones(
                &cached.skeleton,
                &mut cached.pose,
                &cached.config,
                &mut cached.state,
                &forces,
                0.0,
                &mut NoopDebugSink,
            );
        }
        let step_dt = if teleported { 0.0 } else { frame.dt.max(0.0) };
        step_spring_bones(
            &cached.skeleton,
            &mut cached.pose,
            &cached.config,
            &mut cached.state,
            &forces,
            step_dt,
            &mut NoopDebugSink,
        );

        // Pre-resolve active colliders once per chain into `work.resolved_colliders` (zero alloc
        // in steady state) using `afterpose 0.4.0`'s exact scale and oblique plane math.
        resolve_external_colliders(&work.colliders, &mut work.resolved_colliders);

        // The native solver owns joint projection. Check the final ECS affine because relay
        // transforms may differ from the projected parent. A feasible direction is unchanged.
        // Nara collides endpoints only, so never apply a second rod/pivot correction.
        work.rotations.clear();
        let max_angle = spring.max_angle.clamp(0.0, PI);
        let hit_radius = spring.radius.max(0.0);
        let mut link_parent = parent_a;
        for idx in 0..link_count {
            let bone_id = cached.joint_bone_ids[idx];
            let mut rot = cached.pose.local(bone_id).rotation.normalize();
            let local = work.locals[idx];
            let joint_pivot = link_parent * Affine3A::from_translation(local.translation);
            let scaled = local.scale * work.offsets[idx];
            let seg_len = scaled.length();
            if seg_len > EPS && (max_angle < PI - 1e-4 || !work.resolved_colliders.is_empty()) {
                let rest_dir = (local.orientation() * scaled) / seg_len;
                let solved_dir = (rot * scaled) / seg_len;
                let refined = enforce_cone_and_contact(
                    solved_dir,
                    rest_dir,
                    max_angle,
                    joint_pivot,
                    seg_len,
                    hit_radius,
                    &work.resolved_colliders,
                );
                if (refined - solved_dir).length_squared() > 1e-12 {
                    let arc = Quat::from_rotation_arc(solved_dir, refined);
                    let mapped = arc * solved_dir;
                    let cross = mapped.cross(refined);
                    let residual =
                        Quat::from_xyzw(cross.x, cross.y, cross.z, 1.0 + mapped.dot(refined))
                            .normalize();
                    rot = (residual * arc * rot).normalize();
                }
            }
            if !rot.is_finite() {
                return None;
            }
            let solved_local = Transform {
                translation: local.translation,
                rotation: rot,
                scale: local.scale,
            };
            link_parent = link_parent * solved_local.affine() * work.relays[idx];
            work.rotations.push(rot);
        }
        Some(())
    }

    pub(in crate::pose) fn solve(
        world: &mut World,
        owners_query: &mut SpringOwners,
        colliders_query: &mut SpringColliders,
        wind_query: &mut SceneWind,
        mut work: Local<SpringWork>,
    ) {
        let _fp = verim::fp_guard::DeterministicFpGuard::enter();
        let work = &mut *work;
        let restore_gen = world
            .get_resource::<nara_app::FixedRestoreGeneration>()
            .map_or(0, |g| g.get());
        if restore_gen != work.last_restore_generation {
            work.last_restore_generation = restore_gen;
            work.histories.clear();
            work.time = 0.0;
        }
        // Drop histories for removed SpringBone3d components.
        if let Some(component) = world.component_id::<SpringBone3d>()
            && let Some(removed) = world.removed_components().get(component)
        {
            if work.removed.missed_messages(removed) != 0 {
                work.histories.clear();
            }
            for entity in work.removed.read(removed).cloned() {
                work.histories.remove(&Entity::from(entity));
            }
        }

        let dt = world
            .get_resource::<VirtualTime>()
            .map_or(0.0, |t| t.delta.as_secs_f32())
            .max(0.0);
        work.time += f64::from(dt);
        let sim_time = work.time;

        // Gather WorldWind3d (deterministic lowest Entity if multiple exist).
        let wind = wind_query
            .iter(world)
            .min_by_key(|&(e, _)| e)
            .map(|(_, w)| *w);

        // Gather active SpringBone3d owners sorted by root depth, then Entity.
        work.owners.clear();
        for (owner, spring) in owners_query.iter(world) {
            if !spring.enabled || spring.joints.len() < 2 {
                continue;
            }
            let depth = spring
                .joints
                .first()
                .and_then(|j| j.resolve(world, owner))
                .and_then(|root| {
                    hierarchy_into(world, root, &mut work.path).then_some(work.path.len())
                })
                .unwrap_or(usize::MAX);
            work.owners.push((owner, depth));
        }
        // Clear history when a spring is removed, disabled, or invalid (< 2 joints) so
        // re-enabling starts cleanly without inheriting stale momentum.
        work.histories.retain(|&owner, _| {
            world.get::<Disabled>(owner).is_none()
                && world
                    .get::<SpringBone3d>(owner)
                    .is_some_and(|spring| spring.enabled && spring.joints.len() >= 2)
        });

        if work.owners.is_empty() {
            return;
        }
        work.owners
            .sort_unstable_by_key(|&(owner, depth)| (depth, owner));

        // Gather all world colliders once per frame (sorted by Entity for binary_search).
        work.colliders.clear();
        for (entity, &shape, global) in colliders_query.iter(world) {
            if let Some(origin) = socket::precise_point(world, entity, Vec3::ZERO, &mut work.path)
                && let Some(c) = ColliderWorld::from_world(origin, shape, global)
            {
                work.colliders.push((entity, c));
            }
        }
        work.colliders.sort_unstable_by_key(|&(e, _)| e);

        // Simulate each spring chain and write back rotations (spatial propagation runs
        // in `SpatialSet::SpatialPropagatePose` right after `SecondaryMotion` with zero alloc).
        let frame = Frame {
            dt,
            time: sim_time,
            wind,
            colliders: &work.colliders,
        };

        for &(owner, _) in &work.owners {
            let Some(spring) = world.get::<SpringBone3d>(owner) else {
                continue;
            };
            let history = work.histories.entry(owner).or_default();
            if simulate(world, owner, spring, frame, history, &mut work.chain).is_none() {
                work.histories.remove(&owner);
                continue;
            }
            {
                let mut pose_state = world.resource_mut::<PoseState>();
                for ((&entity, local), &rot) in work
                    .chain
                    .joints
                    .iter()
                    .zip(work.chain.locals.iter())
                    .zip(work.chain.rotations.iter())
                {
                    let base = local.rotation;
                    pose_state.springs_changed |= base != rot;
                    pose_state.remember_rotation(entity, base, rot);
                }
            }
            for (&entity, &rot) in work.chain.joints.iter().zip(work.chain.rotations.iter()) {
                set_rotation(world, entity, rot);
            }
        }
    }

    #[cfg(test)]
    mod allocation_tests {
        include!("../../tests/unit/pose/spring_allocations.rs");
    }

    #[cfg(test)]
    mod spring_regression_tests {
        use std::time::Duration;

        use nara_ecs::{IntoSystem, bevy_ecs::system::System as _};
        use nara_scene::spatial::{propagate_spatial, register_spatial};

        use super::*;
        use crate::pose::{capture_references, restore_procedural_pose};

        #[test]
        fn p1_5_narrow_feasible_cone_interior_converges_and_is_not_overwritten_by_rim() {
            let n = Vec3::new(1.0, 1.0, 0.0).normalize();
            let external = [ExternalSpringCollider {
                shape: ColliderShape::HalfSpacePlane {
                    offset: n * 0.9,
                    normal: n,
                },
                world_transform: Affine3A::IDENTITY,
            }];
            let mut resolved = Vec::new();
            resolve_external_colliders(&external, &mut resolved);

            let dir = enforce_cone_and_contact(
                Vec3::X,
                Vec3::X,
                FRAC_PI_2,
                Affine3A::IDENTITY,
                1.0,
                0.0,
                &resolved,
            );
            assert!(dir.is_finite());
            let angle = unit_angle_between(dir, Vec3::X);
            assert!(
                angle <= FRAC_PI_2 + 1e-4,
                "refined direction {dir:?} exceeded PI/2 cone: angle={angle}"
            );
            let clearance = min_collider_clearance(dir, 0.0, &resolved);
            assert!(
                clearance >= -1e-4,
                "narrow feasible cone interior must clear plane (dot >= 0.9), got dir={dir:?}, dot={}, clearance={clearance}",
                dir.dot(n)
            );
            // Verify we found the optimal interior contact (~0.9446 alignment with +X)
            // rather than snapping to the infeasible cone rim (dot 0.707107).
            assert!(
                dir.x > 0.9,
                "expected interior solution close to +X, got {dir:?}"
            );
        }

        #[test]
        fn p1_6_resolved_colliders_match_afterpose_scale_and_inverse_transpose_plane_normals() {
            // 1) Scaled InsideSphere: local r=1, uniform scale=2 -> world radius 2.0.
            //    And non-uniform scale=(3, 2, 4) -> min-stretch world radius 2.0.
            let mut resolved = Vec::new();
            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::Sphere {
                        offset: Vec3::ZERO,
                        radius: 1.0,
                        inside: true,
                    },
                    world_transform: Affine3A::from_scale(Vec3::splat(2.0)),
                }],
                &mut resolved,
            );
            assert_eq!(resolved.len(), 1);
            let clear_inside = min_collider_clearance(Vec3::new(1.5, 0.0, 0.0), 0.0, &resolved);
            assert!(
                (clear_inside - 0.5).abs() < 1e-5,
                "uniform 2x InsideSphere clearance at x=1.5 should be +0.5, got {clear_inside}"
            );

            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::Sphere {
                        offset: Vec3::ZERO,
                        radius: 1.0,
                        inside: true,
                    },
                    world_transform: Affine3A::from_scale(Vec3::new(3.0, 2.0, 4.0)),
                }],
                &mut resolved,
            );
            let clear_nonuniform = min_collider_clearance(Vec3::new(1.5, 0.0, 0.0), 0.0, &resolved);
            assert!(
                (clear_nonuniform - 0.5).abs() < 1e-5,
                "non-uniform (3,2,4) InsideSphere min-stretch radius=2.0 clearance at x=1.5 should be +0.5, got {clear_nonuniform}"
            );

            // 2) Scaled InsideCapsule: local head=(0,-1,0), tail=(0,1,0), r=0.5, scale=(2,3,2)
            //    -> world segment (0,-3,0)..(0,3,0), min-stretch radius = 0.5 * 2 = 1.0.
            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::Capsule {
                        head: Vec3::new(0.0, -1.0, 0.0),
                        tail: Vec3::new(0.0, 1.0, 0.0),
                        radius: 0.5,
                        inside: true,
                    },
                    world_transform: Affine3A::from_scale(Vec3::new(2.0, 3.0, 2.0)),
                }],
                &mut resolved,
            );
            let cap_clear = min_collider_clearance(Vec3::new(0.75, 2.5, 0.0), 0.0, &resolved);
            assert!(
                (cap_clear - 0.25).abs() < 1e-5,
                "scaled InsideCapsule clearance at (0.75, 2.5, 0) should be +0.25, got {cap_clear}"
            );

            // 3) Non-uniformly scaled oblique HalfSpacePlane:
            //    Local plane x + y = 0 (normal = (1, 1, 0).normalize()).
            //    Under scale (2, 1, 1), point (2, -1, 0) lies ON the transformed plane
            //    (inverse of (2, -1, 0) is (1, -1, 0) where x + y = 0!).
            //    The true world normal is (M^-1)^T * (1, 1, 0) = (0.5, 1.0, 0.0).normalize().
            //    Wrong matrix3 * normal = (2, 1, 0).normalize() would falsely give dot > 0 at (2, -1, 0)!
            let local_n = Vec3::new(1.0, 1.0, 0.0).normalize();
            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::HalfSpacePlane {
                        offset: Vec3::ZERO,
                        normal: local_n,
                    },
                    world_transform: Affine3A::from_scale(Vec3::new(2.0, 1.0, 1.0)),
                }],
                &mut resolved,
            );
            assert_eq!(resolved.len(), 1);
            let on_plane = min_collider_clearance(Vec3::new(2.0, -1.0, 0.0), 0.0, &resolved);
            assert!(
                on_plane.abs() < 1e-5,
                "point (2,-1,0) lies exactly on scale(2,1,1)-transformed x+y=0 plane, got clearance={on_plane}"
            );
            let expected_n = Vec3::new(0.5, 1.0, 0.0).normalize();
            let probe = Vec3::new(1.0, 0.0, 0.0);
            let probe_clear = min_collider_clearance(probe, 0.0, &resolved);
            assert!(
                (probe_clear - probe.dot(expected_n)).abs() < 1e-5,
                "expected inverse-transpose plane clearance {}, got {probe_clear}",
                probe.dot(expected_n)
            );

            // 4) Singular transform on HalfSpacePlane must be skipped cleanly without NaN.
            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::HalfSpacePlane {
                        offset: Vec3::ZERO,
                        normal: Vec3::Y,
                    },
                    world_transform: Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0)),
                }],
                &mut resolved,
            );
            assert!(
                resolved.is_empty(),
                "singular HalfSpacePlane transform should be skipped safely"
            );
        }

        #[test]
        fn p2_2_collinear_sphere_center_and_capsule_axis_escape_laterally() {
            // Sphere center coincides with bone tip (1, 0, 0), max_angle = PI.
            let mut resolved = Vec::new();
            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::Sphere {
                        offset: Vec3::X,
                        radius: 0.5,
                        inside: false,
                    },
                    world_transform: Affine3A::IDENTITY,
                }],
                &mut resolved,
            );
            let escaped = enforce_cone_and_contact(
                Vec3::X,
                Vec3::X,
                PI,
                Affine3A::IDENTITY,
                1.0,
                0.0,
                &resolved,
            );
            assert!(escaped.is_finite());
            let clearance = min_collider_clearance(escaped, 0.0, &resolved);
            assert!(
                clearance >= -1e-4,
                "coincident sphere center must escape laterally, got dir={escaped:?}, clearance={clearance}"
            );

            // Capsule axis coincides with bone tip (1, 0, 0), max_angle = PI.
            resolve_external_colliders(
                &[ExternalSpringCollider {
                    shape: ColliderShape::Capsule {
                        head: Vec3::new(1.0, -1.0, 0.0),
                        tail: Vec3::new(1.0, 1.0, 0.0),
                        radius: 0.4,
                        inside: false,
                    },
                    world_transform: Affine3A::IDENTITY,
                }],
                &mut resolved,
            );
            let escaped_cap = enforce_cone_and_contact(
                Vec3::X,
                Vec3::X,
                PI,
                Affine3A::IDENTITY,
                1.0,
                0.0,
                &resolved,
            );
            assert!(escaped_cap.is_finite());
            let cap_clearance = min_collider_clearance(escaped_cap, 0.0, &resolved);
            assert!(
                cap_clearance >= -1e-4,
                "coincident capsule axis must escape laterally, got dir={escaped_cap:?}, clearance={cap_clearance}"
            );
        }

        #[test]
        fn embedded_pivot_does_not_deflect_a_clear_two_link_chain() {
            let mut world = World::new();
            register_spatial(&mut world);
            world.init_resource::<PoseState>();
            world.insert_resource(VirtualTime {
                delta: Duration::from_millis(16),
                ..Default::default()
            });
            let root = world.spawn(Transform::IDENTITY).id();
            let mid = world
                .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
                .id();
            let tip = world
                .spawn((Transform::from_translation(Vec3::Y), ChildOf(mid)))
                .id();
            let sphere = world
                .spawn((
                    Transform::from_translation(Vec3::X * 0.2),
                    SpringCollider3d::Sphere {
                        offset: Vec3::ZERO,
                        radius: 0.25,
                    },
                ))
                .id();
            let mut chain = SpringBone3d::new([root, mid, tip]);
            chain.colliders = vec![sphere.into()];
            chain.gravity = Vec3::ZERO;
            chain.radius = 0.05;
            chain.max_angle = 0.5;
            world.spawn(chain);
            let mut system = IntoSystem::<(), (), _>::into_system(solve);
            system.initialize(&mut world);
            for _ in 0..8 {
                restore_procedural_pose(&mut world);
                capture_references(&mut world);
                world.run_system_cached(propagate_spatial).unwrap();
                system
                    .run_without_applying_deferred((), &mut world)
                    .unwrap();
                world.run_system_cached(propagate_spatial).unwrap();
                for (entity, y) in [(mid, 1.), (tip, 2.)] {
                    let p = world.get::<GlobalTransform>(entity).unwrap().translation();
                    assert!(
                        p.abs_diff_eq(Vec3::Y * y, 1e-5),
                        "unexpected pivot correction {p:?}"
                    );
                }
            }
        }

        #[test]
        fn p2_3_intermediate_relay_rotation_and_nonuniform_scale_preserve_collider_clearance() {
            let mut world = World::new();
            register_spatial(&mut world);
            world.init_resource::<PoseState>();
            world.insert_resource(VirtualTime {
                delta: Duration::from_millis(16),
                ..Default::default()
            });

            // Multi-link spring chain: root -> relay (rot_y(90 deg) + scale(2, 1, 1)) -> mid -> tip.
            // At rest:
            //   root at (0, 0, 0)
            //   relay at local (1, 0, 0), rot_y(+PI/2), scale(2, 1, 1)
            //   mid at relay-local (0, 0, 0) => world (1, 0, 0)
            //   tip at mid-local (1, 0, 0) => relay scales to (2, 0, 0) then rot_y(+PI/2) => (0, 0, -2)
            //   so rest world tip is at (1, 0, -2)!
            let root = world.spawn(Transform::IDENTITY).id();
            let relay = world
                .spawn((
                    Transform {
                        translation: Vec3::X,
                        rotation: Quat::from_rotation_y(FRAC_PI_2),
                        scale: Vec3::new(2.0, 1.0, 1.0),
                    },
                    ChildOf(root),
                ))
                .id();
            let mid = world.spawn((Transform::IDENTITY, ChildOf(relay))).id();
            let tip = world
                .spawn((Transform::from_translation(Vec3::X), ChildOf(mid)))
                .id();

            // Place a world half-space plane requiring z >= -1.0 (which the rest tip at z = -2.0
            // deeply penetrates!). If the relay's 90 deg rotation & 2x scale were dropped, the
            // solver would place tip near (2, 0, 0) where z = 0 >= -1.0 and leave it unpushed!
            let plane = world
                .spawn((
                    Transform::from_translation(Vec3::new(0.0, 0.0, -1.0)),
                    SpringCollider3d::Plane {
                        offset: Vec3::ZERO,
                        normal: Vec3::Z,
                    },
                ))
                .id();

            let mut spring = SpringBone3d::new([root, mid, tip]);
            spring.gravity = Vec3::new(0.0, 0.0, -15.0);
            spring.stiffness = 0.2;
            spring.radius = 0.05;
            spring.colliders = vec![plane.into()];
            world.spawn(spring);

            let mut system = IntoSystem::<(), (), _>::into_system(solve);
            system.initialize(&mut world);

            for _ in 0..10 {
                restore_procedural_pose(&mut world);
                capture_references(&mut world);
                world.run_system_cached(propagate_spatial).unwrap();
                system
                    .run_without_applying_deferred((), &mut world)
                    .unwrap();
                world.run_system_cached(propagate_spatial).unwrap();
            }

            let tip_world = world.get::<GlobalTransform>(tip).unwrap().translation();
            let mid_world = world.get::<GlobalTransform>(mid).unwrap().translation();
            // Plane requires z >= -1.0 + hit_radius (0.05) = -0.95.
            assert!(
                tip_world.z >= -0.95 - 1e-3,
                "tip through rotated+nonuniformly-scaled relay violated world plane z >= -0.95: tip={tip_world:?}, mid={mid_world:?}"
            );
            assert!(
                tip_world.is_finite() && mid_world.is_finite(),
                "transforms must remain finite"
            );
        }

        #[test]
        fn p2_4_zero_cone_locks_tightly_and_micro_contact_correction_writes_back() {
            // 1) max_angle = 0.0 must reject a 0.003 rad deflection (where cos(0.003) = 0.9999955
            //    previously slipped past `cos_lim - 1e-5`!).
            let deflected = Quat::from_rotation_z(0.003) * Vec3::X;
            let locked = enforce_cone_and_contact(
                deflected,
                Vec3::X,
                0.0,
                Affine3A::IDENTITY,
                1.0,
                0.0,
                &[],
            );
            assert!(
                unit_angle_between(locked, Vec3::X) <= 1e-6,
                "max_angle=0.0 must lock tightly to rest_dir without 0.003 rad drift, got angle={}",
                unit_angle_between(locked, Vec3::X)
            );

            // 2) Tiny cone limit (0.001 rad) must also clamp a 0.003 rad deflection accurately.
            let tight = enforce_cone_and_contact(
                deflected,
                Vec3::X,
                0.001,
                Affine3A::IDENTITY,
                1.0,
                0.0,
                &[],
            );
            let tight_angle = unit_angle_between(tight, Vec3::X);
            assert!(
                (tight_angle - 0.001).abs() < 1e-5,
                "expected 0.001 rad cone clamp, got {tight_angle}"
            );

            // 3) Micro contact correction (~2e-4 rad, where dot = 1 - 2e-8 > 1 - 1e-7) must be
            //    written back to the joint rotation in `simulate` rather than dropped!
            let mut world = World::new();
            register_spatial(&mut world);
            let root = world.spawn(Transform::IDENTITY).id();
            let tip = world
                .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
                .id();
            // Plane at y = 2e-4 requires tip.y >= 2e-4 (~0.0002 rad upward lift from +X).
            let plane = world
                .spawn((
                    Transform::from_translation(Vec3::new(0.0, 2e-4, 0.0)),
                    SpringCollider3d::Plane {
                        offset: Vec3::ZERO,
                        normal: Vec3::Y,
                    },
                ))
                .id();
            world.run_system_cached(propagate_spatial).unwrap();
            let mut path = Vec::new();
            let origin = socket::precise_point(&world, plane, Vec3::ZERO, &mut path).unwrap();
            let global = world.get::<GlobalTransform>(plane).unwrap();
            let shape = *world.get::<SpringCollider3d>(plane).unwrap();
            let colliders = [(
                plane,
                ColliderWorld::from_world(origin, shape, global).unwrap(),
            )];
            let frame = Frame {
                dt: 1.0 / 120.0,
                time: 0.0,
                wind: None,
                colliders: &colliders,
            };
            let mut spring = SpringBone3d::new([root, tip]);
            spring.gravity = Vec3::ZERO;
            spring.stiffness = 1.0;
            spring.colliders = vec![plane.into()];
            let mut work = ChainWork::default();
            simulate(
                &world,
                root,
                &spring,
                frame,
                &mut History::default(),
                &mut work,
            )
            .unwrap();
            let solved_tip = work.rotations[0] * Vec3::X;
            assert!(
                solved_tip.y >= 2e-4 - 1e-5,
                "micro contact lift of 2e-4 rad must write back into rotation, got tip={solved_tip:?}"
            );
        }
    }
}
