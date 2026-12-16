use std::collections::HashMap;

use glam::{DVec3, Vec3Swizzles};
use nara_app::FixedTime;
use nara_core::Vec3;
use nara_ecs::{DetectChangesMut, Entity, Local, ParamSet, Query, Res, ResMut, Resource, With};
use nara_scene::{EntityIdentity, EntityOrderKey, WorldOriginRebasePoses3d, spatial::Transform3d};
use rstar::{AABB, RTree};

use crate::{
    MotionMode, NavAreaMask, NavMesh3dQuery, NavTileObstacle, RepathBudget, TiledNavMesh3d,
    nonnegative,
    orca::{Body, Intent, OrcaScratch, ShapeBody},
    origin::ObstacleOrigins,
    query::Carve,
    tiled::{
        query::{CorridorCursor, SurfaceStep},
        shape::WorldShape,
    },
};

use super::{
    NavAgent3d, NavObstacle3d,
    planner::{Steering, Travel},
    pose::{self, PoseCache, PoseQuery},
};

type TransformAccess<'w, 's> = ParamSet<
    'w,
    's,
    (
        PoseQuery<'static, 'static>,
        Query<'static, 'static, &'static mut Transform3d>,
    ),
>;

struct AgentFrame {
    entity: Entity,
    position: DVec3,
    depth: usize,
    steering: Steering,
    body: Option<Body>,
}

struct Motion {
    entity: Entity,
    depth: usize,
    to: DVec3,
    clamped: bool,
    velocity: Vec3,
    turn: f64,
    corridor: Option<CorridorCursor>,
}

/// Position history and remaining replans for the fixed-step 3D steering solver.
#[derive(Clone, Default, PartialEq, Resource)]
pub struct NavSteeringState3d {
    pub(crate) previous: HashMap<Entity, Vec3>,
    pub(crate) budget: RepathBudget,
}

#[derive(Default)]
pub(crate) struct SteeringScratch {
    current: HashMap<Entity, Vec3>,
    poses: PoseCache,
    entities: Vec<Entity>,
    orca: OrcaScratch,
}

impl NavSteeringState3d {
    pub(crate) fn translate_origin(&mut self, poses: &WorldOriginRebasePoses3d, delta: Vec3) {
        for (&entity, previous) in &mut self.previous {
            *previous = poses.translate_position(entity, *previous, delta);
        }
    }
}

