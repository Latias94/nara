//! In-memory navigation checkpoints for fixed-tick drivers. Clone agent and obstacle
//! components and checkpoint their spatial inputs at the same boundary as these resources.
//! Entity ordinals supplied to the digest must follow the driver's stable entity order.

use std::{any::TypeId, collections::HashMap};

use nara_ecs::{Entity, Resource, World, bevy_ecs::component::Mutable};
use nara_input::replay::{CanonicalDigest, CanonicalDigestError};

use crate::{MotionMode, NavRepathConfig, RepathBudget};
#[cfg(feature = "2d")]
use crate::{NavMesh2dQuery, NavSteeringState2d};
#[cfg(feature = "3d")]
use crate::{
    NavMesh3dQuery, NavSteeringState3d, NavTileBakeFocus, TiledNavMesh3d, TiledNavMeshBakeSettings,
    origin::ObstacleOrigins,
};

pub(crate) fn write_motion<V: Copy>(
    digest: &mut CanonicalDigest,
    motion: Option<&crate::traversal::LinkMotion<V>>,
    ordinal: &impl Fn(Entity) -> Option<u64>,
    vector: impl Fn(&mut CanonicalDigest, V) -> DigestResult,
) -> DigestResult {
    let motion = motion.copied().unwrap_or_default();
    digest.push_u64(motion.revision);
    digest.push_bool(motion.ready);
    digest.push_u8(motion.kind as u8);
    if let Some(anchors) = motion.anchors {
        digest.push_bool(true);
        for anchor in anchors {
            match anchor {
                crate::NavLinkAnchor::World(p) => {
                    digest.push_bool(false);
                    vector(digest, p)?;
                }
                crate::NavLinkAnchor::EntityLocal { entity, offset } => {
                    digest.push_bool(true);
                    digest.push_u64(ordinal(entity).unwrap_or(u64::MAX));
                    vector(digest, offset)?;
                }
            }
        }
    } else {
        digest.push_bool(false);
    }
    optional(digest, motion.last, |digest, [a, b]| {
        vector(digest, a)?;
        vector(digest, b)
    })
}

pub(crate) type DigestResult = Result<(), CanonicalDigestError>;

#[derive(Resource)]
pub(crate) struct PinnedAssetBindings;

/// Resolve currently resident bindings, then suspend automatic asset publications in the
/// fixed and host schedules for the lifetime of this world. Replay can restore an exact query
/// generation even if the asset server has since published a replacement. Install any later
/// query versions through deterministic fixed systems using the same data on every peer.
pub fn pin_asset_bindings(world: &mut World) {
    if world.contains_resource::<PinnedAssetBindings>() {
        return;
    }
    #[cfg(feature = "2d")]
    NavMesh2dQuery::resolve_binding(world);
    #[cfg(feature = "3d")]
    NavMesh3dQuery::resolve_binding(world);
    world.insert_resource(PinnedAssetBindings);
}

/// The steering history, budget, and exact installed XY query generation.
#[cfg(feature = "2d")]
pub struct NavCheckpoint2d {
    config: Option<NavRepathConfig>,
    query: Option<(NavMesh2dQuery, std::sync::Arc<hodox::NavSnapshot2d>)>,
    steering: Option<NavSteeringState2d>,
}

#[cfg(feature = "2d")]
impl NavCheckpoint2d {
    /// The plugin's private requirement for the complete navigation checkpoint.
    #[must_use]
    pub fn requirement() -> TypeId {
        TypeId::of::<crate::Nav2dRollbackGuard>()
    }

    /// Includes entities that may rejoin steering before their last position is evicted.
    pub fn history_entities(world: &World) -> impl Iterator<Item = Entity> {
        world
            .get_resource::<NavSteeringState2d>()
            .into_iter()
            .flat_map(|state| state.previous.keys().copied())
    }

    #[must_use]
    pub fn capture(world: &World, live_simulated: impl Fn(Entity) -> bool) -> Self {
        let mut steering = world.get_resource::<NavSteeringState2d>().cloned();
        if let Some(state) = &mut steering {
            state.previous.retain(|&entity, _| live_simulated(entity));
            state
                .budget
                .history
                .retain(|entity, _| state.previous.contains_key(entity));
        }
        Self {
            config: world.get_resource::<NavRepathConfig>().copied(),
            query: world
                .get_resource::<NavMesh2dQuery>()
                .map(|q| (q.clone(), q.runtime.world.capture())),
            steering,
        }
    }

    pub fn restore(&self, world: &mut World) {
        restore_repath(world, self.config.as_ref());
        restore(
            world,
            self.query.as_ref().map(|(q, _)| q),
            NavMesh2dQuery::checkpoint_eq,
        );
        if let Some((host, snapshot)) = &self.query {
            let mut q = world.resource_mut::<NavMesh2dQuery>();
            let runtime = &mut nara_ecs::DetectChangesMut::bypass_change_detection(&mut q).runtime;
            runtime.world.restore(snapshot);
            runtime.history = host.runtime.history.clone();
        }
        restore(world, self.steering.as_ref(), PartialEq::eq);
    }

