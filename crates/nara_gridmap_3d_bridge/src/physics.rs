//! Synchronous publication between the committed character sweep and body step.
use crate::GridMapSimCommitGate3d;
use nara_app::{App, CoreStage, FixedSimSet, PluginError};
use nara_core::{Affine3A, Vec3};
use nara_ecs::{
    ChildOf, Component, DetectChanges, Disabled, Entity, Has, IntoScheduleConfigs, Or, Ref,
    Resource, With, World,
};
use nara_gridmap_3d::{GridChunkCoord as Chunk, GridColliderPartitionKey as Key, *};
use nara_physics3d::{
    Collider3d, CompoundCollider3d, Physics3dSet, PhysicsBackend, PhysicsError3d, PhysicsPose3d,
    PhysicsWorld3d, RigidBody3d,
    stateless::{self, CollisionError, StaticCollisionScene},
};
use nara_scene::spatial::Transform;
use std::collections::{BTreeMap, BTreeSet};

mod checkpoint;
pub use checkpoint::{GridMapColliderCheckpoint3d, GridPhysicsCheckpoint3d};
mod initial;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<GridMapSimCommitGate3d>()?
        .init_resource::<GridColliderDiagnostics3d>()?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                initial::populate
                    .in_set(Physics3dSet::Step)
                    .before(FixedSimSet::NavPlan)
                    .before(Physics3dSet::DriveCharacters),
                initial::resume
                    .in_set(FixedSimSet::CharacterMotor)
                    .after(Physics3dSet::DriveCharacters),
                sync_gridmap_colliders
                    .in_set(Physics3dSet::Step)
                    .after(FixedSimSet::CharacterMotor)
                    .before(Physics3dSet::SimulateBodies),
                enable_committed_seams
                    .in_set(Physics3dSet::Step)
                    .after(Physics3dSet::SimulateBodies),
            ),
        )?;
    Ok(())
}

#[derive(Debug)]
pub enum GridColliderError3d {
    Geometry(GridMap3dError),
    Collider(Chunk, CollisionError),
    Physics(PhysicsError3d),
    MissingEntity(Entity),
    MissingResidencyBridge(Entity),
    UnexpectedMap(Entity),
    WrongWorld,
    MissingPhysics,
    UnsupportedMapTransform,
    CheckpointCaptureMismatch,
    #[cfg(not(feature = "nav"))]
    CheckpointOriginMismatch {
        saved: [f64; 3],
        current: [f64; 3],
    },
    CheckpointTickMismatch {
        grid: u64,
        physics: u64,
    },
    #[cfg(feature = "nav")]
    Navigation(crate::nav::GridMapNavError),
}

#[derive(Resource, Default, Debug)]
pub struct GridColliderDiagnostics3d {
    pub rejected: Option<(Entity, GridColliderError3d)>,
}

#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridCollider3d(pub Key);

#[derive(Component, Debug)]
pub struct RetiredGridCollider3d;

#[derive(Clone, PartialEq)]
enum Shape {
    Compound(CompoundCollider3d),
    Mesh(Collider3d),
}
#[derive(Clone, PartialEq)]
struct Recipe {
    origin: Vec3,
    shape: Shape,
}
#[derive(Clone)]
struct Slot {
    entity: Entity,
    active: Option<Recipe>,
}

// Keep replayable child identities even before a map's first build.
#[derive(Component)]
struct DormantSlots(BTreeMap<Key, Slot>);

fn live_slots(world: &World, owner: Entity) -> Option<&BTreeMap<Key, Slot>> {
    world
        .get::<GridMapColliders3d>(owner)
        .map(|s| &s.slots)
        .or_else(|| world.get::<DormantSlots>(owner).map(|s| &s.0))
}

fn validate_slot(
    world: &World,
    owner: Entity,
    key: Key,
    slot: &Slot,
) -> Result<(), GridColliderError3d> {
    if world.get::<GridCollider3d>(slot.entity) != Some(&GridCollider3d(key))
        || world.get::<ChildOf>(slot.entity).map(ChildOf::parent) != Some(owner)
    {
        return Err(GridColliderError3d::MissingEntity(slot.entity));
    }
    Ok(())
}