pub(crate) fn update(
    (time, (repath, mut latch), origins, identities): (
        Res<FixedTime>,
        crate::repath::RepathInputs<'_>,
        Res<ObstacleOrigins>,
        Query<&EntityIdentity>,
    ),
    mut nav: ResMut<NavMesh3dQuery>,
    tiled: Option<Res<TiledNavMesh3d>>,
    mut transforms: TransformAccess<'_, '_>,
    mut agents: Query<(Entity, &mut NavAgent3d), With<Transform3d>>,
    obstacles: Query<(Entity, &NavObstacle3d), With<Transform3d>>,
    (mut state, mut scratch): (ResMut<NavSteeringState3d>, Local<SteeringScratch>),
) {
    let dt = time.delta().as_secs_f64();
    if dt <= 0.0 {
        return;
    }
    let NavSteeringState3d { previous, budget } = &mut *state;
    let SteeringScratch {
        current,
        poses: cache,
        entities,
        orca,
    } = &mut *scratch;
    budget.begin_tick(time.tick(), latch.at(time.tick(), repath.as_deref()));
    current.clear();
    // Keep measuring idle poses for next tick's avoidance and rollback history.
    let active = agents.iter().any(|(_, agent)| {
        agent.enabled
            && agent.motion_mode != MotionMode::Manual
            && (agent.target.is_some() || agent.has_path())
    });
    let mut crowd = Vec::new();
    let mut moving = Vec::new();
    let mut shapes = Vec::new();
    let tiled = tiled.as_deref().filter(|grid| grid.tile_count() != 0);
    let mut filter = tiled
        .map_or_else(|| nav.filter(), TiledNavMesh3d::filter)
        .clone();
    let default_mask = filter.area_mask.0;
    let order = |entity| {
        (
            EntityOrderKey::new(entity, identities.get(entity).ok()),
            entity,
        )
    };
    {
        let poses = transforms.p0();
        cache.clear();
        let mut carves = Vec::new();
        let source_to_local = nav.source_to_local();
        for (entity, obstacle) in &obstacles {
            if !obstacle.enabled {
                continue;
            }
            let Some(pose) = cache.resolve(entity, &poses) else {
                continue;
            };
            let Some(shape) = NavTileObstacle::new(entity, *obstacle, pose.affine) else {
                continue;
            };
            let world_shape = WorldShape::new(shape);
            let position = Vec3::from(pose.affine.translation);
            current.insert(entity, position);
            let velocity = measured_velocity(previous, entity, position, dt);
            if active && tiled.is_some() {
                shapes.push(ShapeBody {
                    entity,
                    order: order(entity).0,
                    shape: world_shape,
                    velocity: velocity.xz(),
                    bounds: AABB::from_corners(
                        shape.min.as_dvec3().xz().to_array(),
                        shape.max.as_dvec3().xz().to_array(),
                    ),
                    height: [f64::from(shape.min.y), f64::from(shape.max.y)],
                });
            }
            if tiled.is_none() || obstacle.carve {
                let (radius, half_height) = world_shape.cylinder_bounds();
                if active && tiled.is_none() {
                    let center = position.as_dvec3();
                    crowd.push(Body {
                        entity,
                        order: order(entity).0,
                        position: center.xz(),
                        velocity: velocity.xz(),
                        radius,
                        height_span: Some([center.y - half_height, center.y + half_height]),
                        intent: None,
                    });
                }
                if obstacle.carve {
                    carves.push((
                        entity,
                        Carve {
                            base: origins.source_position(pose, source_to_local)
                                - DVec3::Y * half_height,
                            radius,
                            height: 2.0 * half_height,
                        },
                    ));
                }
            }
        }
        carves.sort_unstable_by_key(|(entity, _)| order(*entity));
        if nav
            .bypass_change_detection()
            .set_carves(carves.into_iter().map(|(_, carve)| carve).collect())
        {
            nav.set_changed();
        }

        budget.history.retain(|&entity, _| {
            agents
                .get(entity)
                .is_ok_and(|(_, agent)| agent.enabled && agent.destination().is_some())
        });
        if !active {
            for (entity, mut agent) in &mut agents {
                if agent.enabled
                    && let Some(pose) = cache.resolve(entity, &poses)
                {
                    let position = Vec3::from(pose.affine.translation);
                    current.insert(entity, position);
                    if agent.motion_mode != MotionMode::Manual
                        && let Some((applied, _)) = agent.motion_remainder
                        && (agent.motion_mode != MotionMode::Transform
                            || applied != position
                            || !previous.contains_key(&entity))
                    {
                        agent.motion_remainder = None;
                    }
                }
                zero_velocity(&mut agent);
            }
            budget
                .history
                .retain(|entity, _| current.contains_key(entity));
            std::mem::swap(previous, current);
            return;
        }
        entities.clear();
        entities.extend(agents.iter().map(|(entity, _)| entity));
        entities.sort_unstable_by_key(|&entity| (budget.priority(entity), order(entity)));
        let mut ordered = agents.iter_many_mut(entities.iter().copied());
        while let Some(Ok((entity, mut agent))) = ordered.fetch_next() {
            let placement = agent
                .enabled
                .then(|| cache.resolve(entity, &poses))
                .flatten();
            let Some(world) = placement else {
                zero_velocity(&mut agent);
                continue;
            };
            let position = Vec3::from(world.affine.translation);
            current.insert(entity, position);
            let move_transform = agent.motion_mode == MotionMode::Transform;
            if agent.motion_mode != MotionMode::Manual
                && let Some((applied, _)) = agent.motion_remainder
                && (!move_transform || applied != position || !previous.contains_key(&entity))
            {
                agent.motion_remainder = None;
            }
            filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
            let can_move = agent.motion_mode != MotionMode::Manual
                && (agent.target.is_some() || agent.has_path())
                && (!move_transform
                    || cache
                        .parent(entity, &poses)
                        .and_then(|parent| pose::inverse(parent.affine))
                        .is_some());
            let steering = if can_move {
                agent.prepare(
                    &nav,
                    tiled,
                    &filter,
                    position,
                    dt,
                    &mut budget.request(entity),
                )
            } else {
                None
            };
            let radius = nonnegative(agent.radius);
            let height = nonnegative(agent.height);
            let precise_position = agent.precise_position(position);
            let body = (radius > 0.0 && height > 0.0).then(|| {
                let velocity = if steering.is_some() && move_transform {
                    agent.velocity.as_dvec3()
                } else {
                    measured_velocity(previous, entity, position, dt)
                };
                Body {
                    entity,
                    order: order(entity).0,
                    position: precise_position.xz(),
                    velocity: velocity.xz(),
                    radius,
                    height_span: Some([f64::from(position.y), f64::from(position.y) + height]),
                    intent: steering
                        .filter(|steering| steering.travel != Travel::Link)
                        .map(|steering| Intent {
                            desired: steering.desired.xz(),
                            priority: agent.avoidance_priority,
                            neighbor_distance: nonnegative(agent.neighbor_distance),
                            time_horizon: nonnegative(agent.time_horizon),
                        }),
                }
            });
            crowd.extend(body);
            if let Some(steering) = steering {
                moving.push(AgentFrame {
                    entity,
                    position: precise_position,
                    depth: world.depth,
                    steering,
                    body,
                });
            } else {
                zero_velocity(&mut agent);
            }
        }
    }
    budget
        .history
        .retain(|entity, _| current.contains_key(entity));
    std::mem::swap(previous, current);
    if moving.is_empty() {
        return;
    }
    let crowd = RTree::bulk_load(crowd);
    let shapes = tiled.map(|_| RTree::bulk_load(shapes));
    let mut motions = Vec::new();
    for frame in moving {
        let Ok((entity, mut agent)) = agents.get_mut(frame.entity) else {
            continue;
        };
        filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
        let speed = nonnegative(agent.speed);
        let (destination, corridor) = destination(&frame, speed, dt, &crowd, shapes.as_ref(), orca);
        let (destination, corridor, clamped) = if let Some(step) = corridor {
            if let Some(tiled) = tiled {
                let constrained = agent.path.as_ref().and_then(|path| {
                    tiled.constrain_step(
                        path,
                        agent.corridor,
                        frame.position,
                        SurfaceStep {
                            end: destination.xz(),
                            target: frame.steering.target,
                            distance: step,
                            max_snap_distance: agent.max_snap_distance,
                        },
                    )
                });
                let Some((position, cursor, clamped)) = constrained else {
                    agent.invalidate_tiled_route();
                    zero_velocity(&mut agent);
                    continue;
                };
                (position, Some(cursor), clamped)
            } else {
                let (position, clamped) = nav
                    .constrain_step(frame.position, destination.xz(), &filter)
                    .unwrap_or((frame.position, true));
                (position, None, clamped)
            }
        } else {
            (destination, None, false)
        };
        let move_transform = agent.motion_mode == MotionMode::Transform;
        let solved = if move_transform {
            destination
        } else {
            destination.as_vec3().as_dvec3()
        };
        let velocity = ((solved - frame.position) / dt).as_vec3();
        agent.desired_velocity = frame.steering.desired.as_vec3();
        agent.velocity = if velocity.is_finite() {
            velocity
        } else {
            Vec3::ZERO
        };
        if move_transform {
            motions.push(Motion {
                entity,
                depth: frame.depth,
                to: destination,
                clamped,
                velocity: agent.velocity,
                turn: nonnegative(agent.turn_speed) * dt,
                corridor,
            });
        } else {
            agent.external_step = corridor.map(|cursor| (destination.as_vec3(), cursor));
        }
    }

    // Every agent solves from the same snapshot. Convert destinations to local space using
    // the final parent pose, staging ancestors before descendants.
    motions.sort_unstable_by_key(|motion| (motion.depth, order(motion.entity)));
    let mut staged = Vec::new();
    {
        let poses = transforms.p0();
        cache.clear();
        for motion in motions {
            let result = cache.parent(motion.entity, &poses).and_then(|parent| {
                let (local, _) = poses.get(motion.entity).ok()?;
                let local = pose::local_motion(
                    *local?,
                    parent.affine,
                    motion.to.as_vec3(),
                    motion.velocity,
                    motion.turn,
                )?;
                Some((parent, local))
            });
            let Ok((_, mut agent)) = agents.get_mut(motion.entity) else {
                continue;
            };
            if let Some((parent, local)) = result {
                let Some(applied) = cache.stage(motion.entity, parent, &local) else {
                    agent.velocity = Vec3::ZERO;
                    agent.motion_remainder = None;
                    continue;
                };
                staged.push((motion.entity, local));
                agent.commit_travel(motion.to, motion.corridor);
                agent.motion_remainder = (!motion.clamped && agent.has_path())
                    .then_some((applied, motion.to - applied.as_dvec3()));
            } else {
                agent.velocity = Vec3::ZERO;
                agent.motion_remainder = None;
            }
        }
    }
    let mut transforms = transforms.p1();
    for (entity, pose) in staged {
        if let Ok(mut transform) = transforms.get_mut(entity) {
            transform.set_if_neq(pose);
        }
    }
}

