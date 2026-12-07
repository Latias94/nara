use nara_core::{Affine3A, Mat3, Quat, Vec3};
use nara_ecs::{Component, Entity, World, bevy_ecs::error::BevyError};
use nara_scene::spatial::{GlobalTransform3d, Transform3d};

use super::{
    PoseState, hierarchy_path, joint, math, parent_affine, propagate_pose, reach, set_rotation,
};

/// A preferred bend direction for a two-link joint chain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IkPole3d {
    WorldPosition(Vec3),
    Entity(Entity),
    /// Direction in the root joint's pre-IK local space.
    LocalHint(Vec3),
}

/// Solves two segments by rotating `root` and `mid`. Fixed intermediary nodes, including
/// transformless hierarchy relays, are supported. Authored translations and scales are preserved.
/// The solver operates in the root's parent affine space, where the ancestor scale does not
/// change the link lengths. Each frame uses the unprocessed animation/base rotations.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct TwoBoneIk3d {
    pub root: Entity,
    pub mid: Entity,
    pub tip: Entity,
    /// Target in world space when `target_entity` is absent.
    pub target: Vec3,
    pub target_entity: Option<Entity>,
    /// Point in the target entity's local space.
    pub target_offset: Vec3,
    pub pole: Option<IkPole3d>,
    pub weight: f32,
    /// Maximum reach as a fraction of the farthest reachable distance.
    pub max_stretch: f32,
    /// Minimum reach as a fraction of the farthest reachable distance, bounded by chain geometry.
    pub min_stretch: f32,
    /// An optional world-space tip orientation, blended with its pre-IK world orientation.
    pub align_tip_rotation: Option<Quat>,
    pub enabled: bool,
}

impl TwoBoneIk3d {
    #[must_use]
    pub fn new(root: Entity, mid: Entity, tip: Entity, target: Vec3) -> Self {
        Self {
            root,
            mid,
            tip,
            target,
            ..Self::default()
        }
    }
}

impl Default for TwoBoneIk3d {
    fn default() -> Self {
        Self {
            root: Entity::PLACEHOLDER,
            mid: Entity::PLACEHOLDER,
            tip: Entity::PLACEHOLDER,
            target: Vec3::ZERO,
            target_entity: None,
            target_offset: Vec3::ZERO,
            pole: None,
            weight: 1.0,
            max_stretch: 0.999,
            min_stretch: 0.001,
            align_tip_rotation: None,
            enabled: true,
        }
    }
}

pub(super) fn validate_chain(world: &World, solver: &TwoBoneIk3d) -> Option<(usize, Vec<Entity>)> {
    let [root, mid, tip] = [solver.root, solver.mid, solver.tip];
    let mut path = hierarchy_path(world, tip)?;
    let mid_index = path.iter().position(|&entity| entity == mid)?;
    let root_index = path.iter().position(|&entity| entity == root)?;
    if mid_index == 0 || root_index <= mid_index {
        return None;
    }
    joint(world, root)?;
    joint(world, mid)?;
    joint(world, tip)?;
    let depth = path.len() - root_index;
    if solver.align_tip_rotation.is_none() {
        // The tip's own rotation has no effect on endpoint position.
        path.remove(0);
    }
    Some((depth, path))
}

#[derive(Clone, Copy)]
pub(super) struct BendFrame {
    chain: [Entity; 3],
    hinge: Vec3,
    bend: Vec3,
}

/// Carry the last well-conditioned axis through the straight pose. Interpolating the signed
/// angle around the joint axis keeps the blend well-defined for opposing bend hints.
fn stable_perpendicular(
    axis: Vec3,
    hint: Vec3,
    last: Option<Vec3>,
    fallback: Vec3,
) -> (Vec3, Vec3) {
    let axis = axis.as_dvec3().normalize();
    let project = |vector: Vec3| {
        let vector = vector.as_dvec3();
        vector - axis * axis.dot(vector)
    };
    let anchor = last
        .and_then(|last| project(last).try_normalize())
        .or_else(|| project(fallback).try_normalize())
        .unwrap_or_else(|| axis.any_orthonormal_vector());
    let hint = project(hint);
    let length = hint.length();
    let confidence = math::smoothstep((length - 1e-5) / (1e-3 - 1e-5));
    if confidence == 0.0 || !length.is_finite() {
        return (anchor.as_vec3(), anchor.as_vec3());
    }
    let desired = hint / length;
    if confidence == 1.0 {
        return (desired.as_vec3(), desired.as_vec3());
    }
    let angle = axis.dot(anchor.cross(desired)).atan2(anchor.dot(desired));
    let (sine, cosine) = (angle * confidence).sin_cos();
    (
        (anchor * cosine + axis.cross(anchor) * sine).as_vec3(),
        anchor.as_vec3(),
    )
}