    pub fn write_digest(
        world: &World,
        ordinal: impl Fn(Entity) -> Option<u64>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        optional(
            digest,
            world.get_resource::<NavRepathConfig>(),
            |digest, config| {
                digest.push_u64(config.searches_per_tick as u64);
                Ok(())
            },
        )?;
        optional(
            digest,
            world.get_resource::<NavMesh2dQuery>(),
            |digest, query| query.write_digest(digest, &ordinal),
        )?;
        optional(
            digest,
            world.get_resource::<NavSteeringState2d>(),
            |digest, state| {
                write_budget(digest, &state.budget, &ordinal)?;
                write_rows(digest, &state.previous, &ordinal, |digest, value| {
                    digest.push_vec2(*value)
                })
            },
        )
    }
}

/// The steering and obstacle history, exact XYZ query generation, and tiled publication state.
/// Tiled bakers in a rollback world run inline in the fixed schedule.
#[cfg(feature = "3d")]
pub struct NavCheckpoint3d {
    config: Option<NavRepathConfig>,
    query: Option<(NavMesh3dQuery, std::sync::Arc<hodox::NavSnapshot3d>)>,
    steering: Option<NavSteeringState3d>,
    origins: Option<ObstacleOrigins>,
    tiled: Option<(TiledNavMesh3d, std::sync::Arc<hodox::NavSnapshot3d>)>,
    focus: Option<NavTileBakeFocus>,
    settings: Option<TiledNavMeshBakeSettings>,
}

#[cfg(feature = "3d")]
impl NavCheckpoint3d {
    /// The plugin's private requirement for the complete navigation checkpoint.
    #[must_use]
    pub fn requirement() -> TypeId {
        TypeId::of::<crate::Nav3dRollbackGuard>()
    }

    /// Includes entities that may rejoin steering before their last position is evicted.
    pub fn history_entities(world: &World) -> impl Iterator<Item = Entity> {
        world
            .get_resource::<NavSteeringState3d>()
            .into_iter()
            .flat_map(|state| state.previous.keys().copied())
            .chain(
                world
                    .get_resource::<ObstacleOrigins>()
                    .into_iter()
                    .flat_map(|origins| origins.0.keys().copied()),
            )
    }

    #[must_use]
    pub fn capture(world: &World, live_simulated: impl Fn(Entity) -> bool) -> Self {
        let mut steering = world.get_resource::<NavSteeringState3d>().cloned();
        if let Some(state) = &mut steering {
            state.previous.retain(|&entity, _| live_simulated(entity));
            state
                .budget
                .history
                .retain(|entity, _| state.previous.contains_key(entity));
        }
        let mut origins = world.get_resource::<ObstacleOrigins>().cloned();
        if let Some(origins) = &mut origins {
            origins.0.retain(|&entity, _| live_simulated(entity));
        }
        Self {
            config: world.get_resource::<NavRepathConfig>().copied(),
            query: world
                .get_resource::<NavMesh3dQuery>()
                .map(|q| (q.clone(), q.runtime.world.capture())),
            steering,
            origins,
            tiled: world
                .get_resource::<TiledNavMesh3d>()
                .map(|grid| (grid.checkpoint_clone(), grid.runtime.world.capture())),
            focus: world.get_resource::<NavTileBakeFocus>().copied(),
            settings: world.get_resource::<TiledNavMeshBakeSettings>().copied(),
        }
    }

    pub fn restore(&self, world: &mut World) {
        restore_repath(world, self.config.as_ref());
        restore(
            world,
            self.query.as_ref().map(|(q, _)| q),
            NavMesh3dQuery::checkpoint_eq,
        );
        if let Some((host, snapshot)) = &self.query {
            let mut q = world.resource_mut::<NavMesh3dQuery>();
            let runtime = &mut nara_ecs::DetectChangesMut::bypass_change_detection(&mut q).runtime;
            runtime.world.restore(snapshot);
            runtime.history = host.runtime.history.clone();
        }
        restore(world, self.steering.as_ref(), PartialEq::eq);
        restore(world, self.origins.as_ref(), PartialEq::eq);
        if let Some((tiled, snapshot)) = &self.tiled {
            tiled.restore_checkpoint(world, snapshot);
        } else {
            world.remove_resource::<TiledNavMesh3d>();
        }
        restore(world, self.focus.as_ref(), PartialEq::eq);
        restore(world, self.settings.as_ref(), PartialEq::eq);
    }

