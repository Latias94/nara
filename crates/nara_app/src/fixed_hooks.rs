//! Plugin-owned checkpoints for fixed systems whose concrete types cannot be linked by a driver.
use crate::{App, FixedCheckpointError, PluginId};
use nara_ecs::{
    Component, Entity, Resource, World,
    bevy_ecs::{component::Mutable, world::WorldId},
};
use std::{
    any::{Any, TypeId, type_name},
    cell::RefCell,
    collections::{HashMap, btree_map::Entry},
    sync::Arc,
    time::Duration,
};

pub type FixedRestore = Box<dyn Fn(&mut World) + Send + Sync>;

/// Restore all registered component groups in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixedRestorePhase {
    Write,
    Prune,
    Finalize,
}

/// Read-only restore preflight executed before `restore_fixed_timeline` mutates world state.
pub type FixedRestorePreflight =
    Box<dyn Fn(&World) -> Result<(), FixedCheckpointError> + Send + Sync>;

/// Captured restore hooks for one `FixedCheckpoint` group.
pub struct FixedCapturedComponents {
    pub preflight: Option<FixedRestorePreflight>,
    pub restore: FixedComponentRestore,
}

/// The entity slice contains owners that were fixed just before restoration and absent from
/// the checkpoint's fixed scope. This stays stable even when restoring clock inputs.
pub type FixedComponentRestore = Box<
    dyn Fn(&mut World, FixedRestorePhase, &[Entity]) -> Result<(), FixedCheckpointError>
        + Send
        + Sync,
>;

