use std::collections::{BTreeMap, BTreeSet};

use nara_core::{Affine3A, AssetId, EntityUuid, Quat, Vec3};
use nara_ecs::{Children, Component, Entity, Mut, Resource, World};
use nara_scene_data::{PersistentPlacementId, RegionId};
use thiserror::Error;

use crate::{
    SceneActivationKey, SceneInstanceId, SceneLoadState, SceneManager, WorldOriginOffset3d,
    spatial::{GlobalTransform, OriginExempt, SpatialAffineOverride, Transform, hierarchy_into},
};

mod codec;
mod coordinates;
mod mutation;
mod ownership;
mod query;
mod reconcile;
mod restoration;
mod snapshot;
#[cfg(test)]
mod tests;

pub use query::ChunkLookup;
pub use reconcile::ReconcileChunkReport;
pub use snapshot::{
    ChunkEntityStateSnapshot, ChunkStateSnapshot, PartitionLedgerError, PartitionLedgerSnapshot,
};
use snapshot::{MIN_INBOUND_BYTES, add_payload_bytes, measure_state_map};

pub(crate) use coordinates::extract_local_origin_pose;
pub use coordinates::{ChunkCoord2d, WorldPoint3d};
use mutation::LedgerUsage;
use ownership::migration_bytes;
pub(crate) use restoration::PlacementRestore;

const LEDGER_MAGIC: &[u8; 4] = b"NPL1";
const MAX_CROSSED_CHUNKS: i64 = 65_536;
const MAX_LEDGER_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_LEDGER_CHUNKS: usize = 1_048_576;
const MAX_ENTITIES_PER_CHUNK: usize = 262_144;
const MAX_TOTAL_ENTITIES: usize = 4_194_304;
const MAX_STATE_PAIRS_PER_ENTITY: usize = 4_096;
const MAX_STRING_BYTES: usize = 65_536;

#[cfg(feature = "serde")]
mod quat_serde {
    use nara_core::Quat;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct RawQuat {
        x: f32,
        y: f32,
        z: f32,
        w: f32,
    }

    pub fn serialize<S: Serializer>(q: &Quat, serializer: S) -> Result<S::Ok, S::Error> {
        RawQuat {
            x: q.x,
            y: q.y,
            z: q.z,
            w: q.w,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Quat, D::Error> {
        let raw = RawQuat::deserialize(deserializer)?;
        Ok(Quat::from_xyzw(raw.x, raw.y, raw.z, raw.w))
    }
}

#[cfg(feature = "serde")]
mod vec3_serde {
    use nara_core::Vec3;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct RawVec3 {
        x: f32,
        y: f32,
        z: f32,
    }

    pub fn serialize<S: Serializer>(v: &Vec3, serializer: S) -> Result<S::Ok, S::Error> {
        RawVec3 {
            x: v.x,
            y: v.y,
            z: v.z,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec3, D::Error> {
        let raw = RawVec3::deserialize(deserializer)?;
        Ok(Vec3::new(raw.x, raw.y, raw.z))
    }
}

/// Orthogonal key-value gameplay state retained for mutated or migrated persistent entities.
#[derive(Clone, Debug, Default, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PersistedEntityState {
    pub revision: u64,
    pub state: BTreeMap<String, String>,
}

/// Current persistent owner of a migrated entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OwnershipTarget {
    #[schema(discriminant = 0)]
    Region(RegionId),
    #[schema(discriminant = 1)]
    PersistentWorld,
}

/// Persisted cross-chunk entity state retained in the entity's home region across unload/reload
/// and save/load cycles.
#[derive(Clone, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ChunkEntityState {
    /// Entity was permanently consumed or despawned and must be suppressed before spawn on reload.
    #[schema(discriminant = 0)]
    Despawned,
    /// Entity remains owned by its home region with persisted key-value state and revision.
    #[schema(discriminant = 1)]
    Mutated {
        revision: u64,
        state: BTreeMap<String, String>,
    },
    /// Entity migrated out of its home region; authored row is suppressed on reload and restored
    /// from the durable [`MigratedInboundRecord`] stored on `destination`.
    #[schema(discriminant = 2)]
    Migrated { destination: OwnershipTarget },
}

/// Durable inbound record stored on a destination region (or `PersistentWorld`) so cross-region
/// migrations (`A -> B -> C`, return to `A`, destination-unloads-first, save-while-both-unloaded,
/// and any reload order) restore the entity once with its exact pose and gameplay state.
#[derive(Clone, Debug, PartialEq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MigratedInboundRecord {
    pub placement: PersistentPlacementId,
    pub template_scene: AssetId,
    pub template_entity: EntityUuid,
    pub absolute_translation: WorldPoint3d,
    #[cfg_attr(feature = "serde", serde(with = "quat_serde"))]
    pub rotation: Quat,
    #[cfg_attr(feature = "serde", serde(with = "vec3_serde"))]
    pub scale: Vec3,
    pub persisted_state: Option<PersistedEntityState>,
}

