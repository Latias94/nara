use crate::runtime::ApplyStep;
use std::collections::{HashMap, HashSet};

use glam::DVec2;
use nara_app::FixedTime;
use nara_core::{Affine2, Affine3A, Vec2};
use nara_ecs::{
    ChildOf, DetectChangesMut, Entity, Local, Mut, ParamSet, Query, Res, ResMut, Resource, With,
    bevy_ecs::system::{QueryParamBuilder, SystemParamBuilder},
};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    spatial::{SpatialAffineOverride, Transform},
};

use crate::{
    MotionMode, NavAreaMask, NavMesh2dQuery, RepathBudget, nonnegative,
    orca::{Body, Crowd, Intent, OrcaScratch},
};

use super::{NavAgent2d, NavObstacle2d, Travel};

type LocalPose = (Option<Transform>, Option<SpatialAffineOverride>);
type Poses<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static ChildOf>,
        Option<&'static SpatialAffineOverride>,
    ),
>;
pub(crate) fn pose_query_builder() -> impl SystemParamBuilder<Poses<'static, 'static>> + Send + Sync
{
    QueryParamBuilder::new(crate::runtime::include_disabled)
}
type TransformAccess<'w, 's> = ParamSet<
    'w,
    's,
    (
        Poses<'static, 'static>,
        Query<'static, 'static, &'static mut Transform>,
    ),
>;

#[derive(Clone, Copy)]
struct Pose {
    affine: Affine2,
    full: Affine3A,
    depth: usize,
}

#[derive(Default)]
struct PoseCache {
    entries: HashMap<Entity, Option<Pose>>,
    chain: Vec<(Entity, LocalPose)>,
    visiting: HashSet<Entity>,
}

impl PoseCache {
    const ROOT: Pose = Pose {
        affine: Affine2::IDENTITY,
        full: Affine3A::IDENTITY,
        depth: 0,
    };

    fn resolve(&mut self, entity: Entity, poses: &Poses<'_, '_>) -> Option<Pose> {
        let mut next = Some(entity);
        let mut result = Some(Self::ROOT);
        while let Some(ancestor) = next {
            if let Some(&cached) = self.entries.get(&ancestor) {
                result = cached;
                break;
            }
            if !self.visiting.insert(ancestor) {
                result = None;
                break;
            }
            let Ok((local, parent, exact)) = poses.get(ancestor) else {
                break;
            };
            self.chain
                .push((ancestor, (local.copied(), exact.copied())));
            next = parent.map(ChildOf::parent);
        }
        self.visiting.clear();
        for (entity, (local, exact)) in self.chain.drain(..).rev() {
            result =
                result.and_then(|parent| Self::compose(parent, local.as_ref(), exact.as_ref()));
            self.entries.insert(entity, result);
        }
        result
    }

    fn parent(&mut self, entity: Entity, poses: &Poses<'_, '_>) -> Option<Pose> {
        match poses.get(entity).ok()?.1 {
            Some(parent) => self.resolve(parent.parent(), poses),
            None => Some(Self::ROOT),
        }
    }

    fn compose(
        parent: Pose,
        local: Option<&Transform>,
        exact: Option<&SpatialAffineOverride>,
    ) -> Option<Pose> {
        let full = exact.map_or_else(
            || local.map_or(parent.full, |local| parent.full * local.affine()),
            |exact| (parent.full.as_daffine3() * exact.0).as_affine3a(),
        );
        let affine = Affine2::from_cols(
            full.matrix3.x_axis.truncate(),
            full.matrix3.y_axis.truncate(),
            full.translation.truncate(),
        );
        full.is_finite().then_some(Pose {
            affine,
            full,
            depth: parent.depth + 1,
        })
    }
}

fn inverse(affine: Affine2) -> Option<Affine2> {
    let determinant = affine.matrix2.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let inverse = affine.inverse();
    inverse.is_finite().then_some(inverse)
}

struct Motion {
    entity: Entity,
    depth: usize,
    to: DVec2,
}

struct MovingAgent {
    entity: Entity,
    from: DVec2,
    depth: usize,
    speed: f64,
    velocity: DVec2,
    travel: Travel,
    body: Option<usize>,
    mask: NavAreaMask,
}

