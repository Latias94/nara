use super::contact::{Collider, constrain};
use super::*;
use nara_app::{SpatialDiscontinuity, VirtualTime};
use std::{f32::consts::PI, time::Duration};

const HZ: u128 = 120;
const TICK: u128 = 1_000_000_000;
const DT: f32 = 1. / HZ as f32;
const MAX_STEPS: u128 = 12;

#[derive(Clone, Copy, Default)]
struct Particle {
    // Relative to the animated root, including the previous position.
    current: Vec2,
    previous: Vec2,
}

#[derive(Default)]
struct History {
    path: Vec<Entity>,
    joints: Vec<Entity>,
    generation: u64,
    root: Vec2,
    particles: Vec<Particle>,
    remainder: u128,
}

/// Per-world presentation history, keyed by the entity carrying SpringBone2d.
/// Fixed timeline restores discard all history. Manual resets seed the next
/// update from the incoming pose with zero velocity.
#[derive(Resource, Default)]
pub struct SpringBone2dState {
    histories: EntityHashMap<History>,
    removed: RemovedComponentReader<SpringBone2d>,
    transforms: RemovedComponentReader<Transform>,
}

impl SpringBone2dState {
    pub fn reset(&mut self, owner: Entity) {
        self.histories.remove(&owner);
    }
    pub fn reset_all(&mut self) {
        self.histories.clear();
    }
    pub(super) fn rebase(&mut self, world: &World, delta: Vec2) {
        for h in self.histories.values_mut() {
            if let Some(&root) = h.joints.first()
                && !is_origin_exempt(world, root)
            {
                h.root -= delta;
            }
        }
    }
    fn invalidate(&mut self, world: &World) {
        if crate::drain_removed(world, &mut self.removed, |entity| {
            self.histories.remove(&entity);
        }) {
            self.reset_all();
        }
        if crate::drain_removed(world, &mut self.transforms, |removed| {
            self.histories.retain(|_, h| !h.path.contains(&removed));
        }) {
            self.reset_all();
        }
        self.histories.retain(|&e, _| {
            world.get::<Disabled>(e).is_none()
                && world.get::<SpringBone2d>(e).is_some_and(|s| s.enabled)
        });
    }
}

fn simulate(
    world: &World,
    s: &SpringBone2d,
    chain: &Chain,
    history: &mut History,
    dt: Duration,
    colliders: &[Collider],
    angles: &mut Vec<f32>,
) -> Option<()> {
    let limit = s.max_angle.unwrap_or(PI);
    let force = s.wind + s.gravity;
    if !force.is_finite()
        || ![
            s.stiffness,
            s.damping,
            s.collider_radius,
            s.teleport_distance,
            limit,
        ]
        .iter()
        .all(|v| v.is_finite())
    {
        return None;
    }
    let root = chain.parent.translation;
    let generation = chain
        .path
        .iter()
        .filter_map(|&id| world.get::<SpatialDiscontinuity>(id))
        .fold(0u64, |sum, d| sum.wrapping_add(d.generation()));
    let shift = history.root - root;
    let reset = history.path != chain.path
        || history.joints != chain.joints
        || history.particles.len() != chain.links.len()
        || generation != history.generation
        || shift.length() > s.teleport_distance.max(0.);
    let teleport = reset && !history.particles.is_empty();
    if reset {
        history.path.clone_from(&chain.path);
        history.joints.clone_from(&chain.joints);
        history.generation = generation;
        history.remainder = 0;
        history
            .particles
            .resize(chain.links.len(), Particle::default());
        let mut point = Vec2::ZERO;
        let mut basis = chain.parent;
        for (link, p) in chain.links.iter().zip(&mut history.particles) {
            point += link.vector(basis, link.angle);
            p.current = point;
            p.previous = point;
            basis = link.advance(basis, link.angle);
        }
    } else {
        for p in &mut history.particles {
            p.current += shift;
            p.previous += shift;
        }
    }
    history.root = root;
    if !teleport {
        // Accumulate fractional ticks exactly across different frame partitions.
        history.remainder += (dt.as_nanos() * HZ).min(MAX_STEPS * TICK);
    }
    let steps = (history.remainder / TICK) as usize;
    history.remainder %= TICK;
    angles.resize(chain.links.len(), 0.);
    let retention = 1. - s.damping.clamp(0., 1.);
    let stiffness = (s.stiffness.max(0.) * DT * DT).min(1.);
    // Even paused frames follow animated pivots and moving colliders. Do not
    // introduce velocity when projecting without a time step.
    for _ in 0..steps.max(1) {
        let mut pivot = Vec2::ZERO;
        let mut basis = chain.parent;
        for ((link, p), angle) in chain
            .links
            .iter()
            .zip(&mut history.particles)
            .zip(angles.iter_mut())
        {
            let rest = link.vector(basis, link.angle);
            rest.try_normalize()?;
            let mut predicted = p.current;
            if steps > 0 {
                predicted += (p.current - p.previous) * retention
                    + (pivot + rest - p.current) * stiffness
                    + force * (DT * DT);
                p.previous = p.current;
            }
            if !predicted.is_finite()
                || !(root + pivot).is_finite()
                || !(predicted - pivot).is_finite()
            {
                return None;
            }
            let v = constrain(
                root + pivot,
                rest,
                predicted - pivot,
                limit.clamp(0., PI),
                s.collider_radius.max(0.),
                colliders,
            );
            *angle = link.aim(basis, v);
            if !angle.is_finite() {
                return None;
            }
            pivot += link.vector(basis, *angle);
            if steps == 0 {
                p.previous += pivot - p.current;
            }
            if !pivot.is_finite() || !p.previous.is_finite() {
                return None;
            }
            p.current = pivot;
            basis = link.advance(basis, *angle);
        }
    }
    Some(())
}

