use std::collections::{HashMap, HashSet};

use glam::DVec2;
use nara_app::FixedTime;
use nara_core::{Affine2, Vec2};
use nara_ecs::{
    ChildOf, DetectChangesMut, Entity, Local, Mut, ParamSet, Query, Res, ResMut, Resource, With,
    bevy_ecs::{entity_disabling::Disabled, query::Allow},
};
use nara_scene::{EntityIdentity, EntityOrderKey, spatial::Transform2d};
use rstar::RTree;

use crate::{
    MotionMode, NavAreaMask, NavMesh2dQuery, RepathBudget, nonnegative,
    orca::{Body, Intent, OrcaScratch},
};

use super::{NavAgent2d, NavObstacle2d, Travel};

type Poses<'w, 's> =
    Query<'w, 's, (Option<&'static Transform2d>, Option<&'static ChildOf>), Allow<Disabled>>;
type TransformAccess<'w, 's> = ParamSet<
    'w,
    's,
    (
        Poses<'static, 'static>,
        Query<'static, 'static, &'static mut Transform2d>,
    ),
>;

#[derive(Clone, Copy)]
struct Pose {
    affine: Affine2,
    depth: usize,
}

#[derive(Default)]
struct PoseCache {
    entries: HashMap<Entity, Option<Pose>>,
    chain: Vec<(Entity, Option<Transform2d>)>,
    visiting: HashSet<Entity>,
}