fn solved_rotations(
    world: &World,
    state: &PoseState,
    owner: Entity,
    solver: &TwoBoneIk3d,
) -> Option<(Quat, Quat, BendFrame)> {
    if !solver.min_stretch.is_finite() || !solver.max_stretch.is_finite() {
        return None;
    }
    let path = hierarchy_path(world, solver.tip)?;
    let mid_index = path.iter().position(|&entity| entity == solver.mid)?;
    let root_index = path.iter().position(|&entity| entity == solver.root)?;
    if mid_index == 0 || root_index <= mid_index {
        return None;
    }
    let root = *world.get::<Transform3d>(solver.root)?;
    let mid = *world.get::<Transform3d>(solver.mid)?;
    let double_trs = |local: Transform3d| {
        let mut affine = Affine3A::IDENTITY.as_daffine3();
        let rotation = local.orientation().as_dquat().normalize();
        affine.translation = local.translation.as_dvec3();
        affine.matrix3.x_axis = (rotation * Vec3::X.as_dvec3()) * f64::from(local.scale.x);
        affine.matrix3.y_axis = (rotation * Vec3::Y.as_dvec3()) * f64::from(local.scale.y);
        affine.matrix3.z_axis = (rotation * Vec3::Z.as_dvec3()) * f64::from(local.scale.z);
        affine
    };
    let relative = |path: &[Entity]| {
        path.iter()
            .rev()
            .filter_map(|&entity| world.get::<Transform3d>(entity))
            .fold(Affine3A::IDENTITY.as_daffine3(), |parent, &local| {
                parent * double_trs(local)
            })
    };
    let world_affine = |entity| {
        let path = state.socket_poses.world_path(world, entity)?;
        let composed = path
            .into_iter()
            .fold(Affine3A::IDENTITY.as_daffine3(), |parent, local| {
                parent * double_trs(local)
            });
        composed.is_finite().then_some(composed)
    };
    let root_parent = match path.get(root_index + 1) {
        Some(&parent) => world_affine(parent)?,
        None => Affine3A::IDENTITY.as_daffine3(),
    };
    let origin = root_parent.transform_point3(root.translation.as_dvec3());
    let into_solve = root_parent.matrix3.inverse();
    let entity_position = |entity, offset: Vec3| {
        world.get::<GlobalTransform3d>(entity)?;
        Some(world_affine(entity)?.transform_point3(offset.as_dvec3()))
    };
    let target = match solver.target_entity {
        Some(entity) => entity_position(entity, solver.target_offset)?,
        None => solver.target.as_dvec3(),
    };
    let target_delta = into_solve * (target - origin);
    let target_distance = target_delta.length();
    if !target_distance.is_finite() {
        return None;
    }

    // Work relative to the root origin throughout. World f32 positions can round away even
    // multi-unit links far from the origin. These paths preserve local offsets in f64.
    let relays = relative(&path[mid_index + 1..root_index]);
    let upper_frame = double_trs(Transform3d {
        translation: Vec3::ZERO,
        ..root
    }) * relays;
    let upper = upper_frame.transform_point3(mid.translation.as_dvec3());
    let lower_local = double_trs(mid).transform_vector3(relative(&path[..mid_index]).translation);
    let lower = upper_frame.transform_vector3(lower_local);
    let length_a = upper.length();
    let length_b_local = lower_local.length();
    let source_x = upper.try_normalize()?;
    let lower_direction = lower.try_normalize()?;
    let direction = target_delta
        .try_normalize()
        .or_else(|| (upper + lower).try_normalize())
        .unwrap_or(source_x);
    let chain = [solver.root, solver.mid, solver.tip];
    let last = state.bends.get(&owner).filter(|frame| frame.chain == chain);
    let natural_bend = direction.cross(source_x.cross(lower_direction));
    let pole = match solver.pole {
        Some(IkPole3d::WorldPosition(position)) => {
            Some(into_solve * (position.as_dvec3() - origin))
        }
        Some(IkPole3d::Entity(entity)) => {
            entity_position(entity, Vec3::ZERO).map(|position| into_solve * (position - origin))
        }
        Some(IkPole3d::LocalHint(hint)) => {
            Some(double_trs(root).transform_vector3(hint.as_dvec3()))
        }
        None => None,
    };
    let bend_hint = pole
        .and_then(|pole| pole.try_normalize())
        .unwrap_or(natural_bend);
    let (bend, bend_anchor) = stable_perpendicular(
        direction.as_vec3(),
        bend_hint.as_vec3(),
        last.map(|frame| frame.bend),
        natural_bend.as_vec3(),
    );
    let (source_y, hinge_anchor) = stable_perpendicular(
        source_x.as_vec3(),
        lower_direction.as_vec3(),
        last.map(|frame| frame.hinge),
        -bend,
    );
    let source_y = source_y.as_dvec3();
    let bend = bend.as_dvec3();
    let inverse = upper_frame.matrix3.inverse();
    let inverse_x = inverse * source_x;
    let inverse_y = inverse * source_y;
    let metric = inverse_x.length_squared();
    let cross_metric = inverse_x.dot(inverse_y);
    let along = length_b_local / metric.sqrt();
    if !along.is_finite() || along <= 0.0 {
        return None;
    }
    let (distance, angle) = if (inverse_y.length_squared() - metric).abs() <= metric * 1e-6
        && cross_metric.abs() <= metric * 1e-6
    {
        let outer = length_a + along;
        let inner = (length_a - along).abs();
        let distance = reach::clamp_distance(
            target_distance,
            inner,
            outer,
            solver.min_stretch,
            solver.max_stretch,
        );
        let cosine = ((distance * distance + (length_a - along) * outer)
            / (2.0 * distance * length_a))
            .clamp(-1.0, 1.0);
        (distance, cosine.acos())
    } else {
        let across = length_b_local / (inverse_y - inverse_x * (cross_metric / metric)).length();
        reach::anisotropic(
            length_a,
            along,
            across,
            -cross_metric / metric * across,
            target_distance,
            solver.min_stretch,
            solver.max_stretch,
        )?
    };
    let (sine, cosine) = angle.sin_cos();
    let desired_x = direction * cosine + bend * sine;
    let desired_y = direction * sine - bend * cosine;
    let root_delta = math::swing_twist(
        source_x.as_vec3(),
        desired_x.as_vec3(),
        source_x.cross(source_y).as_vec3(),
        Some((source_y.as_vec3(), desired_y.as_vec3())),
    )?;
    let root_rotation = (root_delta.as_dquat() * root.orientation().as_dquat())
        .normalize()
        .as_quat();

    // Recompose the mid parent with the fully solved root before aiming the lower link.
    let solved_root = double_trs(Transform3d {
        translation: Vec3::ZERO,
        rotation: root_rotation,
        ..root
    });
    let mid_parent = solved_root * relays;
    let solved_mid = mid_parent.transform_point3(mid.translation.as_dvec3());
    let into_mid_parent = mid_parent.matrix3.inverse();
    let desired = (into_mid_parent * (direction * distance - solved_mid)).try_normalize()?;
    let current = lower_local.try_normalize()?;
    let hinge = (into_mid_parent * solved_mid).cross(desired);
    let mid_delta = math::swing_twist(current.as_vec3(), desired.as_vec3(), hinge.as_vec3(), None)?;
    let mid_rotation = (mid_delta.as_dquat() * mid.orientation().as_dquat())
        .normalize()
        .as_quat();
    let frame = BendFrame {
        chain,
        hinge: hinge_anchor,
        bend: bend_anchor,
    };
    (root_rotation.is_finite() && mid_rotation.is_finite()).then_some((
        root_rotation,
        mid_rotation,
        frame,
    ))
}