impl MigratedInboundRecord {
    #[must_use]
    pub fn local_transform(&self, origin: WorldOriginOffset3d, exempt: bool) -> Transform {
        let translation = if exempt {
            Vec3::new(
                self.absolute_translation.x as f32,
                self.absolute_translation.y as f32,
                self.absolute_translation.z as f32,
            )
        } else {
            origin.world_f64_to_local(self.absolute_translation.to_array())
        };
        let length = self.rotation.length_squared();
        let rotation = if length.is_finite() && length > 0.0 {
            self.rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        Transform {
            translation,
            rotation,
            scale: self.scale,
        }
    }

    pub(crate) fn checked_local_transform(
        &self,
        origin: WorldOriginOffset3d,
        exempt: bool,
    ) -> Result<Transform, PartitionLedgerError> {
        let pose = self.local_transform(origin, exempt);
        if !self.has_valid_pose() || !pose.translation.is_finite() {
            return Err(PartitionLedgerError::InvalidPose);
        }
        Ok(pose)
    }

    #[must_use]
    pub fn has_valid_pose(&self) -> bool {
        self.absolute_translation.is_finite()
            && self.rotation.is_finite()
            && (self.rotation.length_squared() - 1.0).abs() <= 1e-3
            && self.scale.is_finite()
    }
}

/// Immutable home placement identity attached to live partition entities.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PersistentPlacement(pub PersistentPlacementId);

/// Marker attached to entities owned by `PersistentWorld` (never despawned on chunk unload).
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PersistentWorldMember {
    pub placement: PersistentPlacementId,
}

/// Opt-in marker enabling automatic cross-region migration before partition unload evaluation.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartitionTrackedEntity {
    /// When `true`, if the entity leaves its current region while the destination region is not
    /// yet `Ready`, migrate it to `PersistentWorld` instead of risking unload with the old region.
    pub fallback_to_persistent_world: bool,
}

/// Component attached to live partition entities whose mutated state was recorded or restored.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct ChunkEntityPersistedState {
    pub chunk: ChunkCoord2d,
    pub region: RegionId,
    pub entity: EntityUuid,
    pub revision: u64,
    pub state: BTreeMap<String, String>,
}

/// Context passed to registered [`PartitionEntityStateAppliers`] during pre-`Ready` atomic publish.
#[derive(Clone, Copy, Debug)]
pub struct PartitionApplyContext<'a> {
    pub region: RegionId,
    pub placement: PersistentPlacementId,
    pub instance: SceneInstanceId,
    pub revision: u64,
    pub state: &'a BTreeMap<String, String>,
}

