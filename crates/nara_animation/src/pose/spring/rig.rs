use super::{Entity, EntityHashSet, SpringBone3d, Vec3, World, socket};
use crate::{pose::space::EPS, skeletal_clip::nara_to_afterpose_transform};
use afterpose::{
    BoneId, CoordSystem, JointLimit, Pose, Radians, Skeleton, SkeletonBuilder,
    spring_bone::{
        ExternalSpringCollider, ResolvedCollider, SimSpace, SpringChainConfig, SpringNodeConfig,
        SpringRigBuilder, SpringRigConfig, SpringRigState, StiffnessModel, SubstepConfig,
        TargetPoseSource,
    },
};
use nara_core::{Affine3A, Quat};
use nara_scene::spatial::{ChildOf, OriginExempt, Transform};
use std::f32::consts::PI;

const MAX_CHAIN_HOPS: usize = 1024;
// Exact `Duration::from_secs_f64(1.0 / 120.0).as_secs_f32()` so a single 120 Hz frame
// always executes one full substep without falling 1 ULP short of the accumulator step.
pub(super) const FIXED_DT: f32 = 0.008_333_333;
const MAX_SUBSTEPS: u32 = 8;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Anchor {
    pub(super) parent: Option<Entity>,
    pub(super) generation: u64,
    pub(super) position: [f64; 3],
}

#[derive(Clone, PartialEq)]
struct RigSignature {
    joints: Vec<Entity>,
    topology: Vec<(Entity, bool)>,
    origin_exempt: bool,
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
    pub(super) skeleton: Skeleton,
    pub(super) joint_bone_ids: Vec<BoneId>,
    pub(super) config: SpringRigConfig,
    pub(super) state: SpringRigState,
    pub(super) pose: Pose,
    pub(super) predicted: Pose,
    pub(super) restore_generation: u64,
    pub(super) anchor: Option<Anchor>,
    pub(super) last_targets: Vec<Vec3>,
}

#[derive(Default)]
pub(super) struct History {
    cached: Option<CachedSpring>,
}

#[derive(Default)]
pub(super) struct ChainWork {
    pub(super) joints: Vec<Entity>,
    pub(super) path: Vec<Entity>,
    seen: EntityHashSet,
    topology: Vec<(Entity, bool)>,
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

impl History {
    pub(super) fn uses_any(&self, removed: &EntityHashSet) -> bool {
        self.cached.as_ref().is_some_and(|c| {
            c.signature
                .topology
                .iter()
                .any(|(e, _)| removed.contains(e))
        })
    }
}

pub(super) struct PreparedRig<'a> {
    pub(super) cached: &'a mut CachedSpring,
    pub(super) parent_a: Affine3A,
    pub(super) position: [f64; 3],
    pub(super) absolute_position: [f64; 3],
    pub(super) origin_exempt: bool,
    pub(super) max_chain_reach: f64,
}

pub(super) fn prepare<'a>(
    world: &World,
    owner: Entity,
    spring: &SpringBone3d,
    history: &'a mut History,
    work: &mut ChainWork,
) -> Option<PreparedRig<'a>> {
    if !spring.enabled
        || spring.joints.len() < 2
        || spring.joints.len() > crate::pose::chain::MAX_NODES
        || !spring.gravity.is_finite()
        || !spring.gravity.length().is_finite()
        || !spring.max_angle.is_finite()
        || ![
            spring.stiffness,
            spring.drag,
            spring.radius,
            spring.wind_sensitivity,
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
    work.path.clear();
    crate::pose::chain::append_path_with_scratch(world, root, &mut work.path, &mut work.seen)
        .ok()?;

    work.topology.clear();
    work.topology.extend(
        work.path
            .iter()
            .map(|&e| (e, world.get::<Transform>(e).is_some())),
    );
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
    if !absolute_position.iter().all(|v| v.is_finite()) {
        return None;
    }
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
    // The Frobenius norm bounds parent stretch in every possible solved direction.
    // Subsequent joint rotations are isometries, so propagate only scale and relays.
    let stretch = |a: Affine3A| {
        a.matrix3
            .to_cols_array()
            .into_iter()
            .map(|x| f64::from(x).powi(2))
            .sum::<f64>()
            .sqrt()
    };
    let mut parent_stretch = stretch(parent_a);
    let mut max_chain_reach = 0.0_f64;
    for idx in 0..link_count {
        let p_ent = work.joints[idx];
        let c_ent = work.joints[idx + 1];
        if p_ent == c_ent || work.topology.len() >= crate::pose::chain::MAX_NODES {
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
        work.topology
            .push((cur, world.get::<Transform>(cur).is_some()));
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
            if work.topology.len() >= crate::pose::chain::MAX_NODES {
                return None;
            }
            work.topology
                .push((cur, world.get::<Transform>(cur).is_some()));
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
        max_chain_reach +=
            parent_stretch * (local.scale.as_dvec3() * tip_in_parent.as_dvec3()).length();
        parent_stretch *= f64::from(local.scale.abs().max_element());
        if relay_affine != Affine3A::IDENTITY {
            parent_stretch *= stretch(relay_affine);
        }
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
    let bits = |v: f32| (v + 0.0).to_bits();
    let max_angle = spring.max_angle.clamp(0.0, PI);
    let gravity_bits = spring.gravity.to_array().map(bits);
    let stiffness_bits = bits(spring.stiffness.max(0.0));
    let drag_bits = bits(spring.drag.max(0.0));
    let radius_bits = bits(spring.radius.max(0.0));
    let max_angle_bits = bits(max_angle);

    let matches_cache = history.cached.as_ref().is_some_and(|c| {
        c.signature.joints == work.joints
            && c.signature.topology == work.topology
            && c.signature.origin_exempt == origin_exempt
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
                .all(|(a, b)| *a == b.to_array().map(bits))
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
            // Afterpose projects each joint in its solved parent space.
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
            topology: work.topology.clone(),
            origin_exempt,
            skeleton_entities: work.skeleton_bones.iter().map(|&(e, _)| e).collect(),
            offsets: work
                .offsets
                .iter()
                .map(|o| o.to_array().map(bits))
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
            predicted: pose.clone(),
            restore_generation: 0,
            pose,
            anchor: None,
            last_targets: work.targets.clone(),
        });
    }
    Some(PreparedRig {
        cached: history.cached.as_mut()?,
        parent_a,
        position,
        absolute_position,
        origin_exempt,
        max_chain_reach,
    })
}

#[test]
fn signed_zero_preserves_spring_state_and_nonfinite_angles_are_rejected() {
    let mut world = World::new();
    let root = world.spawn(Transform::IDENTITY).id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    let mut spring = SpringBone3d::new([root, tip]);
    spring.gravity = Vec3::ZERO;
    spring.max_angle = 0.;
    let mut history = History::default();
    let mut work = ChainWork::default();
    prepare(&world, root, &spring, &mut history, &mut work)
        .unwrap()
        .cached
        .restore_generation = 7;
    spring.gravity = Vec3::splat(-0.);
    spring.max_angle = -0.;
    assert_eq!(
        prepare(&world, root, &spring, &mut history, &mut work)
            .unwrap()
            .cached
            .restore_generation,
        7
    );
    for angle in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        spring.max_angle = angle;
        assert!(prepare(&world, root, &spring, &mut history, &mut work).is_none());
    }
}