impl PoseCache {
    const ROOT: Pose = Pose {
        affine: Affine2::IDENTITY,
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
            let Ok((local, parent)) = poses.get(ancestor) else {
                break;
            };
            self.chain.push((ancestor, local.copied()));
            next = parent.map(ChildOf::parent);
        }
        self.visiting.clear();
        for (entity, local) in self.chain.drain(..).rev() {
            result = result.and_then(|parent| Self::compose(parent, local.as_ref()));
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

    fn compose(parent: Pose, local: Option<&Transform2d>) -> Option<Pose> {
        let affine = local.map_or(parent.affine, |local| parent.affine * local.affine());
        affine.is_finite().then_some(Pose {
            affine,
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
    clamped: bool,
}

struct MovingAgent {
    entity: Entity,
    pose: Pose,
    travel: Travel,
    body: Option<Body>,
}

/// Position history and remaining replans for a fixed-step XY navigation snapshot.
#[derive(Clone, Default, PartialEq, Resource)]
pub struct NavSteeringState2d {
    pub(crate) previous: HashMap<Entity, Vec2>,
    pub(crate) budget: RepathBudget,
}

#[derive(Default)]
pub(crate) struct Scratch {
    current: HashMap<Entity, Vec2>,
    poses: PoseCache,
    entities: Vec<Entity>,
    orca: OrcaScratch,
}

pub(crate) fn update(
    (time, (repath, mut latch)): (Res<FixedTime>, crate::repath::RepathInputs<'_>),
    nav: Res<NavMesh2dQuery>,
    mut transforms: TransformAccess<'_, '_>,
    mut agents: Query<(Entity, &mut NavAgent2d), With<Transform2d>>,
    obstacles: Query<(Entity, &NavObstacle2d), With<Transform2d>>,
    mut state: ResMut<NavSteeringState2d>,
    (mut scratch, identities): (Local<Scratch>, Query<&EntityIdentity>),
) {
    let dt = time.delta().as_secs_f64();
    if dt == 0.0 {
        return;
    }
    let NavSteeringState2d { previous, budget } = &mut *state;
    let Scratch {
        current,
        poses: cache,
        entities,
        orca,
    } = &mut *scratch;
    budget.begin_tick(time.tick(), latch.at(time.tick(), repath.as_deref()));
    current.clear();
    cache.entries.clear();
    // Keep measuring idle poses for next tick's avoidance and rollback history.
    let active = agents.iter().any(|(_, agent)| {
        agent.enabled
            && agent.motion_mode != MotionMode::Manual
            && (agent.target.is_some() || agent.has_path())
    });
    let mut crowd = Vec::new();
    let mut moving = Vec::new();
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
        for (entity, obstacle) in &obstacles {
            let radius = nonnegative(obstacle.radius);
            if !obstacle.enabled || radius == 0.0 {
                continue;
            }
            if let Some(pose) = cache.resolve(entity, &poses) {
                let position = pose.affine.translation;
                current.insert(entity, position);
                if !active {
                    continue;
                }
                crowd.push(Body {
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
                    let position = pose.affine.translation;
                    current.insert(entity, position);
                    if let Some((applied, _)) = agent.motion_remainder
                        && (agent.motion_mode != MotionMode::Transform
                            || applied != position
                            || !previous.contains_key(&entity))
                    {
                        agent.motion_remainder = None;
                    }
                }
                stop_steering(&mut agent);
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
            let Some(pose) = agent
                .enabled
                .then(|| cache.resolve(entity, &poses))
                .flatten()
            else {
                stop_steering(&mut agent);
                continue;
            };
            let position = pose.affine.translation;
            current.insert(entity, position);
            let move_transform = agent.motion_mode == MotionMode::Transform;
            if let Some((applied, _)) = agent.motion_remainder
                && (!move_transform || applied != position || !previous.contains_key(&entity))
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
                        neighbor_distance: nonnegative(agent.neighbor_distance),
                        time_horizon: nonnegative(agent.time_horizon),
                    }),
            });
            crowd.extend(body);
            if let Some(travel) = travel {
                moving.push(MovingAgent {
                    entity,
                    pose,
                    travel,
                    body,
                });
            } else {
                stop_steering(&mut agent);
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
    let mut motions = Vec::new();
    for MovingAgent {
        entity,
        pose,
        travel,
        body,
    } in moving
    {
        let Ok((_, mut agent)) = agents.get_mut(entity) else {
            continue;
        };
        let from = agent.precise_position(pose.affine.translation);
        let speed = nonnegative(agent.speed);
        let velocity = body.map_or(travel.preferred, |body| {
            orca.solve(
                body,
                travel.preferred,
                (speed, travel.distance / dt),
                dt,
                &crowd,
                #[cfg(feature = "3d")]
                None,
            )
        });
        let goal = from + velocity * dt;
        filter.area_mask = NavAreaMask(default_mask & agent.area_mask.0);
        let (to, clamped) = if travel.approach || travel.crossing {
            (goal, false)
        } else {
            nav.constrain_step(from, goal, &filter)
                .unwrap_or((from, true))
        };
        agent.desired_velocity = travel.desired.as_vec2();
        if agent.motion_mode == MotionMode::Transform {
            agent.velocity = measured_velocity(from, to, dt);
            motions.push(Motion {
                entity,
                to,
                clamped,
                depth: pose.depth,
            });
        } else {
            agent.velocity = measured_velocity(from, to.as_vec2().as_dvec2(), dt);
        }
    }

    // Solve from one snapshot. Convert world-space destinations using final parent poses,
    // including ancestors separated by entities without local transforms.
    motions.sort_unstable_by_key(|motion| (motion.depth, order(motion.entity)));
    let mut staged = Vec::new();
    {
        let poses = transforms.p0();
        cache.entries.clear();
        for motion in motions {
            let result = cache.parent(motion.entity, &poses).and_then(|parent| {
                let (local, _) = poses.get(motion.entity).ok()?;
                let local = local?.with_translation(
                    inverse(parent.affine)?.transform_point2(motion.to.as_vec2()),
                );
                let pose = PoseCache::compose(parent, Some(&local))?;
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
                agent.consume_waypoints(motion.to);
                agent.motion_remainder = (!motion.clamped && agent.has_path())
                    .then_some((applied, motion.to - applied.as_dvec2()));
            } else {
                agent.velocity = Vec2::ZERO;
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
    if agent.motion_remainder.is_some() {
        agent.motion_remainder = None;
    }
    if agent.velocity != Vec2::ZERO || agent.desired_velocity != Vec2::ZERO {
        agent.velocity = Vec2::ZERO;
        agent.desired_velocity = Vec2::ZERO;
    }
}