#[derive(Default)]
pub(super) struct SpringScratch {
    path: Vec<Entity>,
    order: Vec<(usize, (nara_scene_data::EntityOrderKey, Entity))>,
    colliders: Vec<(Entity, Collider)>,
    selected: Vec<Collider>,
    indices: Vec<usize>,
    angles: Vec<f32>,
    chain: Chain,
}

pub(super) fn solve(
    world: &mut World,
    owners: &mut QueryState<(Entity, &SpringBone2d)>,
    shapes: &mut QueryState<(Entity, &SpringCollider2d)>,
    mut work: nara_ecs::Local<SpringScratch>,
) {
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    world.resource_scope(|world, mut state: Mut<SpringBone2dState>| {
        state.invalidate(world);
        let SpringScratch {
            path,
            order,
            colliders,
            selected,
            indices,
            angles,
            chain,
        } = &mut *work;
        order.clear();
        for (owner, s) in owners.iter(world) {
            if !s.enabled {
                continue;
            }
            if let Some(root) = s.joints.first().and_then(|j| j.resolve(world, owner))
                && hierarchy_into(world, root, path)
            {
                order.push((path.len(), crate::animation_order(world, owner)));
            } else {
                state.reset(owner);
            }
        }
        if order.is_empty() {
            return;
        }
        order.sort_unstable();
        let dt = world.resource::<VirtualTime>().delta;
        colliders.clear();
        colliders.extend(
            shapes
                .iter(world)
                .filter_map(|(e, &shape)| Some((e, Collider::new(world, e, shape)?))),
        );
        colliders.sort_unstable_by_key(|&(e, _)| crate::animation_order(world, e));
        for &(_, (_, owner)) in order.iter() {
            let Some(s) = world.get::<SpringBone2d>(owner) else {
                continue;
            };
            if chain
                .resolve_into(world, owner, &s.joints, s.tip_length)
                .is_none()
            {
                state.reset(owner);
                continue;
            };
            selected.clear();
            if s.colliders.is_empty() {
                selected.extend(colliders.iter().map(|&(_, c)| c));
            } else {
                indices.clear();
                for reference in &s.colliders {
                    if let Some(entity) = reference.resolve(world, owner)
                        && let Ok(i) = colliders.binary_search_by_key(
                            &crate::animation_order(world, entity),
                            |&(e, _)| crate::animation_order(world, e),
                        )
                    {
                        indices.push(i);
                    }
                }
                indices.sort_unstable();
                indices.dedup();
                selected.extend(indices.iter().map(|&i| colliders[i].1));
            }
            let history = state.histories.entry(owner).or_default();
            if simulate(world, s, chain, history, dt, selected, angles).is_some() {
                world.resource_scope(|world, mut cache: Mut<PoseCache>| {
                    cache.apply(world, chain, angles, 1.)
                });
            } else {
                state.reset(owner);
            }
        }
    });
}
