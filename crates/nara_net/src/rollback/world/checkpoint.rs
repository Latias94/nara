use super::{ResolveComponent, RollbackRng, RollbackWorldRunner, required};
use crate::{
    NetError,
    participant::ParticipantSlot,
    rollback::{RollbackLocal, scope::EntityScope, spatial},
};
use nara_app::FixedTimelineSnapshot;
use nara_ecs::{Component, Entity, Resource, World};
use nara_input::{ActionBuffer, ActionBufferSnapshot, FixedActionState, RecordedActions};
use nara_scene_data::spatial::WorldOriginOffset3d;
use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashMap, HashSet},
};
type RestoreWorld = Box<
    dyn Fn(&mut World, &RestoreEntities<'_>, RestorePhase) -> Result<(), NetError> + Send + Sync,
>;
#[derive(Clone, Copy, PartialEq, Eq)]
enum RestorePhase {
    Write,
    Prune,
    Verify,
}

struct RestoreEntities<'a> {
    checkpoint: &'a [Entity],
    extra: &'a [Entity],
    tracked: &'a HashMap<TypeId, ResolveComponent>,
}

pub(in crate::rollback) struct SavedWorld {
    entities: Vec<Entity>,
    restore: RestoreWorld,
}

impl SavedWorld {
    pub(in crate::rollback) fn custom(
        entities: Vec<Entity>,
        restore: impl Fn(&mut World) -> Result<(), NetError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            entities,
            restore: Box::new(move |world, _, phase| match phase {
                RestorePhase::Write => restore(world),
                RestorePhase::Prune | RestorePhase::Verify => Ok(()),
            }),
        }
    }
}

/// Checkpoint at a completed fixed boundary in the originating app.
pub struct NaraSnapshot {
    pub(in crate::rollback) owner: std::sync::Arc<()>,
    slots: BTreeMap<&'static str, ParticipantSlot>,
    timeline: FixedTimelineSnapshot,
    rng: RollbackRng,
    actions: RecordedActions,
    buffer: ActionBufferSnapshot,
    origin: Option<WorldOriginOffset3d>,
    entities: Vec<Entity>,
    saved: Vec<SavedWorld>,
}

impl NaraSnapshot {
    fn validate_entities(&self, world: &World) -> Result<(), NetError> {
        let saved_entities = self.saved.iter().flat_map(|part| &part.entities);
        for &entity in self.entities.iter().chain(saved_entities) {
            if !world.entities().contains_spawned(entity) {
                return Err(NetError::MissingCheckpointEntity(entity));
            }
            if world.get::<RollbackLocal>(entity).is_some() {
                return Err(component_restore_mismatch::<RollbackLocal>(entity));
            }
        }
        Ok(())
    }
}

impl RollbackWorldRunner {
    /// Captures the app's fixed timeline plus the runner's RNG, input snapshot and
    /// buffer, world origin, scoped entities, spatial data and registered state.
    /// Keep checkpoint entities alive until the checkpoint leaves the rollback window.
    pub fn capture_checkpoint(&mut self) -> Result<NaraSnapshot, NetError> {
        self.validate_checkpoint_resources()?;
        let world = self.app.world();
        let scope = self.entity_scope()?;
        let mut snapshot = NaraSnapshot {
            owner: self.owner.clone(),
            slots: Default::default(),
            timeline: self.app.capture_fixed_timeline()?,
            rng: *required::<RollbackRng>(world)?,
            actions: required::<FixedActionState>(world)?.snapshot(),
            buffer: required::<ActionBuffer>(world)?.snapshot(),
            origin: world.get_resource::<WorldOriginOffset3d>().copied(),
            entities: scope.entities().to_vec(),
            saved: self
                .captures
                .iter()
                .chain(&self.spatial_captures)
                .map(|capture| capture(world, &scope))
                .collect(),
        };
        let world = self.app.world_mut()?;
        for (&id, p) in &self.participants {
            let slot = snapshot.slots.entry(id).or_default();
            let result = p.capture_into(world, slot).and_then(|()| {
                slot.as_ref()
                    .map(|_| ())
                    .ok_or(NetError::InvalidConfig("empty participant slot"))
            });
            if let Err(error) = result {
                self.recycle_checkpoint(snapshot);
                return Err(error);
            }
        }
        Ok(snapshot)
    }

    pub fn recycle_checkpoint(&mut self, mut snapshot: NaraSnapshot) {
        if std::sync::Arc::ptr_eq(&snapshot.owner, &self.owner)
            && let Ok(world) = self.app.world_mut()
        {
            for (id, slot) in &mut snapshot.slots {
                self.participants[id].recycle(world, slot)
            }
        }
    }