/// Runtime state on a map. Retired slots remain addressable across rollback.
#[derive(Component, Clone, Default)]
pub struct GridMapColliders3d {
    slots: BTreeMap<Key, Slot>,
    committed: BTreeMap<Chunk, PublicationToken>,
    pending: BTreeSet<Chunk>,
    proxy_tick: Option<nara_ecs::bevy_ecs::change_detection::Tick>,
}
impl GridMapColliders3d {
    pub fn entity(&self, key: Key) -> Option<Entity> {
        self.slots.get(&key).map(|s| s.entity)
    }
    pub fn committed(&self, chunk: Chunk) -> Option<&PublicationToken> {
        self.committed.get(&chunk)
    }
    pub fn pending(&self) -> &BTreeSet<Chunk> {
        &self.pending
    }

    /// Release disabled slots after all checkpoints referencing them have expired.
    /// Live slots keep their entity IDs. Returns the number of children despawned.
    pub fn prune_retired_slots(world: &mut World, owner: Entity) -> usize {
        let Some(slots) = live_slots(world, owner) else {
            return 0;
        };
        let retired: Vec<_> = slots
            .iter()
            .filter_map(|(&key, slot)| {
                let id = slot.entity;
                (slot.active.is_none()
                    && world.get::<Disabled>(id).is_some()
                    && world.get::<RetiredGridCollider3d>(id).is_some()
                    && world.get::<GridCollider3d>(id) == Some(&GridCollider3d(key))
                    && world.get::<ChildOf>(id).map(ChildOf::parent) == Some(owner))
                .then_some((key, id))
            })
            .collect();
        for &(key, id) in &retired {
            if let Some(mut state) = world.get_mut::<Self>(owner) {
                state.slots.remove(&key);
            } else {
                world.get_mut::<DormantSlots>(owner).unwrap().0.remove(&key);
            }
            world.despawn(id);
        }
        retired.len()
    }

    fn dirty(&self, map: Option<&GridMap3d>, proxies_changed: bool) -> BTreeSet<Chunk> {
        let mut pending = self.pending.clone();
        for &c in self.committed.keys() {
            if map.is_none_or(|m| m.chunk(c).is_none()) {
                pending.insert(c);
            }
        }
        if let Some(map) = map {
            for c in map.occupied_chunks() {
                if proxies_changed
                    || !self
                        .committed
                        .get(&c)
                        .is_some_and(|t| map.is_token_current(t))
                {
                    pending.insert(c);
                }
            }
        }
        pending
    }
}

fn build_shapes(
    products: GridChunkCollisionProducts,
    origin: Vec3,
    backend: PhysicsBackend,
) -> Result<BTreeMap<Key, Recipe>, CollisionError> {
    let mut shapes = BTreeMap::new();
    let mut validation = Vec::new();
    let pose = PhysicsPose3d {
        translation: origin,
        ..PhysicsPose3d::IDENTITY
    };
    let compound_key = products.partition_key(GridColliderClass::ConvexCompound);
    let mesh_key = products.partition_key(GridColliderClass::ConcaveTriMesh);
    let GridChunkCollisionProducts {
        cuboids,
        hulls,
        trimesh,
        ..
    } = products;
    let mut parts = cuboids
        .into_iter()
        .map(|part| {
            (
                PhysicsPose3d {
                    translation: part.center_local,
                    ..PhysicsPose3d::IDENTITY
                },
                Collider3d::cuboid_half(part.half_extents),
            )
        })
        .collect::<Vec<_>>();
    for hull in hulls {
        // Center the vertices before computing mass properties, even for a
        // small wedge at the far end of a large, anisotropic chunk.
        let mut lo = Vec3::INFINITY;
        let mut hi = Vec3::NEG_INFINITY;
        for &p in &hull.points {
            lo = lo.min(p);
            hi = hi.max(p);
        }
        let center = lo + (hi - lo) * 0.5;
        let points = hull.points.into_iter().map(|v| v - center).collect();
        parts.push((
            PhysicsPose3d {
                translation: center,
                ..PhysicsPose3d::IDENTITY
            },
            Collider3d::ConvexHull { points },
        ));
    }
    if let Some(key) = compound_key {
        let compound = CompoundCollider3d::new(parts)?;
        validation.push(stateless::compound_collider(&compound, pose)?);
        shapes.insert(
            key,
            Recipe {
                origin,
                shape: Shape::Compound(compound),
            },
        );
    }
    if let Some(key) = mesh_key {
        let collider = Collider3d::TriMesh {
            vertices: trimesh.vertices.into(),
            indices: trimesh.indices.into(),
        };
        validation.push(stateless::shape_collider(&collider, pose)?);
        shapes.insert(
            key,
            Recipe {
                origin,
                shape: Shape::Mesh(collider),
            },
        );
    }
    // With both solvers compiled, some shape construction is lazy. Force
    // admission on the selected solver while the entire batch is disposable.
    StaticCollisionScene::with_backend(backend, validation)?;
    Ok(shapes)
}

