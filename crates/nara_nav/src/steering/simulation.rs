use crate::runtime::ApplyStep;
use std::collections::HashMap;

use glam::{DVec3, Vec3Swizzles};
use nara_app::FixedTime;
use nara_core::Vec3;
use nara_ecs::{DetectChangesMut, Entity, Local, Query, Res, ResMut, Resource, With};
use nara_scene::{EntityIdentity, EntityOrderKey, WorldOriginRebasePoses3d, spatial::Transform};
use rstar::{AABB, RTree};

use crate::{
    MotionMode, NavAreaMask, NavMesh3dQuery, NavTileObstacle, RepathBudget, TiledNavMesh3d,
    nonnegative,
    orca::{Body, Crowd, Intent, OrcaScratch, ShapeBody},
    origin::ObstacleOrigins,
    pose::{self, PoseCache, TransformAccess},
    query::Carve,
    tiled::{
        query::{CorridorCursor, SurfaceStep},
        shape::WorldShape,
    },
};

use super::{
    NavAgent3d, NavObstacle3d,
    planner::{Steering, Travel},
};

struct AgentFrame {
    platform: Option<super::platform::Platform>,
    entity: Entity,
    position: DVec3,
    depth: usize,
    speed: f64,
    solved: (DVec3, Option<f64>),
    steering: Steering,
    body: Option<usize>,
    filter: hodox::filter::NavQueryFilter,
}

struct Motion {
    entity: Entity,
    depth: usize,
    to: DVec3,
    velocity: Vec3,
    turn: f64,
    corridor: Option<CorridorCursor>,
}

/// Position history and remaining replans for the fixed-step 3D steering solver.
#[derive(Clone, Default, PartialEq, Resource)]
pub struct NavSteeringState3d {
    pub(crate) attachments: HashMap<Entity, crate::runtime::Attachment>,
    pub(crate) previous: HashMap<Entity, Vec3>,
    pub(crate) budget: RepathBudget,
}