fn tip_solution(
    world: &World,
    tip: Entity,
    scale: Vec3,
    previous_world: Affine3A,
    desired: Quat,
    weight: f32,
) -> Option<Quat> {
    if !desired.is_finite()
        || desired.as_dquat().length_squared() == 0.0
        || scale.abs().min_element() == 0.0
    {
        return None;
    }
    let parent = parent_affine(world, tip)?;
    if !math::invertible(parent) {
        return None;
    }
    let previous = math::rotation(previous_world)?;
    let desired = math::blend(previous, desired, weight);
    let basis = parent.as_daffine3().inverse() * Affine3A::from_quat(desired).as_daffine3();
    let rotation = math::rotation(basis.as_affine3a())?;
    // Affine decomposition attributes any reflection to X. Undo the rotation induced by
    // authored negative Y/Z scales while retaining the signed scale on the joint itself.
    let signs = scale.signum();
    let correction = Vec3::new(signs.y * signs.z, signs.y, signs.z);
    Some((rotation * Quat::from_mat3(&Mat3::from_diagonal(correction))).normalize())
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    owner: Entity,
    solver: &TwoBoneIk3d,
) -> Result<(), BevyError> {
    let Some((root_rotation, mid_rotation, bend)) = solved_rotations(world, state, owner, solver)
    else {
        return Ok(());
    };
    let (Some((root_base, _)), Some((mid_base, _)), Some((tip_base, tip_world))) = (
        joint(world, solver.root),
        joint(world, solver.mid),
        joint(world, solver.tip),
    ) else {
        return Ok(());
    };
    let weight = solver.weight.clamp(0.0, 1.0);
    let root_rotation = math::blend(root_base.orientation(), root_rotation, weight);
    let mid_rotation = math::blend(mid_base.orientation(), mid_rotation, weight);
    set_rotation(world, solver.root, root_rotation);
    set_rotation(world, solver.mid, mid_rotation);
    propagate_pose(world, state, solver.root)?;
    if joint(world, solver.tip).is_none() || joint(world, solver.mid).is_none() {
        set_rotation(world, solver.root, root_base.rotation);
        set_rotation(world, solver.mid, mid_base.rotation);
        propagate_pose(world, state, solver.root)?;
        return Ok(());
    }
    state.bends.insert(owner, bend);
    state.remember_rotation(solver.root, root_base.rotation, root_rotation);
    state.remember_rotation(solver.mid, mid_base.rotation, mid_rotation);
    if let Some(desired) = solver.align_tip_rotation
        && let Some(rotation) = tip_solution(
            world,
            solver.tip,
            tip_base.scale,
            tip_world,
            desired,
            weight,
        )
    {
        state.remember_rotation(solver.tip, tip_base.rotation, rotation);
        set_rotation(world, solver.tip, rotation);
        propagate_pose(world, state, solver.tip)?;
    }
    Ok(())
}