struct Batch {
    pending: BTreeSet<Chunk>,
    tokens: BTreeMap<Chunk, PublicationToken>,
    recipes: BTreeMap<Key, Recipe>,
}
impl Batch {
    fn prepare(
        &mut self,
        world: &World,
        owner: Entity,
        backend: PhysicsBackend,
    ) -> Result<(), GridColliderError3d> {
        if let Some(slots) = live_slots(world, owner) {
            for (&key, slot) in slots {
                validate_slot(world, owner, key, slot)?;
            }
        }
        let Some(map) = world
            .get::<GridMap3d>(owner)
            .filter(|_| world.get::<Disabled>(owner).is_none())
        else {
            return Ok(());
        };
        let empty = GridKitCollisionProxies::default();
        let proxies = world
            .get::<GridKitCollisionProxies>(owner)
            .unwrap_or(&empty);
        for &chunk in &self.pending {
            if map.chunk(chunk).is_none() {
                continue;
            }
            let snapshot = map.snapshot(chunk).map_err(GridColliderError3d::Geometry)?;
            let origin = chunk
                .origin()
                .and_then(|p| map.topology().local_origin(p, map.cell_size()))
                .map(|v| Vec3::from_array(v.map(|x| x as f32)))
                .filter(|v| v.is_finite())
                .ok_or(GridColliderError3d::Geometry(
                    GridMap3dError::CoordinateOverflow,
                ))?;
            let products = synthesize_chunk_collision_with_proxies(&snapshot, proxies)
                .map_err(GridColliderError3d::Geometry)?;
            self.recipes.extend(
                build_shapes(products, origin, backend)
                    .map_err(|e| GridColliderError3d::Collider(chunk, e))?,
            );
            self.tokens.insert(chunk, snapshot.token);
        }
        Ok(())
    }

    fn apply(self, world: &mut World, owner: Entity) {
        let mut state = take_state(world, owner);
        for (key, slot) in &mut state.slots {
            if self.pending.contains(&key.chunk)
                && !self.recipes.contains_key(key)
                && slot.active.take().is_some()
            {
                write_slot(world, slot);
            }
        }
        for (key, recipe) in self.recipes {
            let slot = state.slots.entry(key).or_insert_with(|| Slot {
                entity: world.spawn((ChildOf(owner), GridCollider3d(key))).id(),
                active: None,
            });
            // A halo edit can invalidate a token without changing the shape.
            if slot.active.as_ref() != Some(&recipe) {
                slot.active = Some(recipe);
                write_slot(world, slot);
            }
        }
        for c in self.pending {
            state.committed.remove(&c);
        }
        if let Some(mut map) = world.get_mut::<GridMap3d>(owner) {
            for token in self.tokens.values() {
                map.acknowledge(token, ChunkDirtyDomains::PHYSICS_COLLIDER);
            }
        }
        state.committed.extend(self.tokens);
        state.proxy_tick = world
            .entity(owner)
            .get_ref::<GridKitCollisionProxies>()
            .map(|p| p.last_changed());
        state.pending.clear();
        world.entity_mut(owner).insert(state);
    }
}

fn take_state(world: &mut World, owner: Entity) -> GridMapColliders3d {
    let mut entity = world.entity_mut(owner);
    let mut state = entity.take::<GridMapColliders3d>().unwrap_or_default();
    if let Some(pool) = entity.take::<DormantSlots>() {
        state.slots.extend(pool.0);
    }
    state
}

fn write_slot(world: &mut World, slot: &Slot) {
    let mut child = world.entity_mut(slot.entity);
    let Some(recipe) = &slot.active else {
        child
            .remove::<(RigidBody3d, Collider3d, CompoundCollider3d)>()
            .insert((Disabled, RetiredGridCollider3d));
        return;
    };
    child.remove::<(Disabled, RetiredGridCollider3d)>().insert((
        RigidBody3d::Static,
        Transform::from_translation(recipe.origin),
    ));
    match &recipe.shape {
        Shape::Compound(shape) => {
            child.remove::<Collider3d>().insert(shape.clone());
        }
        Shape::Mesh(shape) => {
            child.remove::<CompoundCollider3d>().insert(shape.clone());
        }
    }
}