#[derive(Default)]
pub(crate) struct SteeringScratch {
    bound: HashMap<Entity, crate::runtime::Attachment>,
    current: HashMap<Entity, Vec3>,
    carves: Vec<Carve>,
    carved: Vec<bool>,
    poses: PoseCache,
    entities: Vec<(crate::repath::Priority, (EntityOrderKey, Entity))>,
    obstacle_order: Vec<(EntityOrderKey, Entity)>,
    shapes: Vec<ShapeBody>,
    crowd: Crowd,
    moving: Vec<AgentFrame>,
    motions: Vec<Motion>,
    staged: Vec<(Entity, Transform)>,
    orca: Vec<OrcaScratch>,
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
    mut tiled: Option<ResMut<TiledNavMesh3d>>,
    mut transforms: TransformAccess<'_, '_>,
    mut agents: Query<(Entity, &mut NavAgent3d), With<Transform>>,
    obstacles: Query<(Entity, &NavObstacle3d, Option<&crate::NavObstacleIsland>), With<Transform>>,
    (mut state, mut scratch, mut metrics): (
        ResMut<NavSteeringState3d>,
        Local<SteeringScratch>,
        ResMut<crate::NavStepMetrics3d>,
    ),
) {
    let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
    nav.bypass_change_detection().update_gangplanks(
        time.tick(),
        agents
            .iter()
            .filter_map(|(_, agent)| agent.active_off_mesh_link()),
    );
    *metrics = Default::default();
    let mut clock = crate::metrics::PhaseClock::start();
    let dt = time.delta().as_secs_f64();
    if dt <= 0.0 {
        return;
    }
    let NavSteeringState3d {
        previous,
        attachments,
        budget,
    } = &mut *state;
    let SteeringScratch {
        current,
        bound,
        carves,
        carved,
        poses: cache,
        entities,
        obstacle_order,
        shapes,
        crowd,
        moving,
        motions,
        staged,
        orca,
    } = &mut *scratch;
    budget.begin_tick(time.tick(), latch.at(time.tick(), repath.as_deref()));

    let initial = budget.attempts.min(budget.config.searches_per_tick);
    bound.clear();
    current.clear();
    // Keep measuring idle poses for next tick's avoidance and rollback history.
    let active = agents.iter().any(|(_, agent)| {
        agent.enabled
            && agent.motion_mode != MotionMode::Manual
            && (agent.target.is_some() || agent.has_path() || agent.passenger.is_some())
    });
    crowd.bodies.clear();
    moving.clear();
    motions.clear();
    staged.clear();
    shapes.clear();
    {
        let poses = transforms.p0();
        cache.clear();
        let mut resolve = |entity, offset| {
            poses.get(entity).ok()?.0?;
            let pose = cache.agent_pose(entity, &poses)?;
            Some(pose.affine.transform_point3(offset))
        };
        if nav
            .bypass_change_detection()
            .update_link_anchors(&mut resolve)
        {
            nav.set_changed();
        }
        if let Some(grid) = &mut tiled
            && grid.bypass_change_detection().update_link_anchors(resolve)
        {
            grid.set_changed();
        }
    }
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
        carves.clear();
        obstacle_order.clear();
        obstacle_order.extend(obstacles.iter().map(|(entity, _, _)| order(entity)));
        obstacle_order.sort_unstable();
        let source_to_local = nav.source_to_local();
        for &(entity_order, entity) in obstacle_order.iter() {
            let Ok((_, obstacle, island)) = obstacles.get(entity) else {
                continue;
            };
            if !obstacle.enabled {
                continue;
            }
            let Some(pose) = cache.agent_pose(entity, &poses) else {
                continue;
            };
            let Some(shape) = NavTileObstacle::new(entity, *obstacle, pose.affine) else {
                continue;
            };
            let world_shape = WorldShape::new(shape);
            let island = island.copied().unwrap_or_default().0;
            let source = origins.source_position(pose, source_to_local);
            let mut carve = obstacle.carve.then(|| world_shape.carve(source, island));
            let position = if island.0 != 0 {
                let Some((binding, live)) = crate::runtime::Attachment::resolve(
                    &nav.view(),
                    island,
                    source,
                    attachments.get(&entity),
                    carve.as_mut(),
                ) else {
                    continue;
                };
                bound.insert(entity, binding);
                (live + source_to_local).as_vec3()
            } else {
                Vec3::from(pose.affine.translation)
            };
            current.insert(entity, position);
            let velocity = measured_velocity(previous, entity, position, dt);
            if active
                && tiled.is_some_and(|g| {
                    !obstacle.carve || velocity != DVec3::ZERO || !g.obstacle_is_baked(entity)
                })
            {
                let shape = if let Some(binding) = bound.get(&entity) {
                    let Some(live) = binding
                        .live_affine(&nav.view(), pose.affine, position)
                        .and_then(|affine| NavTileObstacle::new(entity, *obstacle, affine))
                    else {
                        continue;
                    };
                    live
                } else {
                    shape
                };
                shapes.push(ShapeBody {
                    entity,
                    order: entity_order,
                    shape: WorldShape::new(shape),
                    velocity: velocity.xz(),
                    bounds: AABB::from_corners(
                        shape.min.as_dvec3().xz().to_array(),
                        shape.max.as_dvec3().xz().to_array(),
                    ),
                    height: [f64::from(shape.min.y), f64::from(shape.max.y)],
                });
            }
            if active && tiled.is_none() {
                let (radius, half_height) = world_shape.cylinder_bounds();
                let center = position.as_dvec3();
                crowd.bodies.push(Body {
                    entity,
                    order: entity_order,
                    position: center.xz(),
                    velocity: velocity.xz(),
                    radius,
                    height_span: Some([center.y - half_height, center.y + half_height]),
                    intent: None,
                });
            }
            if let Some(carve) = carve {
                carves.push(carve);
            }
        }
        std::mem::swap(attachments, bound);
        if nav.bypass_change_detection().update_carves(carves, carved) {
            nav.set_changed();
        }

        budget.retain(|entity| {
            agents
                .get(entity)
                .is_ok_and(|(_, agent)| agent.enabled && agent.destination().is_some())
        });
        if !active {
            for (entity, mut agent) in &mut agents {
                if agent.enabled
                    && let Some(pose) = cache.agent_pose(entity, &poses)
                {
                    let position = Vec3::from(pose.affine.translation);
                    current.insert(entity, position);
                    if agent.motion_mode != MotionMode::Manual
                        && let Some((applied, _)) = agent.motion_remainder
                        && (agent.motion_mode != MotionMode::Transform
                            || applied != position
                            || (!previous.contains_key(&entity) && agent.resumed.is_none()))
                    {
                        agent.motion_remainder = None;
                    }
                }
                zero_velocity(&mut agent);
            }
            budget.retain(|entity| current.contains_key(&entity));
            std::mem::swap(previous, current);
            metrics.repath_queue_us = clock.lap();
            return;
        }
        budget.queue(
            entities,
            agents.iter().map(|(entity, _)| (entity, order(entity))),
        );
        metrics.repath_queue_us = clock.lap();
        let mut ordered = agents.iter_many_mut(entities.iter().map(|&(_, (_, entity))| entity));
        while let Some(Ok((entity, mut agent))) = ordered.fetch_next() {
            let placement = agent
                .enabled
                .then(|| cache.agent_pose(entity, &poses))
                .flatten();
            let Some(world) = placement else {
                zero_velocity(&mut agent);
                continue;
            };
            // Exact affine overrides own the pose. Do not consume a restored pose,
            // transport a passenger or commit route progress without a writable transform.
            if agent.motion_mode == MotionMode::Transform
                && !matches!(poses.get(entity), Ok((Some(_), _, None)))
            {
                current.insert(entity, Vec3::from(world.affine.translation));
                zero_velocity(&mut agent);
                continue;
            }
            let raw_position = agent.restored_position(
                Vec3::from(world.affine.translation),
                super::crossing_surface(&nav, tiled),
            );
            let prior = agent
                .motion_remainder
                .or_else(|| previous.get(&entity).map(|&p| (p, DVec3::ZERO)));
            let external_edit = prior.is_some_and(|(applied, _)| applied != raw_position);
            let carry = if tiled.is_none() && agent.motion_mode != MotionMode::Manual {
                agent.carry(&nav, raw_position, dt, external_edit)
            } else {
                super::platform::CarryOutcome::unchanged(raw_position)
            };
            let position = carry.position;
            let mut platform = carry.platform;
            current.insert(entity, position);
            filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
            // An external edit or controller step can cross a portal just before
            // the filter tightens. Trace in the live deck frame before clearing
            // `motion_remainder` so `current_face` and `corridor` advance cleanly.
            if tiled.is_none()
                && agent.motion_mode != MotionMode::Manual
                && agent.current_face.is_some()
                && agent.resumed.is_none()
                && agent.committed_progress.is_none()
                && (external_edit || agent.motion_mode == MotionMode::Velocity)
                && let Some((applied, remainder)) = prior
            {
                let observed_from = carry.carry_point(applied.as_dvec3() + remainder);
                let observed_to = agent.precise_position(position);
                if observed_from != observed_to {
                    agent.surface_step(
                        &nav,
                        observed_from,
                        observed_to,
                        &filter,
                        ApplyStep::Observe,
                    );
                }
            }
            let move_transform = agent.motion_mode == MotionMode::Transform;
            if agent.motion_mode != MotionMode::Manual
                && let Some((applied, _)) = agent.motion_remainder
                && (!move_transform
                    || applied != position
                    || (!previous.contains_key(&entity) && agent.resumed.is_none()))
            {
                agent.motion_remainder = None;
            }
            let can_move = agent.motion_mode != MotionMode::Manual
                && (agent.target.is_some() || agent.has_path())
                && (!move_transform
                    || world.depth == 1
                    || cache
                        .parent(entity, &poses)
                        .and_then(|parent| pose::inverse(parent.affine))
                        .is_some());
            // Acceleration is relative to the supporting deck. The published
            // velocity includes transport, which must not feed the speed limit.
            if let Some((deck, passenger)) = platform.zip(agent.passenger)
                && move_transform
            {
                agent.velocity = (deck.world(passenger.local_velocity)
                    - deck.world(hodox::verim::Vec3::ZERO))
                .as_vec3();
            }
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
            if agent.passenger.is_none() {
                platform = None;
            }
            if platform.is_none()
                && tiled.is_none()
                && can_move
                && agent.current_face.is_some_and(|k| k.island.0 != 0)
            {
                platform = agent.carry(&nav, position, dt, false).platform;
            }
            let radius = nonnegative(agent.radius);
            let height = nonnegative(agent.height);
            let precise_position = agent.precise_position(position);
            let body = (radius > 0.0 && height > 0.0).then(|| {
                let velocity = if steering.is_some() && move_transform {
                    platform.zip(agent.passenger).map_or_else(
                        || agent.velocity.as_dvec3(),
                        |(p, s)| p.world(s.local_velocity),
                    )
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
                            desired: steering.desired.xz()
                                + platform.map_or(glam::DVec2::ZERO, |deck| {
                                    deck.world(hodox::verim::Vec3::ZERO).xz()
                                }),
                            priority: agent.avoidance_priority,
                            max_speed: nonnegative(agent.speed),
                            layers: agent.avoidance_layers,
                            mask: agent.avoidance_mask,
                            neighbor_distance: nonnegative(agent.neighbor_distance),
                            time_horizon: nonnegative(agent.time_horizon),
                        }),
                }
            });
            let body = body.map(|body| {
                let index = crowd.bodies.len();
                crowd.bodies.push(body);
                index
            });
            if let Some(steering) = steering {
                moving.push(AgentFrame {
                    platform,
                    entity,
                    position: precise_position,
                    depth: world.depth,
                    speed: nonnegative(agent.speed),
                    solved: (DVec3::ZERO, None),
                    steering,
                    body,
                    filter: tiled.map_or(&nav.runtime, |g| &g.runtime).filter(&filter),
                });
            } else if let Some(deck) = platform
                && move_transform
            {
                let velocity = deck.world(hodox::verim::Vec3::ZERO).as_vec3();
                if let Some(passenger) = &mut agent.passenger {
                    passenger.local_velocity = hodox::verim::Vec3::ZERO;
                }
                agent.velocity = velocity;
                agent.desired_velocity = velocity;
                motions.push(Motion {
                    entity,
                    depth: world.depth,
                    to: precise_position,
                    velocity,
                    turn: 0.,
                    corridor: None,
                });
            } else {
                zero_velocity(&mut agent);
            }
        }
    }
    budget.retain(|entity| current.contains_key(&entity));
    std::mem::swap(previous, current);
    metrics.path_planning_us = clock.lap();
    metrics.active_agents = moving.len();
    metrics.searches_performed = budget.attempts.min(budget.config.searches_per_tick) - initial;
    if moving.is_empty() && motions.is_empty() {
        return;
    }
    crowd.rebuild();
    let shape_tree = (!shapes.is_empty()).then(|| RTree::bulk_load(shapes.clone()));
    metrics.spatial_index_us = clock.lap();
    for worker in orca.iter_mut() {
        worker.infeasible = 0;
        worker.work = Default::default();
    }
    metrics.avoidance_neighbors_tested = solve_crowd(
        moving,
        dt,
        crowd,
        tiled.is_some(),
        shape_tree.as_ref(),
        orca,
        &tiled.map_or(&nav.runtime, |g| &g.runtime).world.view(),
    );
    for worker in orca.iter() {
        metrics.avoidance_infeasible += worker.infeasible;
        metrics.add_work(&worker.work);
    }
    metrics.avoidance_us = clock.lap();
    for frame in moving.iter() {
        let Ok((entity, mut agent)) = agents.get_mut(frame.entity) else {
            continue;
        };
        filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
        let (destination, corridor) = frame.solved;
        let (destination, corridor) = if let Some(step) = corridor {
            if let Some(tiled) = tiled {
                let constrained = agent.path.as_ref().and_then(|path| {
                    tiled.constrain_step(
                        path,
                        agent.corridor,
                        frame.position,
                        SurfaceStep {
                            filter: frame.filter,
                            end: destination.xz(),
                            target: frame.steering.target,
                            distance: step,
                            max_snap_distance: agent.max_snap_distance,
                        },
                    )
                });
                let Some((position, cursor, _)) = constrained else {
                    agent.invalidate_tiled_route();
                    zero_velocity(&mut agent);
                    continue;
                };
                (position, Some(cursor))
            } else {
                let apply = if agent.motion_mode == MotionMode::Transform {
                    ApplyStep::Commit
                } else {
                    ApplyStep::Predict
                };
                let heading = (destination - frame.position).normalize_or_zero();
                let position = agent
                    .surface_step(
                        &nav,
                        frame.position,
                        frame.position + heading * step,
                        &filter,
                        apply,
                    )
                    .map_or(frame.position, |s| s.point);
                (position, None)
            }
        } else {
            if frame.steering.travel == Travel::Link {
                agent.current_face = None;
            }
            (destination, None)
        };
        let move_transform = agent.motion_mode == MotionMode::Transform;
        let solved = if move_transform {
            destination
        } else {
            destination.as_vec3().as_dvec3()
        };
        let velocity = (solved - frame.position) / dt;
        let transport = frame
            .platform
            .map_or(DVec3::ZERO, |p| p.world(hodox::verim::Vec3::ZERO));
        let velocity = velocity + transport;
        if let Some(p) = frame.platform
            && let Some(passenger) = &mut agent.passenger
        {
            passenger.local_velocity = p.local(velocity);
        }
        agent.desired_velocity = (frame.steering.desired + transport).as_vec3();
        agent.velocity = if velocity.is_finite() {
            velocity.as_vec3()
        } else {
            Vec3::ZERO
        };
        if move_transform {
            motions.push(Motion {
                entity,
                depth: frame.depth,
                to: destination,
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
    let roots_only = motions.iter().all(|motion| motion.depth == 1);
    motions.sort_unstable_by_key(|motion| (motion.depth, order(motion.entity)));

    {
        let poses = transforms.p0();
        cache.clear();
        for motion in motions.drain(..) {
            let result = cache.parent(motion.entity, &poses).and_then(|parent| {
                let (local, _, exact) = poses.get(motion.entity).ok()?;
                if exact.is_some() {
                    return None;
                }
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
                let applied = if roots_only {
                    Some(local.translation)
                } else {
                    cache.stage(motion.entity, parent, &local)
                };
                let Some(applied) = applied else {
                    agent.velocity = Vec3::ZERO;
                    agent.motion_remainder = None;
                    continue;
                };
                staged.push((motion.entity, local));
                // A resumed landing has no route until the next budgeted search.
                // Retain its exact start projection across large world rebases.
                let resumed = agent.resumed.is_some();
                agent.commit_travel(motion.to, motion.corridor);
                agent.motion_remainder = (resumed
                    || agent.has_path()
                    || agent.passenger.is_some()
                    || agent.retreat.is_some())
                .then_some((applied, motion.to - applied.as_dvec3()));
                if agent.motion_remainder.is_none() {
                    previous.insert(motion.entity, applied);
                }
            } else {
                agent.velocity = Vec3::ZERO;
                agent.motion_remainder = None;
            }
        }
    }
    let mut transforms = transforms.p1();
    for (entity, pose) in staged.drain(..) {
        if let Ok(mut transform) = transforms.get_mut(entity) {
            transform.set_if_neq(pose);
        }
    }
    metrics.motion_commit_us = clock.lap();
}

// Workers only read the frozen snapshot. Every output belongs to one frame, and all
// ECS effects (including parent-before-child conversion) remain in canonical order.
fn solve_crowd(
    frames: &mut [AgentFrame],
    dt: f64,
    crowd: &Crowd,
    is_tiled: bool,
    shapes: Option<&RTree<ShapeBody>>,
    scratch: &mut Vec<OrcaScratch>,
    view: &hodox::NavView3d,
) -> usize {
    let solve = |chunk: &mut [AgentFrame], orca: &mut OrcaScratch| {
        let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
        orca.tested = 0;
        for frame in chunk {
            orca.frame_velocity = frame
                .platform
                .map_or(DVec3::ZERO, |p| p.world(hodox::verim::Vec3::ZERO))
                .xz();
            if frame.steering.travel != Travel::Surface {
                orca.clear_walls();
            }
            if let Some(index) = frame.body
                && frame.steering.travel == Travel::Surface
                && !orca.walls3(view, frame.filter, crowd.bodies[index], frame.speed, dt)
            {
                frame.solved = (frame.position, Some(0.));
                continue;
            }
            frame.solved = destination(frame, frame.speed, dt, crowd, is_tiled, shapes, orca);
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    if frames.len() >= 512
        && let Some(pool) = nara_app::tasks::ComputeTaskPool::try_get()
        && pool.thread_num() > 1
    {
        let count = pool.thread_num().max(1).min(frames.len().div_ceil(128));
        let batch = frames.len().div_ceil(count);
        if scratch.len() < count {
            scratch.resize_with(count, Default::default);
        }
        pool.scope(|scope| {
            for (chunk, worker) in frames.chunks_mut(batch).zip(scratch.iter_mut()) {
                scope.spawn(async move { solve(chunk, worker) });
            }
        });
        return scratch
            .iter()
            .take(frames.len().div_ceil(batch))
            .map(|w| w.tested)
            .sum();
    }
    if scratch.is_empty() {
        scratch.push(Default::default());
    }
    solve(frames, &mut scratch[0]);
    scratch[0].tested
}

fn destination(
    frame: &AgentFrame,
    speed: f64,
    dt: f64,
    crowd: &Crowd,
    is_tiled: bool,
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
        orca.solve(
            crowd.bodies[body],
            preferred,
            (speed, waypoint_speed),
            dt,
            crowd,
            shapes,
        )
    });
    let step = velocity * dt;
    let end = start.xz() + step;
    if steering.travel == Travel::Approach {
        let offset = DVec3::new(step.x, steering.preferred.y * dt, step.y);
        let offset = if is_tiled {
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
