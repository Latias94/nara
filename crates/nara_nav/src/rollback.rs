//! In-memory navigation checkpoints for fixed-tick drivers. Clone agent and obstacle
//! components, including any [`crate::NavObstacleIsland`] attachment, and checkpoint
//! their spatial inputs at the same boundary as these resources.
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
    digest.push_bool(motion.kind_overridden);
    optional(digest, motion.published, |d, [a, b]| {
        vector(d, a)?;
        vector(d, b)
    })?;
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
    query: Option<NavMesh2dQuery>,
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
            .flat_map(|state| {
                state
                    .previous
                    .keys()
                    .chain(state.attachments.keys())
                    .copied()
            })
    }

    #[must_use]
    pub fn capture(world: &World, live_simulated: impl Fn(Entity) -> bool) -> Self {
        let mut steering = world.get_resource::<NavSteeringState2d>().cloned();
        if let Some(state) = &mut steering {
            state
                .attachments
                .retain(|&entity, _| live_simulated(entity));
            state.previous.retain(|&entity, _| live_simulated(entity));
            state
                .budget
                .history
                .retain(|entity, _| state.previous.contains_key(entity));
        }
        Self {
            config: world.get_resource::<NavRepathConfig>().copied(),
            query: world.get_resource::<NavMesh2dQuery>().cloned(),
            steering,
        }
    }

    pub fn restore(&self, world: &mut World) {
        restore_repath(world, self.config.as_ref());
        if let Some(saved) = &self.query
            && let Some(mut current) = world.get_resource_mut::<NavMesh2dQuery>()
            && current.checkpoint_eq(saved)
        {
            nara_ecs::DetectChangesMut::bypass_change_detection(&mut current)
                .runtime
                .restore(&saved.runtime);
        } else {
            restore(world, self.query.as_ref(), |_, _| false);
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
                write_rows(digest, &state.attachments, &ordinal, |d, binding| {
                    binding.digest(d)
                })?;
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
    query: Option<NavMesh3dQuery>,
    steering: Option<NavSteeringState3d>,
    origins: Option<ObstacleOrigins>,
    tiled: Option<TiledNavMesh3d>,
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
            .flat_map(|state| {
                state
                    .previous
                    .keys()
                    .chain(state.attachments.keys())
                    .copied()
            })
            .chain(
                world
                    .get_resource::<ObstacleOrigins>()
                    .into_iter()
                    .flat_map(|origins| origins.0.keys().copied()),
            )
    }

    /// Capture a world whose bake settings and executor have already been validated.
    ///
    /// # Panics
    /// Panics if tile work is not checkpointable. Use [Self::try_capture] to handle rejection.
    #[must_use]
    pub fn capture(world: &World, live_simulated: impl Fn(Entity) -> bool) -> Self {
        Self::try_capture(world, live_simulated)
            .expect("rollback requires deterministic, settled tile baking")
    }

    /// Reject a checkpoint if any tile work depends on an executor outside the snapshot.
    pub fn try_capture(
        world: &World,
        live_simulated: impl Fn(Entity) -> bool,
    ) -> Result<Self, BakeCheckpointError> {
        crate::tiled::rollback::admit_world(world, false)?;
        let mut steering = world.get_resource::<NavSteeringState3d>().cloned();
        if let Some(state) = &mut steering {
            state
                .attachments
                .retain(|&entity, _| live_simulated(entity));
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
        Ok(Self {
            config: world.get_resource::<NavRepathConfig>().copied(),
            query: world.get_resource::<NavMesh3dQuery>().cloned(),
            steering,
            origins,
            tiled: world
                .get_resource::<TiledNavMesh3d>()
                .map(TiledNavMesh3d::checkpoint_clone),
            focus: world.get_resource::<NavTileBakeFocus>().copied(),
            settings: world.get_resource::<TiledNavMeshBakeSettings>().copied(),
        })
    }

    pub fn restore(&self, world: &mut World) {
        restore_repath(world, self.config.as_ref());
        if let Some(saved) = &self.query
            && let Some(mut current) = world.get_resource_mut::<NavMesh3dQuery>()
            && current.checkpoint_eq(saved)
        {
            nara_ecs::DetectChangesMut::bypass_change_detection(&mut current)
                .runtime
                .restore(&saved.runtime);
        } else {
            restore(world, self.query.as_ref(), |_, _| false);
        }
        restore(world, self.steering.as_ref(), PartialEq::eq);
        restore(world, self.origins.as_ref(), PartialEq::eq);
        if let Some(tiled) = &self.tiled {
            tiled.restore_checkpoint(world);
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
                write_rows(digest, &state.attachments, &ordinal, |d, binding| {
                    binding.digest(d)
                })?;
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
pub use crate::tiled::rollback::{BakeCheckpointError, tiled_bakes_are_checkpointable};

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

pub(crate) fn dvec3(digest: &mut CanonicalDigest, value: glam::DVec3) -> DigestResult {
    for value in value.to_array() {
        digest.push_f64(value)?;
    }
    Ok(())
}

pub(crate) fn surface_key(
    d: &mut CanonicalDigest,
    key: hodox::identity::SurfaceKey,
) -> DigestResult {
    push_key(d, key);
    Ok(())
}
fn push_key(digest: &mut CanonicalDigest, key: hodox::identity::SurfaceKey) {
    digest.push_u64(key.island.0);
    digest.push_u64(key.incarnation.0);
    digest.push_u32(key.tile.0 as u32);
    digest.push_u32(key.tile.1 as u32);
    digest.push_u32(key.sheet.0);
    digest.push_u64(key.face.0);
}

impl<V: hodox::SurfacePoint> crate::runtime::Runtime<V> {
    pub(crate) fn write_digest(
        &self,
        d: &mut CanonicalDigest,
        hash: impl Fn(&hodox::NavWorld<V>) -> [u8; 32],
    ) -> DigestResult {
        d.push_bytes(&hash(&self.world));
        for x in [
            self.profile.radius(),
            self.profile.height(),
            self.profile.max_climb(),
            self.profile.max_slope_rad(),
        ] {
            d.push_f64(x)?;
        }
        d.push_u64(self.ids.len() as u64);
        for key in self.ids.values() {
            d.push_u64(key.0);
        }
        d.push_u64(self.history.tick);
        d.push_u64(self.history.seq);
        d.push_u64(self.history.carve_start);
        d.push_bytes(&self.history.window_digest);
        // A staged change hides the root that cancellation would reveal. Its
        // same-tick undo relationship still affects the next input.
        let effective = self.policy_edit.as_ref().filter(|edit| {
            let mut committed = hodox::NavWorld::new();
            committed.restore(&self.world.capture());
            if let Some(token) = committed.provisional_token() {
                committed
                    .cancel_provisional(&token)
                    .expect("fresh authority");
            }
            edit.tick == self.history.tick
                && std::sync::Arc::ptr_eq(&edit.after, &committed.capture())
        });
        optional(d, effective, |d, edit| {
            d.push_u64(edit.key.0);
            d.push_u8(edit.previous as u8);
            let mut before = hodox::NavWorld::new();
            before.restore(&edit.before);
            d.push_bytes(&hash(&before));
            Ok(())
        })
    }
}

// Each leaf includes its absolute sequence. XOR lets eviction and same-tick correction
// remove exactly that leaf without hashing the other 1,023 publications again.
pub(crate) fn toggle_publication(
    window: &mut [u8; 32],
    (tick, seq, changes, delta): &crate::NavPublication,
) {
    use hodox::{PortalChange, PortalId};
    let mut d = CanonicalDigest::new("nara.nav.publication.v1");
    for n in [
        *tick,
        *seq,
        changes.admission.0,
        changes.topology.0,
        changes.pose.0,
    ] {
        d.push_u64(n);
    }
    d.push_u64(changes.moved.len() as u64);
    for id in &changes.moved {
        d.push_u64(id.0);
    }
    d.push_u64(changes.tile_keys.len() as u64);
    for (id, c) in &changes.tile_keys {
        d.push_u64(id.0);
        d.push_i32(c.0);
        d.push_i32(c.1);
    }
    d.push_u64(changes.links.len() as u64);
    for key in &changes.links {
        d.push_u64(key.0);
    }
    d.push_u64(delta.link_policies.len() as u64);
    for (key, policy) in &delta.link_policies {
        d.push_u64(key.0);
        d.push_u8(*policy as u8);
    }
    d.push_u64(delta.portals.len() as u64);
    for change in &delta.portals {
        let (kind, portal, next) = match change {
            PortalChange::Added(a) => (0, a, None),
            PortalChange::Removed(a) => (1, a, None),
            PortalChange::Updated(a, b) => (2, a.as_ref(), Some(b)),
        };
        d.push_u8(kind);
        for p in std::iter::once(portal).chain(next) {
            let (tag, island, key, part, reverse) = match p.id {
                PortalId::Seam(b, r) => (0, 0, b, 0, r),
                PortalId::IslandSeam(i, b, r) => (1, i.0, b, 0, r),
                PortalId::Segment((i, b), n, r) => (2, i.0, b, n, r),
                PortalId::Link(k) => (3, 0, k.link.0, 0, k.reverse),
            };
            d.push_u8(tag);
            d.push_u64(island);
            d.push_u64(key);
            d.push_u32(part);
            d.push_bool(reverse);
            push_key(&mut d, p.from);
            push_key(&mut d, p.to);
            d.push_bytes(&p.stamp);
        }
    }
    for (byte, leaf) in window.iter_mut().zip(d.finish()) {
        *byte ^= leaf;
    }
}