/// Fallible applier callback invoked pre-`Ready` for every entity carrying persisted state.
pub type PartitionStateApplierFn =
    Box<dyn Fn(&mut World, Entity, &PartitionApplyContext<'_>) -> Result<(), String> + Send + Sync>;

/// Registry of fallible typed state appliers invoked atomically BEFORE `SceneLoadState::Ready`
/// so restored entities never experience a 1-frame uninitialized pop-in.
#[derive(Default, Resource)]
pub struct PartitionEntityStateAppliers {
    appliers: BTreeMap<String, PartitionStateApplierFn>,
}

impl PartitionEntityStateAppliers {
    pub fn register(
        &mut self,
        name: impl Into<String>,
        applier: impl Fn(&mut World, Entity, &PartitionApplyContext<'_>) -> Result<(), String>
        + Send
        + Sync
        + 'static,
    ) {
        self.appliers.insert(name.into(), Box::new(applier));
    }

    pub fn register_component<T: Component<Mutability = nara_ecs::bevy_ecs::component::Mutable>>(
        &mut self,
        name: impl Into<String>,
        applier: impl Fn(&mut T, &PartitionApplyContext<'_>) -> Result<(), String>
        + Send
        + Sync
        + 'static,
    ) {
        self.register(name, move |world, entity, ctx| {
            if let Some(mut component) = world.get_mut::<T>(entity) {
                applier(&mut component, ctx)?;
            }
            Ok(())
        });
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        self.appliers.remove(name).is_some()
    }

    pub(crate) fn apply_for_entity(
        world: &mut World,
        entity: Entity,
        ctx: &PartitionApplyContext<'_>,
    ) -> Result<(), String> {
        if !world.contains_resource::<Self>() {
            return Ok(());
        }
        world.resource_scope(|world, registry: Mut<Self>| {
            for applier in registry.appliers.values() {
                applier(world, entity, ctx)?;
            }
            Ok(())
        })
    }
}

/// Live ECS entity binding for a unique [`PersistentPlacementId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActivePlacement {
    pub owner: OwnershipTarget,
    pub instance: Option<SceneInstanceId>,
    pub generation: u64,
    pub entity: Entity,
}

#[derive(Default)]
struct RegionLedgerRecord {
    last_generation: u64,
    visit_count: u64,
    active_instance: Option<(SceneInstanceId, u64)>,
    live_entities: BTreeMap<EntityUuid, Entity>,
    persisted_entities: BTreeMap<EntityUuid, ChunkEntityState>,
    inbound_entities: BTreeMap<PersistentPlacementId, MigratedInboundRecord>,
}

impl ActivePlacement {
    fn belongs_to(&self, region: RegionId, instance: SceneInstanceId, generation: u64) -> bool {
        self.owner == OwnershipTarget::Region(region)
            && self.instance == Some(instance)
            && self.generation == generation
    }
}

// A replacement resource can have the same numeric revision as the previous save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LedgerStamp(u64, u64);
impl LedgerStamp {
    pub(crate) fn identity(self) -> u64 {
        self.0
    }
}
struct LedgerIdentity(u64);
impl Default for LedgerIdentity {
    fn default() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Per-region 3D entity identity tracker, pre-`Ready` state restoration ledger, and durable
/// cross-region ownership registry.
#[derive(Default, Resource)]
pub struct PartitionChunkLedger {
    identity: LedgerIdentity,
    usage: LedgerUsage,
    regions: BTreeMap<RegionId, RegionLedgerRecord>,
    persistent_world: BTreeMap<PersistentPlacementId, MigratedInboundRecord>,
    active_placements: BTreeMap<PersistentPlacementId, ActivePlacement>,
    revision: u64,
    duplicate_spawns_prevented: u64,
    despawned_entities_suppressed: u64,
    migrated_entities_suppressed: u64,
    mutated_entities_restored: u64,
    inbound_entities_spawned: u64,
}

impl PartitionChunkLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn stamp(&self) -> LedgerStamp {
        LedgerStamp(self.identity.0, self.revision)
    }

    // Compound placement changes touch only the home, old owner and new owner.
    // Checkpoint those map entries, keeping admission against the actual global limits.
    fn transaction<T>(
        &mut self,
        placements: impl IntoIterator<Item = PersistentPlacementId>,
        destination: Option<OwnershipTarget>,
        apply: impl FnOnce(&mut Self) -> Result<T, PartitionLedgerError>,
    ) -> Result<T, PartitionLedgerError> {
        let stamp = self.stamp();
        let usage = self.usage;
        let mut absent = BTreeSet::new();
        let mut regional = BTreeMap::new();
        let mut global = BTreeMap::new();
        for p in placements {
            let active = self.active_placements.get(&p).copied();
            let home = self.entity_state(p.home_region, p.entity).cloned();
            let prior = match &home {
                Some(ChunkEntityState::Migrated { destination }) => Some(*destination),
                _ => None,
            };
            global.insert(p, (home, active, self.persistent_world.get(&p).cloned()));
            for owner in [
                Some(OwnershipTarget::Region(p.home_region)),
                prior,
                active.map(|a| a.owner),
                destination,
            ] {
                if let Some(OwnershipTarget::Region(region)) = owner {
                    if let Some(record) = self.regions.get(&region) {
                        regional.entry((region, p)).or_insert_with(|| {
                            (
                                record.live_entities.get(&p.entity).copied(),
                                record.inbound_entities.get(&p).cloned(),
                            )
                        });
                    } else {
                        absent.insert(region);
                    }
                }
            }
        }
        let result = apply(self);
        if result.is_err() {
            self.identity.0 = stamp.0;
            self.revision = stamp.1;
            self.usage = usage;
            for region in absent {
                self.regions.remove(&region);
            }
            for (p, (home, active, inbound)) in global {
                if let Some(record) = self.regions.get_mut(&p.home_region) {
                    restore(&mut record.persisted_entities, p.entity, home);
                }
                restore(&mut self.active_placements, p, active);
                restore(&mut self.persistent_world, p, inbound);
            }
            for ((region, p), (live, inbound)) in regional {
                if let Some(record) = self.regions.get_mut(&region) {
                    restore(&mut record.live_entities, p.entity, live);
                    restore(&mut record.inbound_entities, p, inbound);
                }
            }
        }
        result
    }

    fn bump_revision(&mut self) {
        if let Some(next) = self.revision.checked_add(1) {
            self.revision = next;
        } else {
            // Invalidate outstanding CAS plans even across a revision rollover.
            self.identity = LedgerIdentity::default();
            self.revision = 0;
        }
    }
}

fn restore<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, previous: Option<V>) {
    if let Some(value) = previous {
        map.insert(key, value);
    } else {
        map.remove(&key);
    }
}