fn destination(
    frame: &AgentFrame,
    speed: f64,
    dt: f64,
    crowd: &RTree<Body>,
    shapes: Option<&RTree<ShapeBody>>,
    orca: &mut OrcaScratch,
) -> (DVec3, Option<f64>) {
    let start = frame.position;
    let steering = frame.steering;
    if steering.travel == Travel::Link {
        return (start + steering.preferred * dt, None);
    }
    let preferred = steering.preferred.xz();
    let waypoint_speed = (steering.target - start).xz().length() / dt;
    let velocity = frame.body.map_or(preferred, |body| {
        orca.solve(body, preferred, (speed, waypoint_speed), dt, crowd, shapes)
    });
    let step = velocity * dt;
    let end = start.xz() + step;
    if steering.travel == Travel::Approach {
        let offset = DVec3::new(step.x, steering.preferred.y * dt, step.y);
        let offset = if shapes.is_some() {
            offset.clamp_length_max(speed * dt)
        } else {
            offset
        };
        (start + offset, None)
    } else {
        let distance = DVec3::new(velocity.x, steering.preferred.y, velocity.y)
            .length()
            .min(speed)
            * dt;
        (DVec3::new(end.x, start.y, end.y), Some(distance))
    }
}

fn measured_velocity(
    previous: &HashMap<Entity, Vec3>,
    entity: Entity,
    position: Vec3,
    dt: f64,
) -> DVec3 {
    previous.get(&entity).map_or(DVec3::ZERO, |before| {
        (position.as_dvec3() - before.as_dvec3()) / dt
    })
}

fn zero_velocity(agent: &mut nara_ecs::Mut<'_, NavAgent3d>) {
    if agent.motion_mode != MotionMode::Manual
        && agent.retreat.is_none()
        && agent.motion_remainder.is_some()
    {
        agent.motion_remainder = None;
    }
    if agent.velocity != Vec3::ZERO || agent.desired_velocity != Vec3::ZERO {
        agent.velocity = Vec3::ZERO;
        agent.desired_velocity = Vec3::ZERO;
    }
}