/// Registers native clones, a simulation scope and a canonical encoding together.
/// The snapshot must not own irreversible presentation resources.
pub trait FixedCheckpoint: Component<Mutability = Mutable> + Clone {
    const KEY: &'static str;
    fn fixed(&self) -> bool {
        true
    }
    /// Selects fixed ownership when it depends on other components or resources.
    fn fixed_in_world(&self, _world: &World, _owner: Entity) -> bool {
        self.fixed()
    }
    fn related(&self, _world: &World, _owner: Entity, _entities: &mut Vec<Entity>) {}
    fn encode(&self, world: &World, owner: Entity, out: &mut FixedBytes<'_>);
    /// Compare the fields owned by fixed simulation. Equal values retain their change ticks.
    /// Keep this projection in sync with restore and normalize signed zero as in FixedBytes.
    fn same_fixed_state(&self, saved: &Self) -> bool;

    /// Merge only simulation-owned state for components shared with presentation clocks.
    fn restore(&mut self, saved: &Self) {
        self.clone_from(saved);
    }
    /// Rebuild a removed component without bringing back deleted presentation state.
    fn restore_missing(&self) -> Option<Self> {
        Some(self.clone())
    }
    /// Return true to retain a host-owned remainder on a component added after capture.
    fn prune(&mut self) -> bool {
        false
    }
    fn capture_related(_world: &World, _owners: &[Entity]) -> FixedRestore {
        Box::new(|_| {})
    }
    /// Captures related state that needs to participate in the component restore phases.
    fn capture_related_restore(world: &World, owners: &[Entity]) -> FixedComponentRestore {
        let related = Self::capture_related(world, owners);
        Box::new(move |world, phase, _| {
            if phase == FixedRestorePhase::Write {
                related(world);
            }
            Ok(())
        })
    }
    /// Captures components that must be restored as a group. The default restores the
    /// registered component alongside its related state.
    fn capture_components(world: &World, owners: &[Entity]) -> FixedComponentRestore {
        capture_components::<Self>(world, owners)
    }
    /// Fallible capture with an optional read-only restore preflight executed before
    /// `restore_fixed_timeline` mutates world state.
    fn try_capture_components(
        world: &World,
        owners: &[Entity],
    ) -> Result<FixedCapturedComponents, FixedCheckpointError> {
        Ok(FixedCapturedComponents {
            preflight: None,
            restore: Self::capture_components(world, owners),
        })
    }
    fn encode_shared(_world: &World, _out: &mut FixedBytes<'_>) {}
}

/// Resource-owned simulation state. Capture only reversible state and keep its digest
/// projection in sync with restore. All groups share one key namespace and phase order.
pub trait FixedResourceCheckpoint: Resource {
    const KEY: &'static str;
    /// Returns true when the resource is a legal optional checkpoint.
    fn optional() -> bool {
        false
    }
    /// Reset host projections when restoring a snapshot taken without this resource.
    fn restored_absence(_world: &mut World) {}
    fn capture(&self, world: &World) -> Result<FixedCapturedResource, FixedCheckpointError>;
    fn encode(&self, world: &World, out: &mut FixedBytes<'_>);
    /// Include entity references that need stable simulation ordinals during encoding.
    fn related(&self, _world: &World, _entities: &mut Vec<Entity>) {}
}

pub type FixedResourceRestore =
    Box<dyn Fn(&mut World, FixedRestorePhase) -> Result<(), FixedCheckpointError> + Send + Sync>;

/// The read-only resource compatibility check runs before Write and again
/// after all descriptors finish Finalize.
pub struct FixedCapturedResource {
    pub preflight: Option<FixedRestorePreflight>,
    pub restore: FixedResourceRestore,
}

/// Process-local identity for one immutable asset revision. Never serialized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AssetDigestKey {
    kind: TypeId,
    id: u64,
    revision: u64,
}

impl AssetDigestKey {
    pub fn new<T: 'static>(id: u64, revision: u64) -> Self {
        Self {
            kind: TypeId::of::<T>(),
            id,
            revision,
        }
    }
}

/// Length-framed little-endian input to the driver's simulation digest. Entity references
/// use the driver's stable simulation ordinals rather than allocator slots.
pub struct FixedBytes<'a> {
    bytes: Vec<u8>,
    assets: HashMap<AssetDigestKey, Vec<u8>>,
    error: Option<FixedDigestError>,
    ordinal: &'a dyn Fn(Entity) -> Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum FixedDigestError {
    #[error("fixed checkpoint values must be finite")]
    NonFinite,
    #[error("could not encode fixed checkpoint data: {0}")]
    Encoding(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl<'a> FixedBytes<'a> {
    pub fn new(ordinal: &'a dyn Fn(Entity) -> Option<u64>) -> Self {
        Self {
            bytes: Vec::new(),
            assets: HashMap::new(),
            error: None,
            ordinal,
        }
    }
    pub fn try_finish(self) -> Result<Vec<u8>, FixedDigestError> {
        self.error.map_or(Ok(self.bytes), Err)
    }
    /// Borrows the bytes written so far. Validate the complete stream with `Self::try_finish`.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    /// Returns the raw accumulated bytes. Use `try_finish` to validate digest input.
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
    pub fn bytes(&mut self, b: &[u8]) {
        self.len_prefix(b.len());
        self.bytes.extend_from_slice(b);
    }
    pub fn encoded_bytes(
        &mut self,
        encoded: Result<Vec<u8>, impl std::error::Error + Send + Sync + 'static>,
    ) {
        match encoded {
            Ok(bytes) => self.bytes(&bytes),
            Err(error) => self.fail(FixedDigestError::Encoding(Box::new(error))),
        }
    }
    pub fn fail(&mut self, error: FixedDigestError) {
        self.error.get_or_insert(error);
    }
    /// Reuse the exact framed output within this digest, including nested asset references.
    /// The encoder must depend only on the asset and the immutable world for this digest.
    pub fn cached_asset_bytes(&mut self, key: AssetDigestKey, encode: impl FnOnce(&mut Self)) {
        if let Some(bytes) = self.assets.get(&key) {
            self.bytes.extend_from_slice(bytes);
            return;
        }
        let start = self.bytes.len();
        encode(self);
        if self.error.is_none() {
            self.assets.insert(key, self.bytes[start..].to_vec());
        }
    }

    /// Encode a sortable entry using this digest's ordinal map and asset cache.
    pub fn entry_bytes(&mut self, encode: impl FnOnce(&mut Self)) -> Vec<u8> {
        let start = self.bytes.len();
        encode(self);
        self.bytes.split_off(start)
    }
    pub fn text(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    pub fn flag(&mut self, b: bool) {
        self.tag(u8::from(b));
    }
    pub fn tag(&mut self, v: u8) {
        self.bytes.push(v);
    }
    pub fn u64(&mut self, v: u64) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }
    pub fn len_prefix(&mut self, v: usize) {
        self.u64(v as u64);
    }
    pub fn f32(&mut self, v: f32) {
        if !v.is_finite() {
            self.fail(FixedDigestError::NonFinite);
        }
        self.bytes.extend_from_slice(&(v + 0.0).to_le_bytes());
    }
    pub fn floats(&mut self, values: impl IntoIterator<Item = f32>) {
        for v in values {
            self.f32(v);
        }
    }
    /// Encodes a quaternion (`[x, y, z, w]`) in a sign-invariant canonical hemisphere with signed
    /// zeros normalized to `+0.0`, so `q` and `-q` hash identically.
    pub fn quat(&mut self, xyzw: [f32; 4]) {
        if !xyzw.iter().all(|c| c.is_finite()) {
            self.fail(FixedDigestError::NonFinite);
            return;
        }
        let mut comps = [xyzw[0] + 0.0, xyzw[1] + 0.0, xyzw[2] + 0.0, xyzw[3] + 0.0];
        let flip = [comps[3], comps[2], comps[1], comps[0]]
            .into_iter()
            .find(|&c| c != 0.0)
            .is_some_and(|c| c < 0.0);
        if flip {
            for c in &mut comps {
                *c = -*c + 0.0;
            }
        }
        self.floats(comps);
    }
    pub fn f64(&mut self, v: f64) {
        if !v.is_finite() {
            self.fail(FixedDigestError::NonFinite);
        }
        self.bytes.extend_from_slice(&(v + 0.0).to_le_bytes());
    }
    pub fn duration(&mut self, d: Duration) {
        self.u64(d.as_secs());
        self.u64(d.subsec_nanos().into());
    }
    pub fn entity(&mut self, e: Entity) {
        self.u64(self.order(e));
    }
    pub fn order(&self, e: Entity) -> u64 {
        (self.ordinal)(e).unwrap_or(u64::MAX)
    }
    pub fn option<T>(&mut self, v: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.flag(v.is_some());
        if let Some(v) = v {
            write(self, v);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointRegistrationError {
    #[error("fixed checkpoint key {key} is registered as {existing:?}, attempted {attempted:?}")]
    DescriptorKindConflict {
        key: &'static str,
        existing: DescriptorKind,
        attempted: DescriptorKind,
    },
    #[error("fixed checkpoint key {key} already belongs to {existing:?}, attempted {attempted:?}")]
    KeyConflict {
        key: &'static str,
        existing: TypeId,
        attempted: TypeId,
    },
    #[error("cannot register fixed checkpoint coverage for uninstalled plugin {plugin}")]
    PluginNotInstalled { plugin: PluginId },
    #[error("plugin {active} cannot register fixed checkpoint coverage for plugin {attempted}")]
    WrongPluginContext {
        active: PluginId,
        attempted: PluginId,
    },
    #[error(
        "fixed checkpoint key {key} is already registered without plugin ownership ({existing:?}) and cannot be claimed by {attempted}"
    )]
    CheckpointOwnerConflict {
        key: &'static str,
        existing: Option<PluginId>,
        attempted: PluginId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorKind {
    Component,
    Resource,
    PresentationResource,
}

pub(crate) struct FixedCheckpointDescriptor {
    type_id: TypeId,
    pub(super) key: &'static str,
    kind: DescriptorKind,
    owner: Option<PluginId>,
    pub(super) capture: fn(&World) -> Result<FixedComponentSnapshot, FixedCheckpointError>,
    entities: fn(&World, &mut Vec<Entity>),
    encode: fn(&World, &[Entity], &mut FixedBytes<'_>),
}

type FixedRestoreVerification =
    Box<dyn Fn(&World, &FixedComponentSnapshot) -> Result<(), FixedCheckpointError> + Send + Sync>;

pub(super) struct FixedComponentSnapshot {
    pub(super) component_name: &'static str,
    pub(super) preflight: Option<FixedRestorePreflight>,
    pub(super) restore: FixedComponentRestore,
    owners: Vec<Entity>,
    collect_extra: fn(&World, &[Entity]) -> Vec<Entity>,
    verify_restored: FixedRestoreVerification,
}

impl FixedComponentSnapshot {
    pub(super) fn preflight(&self, world: &World) -> Result<(), FixedCheckpointError> {
        if let Some(check) = &self.preflight {
            check(world)?;
        }
        Ok(())
    }

    pub(super) fn extra_owners(&self, world: &World) -> Vec<Entity> {
        (self.collect_extra)(world, &self.owners)
    }

    pub(super) fn verify(&self, world: &World) -> Result<(), FixedCheckpointError> {
        if let Some(entity) = self.first_despawned_owner(world) {
            return Err(FixedCheckpointError::DespawnedEntity {
                entity,
                component: self.component_name,
            });
        }
        (self.verify_restored)(world, self)?;
        if let Some(&entity) = self.extra_owners(world).first() {
            return Err(FixedCheckpointError::ComponentRestoreMismatch {
                entity,
                component: self.component_name,
            });
        }
        Ok(())
    }

    pub(super) fn first_despawned_owner(&self, world: &World) -> Option<Entity> {
        self.owners
            .iter()
            .copied()
            .find(|&entity| !world.entities().contains_spawned(entity))
    }
}

fn owners<T: FixedCheckpoint>(world: &World) -> impl Iterator<Item = (Entity, &T)> {
    let id = world.component_id::<T>();
    world
        .archetypes()
        .iter()
        .filter(move |a| id.is_some_and(|id| a.contains(id)))
        .flat_map(|a| a.entities())
        .filter_map(|row| {
            let value = world.get::<T>(row.id())?;
            value
                .fixed_in_world(world, row.id())
                .then_some((row.id(), value))
        })
}

type SavedRows<T> = Arc<[(Entity, T)]>;

// Public capture hooks receive only a world and owner IDs. Share the immutable
// verification rows with the standard restore helper for this synchronous call.
// Custom projections and calls on other worlds retain their own capture semantics.
thread_local! {
    static CAPTURE_ROWS: RefCell<Option<Box<dyn Any>>> = const { RefCell::new(None) };
}

struct CaptureScope(Option<Box<dyn Any>>);

impl Drop for CaptureScope {
    fn drop(&mut self) {
        CAPTURE_ROWS.set(self.0.take());
    }
}

fn capture<T: FixedCheckpoint>(
    world: &World,
) -> Result<FixedComponentSnapshot, FixedCheckpointError> {
    let mut saved: Vec<_> = owners::<T>(world).map(|(entity, _)| entity).collect();
    saved.sort_unstable();
    let expected: SavedRows<T> = saved
        .iter()
        .map(|&entity| {
            (
                entity,
                world
                    .get::<T>(entity)
                    .expect("captured fixed owner")
                    .clone(),
            )
        })
        .collect();
    let captured = {
        let rows = Box::new((world.id(), Arc::clone(&expected)));
        let _scope = CaptureScope(CAPTURE_ROWS.replace(Some(rows)));
        T::try_capture_components(world, &saved)?
    };
    Ok(FixedComponentSnapshot {
        component_name: type_name::<T>(),
        preflight: captured.preflight,
        restore: captured.restore,
        owners: saved,
        verify_restored: Box::new(move |world, _| {
            for (entity, saved) in expected.iter() {
                let valid = match world.get::<T>(*entity) {
                    Some(value) => {
                        value.fixed_in_world(world, *entity) && value.same_fixed_state(saved)
                    }
                    None => saved.restore_missing().is_none(),
                };
                if !valid {
                    return Err(FixedCheckpointError::ComponentRestoreMismatch {
                        entity: *entity,
                        component: type_name::<T>(),
                    });
                }
            }
            Ok(())
        }),
        collect_extra: |world, saved| {
            let mut extra: Vec<_> = owners::<T>(world)
                .filter_map(|(entity, _)| saved.binary_search(&entity).is_err().then_some(entity))
                .collect();
            extra.sort_unstable();
            extra
        },
    })
}

fn capture_components<T: FixedCheckpoint>(
    world: &World,
    owners: &[Entity],
) -> FixedComponentRestore {
    capture_fixed_components_with_related::<T>(
        world,
        owners,
        T::capture_related_restore(world, owners),
    )
}

/// Captures `T`'s owned component rows together with a caller-supplied related restore hook.
pub fn capture_fixed_components_with_related<T: FixedCheckpoint>(
    world: &World,
    owners: &[Entity],
    related: FixedComponentRestore,
) -> FixedComponentRestore {
    let rows = CAPTURE_ROWS
        .with_borrow(|active| {
            let (id, rows) = active.as_ref()?.downcast_ref::<(WorldId, SavedRows<T>)>()?;
            (*id == world.id() && rows.iter().map(|(entity, _)| entity).eq(owners))
                .then(|| Arc::clone(rows))
        })
        .unwrap_or_else(|| {
            // Standalone callers may provide unsorted or repeated IDs.
            let mut ids = owners.to_vec();
            ids.sort_unstable();
            ids.dedup();
            ids.into_iter()
                .filter_map(|entity| Some((entity, world.get::<T>(entity)?.clone())))
                .collect()
        });
    Box::new(move |world, phase, extra_owners| {
        match phase {
            FixedRestorePhase::Write => {
                for &(entity, ref saved) in rows.iter() {
                    if let Some(current) = world.get::<T>(entity) {
                        if !current.same_fixed_state(saved)
                            && let Some(mut current) = world.get_mut::<T>(entity)
                        {
                            current.restore(saved);
                        }
                    } else if let Ok(mut row) = world.get_entity_mut(entity)
                        && let Some(restored) = saved.restore_missing()
                    {
                        row.insert(restored);
                    }
                }
            }
            FixedRestorePhase::Prune => {
                // Collect after the write phase to include Bevy's implicit insertions.
                let mut extra: Vec<_> = self::owners::<T>(world)
                    .filter_map(|(entity, _)| {
                        rows.binary_search_by_key(&entity, |row| row.0)
                            .is_err()
                            .then_some(entity)
                    })
                    .collect();
                extra.sort_unstable();
                for entity in extra {
                    if let Some(mut value) = world.get_mut::<T>(entity)
                        && !value.prune()
                    {
                        world.entity_mut(entity).remove::<T>();
                    }
                }
            }
            FixedRestorePhase::Finalize => {}
        }
        related(world, phase, extra_owners)
    })
}
impl FixedCheckpointDescriptor {
    fn component<T: FixedCheckpoint>(owner: Option<PluginId>) -> Self {
        FixedCheckpointDescriptor {
            type_id: TypeId::of::<T>(),
            key: T::KEY,
            kind: DescriptorKind::Component,
            owner,
            capture: capture::<T>,
            entities: |world, out| {
                for (e, v) in owners::<T>(world) {
                    out.push(e);
                    v.related(world, e, out);
                }
            },
            encode: |world, entities, out| {
                for &e in entities {
                    if let Some(v) = world.get::<T>(e).filter(|v| v.fixed_in_world(world, e)) {
                        out.flag(true);
                        out.entity(e);
                        v.encode(world, e, out);
                    }
                }
                out.flag(false);
                T::encode_shared(world, out);
            },
        }
    }

    fn resource<R: FixedResourceCheckpoint>(owner: Option<PluginId>) -> Self {
        fn verify_presence<R: FixedResourceCheckpoint>(present: bool) -> FixedRestoreVerification {
            Box::new(move |world, snapshot| {
                if world.contains_resource::<R>() != present {
                    return Err(FixedCheckpointError::ResourceRestoreMismatch {
                        resource: R::KEY,
                        reason: "resource presence changed during restore",
                    });
                }
                snapshot.preflight(world)
            })
        }
        fn missing<R: FixedResourceCheckpoint>() -> FixedCheckpointError {
            FixedCheckpointError::ResourceCaptureFailed {
                resource: R::KEY,
                reason: "missing resource",
            }
        }
        Self {
            type_id: TypeId::of::<R>(),
            key: R::KEY,
            kind: DescriptorKind::Resource,
            owner,
            capture: |world| {
                let Some(resource) = world.get_resource::<R>() else {
                    if !R::optional() {
                        return Err(missing::<R>());
                    }
                    return Ok(FixedComponentSnapshot {
                        component_name: type_name::<R>(),
                        owners: Vec::new(),
                        collect_extra: |_, _| Vec::new(),
                        verify_restored: verify_presence::<R>(false),
                        preflight: None,
                        restore: Box::new(|world, phase, _| {
                            if phase == FixedRestorePhase::Write {
                                world.remove_resource::<R>();
                                R::restored_absence(world);
                            }
                            Ok(())
                        }),
                    });
                };
                let mut captured = resource.capture(world)?;
                if R::optional() {
                    let validate = captured.preflight.take();
                    captured.preflight = Some(Box::new(move |world| {
                        if !world.contains_resource::<R>() {
                            return Err(FixedCheckpointError::ResourceRestoreMismatch {
                                resource: R::KEY,
                                reason: "missing resource captured as present",
                            });
                        }
                        validate.as_ref().map_or(Ok(()), |check| check(world))
                    }));
                }
                Ok(FixedComponentSnapshot {
                    component_name: type_name::<R>(),
                    owners: Vec::new(),
                    collect_extra: |_, _| Vec::new(),
                    verify_restored: verify_presence::<R>(true),
                    preflight: captured.preflight,
                    restore: Box::new(move |world, phase, _| (captured.restore)(world, phase)),
                })
            },
            entities: |world, entities| {
                if let Some(resource) = world.get_resource::<R>() {
                    resource.related(world, entities);
                }
            },
            encode: |world, _, out| {
                // Preserve the empty owner list framing used by shared component state.
                out.flag(false);
                let resource = world.get_resource::<R>();
                if R::optional() {
                    out.option(resource, |out, value| value.encode(world, out));
                } else if let Some(value) = resource {
                    value.encode(world, out);
                } else {
                    out.fail(FixedDigestError::Encoding(Box::new(missing::<R>())));
                }
            },
        }
    }
}

impl App {
    /// Install a checkpoint owned by `plugin` and attest that it covers the plugin's fixed state.
    /// The plugin must already be installed; inside a plugin hook, a plugin may only register
    /// coverage for itself; and a checkpoint key cannot be claimed by two different owners or
    /// hijacked from an unowned registration.
    pub fn register_fixed_checkpoint_for_plugin<T: FixedCheckpoint>(
        &mut self,
        plugin: PluginId,
    ) -> Result<&mut Self, CheckpointRegistrationError> {
        self.register_checkpoint(FixedCheckpointDescriptor::component::<T>(Some(plugin)))
    }

    /// Install capture, scope and digest hooks together. Repeating the same type is a no-op.
    pub fn register_fixed_checkpoint<T: FixedCheckpoint>(
        &mut self,
    ) -> Result<&mut Self, CheckpointRegistrationError> {
        self.register_checkpoint(FixedCheckpointDescriptor::component::<T>(None))
    }

    /// Register resource capture and digest hooks without claiming plugin coverage.
    pub fn register_resource_checkpoint<R: FixedResourceCheckpoint>(
        &mut self,
    ) -> Result<&mut Self, CheckpointRegistrationError> {
        self.register_checkpoint(FixedCheckpointDescriptor::resource::<R>(None))
    }

    /// Register a resource group and attest that it covers the plugin's fixed state.
    pub fn register_plugin_resource_checkpoint<R: FixedResourceCheckpoint>(
        &mut self,
        plugin: PluginId,
    ) -> Result<&mut Self, CheckpointRegistrationError> {
        self.register_checkpoint(FixedCheckpointDescriptor::resource::<R>(Some(plugin)))
    }

    /// Capture local presentation state for same-world restores only. This cannot attest
    /// simulation coverage and contributes no keys, entities or bytes to peer digests.
    pub fn register_presentation_resource_checkpoint<R: FixedResourceCheckpoint>(
        &mut self,
    ) -> Result<&mut Self, CheckpointRegistrationError> {
        let mut descriptor = FixedCheckpointDescriptor::resource::<R>(None);
        descriptor.kind = DescriptorKind::PresentationResource;
        self.register_checkpoint(descriptor)
    }

    pub(super) fn simulation_checkpoints(
        &self,
    ) -> impl Iterator<Item = &FixedCheckpointDescriptor> {
        self.fixed_checkpoints
            .values()
            .filter(|descriptor| descriptor.kind != DescriptorKind::PresentationResource)
    }

    fn register_checkpoint(
        &mut self,
        descriptor: FixedCheckpointDescriptor,
    ) -> Result<&mut Self, CheckpointRegistrationError> {
        let owner = descriptor.owner;
        if let Some(plugin) = owner {
            if !self.has_plugin(plugin) {
                return Err(CheckpointRegistrationError::PluginNotInstalled { plugin });
            }
            if let Some(active) = self.active_plugin_hook
                && active != plugin
            {
                return Err(CheckpointRegistrationError::WrongPluginContext {
                    active,
                    attempted: plugin,
                });
            }
        }
        let key = descriptor.key;
        match self.fixed_checkpoints.entry(key) {
            Entry::Occupied(entry) => {
                let existing = entry.get();
                if existing.kind != descriptor.kind {
                    return Err(CheckpointRegistrationError::DescriptorKindConflict {
                        key,
                        existing: existing.kind,
                        attempted: descriptor.kind,
                    });
                }
                if existing.type_id != descriptor.type_id {
                    return Err(CheckpointRegistrationError::KeyConflict {
                        key,
                        existing: existing.type_id,
                        attempted: descriptor.type_id,
                    });
                }
                if let Some(plugin) = owner
                    && existing.owner != owner
                {
                    return Err(CheckpointRegistrationError::CheckpointOwnerConflict {
                        key,
                        existing: existing.owner,
                        attempted: plugin,
                    });
                }
            }
            Entry::Vacant(slot) => {
                slot.insert(descriptor);
                self.fixed_registration_generation += 1;
                self.bump_configuration();
            }
        }
        if let Some(plugin) = owner
            && self.covered_checkpointable_plugins.insert(plugin)
        {
            self.bump_configuration();
        }
        Ok(self)
    }

    pub fn fixed_checkpoint_entities(&self, entities: &mut Vec<Entity>) {
        for hooks in self.simulation_checkpoints() {
            (hooks.entities)(&self.world, entities);
        }
    }
    pub fn encode_fixed_checkpoints(&self, ordered: &[Entity], out: &mut FixedBytes<'_>) {
        self.write_fixed_checkpoints::<false>(ordered, out, |_, _| {});
    }

    /// Visits each simulation descriptor's newly written bytes, including its framed key.
    /// All descriptors share the same ordinal map and asset cache. Validate the stream with
    /// `FixedBytes::try_finish` before using the digest input.
    pub fn encode_fixed_checkpoints_with_leaves(
        &self,
        ordered: &[Entity],
        out: &mut FixedBytes<'_>,
        on_leaf: impl FnMut(&'static str, &[u8]),
    ) {
        self.write_fixed_checkpoints::<true>(ordered, out, on_leaf);
    }

    fn write_fixed_checkpoints<const LEAVES: bool>(
        &self,
        ordered: &[Entity],
        out: &mut FixedBytes<'_>,
        mut on_leaf: impl FnMut(&'static str, &[u8]),
    ) {
        for hooks in self.simulation_checkpoints() {
            let start = if LEAVES { out.as_bytes().len() } else { 0 };
            out.text(hooks.key);
            (hooks.encode)(&self.world, ordered, out);
            if LEAVES {
                on_leaf(hooks.key, &out.as_bytes()[start..]);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/fixed_hooks.rs"]
mod tests;