/// Position history and remaining replans for a fixed-step XY navigation snapshot.
#[derive(Clone, Default, PartialEq, Resource)]
pub struct NavSteeringState2d {
    pub(crate) attachments: HashMap<Entity, crate::runtime::Attachment>,
    pub(crate) previous: HashMap<Entity, Vec2>,
    pub(crate) budget: RepathBudget,
}

#[derive(Default)]
pub(crate) struct Scratch {
    bound: HashMap<Entity, crate::runtime::Attachment>,
    current: HashMap<Entity, Vec2>,
    poses: PoseCache,
    entities: Vec<(crate::repath::Priority, (EntityOrderKey, Entity))>,
    crowd: Crowd,
    moving: Vec<MovingAgent>,
    motions: Vec<Motion>,
    staged: Vec<(Entity, Transform)>,
    orca: OrcaScratch,
    footprints: Vec<crate::runtime::Carve>,
    obstacle_order: Vec<Entity>,
}

pub(crate) fn update(
    (time, (repath, mut latch)): (Res<FixedTime>, crate::repath::RepathInputs<'_>),
    mut nav: ResMut<NavMesh2dQuery>,
    mut transforms: TransformAccess<'_, '_>,
    mut agents: Query<(Entity, &mut NavAgent2d), With<Transform>>,
    obstacles: Query<(Entity, &NavObstacle2d, Option<&crate::NavObstacleIsland>), With<Transform>>,
    mut state: ResMut<NavSteeringState2d>,
    (mut scratch, identities, mut metrics): (
        Local<Scratch>,
        Query<&EntityIdentity>,
        ResMut<crate::NavStepMetrics2d>,
    ),
) {
    let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
    nav.bypass_change_detection().begin_tick(time.tick());
    *metrics = Default::default();
    let mut clock = crate::metrics::PhaseClock::start();
    let dt = time.delta().as_secs_f64();
    if dt == 0.0 {
        return;
    }
    let NavSteeringState2d {
        previous,
        attachments,
        budget,
    } = &mut *state;
    let Scratch {
        current,
        bound,
        poses: cache,
        entities,
        crowd,
        moving,
        motions,
        staged,
        orca,
        footprints,
        obstacle_order,
    } = &mut *scratch;
    budget.begin_tick(time.tick(), latch.at(time.tick(), repath.as_deref()));
    orca.tested = 0;
    orca.infeasible = 0;
    orca.work = Default::default();
    let initial = budget.attempts.min(budget.config.searches_per_tick);
    bound.clear();
    current.clear();
    cache.entries.clear();
    // Keep measuring idle poses for next tick's avoidance and rollback history.
    let active = agents.iter().any(|(_, agent)| {
        agent.enabled
            && agent.motion_mode != MotionMode::Manual
            && (agent.target.is_some() || agent.has_path())
    });
    crowd.bodies.clear();
    moving.clear();
    motions.clear();
    staged.clear();
    let mut filter = nav.filter().clone();
    let default_mask = filter.area_mask.0;
    let order = |entity| {
        (
            EntityOrderKey::new(entity, identities.get(entity).ok()),
            entity,
        )
    };
    {
        let poses = transforms.p0();
        footprints.clear();
        obstacle_order.clear();
        obstacle_order.extend(obstacles.iter().map(|(e, _, _)| e));
        obstacle_order.sort_unstable_by_key(|&entity| order(entity));
        for (entity, obstacle, island) in obstacles
            .iter_many(obstacle_order.iter().copied())
            .flatten()
        {
            if let Some(pose) = cache.resolve(entity, &poses)
                && let Some((position, radius)) = nav.obstacle_pose(
                    entity,
                    obstacle,
                    pose.affine,
                    island.copied().unwrap_or_default().0,
                    footprints,
                    (attachments, bound),
                )
                && obstacle.avoid
            {
                let radius = f64::from(radius);
                current.insert(entity, position);
                if !active {
                    continue;
                }
                crowd.bodies.push(Body {
                    entity,
                    order: order(entity).0,
                    position: position.as_dvec2(),
                    radius,
                    velocity: observed_velocity(previous, entity, position, dt),
                    height_span: None,
                    intent: None,
                });
            }
        }
        std::mem::swap(attachments, bound);
        let carved = nav.bypass_change_detection().set_ecs_carves(footprints);
        let moved = nav
            .bypass_change_detection()
            .update_link_anchors(|entity, offset| {
                poses.get(entity).ok()?.0?;
                Some(
                    cache
                        .resolve(entity, &poses)?
                        .affine
                        .transform_point2(offset),
                )
            });
        if carved || moved {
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
                    && let Some(pose) = cache.resolve(entity, &poses)
                {
                    let position = pose.affine.translation;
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
                stop_steering(&mut agent);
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
            let Some(pose) = agent
                .enabled
                .then(|| cache.resolve(entity, &poses))
                .flatten()
            else {
                stop_steering(&mut agent);
                continue;
            };
            // Exact affine overrides own the pose. Do not consume a restored pose,
            // transport a passenger or commit route progress without a writable transform.
            if agent.motion_mode == MotionMode::Transform
                && !matches!(poses.get(entity), Ok((Some(_), _, None)))
            {
                current.insert(entity, pose.affine.translation);
                stop_steering(&mut agent);
                continue;
            }
            let position = agent.restored_position(pose.affine.translation, &nav);
            current.insert(entity, position);
            // An external edit can cross a portal just before the filter changes.
            // Trace from the last applied location to retain the departure sheet.
            if let Some((applied, remainder)) = agent
                .motion_remainder
                .or_else(|| previous.get(&entity).map(|&p| (p, DVec2::ZERO)))
                && applied != position
                && agent.has_path()
                && agent.motion_mode != MotionMode::Manual
                && agent.current_face.is_some()
            {
                filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
                agent.surface_step(
                    &nav,
                    applied.as_dvec2() + remainder,
                    position.as_dvec2(),
                    &filter,
                    ApplyStep::Observe,
                );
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
            filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
            let can_move = agent.motion_mode != MotionMode::Manual
                && (agent.destination().is_some() || agent.has_path())
                && (!move_transform
                    || cache
                        .parent(entity, &poses)
                        .and_then(|pose| inverse(pose.affine))
                        .is_some());
            let travel = if can_move {
                agent.prepare(&nav, &filter, position, dt, &mut budget.request(entity))
            } else {
                None
            };
            let radius = nonnegative(agent.radius);
            let body = (radius > 0.0).then(|| Body {
                entity,
                order: order(entity).0,
                position: agent.precise_position(position),
                radius,
                height_span: None,
                velocity: if travel.is_some() && move_transform {
                    agent.velocity.as_dvec2()
                } else {
                    observed_velocity(previous, entity, position, dt)
                },
                intent: travel
                    .filter(|travel| !travel.crossing)
                    .map(|travel| Intent {
                        desired: travel.desired,
                        priority: agent.avoidance_priority,
                        max_speed: nonnegative(agent.speed),
                        layers: agent.avoidance_layers,
                        mask: agent.avoidance_mask,
                        neighbor_distance: nonnegative(agent.neighbor_distance),
                        time_horizon: nonnegative(agent.time_horizon),
                    }),
            });
            let body = body.map(|body| {
                let index = crowd.bodies.len();
                crowd.bodies.push(body);
                index
            });
            if let Some(travel) = travel {
                moving.push(MovingAgent {
                    entity,
                    from: agent.precise_position(position),
                    depth: pose.depth,
                    speed: nonnegative(agent.speed),
                    velocity: DVec2::ZERO,
                    travel,
                    body,
                    mask: filter.area_mask,
                });
            } else {
                stop_steering(&mut agent);
            }
        }
    }
    budget.retain(|entity| current.contains_key(&entity));
    std::mem::swap(previous, current);
    metrics.path_planning_us = clock.lap();
    metrics.active_agents = moving.len();
    metrics.searches_performed = budget.attempts.min(budget.config.searches_per_tick) - initial;
    if moving.is_empty() {
        return;
    }
    crowd.rebuild();
    metrics.spatial_index_us = clock.lap();
    let view = nav.view();
    for frame in moving.iter_mut() {
        let travel = frame.travel;
        frame.velocity = frame.body.map_or(travel.preferred, |body| {
            filter.area_mask = frame.mask;
            if travel.crossing {
                return travel.preferred;
            }
            if travel.approach {
                orca.clear_walls();
            } else if !orca.walls2(
                &view,
                nav.runtime.filter(&filter),
                crowd.bodies[body],
                frame.speed,
                dt,
            ) {
                return DVec2::ZERO;
            }
            orca.solve(
                crowd.bodies[body],
                travel.preferred,
                (frame.speed, travel.distance / dt),
                dt,
                crowd,
                #[cfg(feature = "3d")]
                None,
            )
        });
    }
    metrics.avoidance_us = clock.lap();
    metrics.avoidance_neighbors_tested = orca.tested;
    metrics.avoidance_infeasible = orca.infeasible;
    metrics.add_work(&orca.work);
    for MovingAgent {
        entity,
        from,
        depth,
        travel,
        velocity,
        ..
    } in moving.drain(..)
    {
        let Ok((_, mut agent)) = agents.get_mut(entity) else {
            continue;
        };

        let goal = from + velocity * dt;
        filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
        let to = if travel.approach || travel.crossing {
            if travel.crossing {
                agent.current_face = None;
            }
            goal
        } else {
            let apply = if agent.motion_mode == MotionMode::Transform {
                ApplyStep::Commit
            } else {
                ApplyStep::Predict
            };
            agent
                .surface_step(&nav, from, goal, &filter, apply)
                .map_or(from, |s| s.point)
        };
        agent.desired_velocity = travel.desired.as_vec2();
        if agent.motion_mode == MotionMode::Transform {
            agent.velocity = measured_velocity(from, to, dt);
            motions.push(Motion { entity, to, depth });
        } else {
            agent.velocity = measured_velocity(from, to.as_vec2().as_dvec2(), dt);
        }
    }

    // Solve from one snapshot. Convert world-space destinations using final parent poses,
    // including ancestors separated by entities without local transforms.
    motions.sort_unstable_by_key(|motion| (motion.depth, order(motion.entity)));

    {
        let poses = transforms.p0();
        cache.entries.clear();
        for motion in motions.drain(..) {
            let result = cache.parent(motion.entity, &poses).and_then(|parent| {
                let (local, _, exact) = poses.get(motion.entity).ok()?;
                if exact.is_some() {
                    return None;
                }
                let mut local = *local?;
                let z_offset = parent.full.matrix3.z_axis.truncate() * local.translation.z;
                local.set_xy(
                    inverse(parent.affine)?.transform_point2(motion.to.as_vec2() - z_offset),
                );
                let pose = PoseCache::compose(parent, Some(&local), None)?;
                Some((pose, local))
            });
            let Ok((_, mut agent)) = agents.get_mut(motion.entity) else {
                continue;
            };
            if let Some((pose, local)) = result {
                cache.entries.insert(motion.entity, Some(pose));
                staged.push((motion.entity, local));
                let applied = pose.affine.translation;
                if let Some(retreat) = &mut agent.retreat {
                    retreat.last_position = applied;
                }
                agent.commit_link_motion(motion.to, false);
                agent.consume_waypoints(motion.to);
                agent.motion_remainder = agent
                    .has_path()
                    .then_some((applied, motion.to - applied.as_dvec2()));
            } else {
                agent.velocity = Vec2::ZERO;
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

fn observed_velocity(
    previous: &HashMap<Entity, Vec2>,
    entity: Entity,
    position: Vec2,
    dt: f64,
) -> DVec2 {
    previous.get(&entity).map_or(DVec2::ZERO, |before| {
        (position.as_dvec2() - before.as_dvec2()) / dt
    })
}

fn measured_velocity(from: DVec2, to: DVec2, dt: f64) -> Vec2 {
    let velocity = ((to - from) / dt).as_vec2();
    if velocity.is_finite() {
        velocity
    } else {
        Vec2::ZERO
    }
}

fn stop_steering(agent: &mut Mut<'_, NavAgent2d>) {
    if agent.motion_mode != MotionMode::Manual && agent.motion_remainder.is_some() {
        agent.motion_remainder = None;
    }
    if agent.velocity != Vec2::ZERO || agent.desired_velocity != Vec2::ZERO {
        agent.velocity = Vec2::ZERO;
        agent.desired_velocity = Vec2::ZERO;
    }
}
