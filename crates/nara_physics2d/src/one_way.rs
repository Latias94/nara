#[cfg(feature = "rapier")]
use std::{
    collections::{BTreeMap, BTreeSet},
    f32::consts::FRAC_1_SQRT_2,
    sync::{Mutex, PoisonError},
};

use nara_core::Vec2;
#[cfg(feature = "rapier")]
use nara_ecs::bevy_ecs::entity::Entities;
use nara_ecs::{Component, Entity};
#[cfg(feature = "rapier")]
use rapier2d::{
    math::{Pose, Vector},
    parry::bounding_volume::{Aabb, BoundingVolume},
    parry::query::{ShapeCastOptions, ShapeCastStatus, cast_shapes, contact, intersection_test},
    prelude::{Collider, ColliderHandle, RigidBodyType, Shape},
};

use crate::{OneWayCollider2d, PhysicsError2d, nonnegative_finite};
#[cfg(feature = "rapier")]
use crate::{backend::rapier::RapierWorld2d, native_vector};

#[cfg(feature = "rapier")]
mod solver;

#[cfg(feature = "rapier")]
pub(crate) use solver::OneWayPhysicsHooks;
#[cfg(feature = "rapier")]
use solver::{ColliderSweep, cast_motion, intersects_parts, with_part};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct NormalizedOneWaySurface {
    pub(crate) normal: Vec2,
    pub(crate) tolerance: f32,
}

impl OneWayCollider2d {
    pub(crate) fn surface(self) -> Result<NormalizedOneWaySurface, PhysicsError2d> {
        if !nonnegative_finite(self.surface_tolerance) {
            return Err(PhysicsError2d::InvalidOneWayCollider);
        }
        Ok(NormalizedOneWaySurface {
            normal: crate::character::normalized_direction(self.normal)
                .ok_or(PhysicsError2d::InvalidOneWayCollider)?,
            tolerance: self.surface_tolerance,
        })
    }
}

/// Runtime drop-through state for a dynamic or kinematic body.
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct OneWayPassThrough2d {
    /// Ignore every one-way surface while positive. Physics decrements this after each fixed tick.
    pub remaining_seconds: f32,
    /// Ignore these collider entities through their next contact. Physics removes an entry when
    /// that contact ends. To drop through a tile platform, use its generated collider entity.
    pub ignored_platforms: Vec<Entity>,
}

impl OneWayPassThrough2d {
    pub(crate) fn ignores(&self, platform: Entity) -> bool {
        (self.remaining_seconds.is_finite() && self.remaining_seconds > 0.0)
            || self.ignored_platforms.contains(&platform)
    }

    pub(crate) fn requested(&self) -> bool {
        self.remaining_seconds > 0.0 || !self.ignored_platforms.is_empty()
    }
}

#[cfg(feature = "rapier")]
mod rapier_impl {
    use super::*;

    impl NormalizedOneWaySurface {
        pub(crate) fn normal(self, pose: &Pose) -> Vector {
            pose.rotation * native_vector(self.normal)
        }

        pub(crate) fn faces(normal: Vector, outward: Vector) -> bool {
            normal.dot(outward) >= FRAC_1_SQRT_2
        }
    }

