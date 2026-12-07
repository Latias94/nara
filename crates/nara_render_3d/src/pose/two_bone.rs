use std::f64::consts::PI;

use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{Component, Entity, World, bevy_ecs::error::BevyError};

use super::{
    PoseState, hierarchy_path, joint, math, parent_affine, propagate, set_rotation, target_position,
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
    /// Maximum reach as a fraction of the sum of the two link lengths.
    pub max_stretch: f32,
    /// Minimum reach as a fraction of the sum of the two link lengths, bounded by leg geometry.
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

pub(super) fn validate_chain(world: &World, solver: &TwoBoneIk3d) -> Option<usize> {
    let [root, mid, tip] = [solver.root, solver.mid, solver.tip];
    if root == mid || root == tip || mid == tip {
        return None;
    }
    let mid_path = hierarchy_path(world, mid)?;
    let tip_path = hierarchy_path(world, tip)?;
    if !mid_path.contains(&root) || !tip_path.contains(&mid) {
        return None;
    }
    joint(world, root)?;
    joint(world, mid)?;
    joint(world, tip)?;
    Some(hierarchy_path(world, root)?.len())
}

struct RootSolution {
    rotation: Quat,
    target: Vec3,
}

fn root_solution(world: &World, solver: &TwoBoneIk3d) -> Option<RootSolution> {
    let (root_local, root) = joint(world, solver.root)?;
    let (_, mid) = joint(world, solver.mid)?;
    let (_, tip) = joint(world, solver.tip)?;
    let parent = parent_affine(world, solver.root)?;
    let mid_parent = parent_affine(world, solver.mid)?;
    if !math::invertible(parent)
        || !math::invertible(mid_parent)
        || !solver.min_stretch.is_finite()
        || !solver.max_stretch.is_finite()
    {
        return None;
    }
    let target = target_position(
        world,
        solver.target,
        solver.target_entity,
        solver.target_offset,
    )?;
    let parent = parent.as_daffine3();
    let into_solve = parent.inverse();
    let origin = root.translation.as_dvec3();
    let upper = into_solve.transform_vector3(mid.translation.as_dvec3() - origin);
    let lower =
        into_solve.transform_vector3(tip.translation.as_dvec3() - mid.translation.as_dvec3());
    let length_a = upper.length();
    let source_x = upper.try_normalize()?;
    let lower_direction = lower.try_normalize()?;
    let target_delta = into_solve.transform_vector3(target.as_dvec3() - origin);
    let target_distance = target_delta.length();
    let direction = target_delta
        .try_normalize()
        .or_else(|| (upper + lower).try_normalize())
        .unwrap_or(source_x);
    let source_plane = source_x.cross(lower_direction);
    let has_bend = source_plane.length_squared() > 1e-12;
    let pole = match solver.pole {
        Some(IkPole3d::WorldPosition(position)) => {
            Some(into_solve.transform_vector3(position.as_dvec3() - origin))
        }
        Some(IkPole3d::Entity(entity)) => world
            .get::<nara_scene::spatial::GlobalTransform3d>(entity)
            .map(|global| into_solve.transform_vector3(global.translation().as_dvec3() - origin)),
        Some(IkPole3d::LocalHint(hint)) => Some(
            root_local
                .affine()
                .as_daffine3()
                .transform_vector3(hint.as_dvec3()),
        ),
        None => None,
    };
    let bend = pole
        .and_then(|pole| {
            let pole = pole.try_normalize()?;
            let projected = pole - direction * pole.dot(direction);
            (projected.length_squared() > 1e-12).then(|| projected.normalize())
        })
        .or_else(|| {
            if has_bend {
                let projected = direction.cross(source_plane.normalize());
                if projected.length_squared() > 1e-12 {
                    return projected.try_normalize();
                }
            }
            None
        })
        .unwrap_or_else(|| direction.any_orthonormal_vector());
    let source_y = if has_bend {
        source_plane.normalize().cross(source_x)
    } else {
        (-bend + source_x * source_x.dot(bend))
            .try_normalize()
            .unwrap_or_else(|| source_x.any_orthonormal_vector())
    };

    // Measure the second link in its own parent space. The root swing/twist rotates that entire
    // space with the upper link. With internal non-uniform scale the second link traces an ellipse;
    // its collinear length determines a reachable interval even when the plane is anisotropic.
    let into_mid_parent = mid_parent.as_daffine3().inverse() * parent;
    let inverse_x = into_mid_parent.transform_vector3(source_x);
    let inverse_y = into_mid_parent.transform_vector3(source_y);
    let second_length = into_mid_parent.transform_vector3(lower).length();
    let length_b = second_length / inverse_x.length();
    let outer = length_a + length_b;
    let inner = (length_a - length_b).abs();
    if !outer.is_finite() || length_a <= 0.0 || length_b <= 0.0 {
        return None;
    }
    // Avoid division by zero even when the requested minimum is zero and the links are equal.
    let reach = |fraction: f32| {
        (outer * f64::from(fraction.clamp(0.0, 1.0)))
            .max(inner)
            .max(outer * 1e-9)
    };
    let max = reach(solver.max_stretch);
    let min = reach(solver.min_stretch).min(max);
    let distance = target_distance.clamp(min, max);
    let cosine = ((distance * distance + (length_a - length_b) * outer)
        / (2.0 * distance * length_a))
        .clamp(-1.0, 1.0);
    let mut angle = cosine.acos();
    // Ordinary joint scales use the analytical law of cosines. Under a non-uniform scale inside
    // the chain, refine the elbow angle in its fixed bend plane against the exact affine metric.
    // The collinear reach bounds bracket a solution, without iterating joint transforms.
    let metric = inverse_x.length_squared();
    if (inverse_y.length_squared() - metric).abs() > metric * 1e-9
        || inverse_x.dot(inverse_y).abs() > metric * 1e-9
    {
        let mut low = 0.0;
        let mut high = PI;
        for _ in 0..48 {
            let middle = (low + high) * 0.5;
            let (sine, cosine) = middle.sin_cos();
            let link = inverse_x * (distance * cosine - length_a) + inverse_y * (distance * sine);
            if link.length_squared() < second_length * second_length {
                low = middle;
            } else {
                high = middle;
            }
        }
        angle = (low + high) * 0.5;
    }
    let (sine, cosine) = angle.sin_cos();
    let desired_x = direction * cosine + bend * sine;
    let desired_y = direction * sine - bend * cosine;
    let delta = math::swing_twist(
        source_x.as_vec3(),
        desired_x.as_vec3(),
        source_x.cross(source_y).as_vec3(),
        Some((source_y.as_vec3(), desired_y.as_vec3())),
    )?;
    let rotation = (delta.as_dquat() * root_local.orientation().as_dquat())
        .normalize()
        .as_quat();
    let target = (origin + parent.transform_vector3(direction * distance)).as_vec3();
    (rotation.is_finite() && target.is_finite()).then_some(RootSolution { rotation, target })
}

fn mid_solution(world: &World, solver: &TwoBoneIk3d, target: Vec3) -> Option<Quat> {
    let (local, mid) = joint(world, solver.mid)?;
    let (_, root) = joint(world, solver.root)?;
    let (_, tip) = joint(world, solver.tip)?;
    let parent = parent_affine(world, solver.mid)?;
    if !math::invertible(parent) {
        return None;
    }
    let inverse = parent.as_daffine3().inverse();
    let origin = mid.translation.as_dvec3();
    let current = inverse
        .transform_vector3(tip.translation.as_dvec3() - origin)
        .try_normalize()?;
    let desired = inverse
        .transform_vector3(target.as_dvec3() - origin)
        .try_normalize()?;
    let upper = inverse.transform_vector3(origin - root.translation.as_dvec3());
    let delta = math::swing_twist(
        current.as_vec3(),
        desired.as_vec3(),
        upper.cross(desired).as_vec3(),
        None,
    )?;
    let rotation = (delta.as_dquat() * local.orientation().as_dquat())
        .normalize()
        .as_quat();
    rotation.is_finite().then_some(rotation)
}

fn tip_solution(
    world: &World,
    tip: Entity,
    previous_world: Affine3A,
    desired: Quat,
    weight: f32,
) -> Option<Quat> {
    if !desired.is_finite() || desired.as_dquat().length_squared() == 0.0 {
        return None;
    }
    let parent = parent_affine(world, tip)?;
    if !math::invertible(parent) {
        return None;
    }
    let previous = math::rotation(previous_world)?;
    let desired = math::blend(previous, desired, weight);
    let local_basis = parent.as_daffine3().inverse() * Affine3A::from_quat(desired).as_daffine3();
    math::rotation(local_basis.as_affine3a())
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    solver: &TwoBoneIk3d,
) -> Result<(), BevyError> {
    let Some(solution) = root_solution(world, solver) else {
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
    // Solve the full chain before applying partial weights, so root and mid each slerp from
    // the incoming pose to their corresponding fully solved rotation.
    set_rotation(world, solver.root, solution.rotation);
    propagate(world)?;
    let Some(mid_rotation) = mid_solution(world, solver, solution.target) else {
        set_rotation(world, solver.root, root_base.rotation);
        propagate(world)?;
        return Ok(());
    };
    let root_rotation = math::blend(root_base.orientation(), solution.rotation, weight);
    let mid_rotation = math::blend(mid_base.orientation(), mid_rotation, weight);
    set_rotation(world, solver.root, root_rotation);
    set_rotation(world, solver.mid, mid_rotation);
    propagate(world)?;
    if joint(world, solver.tip).is_none() || joint(world, solver.mid).is_none() {
        set_rotation(world, solver.root, root_base.rotation);
        set_rotation(world, solver.mid, mid_base.rotation);
        propagate(world)?;
        return Ok(());
    }
    state.remember_rotation(solver.root, root_base.rotation, root_rotation);
    state.remember_rotation(solver.mid, mid_base.rotation, mid_rotation);
    if let Some(desired) = solver.align_tip_rotation
        && let Some(rotation) = tip_solution(world, solver.tip, tip_world, desired, weight)
    {
        state.remember_rotation(solver.tip, tip_base.rotation, rotation);
        set_rotation(world, solver.tip, rotation);
        propagate(world)?;
    }
    Ok(())
}
