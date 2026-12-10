use std::f32::consts::PI;

use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{Component, Entity, World, bevy_ecs::error::BevyError};
use nara_reflect::Schema;

use super::{
    IkPole3d, PoseState,
    chain::{BoneLink, perpendicular},
    hierarchy_path, math, parent_affine, propagate_pose, set_rotation, target_position,
};
use nara_render_data::PoseEntity3d;

/// Rotates a chain of joints toward a target using FABRIK. The final joint is the endpoint.
/// Fixed hierarchy relays and authored translations and scales are preserved.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.FabrikIk3d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct FabrikIk3d {
    /// Ordered joints, from the root through the tip.
    pub joints: Vec<PoseEntity3d>,
    /// World-space target when `target_entity` is absent.
    pub target: Vec3,
    pub target_entity: Option<PoseEntity3d>,
    /// Point relative to `target_entity`.
    pub target_offset: Vec3,
    pub pole: Option<IkPole3d>,
    /// Local swing limits in radians relative to the incoming pose, one per rotating joint.
    /// Missing entries and `None` leave swing unrestricted.
    pub swing_limits: Vec<Option<f32>>,
    pub weight: f32,
    pub max_iterations: u32,
    /// Reach tolerance in the root joint's parent coordinates.
    pub epsilon: f32,
    pub enabled: bool,
}

impl FabrikIk3d {
    #[must_use]
    pub fn new(joints: impl IntoIterator<Item = Entity>, target: Vec3) -> Self {
        Self {
            joints: joints.into_iter().map(Into::into).collect(),
            target,
            ..Self::default()
        }
    }
}

impl Default for FabrikIk3d {
    fn default() -> Self {
        Self {
            joints: Vec::new(),
            target: Vec3::ZERO,
            target_entity: None,
            target_offset: Vec3::ZERO,
            pole: None,
            swing_limits: Vec::new(),
            weight: 1.0,
            max_iterations: 64,
            epsilon: 1e-5,
            enabled: true,
        }
    }
}

pub(super) struct ResolvedFabrik {
    pub joints: Vec<Entity>,
    pub target_entity: Option<Entity>,
    pub pole_entity: Option<Entity>,
}

impl ResolvedFabrik {
    pub(super) fn prepare(
        world: &World,
        owner: Entity,
        settings: &FabrikIk3d,
    ) -> Option<(Self, usize, Vec<Entity>)> {
        if !settings.enabled
            || !settings.weight.is_finite()
            || settings.weight <= 0.0
            || settings.joints.len() < 2
            || settings.max_iterations == 0
        {
            return None;
        }
        let joints = settings
            .joints
            .iter()
            .map(|joint| joint.resolve(world, owner))
            .collect::<Option<Vec<_>>>()?;
        if joints
            .windows(2)
            .any(|pair| BoneLink::between(world, pair[0], pair[1]).is_none())
        {
            return None;
        }
        let mut path = hierarchy_path(world, *joints.last()?)?;
        let mut ancestors = path.iter();
        for joint in joints.iter().rev() {
            if !ancestors.any(|entity| entity == joint) {
                return None;
            }
        }
        let depth = ancestors.len() + 1;
        path.remove(0); // The tip's own orientation does not affect its position.
        let target_entity = match settings.target_entity {
            Some(target) => Some(target.resolve(world, owner)?),
            None => None,
        };
        let pole_entity = match settings.pole {
            Some(IkPole3d::Entity(entity)) => entity.resolve(world, owner),
            _ => None,
        };
        Some((
            Self {
                joints,
                target_entity,
                pole_entity,
            },
            depth,
            path,
        ))
    }

