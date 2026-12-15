use std::f32::consts::PI;

use crate::FabrikIk3d;
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{Entity, World, error::BevyError};
use nara_scene::spatial::{ChildOf, GlobalTransform3d};

use super::{
    IkPole3d, PoseConstraintStatus, PoseState,
    chain::{BoneLink, perpendicular},
    hierarchy_path, math, propagate_pose, reach, set_rotation,
    socket::SocketPoses,
};

const MAX_ITERATIONS: u32 = 128;

#[derive(Default)]
pub(super) struct FabrikScratch {
    links: Vec<BoneLink>,
    hierarchy: Vec<Entity>,
    points: Vec<Vec3>,
    lengths: Vec<f32>,
    best: Vec<Quat>,
    rotations: Vec<Quat>,
    previous: Vec<Quat>,
    frames: Vec<(Affine3A, Vec3)>,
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
    ) -> Result<(Self, usize, Vec<Entity>), PoseConstraintStatus> {
        use PoseConstraintStatus::*;
        if !settings.enabled || settings.weight <= 0.0 {
            return Err(Disabled);
        }
        if !settings.weight.is_finite()
            || settings.joints.len() < 2
            || settings.max_iterations == 0
            || !settings.epsilon.is_finite()
        {
            return Err(InvalidChain);
        }
        let joints = settings
            .joints
            .iter()
            .map(|joint| {
                joint
                    .resolve(world, owner)
                    .filter(|&entity| {
                        world
                            .get::<nara_scene::spatial::Transform3d>(entity)
                            .is_some()
                    })
                    .ok_or(MissingJoint)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if joints
            .windows(2)
            .any(|pair| BoneLink::between(world, pair[0], pair[1]).is_none())
        {
            return Err(InvalidChain);
        }
        let mut path =
            hierarchy_path(world, *joints.last().ok_or(InvalidChain)?).ok_or(InvalidChain)?;
        let mut ancestors = path.iter();
        for joint in joints.iter().rev() {
            if !ancestors.any(|entity| entity == joint) {
                return Err(InvalidChain);
            }
        }
        let depth = ancestors.len() + 1;
        path.remove(0); // The tip's own orientation does not affect its position.
        let target_entity = match settings.target_entity {
            Some(target) => Some(target.resolve(world, owner).ok_or(UnresolvedTarget)?),
            None => None,
        };
        let pole_entity = match settings.pole {
            Some(IkPole3d::Entity(entity)) => entity.resolve(world, owner),
            _ => None,
        };
        Ok((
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
    let mut scratch = std::mem::take(&mut state.fabrik);
    let Some(weight) = solution(world, owner, resolved, &state.socket_poses, &mut scratch) else {
        state.fabrik = scratch;
        return Ok(());
    };
    let mut changed = false;
    for (link, &rotation) in scratch.links.iter().zip(&scratch.best) {
        let base = link.local.rotation;
        if base != rotation {
            let output = math::blend(link.local.orientation(), rotation, weight);
            state.remember_rotation(link.entity, base, output);
            set_rotation(world, link.entity, output);
            changed = true;
        }
    }
    state.fabrik = scratch;
    if changed {
        propagate_pose(world, state, resolved.joints[0])?;
    }
    Ok(())
}

fn solution(
    world: &World,
    owner: Entity,
    resolved: &ResolvedFabrik,
    sockets: &SocketPoses,
    scratch: &mut FabrikScratch,
) -> Option<f32> {
    let settings = world.get::<FabrikIk3d>(owner)?;
    if !settings.epsilon.is_finite() {
        return None;
    }
    let FabrikScratch {
        links,
        hierarchy,
        points,
        lengths,
        best,
        rotations,
        previous,
        frames,
    } = scratch;
    links.clear();
    for pair in resolved.joints.windows(2) {
        links.push(BoneLink::between(world, pair[0], pair[1])?);
    }
    let mut root = links[0];
    let mut world_affine = |entity| {
        sockets.fold_world_path(
            world,
            entity,
            hierarchy,
            Affine3A::IDENTITY.as_daffine3(),
            |parent, local| parent * local.affine().as_daffine3(),
        )
    };
    let parent = match world.get::<ChildOf>(root.entity) {
        Some(parent) => world_affine(parent.parent())?,
        None => Affine3A::IDENTITY.as_daffine3(),
    };
    if !parent.is_finite() || parent.matrix3.determinant() == 0.0 {
        return None;
    }
    let origin = parent.transform_point3(root.local.translation.as_dvec3());
    let inverse = parent.matrix3.inverse();
    let mut entity_point = |entity, offset: Vec3| {
        world.get::<GlobalTransform3d>(entity)?;
        Some(world_affine(entity)?.transform_point3(offset.as_dvec3()))
    };
    let target = match resolved.target_entity {
        Some(entity) => entity_point(entity, settings.target_offset)?,
        None => settings.target.as_dvec3(),
    };
    let target = (inverse * (target - origin)).as_vec3();
    if !target.is_finite() {
        return None;
    }
    let pole = match settings.pole {
        Some(IkPole3d::WorldPosition(point)) => {
            Some((inverse * (point.as_dvec3() - origin)).as_vec3())
        }
        Some(IkPole3d::Entity(_)) => resolved
            .pole_entity
            .and_then(|entity| entity_point(entity, Vec3::ZERO))
            .map(|point| (inverse * (point - origin)).as_vec3()),
        Some(IkPole3d::LocalHint(hint)) => Some(root.local.affine().transform_vector3(hint)),
        None => None,
    }
    .filter(|pole| pole.is_finite());

    root.local.translation = Vec3::ZERO;
    links[0] = root;
    let solve_parent = Affine3A::IDENTITY;
    let mut parent = solve_parent;
    points.clear();
    points.push(Vec3::ZERO);
    best.clear();
    for link in links.iter() {
        let (next, tip) = link.advance(parent, link.local.rotation);
        parent = next;
        points.push(tip);
        best.push(link.local.rotation);
    }
    let epsilon = settings.epsilon.max(1e-6);
    let mut best_error = points.last()?.distance(target);
    lengths.clear();
    lengths.extend(points.windows(2).map(|pair| pair[0].distance(pair[1])));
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
    // Earlier non-uniform scales can stretch later links as the joints bend. Multiply the
    // maximum parent stretch along the chain to bound reach over all joint orientations.
    let reach_bound = links
        .iter()
        .scan(1.0, |stretch, link| {
            let bound = *stretch * link.base_vector().as_dvec3().length();
            *stretch *= link.maximum_stretch();
            Some(bound)
        })
        .sum::<f64>();
    let distance = target.length();
    let scaled_reach = reach_bound > f64::from(reach) * (1.0 + 1e-6);
    let far = distance >= reach && (!scaled_reach || f64::from(distance) >= reach_bound);
    if !far && best_error > epsilon {
        let fallback = root.local.orientation() * Vec3::Y;
        seed_bend(points, line, fallback, pole, reach, distance);
    }
    rotations.clone_from(best);
    previous.clone_from(rotations);
    for _ in 0..settings.max_iterations.min(MAX_ITERATIONS) {
        let previous_tip = *points.last()?;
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
        fit(links, settings, solve_parent, points, rotations, stretch)?;
        if let Some(pole) = pole.filter(|_| !far && pole_influence > 0.0) {
            orient_bends(points, pole, fade_distance, pole_influence);
            fit(links, settings, solve_parent, points, rotations, None)?;
        }
        let error = points.last()?.distance(target);
        if error < best_error || (error <= epsilon && best_error <= epsilon) {
            best_error = error;
            best.copy_from_slice(rotations);
        }
        if far
            || best_error <= epsilon
            || (points.last()?.abs_diff_eq(previous_tip, epsilon * 0.01)
                && rotations
                    .iter()
                    .zip(previous.iter())
                    .all(|(rotation, &previous)| rotation.abs_diff_eq(previous, 1e-7)))
        {
            break;
        }
        previous.copy_from_slice(rotations);
        // With scaled joint hierarchies the current affine changes the effective link lengths.
        for (length, pair) in lengths.iter_mut().zip(points.windows(2)) {
            *length = pair[0].distance(pair[1]);
        }
    }
    if scaled_reach && !far && distance >= reach && best_error > epsilon {
        // The usual backward pass can keep a straight chain at its incoming length. Find a
        // bend that uses the actual scaled reach of the downstream chain before giving up.
        extend_scaled_chain(links, settings, solve_parent, target, pole, best, frames);
    }

    Some(settings.weight.clamp(0.0, 1.0))
}

fn extend_scaled_chain(
    links: &[BoneLink],
    settings: &FabrikIk3d,
    mut parent: Affine3A,
    target: Vec3,
    pole: Option<Vec3>,
    rotations: &mut [Quat],
    frames: &mut Vec<(Affine3A, Vec3)>,
) {
    let root = links[0];
    let root_limit = swing_limit(settings, 0);
    if root_limit == 0.0 {
        return;
    }
    frames.clear();
    frames.extend(links.iter().zip(rotations.iter()).map(|(link, &rotation)| {
        let (next, tip) = link.advance(parent, rotation);
        parent = next;
        // The frame maps an aggregate lower link from this joint's parent coordinates.
        (next, tip)
    }));
    let Some(&(_, tip)) = frames.last() else {
        return;
    };
    let mut best_error = tip.distance(target);
    let mut best = None;
    let line = target.normalize();
    let root_orientation = rotations[0].normalize();

    // Hold the intermediate and downstream joints fixed. Bending one joint sweeps the tip
    // along an ellipsoid, while rotating the root aims the resulting vector at the target.
    'joints: for (index, link) in links.iter().enumerate().skip(1) {
        let limit = swing_limit(settings, index);
        if limit == 0.0 {
            continue;
        }
        let (frame, origin) = frames[index - 1];
        if !math::invertible(frame) {
            continue;
        }
        let frame = frame.as_daffine3().matrix3;
        let inverse = frame.inverse();
        let lower = inverse * (tip - origin).as_dvec3();
        let lower_length = lower.length();
        let Some(x) = origin.as_dvec3().try_normalize() else {
            continue;
        };
        let ix = inverse * x;
        let metric = ix.length_squared();
        let along = lower_length / metric.sqrt();
        for hint in [frame.y_axis, frame.z_axis, frame.x_axis] {
            let Some(y) = (hint - x * x.dot(hint)).try_normalize() else {
                continue;
            };
            let iy = inverse * y;
            let shear = ix.dot(iy) / metric;
            let across = lower_length / (iy - ix * shear).length();
            let Some((distance, angle)) = reach::anisotropic(
                origin.as_dvec3().length(),
                along,
                across,
                -shear * across,
                target.as_dvec3().length(),
                0.0,
                1.0,
            ) else {
                continue;
            };
            let y = y.as_vec3();
            let bend = pole
                .and_then(|pole| perpendicular(line, pole).try_normalize())
                .or_else(|| perpendicular(line, -y).try_normalize())
                .unwrap_or_else(|| line.any_orthonormal_vector());
            let (sine, cosine) = angle.sin_cos();
            let desired_x = line * cosine as f32 + bend * sine as f32;
            let desired_y = line * sine as f32 - bend * cosine as f32;
            let Some(swing) = math::swing_twist(x.as_vec3(), desired_x, y, Some((y, desired_y)))
            else {
                continue;
            };
            let root_rotation = (swing * root_orientation).normalize();
            let desired =
                inverse * ((swing.inverse() * line * distance as f32 - origin).as_dvec3());
            let Some(lower_swing) =
                math::swing_twist(lower.as_vec3(), desired.as_vec3(), Vec3::Y, None)
            else {
                continue;
            };
            let rotation = (lower_swing * rotations[index].normalize()).normalize();
            if !within_limit(root, root_rotation, root_limit)
                || !within_limit(*link, rotation, limit)
            {
                continue;
            }
            let end = swing * (origin + (frame * (lower_swing.as_dquat() * lower)).as_vec3());
            let error = end.distance(target);
            if error < best_error {
                best_error = error;
                best = Some((index, root_rotation, rotation));
                if error <= settings.epsilon.max(1e-6) {
                    break 'joints;
                }
            }
        }
    }
    if let Some((index, root_rotation, rotation)) = best {
        rotations[0] = root_rotation;
        rotations[index] = rotation;
    }
}

fn within_limit(link: BoneLink, rotation: Quat, limit: f32) -> bool {
    let base = link.base_vector().normalize_or_zero();
    let direction = (rotation * link.local.orientation().inverse()) * base;
    base.dot(direction) >= limit.cos() - 1e-7
}

fn swing_limit(settings: &FabrikIk3d, index: usize) -> f32 {
    settings
        .swing_limits
        .get(index)
        .copied()
        .flatten()
        .filter(|angle| angle.is_finite())
        .map_or(PI, |angle| angle.clamp(0.0, PI))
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
        *rotation = link.aim(direction, swing_limit(settings, index));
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