    pub fn write_digest(
        world: &World,
        ordinal: impl Fn(Entity) -> Option<u64>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        optional(
            digest,
            world.get_resource::<NavRepathConfig>(),
            |digest, config| {
                digest.push_u64(config.searches_per_tick as u64);
                Ok(())
            },
        )?;
        optional(
            digest,
            world.get_resource::<NavMesh3dQuery>(),
            |digest, query| query.write_digest(digest, &ordinal),
        )?;
        optional(
            digest,
            world.get_resource::<NavSteeringState3d>(),
            |digest, state| {
                write_budget(digest, &state.budget, &ordinal)?;
                write_rows(digest, &state.previous, &ordinal, |digest, value| {
                    digest.push_vec3(*value)
                })
            },
        )?;
        optional(
            digest,
            world.get_resource::<ObstacleOrigins>(),
            |digest, origins| {
                write_rows(digest, &origins.0, &ordinal, |digest, value| {
                    dvec3(digest, *value)
                })
            },
        )?;
        optional(
            digest,
            world.get_resource::<TiledNavMesh3d>(),
            |digest, grid| grid.write_digest(digest, &ordinal),
        )?;
        optional(
            digest,
            world
                .get_resource::<NavTileBakeFocus>()
                .and_then(|focus| focus.0),
            CanonicalDigest::push_vec3,
        )?;
        optional(
            digest,
            world.get_resource::<TiledNavMeshBakeSettings>(),
            |digest, settings| {
                digest.push_bool(settings.deterministic);
                digest.push_u64(settings.max_concurrent_bakes as u64);
                digest.push_u64(settings.max_dispatches_per_frame as u64);
                digest.push_f32(settings.obstacle_change_epsilon)
            },
        )
    }
}

#[cfg(feature = "3d")]
pub use crate::tiled::rollback::tiled_bakes_are_checkpointable;

fn restore_repath(world: &mut World, config: Option<&NavRepathConfig>) {
    restore(world, config, PartialEq::eq);
    // A replay can immediately reuse the tick number from the abandoned timeline.
    if let Some(mut latch) = world.get_resource_mut::<crate::repath::RepathLatch>() {
        *latch = Default::default();
    }
}

fn restore<R: Resource<Mutability = Mutable> + Clone>(
    world: &mut World,
    saved: Option<&R>,
    equal: fn(&R, &R) -> bool,
) {
    match saved {
        Some(saved) => match world.get_resource_mut::<R>() {
            Some(mut current) if !equal(&current, saved) => *current = saved.clone(),
            Some(_) => (),
            None => world.insert_resource(saved.clone()),
        },
        None => {
            world.remove_resource::<R>();
        }
    }
}

pub(crate) fn optional<T>(
    digest: &mut CanonicalDigest,
    value: Option<T>,
    write: impl FnOnce(&mut CanonicalDigest, T) -> DigestResult,
) -> DigestResult {
    digest.push_bool(value.is_some());
    if let Some(value) = value {
        write(digest, value)?;
    }
    Ok(())
}

fn write_budget(
    digest: &mut CanonicalDigest,
    budget: &RepathBudget,
    ordinal: &impl Fn(Entity) -> Option<u64>,
) -> DigestResult {
    digest.push_bool(budget.tick.is_some());
    if let Some(tick) = budget.tick {
        digest.push_u64(tick);
    }
    digest.push_u64(budget.config.searches_per_tick as u64);
    digest.push_u64(budget.attempts as u64);
    write_rows(digest, &budget.history, ordinal, |digest, priority| {
        use crate::repath::Priority;
        match priority {
            Priority::Initial => digest.push_u8(0),
            Priority::Serviced(tick, order) => {
                digest.push_u8(1);
                digest.push_u64(*tick);
                digest.push_u64(*order as u64);
            }
            Priority::Deferred(tick, order) => {
                digest.push_u8(2);
                digest.push_u64(*tick);
                digest.push_u64(*order as u64);
            }
        }
        Ok(())
    })
}

pub(crate) fn write_rows<T>(
    digest: &mut CanonicalDigest,
    rows: &HashMap<Entity, T>,
    ordinal: &impl Fn(Entity) -> Option<u64>,
    write: impl Fn(&mut CanonicalDigest, &T) -> DigestResult,
) -> DigestResult {
    let mut rows: Vec<_> = rows
        .iter()
        .filter_map(|(&entity, value)| Some((ordinal(entity)?, value)))
        .collect();
    rows.sort_unstable_by_key(|row| row.0);
    digest.push_u64(rows.len() as u64);
    for (ordinal, value) in rows {
        digest.push_u64(ordinal);
        write(digest, value)?;
    }
    Ok(())
}

pub(crate) fn write_mode(digest: &mut CanonicalDigest, mode: MotionMode) {
    digest.push_u8(match mode {
        MotionMode::Manual => 0,
        MotionMode::Velocity => 1,
        MotionMode::Transform => 2,
    });
}

pub(crate) fn dvec2(digest: &mut CanonicalDigest, value: glam::DVec2) -> DigestResult {
    digest.push_f64(value.x)?;
    digest.push_f64(value.y)
}

#[cfg(feature = "3d")]
pub(crate) fn dvec3(digest: &mut CanonicalDigest, value: glam::DVec3) -> DigestResult {
    for value in value.to_array() {
        digest.push_f64(value)?;
    }
    Ok(())
}

pub(crate) fn surface_key(
    digest: &mut CanonicalDigest,
    key: hodox::identity::SurfaceKey,
) -> DigestResult {
    digest.push_u64(key.island.0);
    digest.push_u64(key.incarnation.0);
    digest.push_u32(key.tile.0 as u32);
    digest.push_u32(key.tile.1 as u32);
    digest.push_u32(key.sheet.0);
    digest.push_u64(key.face.0);
    Ok(())
}