// The spatial propagation pass runs later. Compose current ancestors so a first-frame
// reflection, scale change or shear cannot slip through a stale global transform.
fn rigid_frame(world: &World, mut entity: Entity) -> Option<Transform> {
    let mut frame = Affine3A::IDENTITY;
    let mut seen = BTreeSet::new();
    loop {
        let local = world.get::<Transform>(entity).copied().unwrap_or_default();
        if !local.scale.abs_diff_eq(Vec3::ONE, 1e-4) || !local.affine().is_finite() {
            return None;
        }
        frame = local.affine() * frame;
        let Some(parent) = world.get::<ChildOf>(entity) else {
            break;
        };
        if !seen.insert(entity) {
            return None;
        }
        entity = parent.parent();
    }
    let transform = Transform::try_from_affine(frame)?;
    transform
        .scale
        .abs_diff_eq(Vec3::ONE, 1e-4)
        .then_some(transform)
}

/// Exclusive access keeps all tokens current through validation and publication.
pub fn sync_gridmap_colliders(world: &mut World) {
    let Some(physics) = world.get_resource::<PhysicsWorld3d>() else {
        return;
    };
    let backend = physics.backend();
    let mut batches = BTreeMap::new();
    let mut gate = GridMapSimCommitGate3d::default();
    let mut rejected = None;
    let mut maps = world.query_filtered::<(
        Entity,
        Option<Ref<GridMap3d>>,
        Option<&GridMapColliders3d>,
        Option<Ref<GridKitCollisionProxies>>,
        Has<Disabled>,
    ), Or<(With<GridMap3d>, With<GridMapColliders3d>)>>();
    for (owner, map, state, proxies, disabled) in maps.iter(world) {
        let empty = GridMapColliders3d::default();
        let state = state.unwrap_or(&empty);
        let proxies_changed = state.proxy_tick != proxies.map(|p| p.last_changed());
        let active = map.filter(|_| !disabled);
        if active.is_some() && rigid_frame(world, owner).is_none() {
            gate.rejected.insert(owner);
            rejected.get_or_insert((owner, GridColliderError3d::UnsupportedMapTransform));
            continue;
        }
        if !proxies_changed
            && state.pending.is_empty()
            && !world.resource::<GridMapSimCommitGate3d>().rejected(owner)
            && active.as_ref().is_some_and(|m| !m.is_changed())
            && !state.committed.is_empty()
        {
            continue;
        }
        let pending = state.dirty(active.as_deref(), proxies_changed);
        if !pending.is_empty() {
            let mut batch = Batch {
                pending,
                tokens: BTreeMap::new(),
                recipes: BTreeMap::new(),
            };
            if let Err(error) = batch.prepare(world, owner, backend) {
                gate.rejected.insert(owner);
                rejected.get_or_insert((owner, error));
            }
            batches.insert(owner, batch);
        }
    }
    // Nav's provisional decision is the last fallible operation for each owner.
    // No system can observe the interval between it and the ECS writes below.
    #[cfg(feature = "nav")]
    crate::nav::coordinate(world, &mut gate);
    for (owner, batch) in batches {
        if gate.rejected(owner) {
            let mut state = take_state(world, owner);
            state.pending = batch.pending;
            world.entity_mut(owner).insert(state);
        } else {
            batch.apply(world, owner);
        }
    }
    *world.resource_mut::<GridMapSimCommitGate3d>() = gate;
    world.resource_mut::<GridColliderDiagnostics3d>().rejected = rejected;
}

// The host selects solver features directly on the physics dependency. Its
// inherent contact hook takes precedence when compiled. A solver without
// that hook already handles independent cuboid seams natively.
#[allow(
    dead_code,
    reason = "used only when the host omits the optional contact hook"
)]
trait NativeSeams {
    fn enable_compound_seams(&mut self, _: Entity);
}
impl NativeSeams for PhysicsWorld3d {
    fn enable_compound_seams(&mut self, _: Entity) {
        debug_assert_eq!(self.backend(), PhysicsBackend::Baryx);
    }
}

fn enable_committed_seams(
    mut physics: nara_ecs::ResMut<PhysicsWorld3d>,
    changed: nara_ecs::Query<Entity, (With<GridCollider3d>, nara_ecs::Changed<CompoundCollider3d>)>,
) {
    for entity in &changed {
        physics.enable_compound_seams(entity);
    }
}