    /// Validates retained entities and restores the full runner checkpoint, including
    /// the fixed timeline. Host presentation and system-local cursors keep advancing.
    /// A retained simulation entity cannot become host-local. Reject this before any writes.
    pub fn restore_checkpoint(&mut self, checkpoint: &NaraSnapshot) -> Result<(), NetError> {
        let world = self.app.world();
        if !std::sync::Arc::ptr_eq(&checkpoint.owner, &self.owner)
            || checkpoint.slots.len() != self.participants.len()
        {
            return Err(nara_app::FixedCheckpointError::WrongWorld.into());
        }
        checkpoint.validate_entities(world)?;
        for (id, p) in &self.participants {
            p.preflight_restore(
                world,
                checkpoint
                    .slots
                    .get(id)
                    .and_then(Option::as_deref)
                    .ok_or(NetError::InvalidConfig("missing participant"))?,
            )?;
        }
        let saved: HashSet<_> = checkpoint.entities.iter().copied().collect();
        let mut extra = self.scope_seeds();
        extra.retain(|entity| !saved.contains(entity));
        crate::rollback::scope::sort_entities(world, &mut extra)?;
        let scope = RestoreEntities {
            checkpoint: &checkpoint.entities,
            extra: &extra,
            tracked: &self.tracked_components,
        };
        required::<FixedActionState>(world)?;
        required::<ActionBuffer>(world)?;
        self.app.restore_fixed_timeline(&checkpoint.timeline)?;
        // App guards timeline writes. Only a complete restore can clear later failures.
        self.restore_incomplete = true;
        let world = self.app.world_mut()?;
        let live_origin = world.get_resource::<WorldOriginOffset3d>().copied();
        restore_resource(world, checkpoint.origin.as_ref());
        restore_resource(world, Some(&checkpoint.rng));
        if world.resource::<FixedActionState>().snapshot() != checkpoint.actions {
            world
                .resource_mut::<FixedActionState>()
                .restore(&checkpoint.actions);
        }
        if world.resource::<ActionBuffer>().snapshot() != checkpoint.buffer {
            world
                .resource_mut::<ActionBuffer>()
                .restore(&checkpoint.buffer);
        }
        for (id, p) in &self.participants {
            p.restore(world, checkpoint.slots[id].as_deref().expect("preflighted"))?;
        }
        // Inserting any saved component can implicitly insert its required components.
        // Finish all writes before deciding which managed components to remove.
        for phase in [
            RestorePhase::Write,
            RestorePhase::Prune,
            RestorePhase::Verify,
        ] {
            for part in &checkpoint.saved {
                (part.restore)(world, &scope, phase)?;
            }
        }
        checkpoint.validate_entities(world)?;
        spatial::restore_host_origin(world, &saved, live_origin, checkpoint.origin);
        let generation = world.resource::<nara_app::FixedRestoreGeneration>().get();
        for hook in self.hooks.values() {
            hook.reconcile_after_restore(world, generation)?
        }
        self.restore_incomplete = false;
        Ok(())
    }
}
pub(super) fn restore_resource<R: Resource + Clone + PartialEq>(
    world: &mut World,
    saved: Option<&R>,
) {
    if world.get_resource::<R>() == saved {
        return;
    }
    if let Some(value) = saved {
        world.insert_resource(value.clone());
    } else {
        world.remove_resource::<R>();
    }
}

pub(super) fn save_components<T: Component + Clone>(
    world: &World,
    scope: &EntityScope,
    equal: fn(&T, &T) -> bool,
    tracks: Option<fn(&T) -> bool>,
) -> SavedWorld {
    let rows: Vec<_> = scope
        .rows::<T>(world)
        .map(|(entity, value)| (entity, value.clone()))
        .collect();
    let saved: HashSet<_> = rows.iter().map(|row| row.0).collect();
    SavedWorld {
        entities: Vec::new(),
        restore: Box::new(move |world, scope, phase| {
            if phase != RestorePhase::Prune {
                for (entity, value) in &rows {
                    let entity = *entity;
                    if world
                        .get::<T>(entity)
                        .is_some_and(|current| equal(current, value))
                    {
                        continue;
                    }
                    let mut entity_mut = world
                        .get_entity_mut(entity)
                        .map_err(|_| NetError::MissingCheckpointEntity(entity))?;
                    if phase == RestorePhase::Verify {
                        return Err(component_restore_mismatch::<T>(entity));
                    }
                    entity_mut.insert(value.clone());
                }
            }
            if phase != RestorePhase::Write {
                let tracked = scope.tracked.contains_key(&TypeId::of::<T>());
                let absent = scope
                    .checkpoint
                    .iter()
                    .filter(|entity| !saved.contains(*entity));
                let extra = scope.extra.iter().filter(|_| tracked || tracks.is_some());
                for (&entity, from_checkpoint) in absent
                    .map(|entity| (entity, true))
                    .chain(extra.map(|entity| (entity, false)))
                {
                    if (from_checkpoint || world.get::<RollbackLocal>(entity).is_none())
                        && world.get::<T>(entity).is_some_and(|value| {
                            from_checkpoint || tracked || tracks.is_some_and(|tracks| tracks(value))
                        })
                    {
                        if phase == RestorePhase::Verify {
                            return Err(component_restore_mismatch::<T>(entity));
                        }
                        world.entity_mut(entity).remove::<T>();
                    }
                }
            }
            Ok(())
        }),
    }
}

fn component_restore_mismatch<T>(entity: Entity) -> NetError {
    NetError::ComponentRestoreMismatch {
        entity,
        component: type_name::<T>(),
    }
}