    pub(super) fn rotating_joints(&self) -> &[Entity] {
        &self.joints[..self.joints.len() - 1]
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    owner: Entity,
    resolved: &ResolvedFabrik,
) -> Result<(), BevyError> {
    let Some(rotations) = solution(world, owner, resolved) else {
        return Ok(());
    };
    if rotations.is_empty() {
        return Ok(());
    }
    for (entity, base, rotation) in rotations {
        state.remember_rotation(entity, base, rotation);
        set_rotation(world, entity, rotation);
    }
    propagate_pose(world, state, resolved.joints[0])
}

fn solution(
    world: &World,
    owner: Entity,
    resolved: &ResolvedFabrik,
) -> Option<Vec<(Entity, Quat, Quat)>> {
    let settings = world.get::<FabrikIk3d>(owner)?;
    if !settings.epsilon.is_finite() {
        return None;
    }
    let links = resolved
        .joints
        .windows(2)
        .map(|pair| BoneLink::between(world, pair[0], pair[1]))
        .collect::<Option<Vec<_>>>()?;
    let root = links[0];
    let parent = parent_affine(world, root.entity)?;
    if !math::invertible(parent) {
        return None;
    }
    let to_parent = parent.as_daffine3().inverse();
    let to_solve = |point: Vec3| {
        (to_parent.transform_point3(point.as_dvec3()) - root.local.translation.as_dvec3()).as_vec3()
    };
    let target = to_solve(target_position(
        world,
        settings.target,
        resolved.target_entity,
        settings.target_offset,
    )?);
    if !target.is_finite() {
        return None;
    }
    let pole = match settings.pole {
        Some(IkPole3d::WorldPosition(point)) => Some(to_solve(point)),
        Some(IkPole3d::Entity(_)) => resolved
            .pole_entity
            .and_then(|entity| target_position(world, Vec3::ZERO, Some(entity), Vec3::ZERO))
            .map(to_solve),
        Some(IkPole3d::LocalHint(hint)) => Some(root.local.affine().transform_vector3(hint)),
        None => None,
    }
    .filter(|pole| pole.is_finite());

    let solve_parent = Affine3A::from_translation(-root.local.translation);
    let mut parent = solve_parent;
    let mut points = Vec::with_capacity(links.len() + 1);
    points.push(Vec3::ZERO);
    let mut best = Vec::with_capacity(links.len());
    for link in &links {
        let (next, tip) = link.advance(parent, link.local.rotation);
        parent = next;
        points.push(tip);
        best.push(link.local.rotation);
    }
    let epsilon = settings.epsilon.max(1e-6);
    let mut best_error = points.last()?.distance(target);
    let mut lengths: Vec<_> = points
        .windows(2)
        .map(|pair| pair[0].distance(pair[1]))
        .collect();
    let reach: f32 = lengths.iter().sum();
    if !reach.is_finite() || reach <= 0.0 || !best_error.is_finite() {
        return None;
    }

    let line = target
        .try_normalize()
        .or_else(|| points.last()?.try_normalize())
        .unwrap_or_else(|| root.base_vector().normalize_or(Vec3::X));
    let fade_distance = (reach * 1e-3).max(1e-6);
    let pole_influence = pole.map_or(0.0, |hint| {
        math::smoothstep(f64::from(
            perpendicular(line, hint).length() / fade_distance,
        )) as f32
    });
    if best_error <= epsilon && pole_influence == 0.0 {
        return None;
    }
    let far = target.length() >= reach;
    if !far && best_error > epsilon {
        let fallback = root.local.orientation() * Vec3::Y;
        seed_bend(&mut points, line, fallback, pole, reach, target.length());
    }
    let mut rotations = best.clone();
    for _ in 0..settings.max_iterations {
        if !far {
            let tip = points.len() - 1;
            points[tip] = target;
            for i in (0..tip).rev() {
                let direction = (points[i] - points[i + 1]).normalize_or(-line);
                points[i] = points[i + 1] + direction * lengths[i];
            }
            points[0] = Vec3::ZERO;
        }
        let stretch = far.then_some(line);
        fit(
            &links,
            settings,
            solve_parent,
            &mut points,
            &mut rotations,
            stretch,
        )?;
        if let Some(pole) = pole.filter(|_| !far && pole_influence > 0.0) {
            orient_bends(&mut points, pole, fade_distance, pole_influence);
            fit(
                &links,
                settings,
                solve_parent,
                &mut points,
                &mut rotations,
                None,
            )?;
        }
        let error = points.last()?.distance(target);
        if error < best_error || (error <= epsilon && best_error <= epsilon) {
            best_error = error;
            best.copy_from_slice(&rotations);
        }
        if far || best_error <= epsilon {
            break;
        }
        // With scaled joint hierarchies the current affine changes the effective link lengths.
        for (length, pair) in lengths.iter_mut().zip(points.windows(2)) {
            *length = pair[0].distance(pair[1]);
        }
    }

    let weight = settings.weight.clamp(0.0, 1.0);
    Some(
        links
            .iter()
            .zip(best)
            .filter_map(|(link, rotation)| {
                let base = link.local.rotation;
                (base != rotation).then(|| {
                    (
                        link.entity,
                        base,
                        math::blend(link.local.orientation(), rotation, weight),
                    )
                })
            })
            .collect(),
    )
}

fn fit(
    links: &[BoneLink],
    settings: &FabrikIk3d,
    mut parent: Affine3A,
    points: &mut [Vec3],
    rotations: &mut [Quat],
    stretch: Option<Vec3>,
) -> Option<()> {
    for (index, (link, rotation)) in links.iter().zip(rotations).enumerate() {
        if !math::invertible(parent) {
            return None;
        }
        let anchor = parent.transform_point3(link.local.translation);
        let direction = stretch.unwrap_or(points[index + 1] - anchor);
        let direction = parent
            .as_daffine3()
            .inverse()
            .transform_vector3(direction.as_dvec3())
            .as_vec3();
        let limit = settings
            .swing_limits
            .get(index)
            .copied()
            .flatten()
            .filter(|angle| angle.is_finite())
            .map_or(PI, |angle| angle.clamp(0.0, PI));
        *rotation = link.aim(direction, limit);
        let (next, tip) = link.advance(parent, *rotation);
        if !tip.is_finite() {
            return None;
        }
        parent = next;
        points[index + 1] = tip;
    }
    Some(())
}

fn seed_bend(
    points: &mut [Vec3],
    axis: Vec3,
    fallback: Vec3,
    pole: Option<Vec3>,
    reach: f32,
    distance: f32,
) {
    let end = points.len() - 1;
    if points[1..end]
        .iter()
        .any(|&point| perpendicular(axis, point).length() > reach * 1e-5)
    {
        return;
    }
    let fallback = perpendicular(axis, fallback)
        .try_normalize()
        .unwrap_or_else(|| axis.any_orthonormal_vector());
    let bend = pole.map_or(fallback, |pole| {
        steer_bend(axis, fallback, pole, reach * 1e-3, 1.0)
    });
    let height = ((reach - distance) * 0.4).clamp(reach * 1e-4, reach * 0.15);
    for (i, point) in points[..end].iter_mut().enumerate().skip(1) {
        let phase = i as f32 / end as f32 * PI;
        *point += bend * (height * phase.sin());
    }
}

fn orient_bends(points: &mut [Vec3], pole: Vec3, fade_distance: f32, influence: f32) {
    for i in 1..points.len() - 1 {
        let previous = points[i - 1];
        if let Some(axis) = (points[i + 1] - previous).try_normalize() {
            let offset = points[i] - previous;
            let orbit = perpendicular(axis, offset);
            if let Some(direction) = orbit.try_normalize() {
                let bend = steer_bend(axis, direction, pole - previous, fade_distance, influence);
                points[i] = previous + axis * offset.dot(axis) + bend * orbit.length();
            }
        }
    }
}

fn steer_bend(axis: Vec3, direction: Vec3, pole: Vec3, fade_distance: f32, influence: f32) -> Vec3 {
    let pole = perpendicular(axis, pole);
    let Some(desired) = pole.try_normalize() else {
        return direction;
    };
    let blend = math::smoothstep(f64::from(pole.length() / fade_distance.max(1e-6))) as f32;
    let angle = axis
        .dot(direction.cross(desired))
        .atan2(direction.dot(desired));
    Quat::from_axis_angle(axis, angle * blend * influence) * direction
}