    // Rapier handles include the generation, so reusing a collider slot cannot inherit a passage.
    pub(super) type ColliderKey = (u32, u32);
    pub(super) type SolverPair = (ColliderKey, ColliderKey);
    pub(super) type EntityPair = (Entity, Entity);

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) struct SubshapePair {
        pub(super) colliders: SolverPair,
        pub(super) body: u32,
        pub(super) platform: u32,
    }

    #[derive(Clone, Default)]
    pub(super) struct SolverPassages {
        pub(super) natural: BTreeSet<SubshapePair>,
        pub(super) pending_natural: BTreeSet<SubshapePair>,
        pub(super) explicit: BTreeMap<SolverPair, EntityPair>,
        pub(super) pending_explicit: BTreeMap<SolverPair, EntityPair>,
        pub(super) swept_explicit: BTreeMap<SolverPair, (ColliderSweep, ColliderSweep)>,
        pub(super) exits: BTreeSet<EntityPair>,
    }

    fn handle((index, generation): ColliderKey) -> ColliderHandle {
        ColliderHandle::from_raw_parts(index, generation)
    }

    pub(super) fn owner(collider: &Collider) -> Entity {
        Entity::from_bits(collider.user_data as u64)
    }

    #[derive(Default)]
    pub(crate) struct OneWayState {
        surfaces: BTreeMap<ColliderKey, NormalizedOneWaySurface>,
        pub(super) solver: Mutex<SolverPassages>,
        pub(crate) sweep_pairs: BTreeMap<Entity, BTreeMap<ColliderKey, CharacterPassage>>,
        sweep_exits: BTreeSet<(Entity, Entity)>,
    }

    impl Clone for OneWayState {
        fn clone(&self) -> Self {
            let solver = self
                .solver
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            Self {
                surfaces: self.surfaces.clone(),
                solver: Mutex::new(solver),
                sweep_pairs: self.sweep_pairs.clone(),
                sweep_exits: self.sweep_exits.clone(),
            }
        }
    }

    impl OneWayState {
        pub(crate) fn translate_origin(
            &mut self,
            colliders: &rapier2d::prelude::ColliderSet,
            poses: &nara_scene::WorldOriginRebasePoses3d,
            delta: nara_core::Vec3,
        ) {
            let solver = self
                .solver
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            for (&(body_key, platform_key), (platform, body)) in &mut solver.swept_explicit {
                for (key, sweep) in [(platform_key, platform), (body_key, body)] {
                    if let Some(collider) = colliders.get(handle(key)) {
                        let shift = poses
                            .translate_position(owner(collider), nara_core::Vec3::ZERO, delta)
                            .truncate();
                        sweep.translate_origin(native_vector(shift));
                    }
                }
            }
        }

        pub(crate) fn has_surfaces(&self) -> bool {
            !self.surfaces.is_empty()
        }

        pub(crate) fn surface(&self, collider: ColliderHandle) -> Option<NormalizedOneWaySurface> {
            self.surfaces.get(&collider.into_raw_parts()).copied()
        }

        pub(crate) fn set_surface(
            &mut self,
            collider: ColliderHandle,
            surface: Option<NormalizedOneWaySurface>,
        ) {
            let key = collider.into_raw_parts();
            if let Some(surface) = surface {
                self.surfaces.insert(key, surface);
            } else {
                self.surfaces.remove(&key);
            }
        }

        pub(crate) fn invalidate_geometry(&mut self, collider: ColliderHandle, entity: Entity) {
            // set_shape preserves the handle, but the old leaf ids no longer identify contacts.
            // Explicit drop-through requests belong to the pair, independent of its geometry.
            let key = collider.into_raw_parts();
            let solver = self
                .solver
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            let unaffected =
                |pair: &SubshapePair| pair.colliders.0 != key && pair.colliders.1 != key;
            solver.natural.retain(unaffected);
            solver.pending_natural.retain(unaffected);
            self.sweep_pairs.retain(|&body, platforms| {
                platforms.retain(|&platform, passage| {
                    if body == entity || platform == key {
                        passage.natural.clear();
                        return passage.explicit;
                    }
                    true
                });
                !platforms.is_empty()
            });
        }

        pub(crate) fn finish_step(
            &mut self,
            world: &rapier2d::prelude::PhysicsWorld,
            entities: &Entities,
        ) -> PassThroughContacts {
            let solver = self
                .solver
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            let mut contacts = PassThroughContacts {
                exited: std::mem::take(&mut self.sweep_exits),
                active: BTreeSet::new(),
            };
            contacts.exited.append(&mut solver.exits);
            let colliders = &world.colliders;
            let live_pair = |(body, platform)| {
                if !self.surfaces.contains_key(&platform) {
                    return None;
                }
                Some((
                    colliders.get(handle(body)).filter(|c| c.is_enabled())?,
                    colliders.get(handle(platform))?,
                ))
            };
            let touching = |key| {
                live_pair(key).is_some_and(|(body, platform)| {
                    intersects(body.position(), body.shape(), platform)
                })
            };
            let touching_subshapes = |key: &SubshapePair| {
                live_pair(key.colliders).is_some_and(|(body, platform)| {
                    intersects_parts(body, key.body, platform, key.platform)
                })
            };
            solver.natural.retain(touching_subshapes);
            solver.natural.extend(
                std::mem::take(&mut solver.pending_natural)
                    .into_iter()
                    .filter(touching_subshapes),
            );
            solver.explicit.retain(|&key, &mut entities| {
                if touching(key) {
                    contacts.active.insert(entities);
                    true
                } else {
                    contacts.exited.insert(entities);
                    false
                }
            });
            for (key, entities) in std::mem::take(&mut solver.pending_explicit) {
                if touching(key) {
                    solver.explicit.insert(key, entities);
                    contacts.active.insert(entities);
                }
            }
            for (key, (platform_start, body_start)) in std::mem::take(&mut solver.swept_explicit) {
                let Some((body, platform)) = live_pair(key) else {
                    continue;
                };
                let entities = (owner(body), owner(platform));
                // CCD hooks see candidate motion before any nearer obstacle clamps it. Check the
                // committed segment to avoid consuming a request for a platform it never reached.
                if !solver.explicit.contains_key(&key)
                    && cast_motion(
                        &platform_start.to(*platform.position()),
                        platform.shape(),
                        &body_start.to(*body.position()),
                        body.shape(),
                    )
                    .is_some_and(|hit| hit.status == ShapeCastStatus::Converged)
                {
                    contacts.exited.insert(entities);
                }
            }
            self.sweep_pairs.retain(|&body, platforms| {
                if !entities.contains_spawned(body) {
                    return false;
                }
                platforms.retain(|&key, passage| {
                    let live = self.surfaces.contains_key(&key) && colliders.contains(handle(key));
                    if passage.explicit {
                        let pair = (body, passage.platform);
                        if live {
                            contacts.active.insert(pair);
                        } else {
                            contacts.exited.insert(pair);
                        }
                    }
                    live
                });
                !platforms.is_empty()
            });
            contacts
        }

        pub(crate) fn ignores_sweep(
            &self,
            entity: Option<Entity>,
            pass: Option<&OneWayPassThrough2d>,
            collider: ColliderHandle,
            platform: &Collider,
            pose: &Pose,
            shape: &dyn Shape,
        ) -> bool {
            pass.is_some_and(|pass| pass.ignores(owner(platform)))
                || self
                    .character_passage(entity, collider)
                    .is_some_and(|passage| passage.explicit && intersects(pose, shape, platform))
        }

        fn character_passage(
            &self,
            entity: Option<Entity>,
            collider: ColliderHandle,
        ) -> Option<&CharacterPassage> {
            self.sweep_pairs
                .get(&entity?)?
                .get(&collider.into_raw_parts())
        }

        pub(crate) fn ignores_sweep_part(
            &self,
            entity: Option<Entity>,
            collider: ColliderHandle,
            part: u32,
        ) -> bool {
            self.character_passage(entity, collider)
                .is_some_and(|passage| passage.natural.contains(&part))
        }
    }

    #[derive(Clone)]
    pub(crate) struct CharacterPassage {
        platform: Entity,
        explicit: bool,
        natural: BTreeSet<u32>,
    }

    #[derive(Default)]
    pub(crate) struct CharacterPath {
        poses: Vec<Pose>,
        pub(crate) push: Option<crate::CharacterPush>,
        pub(crate) hits: Vec<crate::character::PushHit>,
    }

    impl CharacterPath {
        pub(crate) fn from_start(start: Pose) -> Self {
            Self {
                poses: vec![start],
                ..Default::default()
            }
        }

        pub(crate) fn hit(&mut self, hit: crate::character::PushHit) {
            if self.push.is_some() {
                self.hits.push(hit);
            }
        }

        pub(crate) fn record(&mut self, pose: Pose) {
            if self.poses.last().is_some_and(|last| *last != pose) {
                self.poses.push(pose);
            }
        }

        pub(crate) fn segments(&self) -> impl Iterator<Item = (&Pose, &Pose)> {
            self.poses.iter().zip(self.poses.iter().skip(1))
        }
    }

    pub(crate) struct PassThroughContacts {
        active: BTreeSet<(Entity, Entity)>,
        exited: BTreeSet<(Entity, Entity)>,
    }

    impl PassThroughContacts {
        pub(crate) fn ended(&self, body: Entity, platform: Entity) -> bool {
            let pair = (body, platform);
            self.exited.contains(&pair) && !self.active.contains(&pair)
        }
    }

    impl RapierWorld2d {
        pub(crate) fn track_character_passages(
            &mut self,
            shape: &dyn Shape,
            path: &CharacterPath,
            filter: crate::query::QueryPolicy,
            pass: Option<&OneWayPassThrough2d>,
        ) {
            let (Some(entity), Some(start), Some(end)) =
                (filter.owner, path.poses.first(), path.poses.last())
            else {
                return;
            };
            let queries = self.queries(filter.query);
            let mut active = BTreeMap::new();
            let mut exited = BTreeSet::new();
            for (handle, platform) in queries.intersect_shape(*end, shape) {
                if !filter.includes(platform) {
                    continue;
                }
                let Some(surface) = self.one_way.surface(handle) else {
                    continue;
                };
                let explicit =
                    self.one_way
                        .ignores_sweep(Some(entity), pass, handle, platform, start, shape);
                let mut natural = BTreeSet::new();
                if !explicit {
                    let previous = self.one_way.character_passage(Some(entity), handle);
                    let normal = surface.normal(platform.position());
                    let bounds = shape.compute_aabb(end);
                    for_each_part_in_bounds(platform, &bounds, |part, pose, platform_shape| {
                        if !shapes_intersect(end, shape, pose, platform_shape) {
                            return;
                        }
                        let latched = previous
                            .is_some_and(|passage| passage.natural.contains(&part))
                            && shapes_intersect(start, shape, pose, platform_shape);
                        let started_supported =
                            contact(pose, platform_shape, start, shape, surface.tolerance)
                                .ok()
                                .flatten()
                                .is_some_and(|hit| {
                                    NormalizedOneWaySurface::faces(hit.normal1, normal)
                                        && hit.dist >= -surface.tolerance
                                });
                        if latched || !started_supported {
                            natural.insert(part);
                        }
                    });
                }
                if explicit || !natural.is_empty() {
                    active.insert(
                        handle.into_raw_parts(),
                        CharacterPassage {
                            platform: owner(platform),
                            explicit,
                            natural,
                        },
                    );
                }
            }
            // Only executed motion can complete a request. Include the starting pose for a drop
            // that starts overlapping and ends clear, even if no cast reports an initial hit.
            if let Some(pass) = pass {
                for &platform in &pass.ignored_platforms {
                    let Some(body) = self.body_handle(platform) else {
                        continue;
                    };
                    for &handle in queries.bodies[body].colliders() {
                        let collider = &queries.colliders[handle];
                        if self.one_way.surface(handle).is_some()
                            && !active.contains_key(&handle.into_raw_parts())
                            && filter.includes(collider)
                            && queries.filter.test(queries.bodies, handle, collider)
                            && (intersects(start, shape, collider)
                                || path
                                    .segments()
                                    .any(|(from, to)| crosses(from, to, shape, collider)))
                        {
                            exited.insert((entity, platform));
                        }
                    }
                }
            }
            if let Some(previous) = self.one_way.sweep_pairs.remove(&entity) {
                for (key, passage) in previous {
                    if passage.explicit && !active.get(&key).is_some_and(|next| next.explicit) {
                        exited.insert((entity, passage.platform));
                    }
                }
            }
            self.one_way.sweep_exits.append(&mut exited);
            if !active.is_empty() {
                self.one_way.sweep_pairs.insert(entity, active);
            }
        }

        pub(crate) fn retire_character_passages(&mut self, entity: Entity) {
            self.one_way.sweep_pairs.remove(&entity);
        }
    }

    /// Use the same leaf ids for support casts and for latching character passages.
    pub(crate) fn for_each_part_in_bounds(
        collider: &Collider,
        bounds: &Aabb,
        mut visit: impl FnMut(u32, &Pose, &dyn Shape),
    ) {
        if let Some(composite) = collider.shape().as_composite_shape() {
            let local = bounds.transform_by(&collider.position().inverse());
            for part in composite
                .bvh()
                .leaves(|node| node.aabb().intersects(&local))
            {
                with_part(collider, part, |pose, shape| visit(part, pose, shape));
            }
        } else {
            visit(0, collider.position(), collider.shape());
        }
    }

    pub(super) fn intersects(pose: &Pose, shape: &dyn Shape, platform: &Collider) -> bool {
        shapes_intersect(pose, shape, platform.position(), platform.shape())
    }

    pub(crate) fn shapes_intersect(
        first: &Pose,
        first_shape: &dyn Shape,
        second: &Pose,
        second_shape: &dyn Shape,
    ) -> bool {
        intersection_test(first, first_shape, second, second_shape)
            .is_ok_and(|hit| hit.intersecting)
    }

    fn crosses(start: &Pose, end: &Pose, shape: &dyn Shape, platform: &Collider) -> bool {
        cast_shapes(
            start,
            end.translation - start.translation,
            shape,
            platform.position(),
            Vector::ZERO,
            platform.shape(),
            ShapeCastOptions::with_max_time_of_impact(1.0),
        )
        .is_ok_and(|hit| hit.is_some())
    }

    impl OneWayState {
        pub(crate) fn encode(
            &self,
            colliders: &rapier2d::prelude::ColliderSet,
            out: &mut nara_app::FixedBytes<'_>,
        ) {
            let ordinal = |out: &nara_app::FixedBytes<'_>, entity| {
                let order = out.order(entity);
                (order != u64::MAX).then_some(order)
            };
            let id = |out: &nara_app::FixedBytes<'_>, key| {
                ordinal(out, owner(colliders.get(handle(key))?))
            };
            let mut surfaces: Vec<_> = self
                .surfaces
                .iter()
                .filter_map(|(&key, v)| Some((id(out, key)?, v)))
                .collect();
            surfaces.sort_unstable_by_key(|p| p.0);
            out.len_prefix(surfaces.len());
            for (e, s) in surfaces {
                out.u64(e);
                out.floats(s.normal.to_array());
                out.f32(s.tolerance);
            }
            // Snapshot only the rows encoded below. Entity lookup, ordering and writing
            // the digest must not hold the lock used by solver callbacks.
            let (natural, explicit) = {
                let solver = self.solver.lock().unwrap_or_else(PoisonError::into_inner);
                let natural = [&solver.natural, &solver.pending_natural]
                    .map(|set| set.iter().copied().collect::<Vec<_>>());
                let explicit = [
                    solver.explicit.values().copied().collect::<Vec<_>>(),
                    solver.pending_explicit.values().copied().collect(),
                    solver.exits.iter().copied().collect(),
                ];
                (natural, explicit)
            };
            for set in natural {
                let mut pairs: Vec<_> = set
                    .iter()
                    .filter_map(|s| {
                        Some((
                            id(out, s.colliders.0)?,
                            id(out, s.colliders.1)?,
                            s.body,
                            s.platform,
                        ))
                    })
                    .collect();
                pairs.sort_unstable();
                out.len_prefix(pairs.len());
                for (a, b, x, y) in pairs {
                    out.u64(a);
                    out.u64(b);
                    out.u64(x.into());
                    out.u64(y.into());
                }
            }
            let mut pairs = |entries: Vec<EntityPair>| {
                let mut rows: Vec<_> = entries
                    .into_iter()
                    .filter_map(|(a, b)| Some((ordinal(out, a)?, ordinal(out, b)?)))
                    .collect();
                rows.sort_unstable();
                out.len_prefix(rows.len());
                for (a, b) in rows {
                    out.u64(a);
                    out.u64(b);
                }
            };
            for entries in explicit {
                pairs(entries);
            }
            pairs(self.sweep_exits.iter().copied().collect());
            let mut passages = Vec::new();
            for (&e, map) in &self.sweep_pairs {
                let Some(body) = ordinal(out, e) else {
                    continue;
                };
                for p in map.values() {
                    if let Some(platform) = ordinal(out, p.platform) {
                        passages.push((body, platform, p.explicit, &p.natural));
                    }
                }
            }
            passages.sort_unstable();
            out.len_prefix(passages.len());
            for (a, b, explicit, parts) in passages {
                out.u64(a);
                out.u64(b);
                out.flag(explicit);
                out.len_prefix(parts.len());
                for &part in parts {
                    out.u64(part.into());
                }
            }
        }
    }
} // mod rapier_impl

#[cfg(feature = "rapier")]
pub(crate) use rapier_impl::*;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_app::App;

    use super::*;
    use crate::{Collider2d, Physics2dPlugin, PhysicsPose2d, PhysicsWorld2d, TopDownCharacter};

    #[cfg(feature = "rapier")]
    #[test]
    fn stale_polyline_indices_do_not_reach_parry() {
        let collider =
            rapier2d::prelude::ColliderBuilder::polyline(vec![Vector::ZERO, Vector::X], None)
                .build();
        assert_eq!(
            with_part(&collider, 0, |_, shape| shape.as_segment().is_some()),
            Some(true)
        );
        for stale in [1, 4, u32::MAX] {
            assert_eq!(with_part(&collider, stale, |_, _| ()), None);
        }
    }

    #[test]
    fn extreme_normals_preserve_the_front_and_back_of_a_surface() {
        for &backend in crate::simulation::TEST_BACKENDS {
            for scale in [1.0e-30, 1.0e30] {
                let mut app = App::new();
                app.add_plugin(Physics2dPlugin::with_backend(backend))
                    .unwrap();
                let surface = OneWayCollider2d {
                    normal: Vec2::Y * scale,
                    ..Default::default()
                };
                assert_eq!(surface.surface().unwrap().normal, Vec2::Y);
                app.world_mut().unwrap().spawn((
                    Collider2d::Box {
                        half_extents: Vec2::new(2., 0.1),
                    },
                    surface,
                ));
                let dt = Duration::from_millis(10);
                app.step_fixed(dt).unwrap();
                let controller =
                    TopDownCharacter::new(Collider2d::Circle { radius: 0.25 }, 0.01).unwrap();
                let sweep = |start: Vec2| {
                    app.world()
                        .resource::<PhysicsWorld2d>()
                        .move_top_down_character(
                            &controller,
                            PhysicsPose2d::new(start, 0.),
                            -2. * start,
                            dt,
                            None,
                        )
                        .unwrap()
                };
                let landing = sweep(Vec2::Y);
                assert!(
                    landing.translation.y > -0.7 && landing.translation.y < -0.6,
                    "{backend:?} {scale} {landing:?}"
                );
                assert_eq!(sweep(Vec2::NEG_Y).translation, Vec2::Y * 2.);
            }
        }
    }

    #[test]
    fn only_an_included_start_overlap_completes_a_named_drop() {
        for &backend in crate::simulation::TEST_BACKENDS {
            for (exclude, mismatched) in [(true, false), (false, true), (false, false)] {
                let mut app = App::new();
                app.add_plugin(Physics2dPlugin::with_backend(backend))
                    .unwrap();
                let world = app.world_mut().unwrap();
                let platform = world
                    .spawn((
                        Collider2d::Box {
                            half_extents: Vec2::new(2., 0.1),
                        },
                        OneWayCollider2d::default(),
                        crate::CollisionGroups2d::new(1, 1),
                    ))
                    .id();
                let pass = OneWayPassThrough2d {
                    ignored_platforms: vec![platform],
                    ..Default::default()
                };
                let owner = world.spawn(pass.clone()).id();
                let dt = Duration::from_millis(10);
                app.step_fixed(dt).unwrap();
                let filter = crate::PhysicsQueryFilter2d {
                    exclude: Some(owner),
                    exclude_entities: [exclude.then_some(platform), None, None, None],
                    groups: mismatched.then_some(crate::CollisionGroups2d::new(2, 2)),
                    ..Default::default()
                };
                let controller =
                    TopDownCharacter::new(Collider2d::Circle { radius: 0.25 }, 0.01).unwrap();
                let result = app
                    .world_mut()
                    .unwrap()
                    .resource_mut::<PhysicsWorld2d>()
                    .move_top_down_character_with_pass(
                        &controller,
                        PhysicsPose2d::IDENTITY,
                        Vec2::NEG_Y,
                        dt,
                        filter,
                        Some(&pass),
                    )
                    .unwrap();
                assert_eq!(result.translation, Vec2::NEG_Y);
                app.step_fixed(dt).unwrap();
                let after = app.world().get::<OneWayPassThrough2d>(owner).unwrap();
                if exclude || mismatched {
                    assert_eq!(after, &pass);
                } else {
                    assert!(after.ignored_platforms.is_empty());
                }
            }
        }
    }

    #[test]
    fn despawning_a_query_only_character_reclaims_its_passage() {
        for &backend in crate::simulation::TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
            let world = app.world_mut().unwrap();
            let platform = world
                .spawn((
                    Collider2d::Box {
                        half_extents: Vec2::new(2.0, 0.1),
                    },
                    OneWayCollider2d::default(),
                ))
                .id();
            let character = world.spawn_empty().id();
            let step = Duration::from_millis(10);
            app.step_fixed(step).unwrap();

            let controller =
                TopDownCharacter::new(Collider2d::Circle { radius: 0.25 }, 0.01).unwrap();
            let filter = crate::PhysicsQueryFilter2d {
                exclude: Some(character),
                ..Default::default()
            };
            let pass = OneWayPassThrough2d {
                ignored_platforms: vec![platform],
                ..Default::default()
            };
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<PhysicsWorld2d>()
                .move_top_down_character_with_pass(
                    &controller,
                    PhysicsPose2d::new(Vec2::ZERO, 0.0),
                    Vec2::ZERO,
                    step,
                    filter,
                    Some(&pass),
                )
                .unwrap();
            app.step_fixed(step).unwrap();
            let has_passage = |physics: &PhysicsWorld2d| match &physics.inner {
                #[cfg(feature = "rapier")]
                crate::backend::WorldInner2d::Rapier(world) => {
                    world.one_way.sweep_pairs.contains_key(&character)
                }
                #[cfg(feature = "baryx")]
                crate::backend::WorldInner2d::Baryx(world) => {
                    world.has_character_passage(character)
                }
            };
            let physics = app.world().resource::<PhysicsWorld2d>();
            assert!(!physics.contains_body(character));
            assert!(has_passage(physics));

            app.world_mut().unwrap().entity_mut(character).despawn();
            app.step_fixed(step).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            assert!(physics.contains_body(platform));
            assert!(!has_passage(physics));
        }
    }
}
