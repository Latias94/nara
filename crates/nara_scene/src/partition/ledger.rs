use std::collections::{BTreeMap, BTreeSet};

use nara_core::{Affine3A, AssetId, EntityUuid, Quat, Vec3};
use nara_ecs::{Children, Component, Entity, Mut, Resource, World};
use nara_scene_data::{PersistentPlacementId, RegionId};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    SceneInstanceId, SceneLoadState, SceneManager, WorldOriginOffset3d, WorldPartitionState,
    spatial::{GlobalTransform, OriginExempt, SpatialAffineOverride, Transform, hierarchy_into},
};

const LEDGER_MAGIC: &[u8; 4] = b"NPL1";
const MAX_CROSSED_CHUNKS: i64 = 65_536;
const MAX_LEDGER_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_LEDGER_CHUNKS: usize = 1_048_576;
const MAX_ENTITIES_PER_CHUNK: usize = 262_144;
const MAX_TOTAL_ENTITIES: usize = 4_194_304;
const MAX_STATE_PAIRS_PER_ENTITY: usize = 4_096;
const MAX_STRING_BYTES: usize = 65_536;

/// Signed 2D chunk coordinate on the XY plane, using Euclidean division for negative coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkCoord2d {
    pub x: i32,
    pub y: i32,
}

impl ChunkCoord2d {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub const fn to_grid_coord(self) -> [i32; 3] {
        [self.x, self.y, 0]
    }

    #[must_use]
    pub const fn to_region_id(self, scene: AssetId) -> RegionId {
        RegionId::new(scene, self.to_grid_coord())
    }

    #[must_use]
    pub const fn from_grid_coord(coord: [i32; 3]) -> Self {
        Self {
            x: coord[0],
            y: coord[1],
        }
    }

    /// Maps a signed global cell to `(chunk, [local_x, local_y])` via Euclidean division.
    ///
    /// Negative cells map to negative chunks with non-negative local indices in `0..chunk_size`
    /// (for example, cell `-1` with width `16` maps to chunk `-1`, local `15`).
    #[must_use]
    pub fn from_cell(
        cell_x: i32,
        cell_y: i32,
        chunk_width: u32,
        chunk_height: u32,
    ) -> Option<(Self, [u32; 2])> {
        if chunk_width == 0 || chunk_height == 0 {
            return None;
        }
        let width = i64::from(chunk_width);
        let height = i64::from(chunk_height);
        let cx = i32::try_from(i64::from(cell_x).div_euclid(width)).ok()?;
        let cy = i32::try_from(i64::from(cell_y).div_euclid(height)).ok()?;
        let lx = i64::from(cell_x).rem_euclid(width) as u32;
        let ly = i64::from(cell_y).rem_euclid(height) as u32;
        Some((Self { x: cx, y: cy }, [lx, ly]))
    }

    /// Maps an absolute 2D world coordinate to its owning chunk using floored Euclidean division.
    #[must_use]
    pub fn from_world_pos(world_x: f64, world_y: f64, chunk_world_size: f64) -> Option<Self> {
        if !world_x.is_finite()
            || !world_y.is_finite()
            || !chunk_world_size.is_finite()
            || chunk_world_size <= 0.0
        {
            return None;
        }
        let fx = (world_x / chunk_world_size).floor();
        let fy = (world_y / chunk_world_size).floor();
        let bounds = f64::from(i32::MIN)..=f64::from(i32::MAX);
        if !bounds.contains(&fx) || !bounds.contains(&fy) {
            return None;
        }
        Some(Self {
            x: fx as i32,
            y: fy as i32,
        })
    }

    /// Returns the signed global cell origin `(min_cell_x, min_cell_y)` for this chunk.
    #[must_use]
    pub fn cell_origin(self, chunk_width: u32, chunk_height: u32) -> Option<[i32; 2]> {
        if chunk_width == 0 || chunk_height == 0 {
            return None;
        }
        let origin_x = i32::try_from(i64::from(self.x) * i64::from(chunk_width)).ok()?;
        let origin_y = i32::try_from(i64::from(self.y) * i64::from(chunk_height)).ok()?;
        Some([origin_x, origin_y])
    }

    /// Returns absolute `(min, max)` world bounds for this chunk.
    #[must_use]
    pub fn world_bounds(self, chunk_world_size: f64) -> Option<([f64; 2], [f64; 2])> {
        if !chunk_world_size.is_finite() || chunk_world_size <= 0.0 {
            return None;
        }
        let min_x = f64::from(self.x) * chunk_world_size;
        let min_y = f64::from(self.y) * chunk_world_size;
        let max_x = min_x + chunk_world_size;
        let max_y = min_y + chunk_world_size;
        if ![min_x, min_y, max_x, max_y].into_iter().all(f64::is_finite) {
            return None;
        }
        Some(([min_x, min_y], [max_x, max_y]))
    }

    /// Returns the ordered sequence of distinct chunks intersected by the 2D segment `start..=end`.
    #[must_use]
    pub fn crossed_chunks_along(
        start: [f64; 2],
        end: [f64; 2],
        chunk_world_size: f64,
    ) -> Option<Vec<Self>> {
        let first = Self::from_world_pos(start[0], start[1], chunk_world_size)?;
        let last = Self::from_world_pos(end[0], end[1], chunk_world_size)?;
        if first == last {
            return Some(vec![first]);
        }
        let span_x = (i64::from(last.x) - i64::from(first.x)).abs();
        let span_y = (i64::from(last.y) - i64::from(first.y)).abs();
        if span_x + span_y > MAX_CROSSED_CHUNKS {
            return None;
        }
        let mut breaks = vec![0.0_f64, 1.0_f64];
        let dx = end[0] - start[0];
        if dx != 0.0 {
            let (lo, hi) = if first.x < last.x {
                (first.x + 1, last.x)
            } else {
                (last.x + 1, first.x)
            };
            for line in lo..=hi {
                let t = (f64::from(line) * chunk_world_size - start[0]) / dx;
                if t > 0.0 && t < 1.0 {
                    breaks.push(t);
                }
            }
        }
        let dy = end[1] - start[1];
        if dy != 0.0 {
            let (lo, hi) = if first.y < last.y {
                (first.y + 1, last.y)
            } else {
                (last.y + 1, first.y)
            };
            for line in lo..=hi {
                let t = (f64::from(line) * chunk_world_size - start[1]) / dy;
                if t > 0.0 && t < 1.0 {
                    breaks.push(t);
                }
            }
        }
        breaks.sort_by(f64::total_cmp);
        let mut visited = vec![first];
        for pair in breaks.windows(2) {
            let mid = pair[0].midpoint(pair[1]);
            let x = start[0] + dx * mid;
            let y = start[1] + dy * mid;
            let chunk = Self::from_world_pos(x, y, chunk_world_size)?;
            if visited.last() != Some(&chunk) {
                visited.push(chunk);
            }
        }
        if visited.last() != Some(&last) {
            visited.push(last);
        }
        Some(visited)
    }
}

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

/// Double-precision absolute 3D world point that derives both `SchemaValue` and `serde`.
#[derive(Clone, Copy, Debug, Default, PartialEq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WorldPoint3d {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl WorldPoint3d {
    #[must_use]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    #[must_use]
    pub const fn from_array(coords: [f64; 3]) -> Self {
        Self {
            x: coords[0],
            y: coords[1],
            z: coords[2],
        }
    }

    #[must_use]
    pub const fn to_array(self) -> [f64; 3] {
        [self.x, self.y, self.z]
    }

    #[must_use]
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }
}

impl From<[f64; 3]> for WorldPoint3d {
    fn from(coords: [f64; 3]) -> Self {
        Self::from_array(coords)
    }
}

impl From<WorldPoint3d> for [f64; 3] {
    fn from(point: WorldPoint3d) -> Self {
        point.to_array()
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
        let rotation = if self.rotation.is_finite() && self.rotation.length_squared() > 0.0 {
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

    #[must_use]
    pub fn has_valid_pose(&self) -> bool {
        self.absolute_translation.is_finite()
            && self.rotation.is_finite()
            && (self.rotation.length_squared() - 1.0).abs() <= 1e-3
            && self.scale.is_finite()
    }
}

/// Extracts `(local_origin_transform, is_origin_exempt)` for `entity`, walking the live parent
/// chain when [`ChildOf`] is present so parent-local transforms are never persisted as world poses.
pub(crate) fn extract_local_origin_pose(
    world: &World,
    entity: Entity,
) -> Option<(Transform, bool)> {
    let mut path = Vec::new();
    if !hierarchy_into(world, entity, &mut path) {
        return None;
    }
    let exempt = path
        .iter()
        .any(|&node| world.get::<OriginExempt>(node).is_some());
    if path.len() == 1 {
        if let Some(transform) = world.get::<Transform>(entity).copied() {
            return Some((transform, exempt));
        }
        let affine = world.get::<GlobalTransform>(entity)?.affine();
        return Some((affine_to_transform(affine), exempt));
    }

    let has_any_local = path
        .iter()
        .any(|&node| world.get::<Transform>(node).is_some());
    let affine = if has_any_local {
        path.iter().rev().fold(Affine3A::IDENTITY, |parent, &node| {
            world.get::<Transform>(node).map_or(parent, |local| {
                world.get::<SpatialAffineOverride>(node).map_or_else(
                    || parent * local.affine(),
                    |exact| (parent.as_daffine3() * exact.0).as_affine3a(),
                )
            })
        })
    } else {
        world.get::<GlobalTransform>(entity)?.affine()
    };
    Some((affine_to_transform(affine), exempt))
}

fn affine_to_transform(affine: Affine3A) -> Transform {
    if let Some(transform) = Transform::try_from_affine(affine) {
        return transform;
    }
    let (scale, rotation, translation) = affine.to_scale_rotation_translation();
    Transform {
        translation,
        rotation,
        scale,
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

/// Canonical serializable state for one entity inside a partition region.
#[derive(Clone, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkEntityStateSnapshot {
    pub entity: EntityUuid,
    pub state: ChunkEntityState,
}

/// Canonical serializable state for one visited 3D partition region.
#[derive(Clone, Debug, PartialEq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkStateSnapshot {
    pub region: RegionId,
    pub visit_count: u64,
    pub entities: Vec<ChunkEntityStateSnapshot>,
    pub inbound: Vec<MigratedInboundRecord>,
}

/// Errors returned while encoding, decoding, or validating a [`PartitionLedgerSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PartitionLedgerError {
    #[error("partition ledger payload is missing its header magic")]
    InvalidHeader,
    #[error("unsupported partition ledger snapshot version {0}")]
    UnsupportedVersion(u32),
    #[error("unexpected end of partition ledger payload")]
    UnexpectedEof,
    #[error("partition ledger payload contains a nil or invalid UUID")]
    InvalidUuid,
    #[error("partition ledger payload contains invalid UTF-8")]
    InvalidUtf8,
    #[error("partition ledger payload contains unknown entity state tag {0}")]
    InvalidStateTag(u8),
    #[error("partition ledger payload contains unknown ownership target tag {0}")]
    InvalidOwnershipTag(u8),
    #[error("partition ledger payload contains a non-finite or singular transform pose")]
    InvalidPose,
    #[error("partition ledger payload has {0} trailing byte(s)")]
    TrailingBytes(usize),
    #[error("partition ledger payload exceeds limit for {0}")]
    LimitExceeded(&'static str),
    #[error("partition ledger payload contains duplicate {0}")]
    DuplicateEntry(&'static str),
    #[error("partition ledger migration pointers and inbound records are inconsistent")]
    InconsistentMigrationState,
    #[error("partition ledger allocation failed")]
    AllocationFailed,
}

/// Schema-derivable save/load snapshot of 3D cross-region partition entity states, durable
/// migrations, and `PersistentWorld` records compatible with `NSAV v1`.
#[derive(Clone, Debug, PartialEq, nara_reflect::Schema)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PartitionLedgerSnapshot",
    version = 1,
    validate = Self::validate_schema
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PartitionLedgerSnapshot {
    pub version: u32,
    pub regions: Vec<ChunkStateSnapshot>,
    pub persistent_world: Vec<MigratedInboundRecord>,
}

impl Default for PartitionLedgerSnapshot {
    fn default() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            regions: Vec::new(),
            persistent_world: Vec::new(),
        }
    }
}

impl PartitionLedgerSnapshot {
    pub const CURRENT_VERSION: u32 = 1;

    fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        self.validate_and_measure().map(|_| ()).map_err(|error| {
            nara_reflect::ComponentCodecError::invalid_field("snapshot", error.to_string())
        })
    }

    /// Validates all codec and referential invariants without allocating an output byte buffer.
    pub fn validate(&self) -> Result<(), PartitionLedgerError> {
        self.validate_and_measure().map(|_| ())
    }

    fn validate_and_measure(&self) -> Result<usize, PartitionLedgerError> {
        if self.version != Self::CURRENT_VERSION {
            return Err(PartitionLedgerError::UnsupportedVersion(self.version));
        }
        if self.regions.len() > MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        // Header: magic (4) + version (4) + region_count (4) + persistent_world_count (4) = 16.
        let mut total_bytes = 16usize;
        // Minimum region header: x(4)+y(4)+z(4)+scene(16)+visit_count(8)+entities(4)+inbound(4) = 44.
        let min_region_bytes = self
            .regions
            .len()
            .checked_mul(44)
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        if total_bytes
            .checked_add(min_region_bytes)
            .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
        {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }

        let mut seen_regions = BTreeSet::new();
        let mut seen_inbound_placements = BTreeSet::new();
        let mut total_entities = 0usize;
        for region in &self.regions {
            if !seen_regions.insert(region.region) {
                return Err(PartitionLedgerError::DuplicateEntry("chunk record"));
            }
            if region.entities.len() > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            if region.inbound.len() > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded(
                    "inbound entities per chunk",
                ));
            }
            total_entities = total_entities
                .checked_add(region.entities.len())
                .and_then(|n| n.checked_add(region.inbound.len()))
                .filter(|&total| total <= MAX_TOTAL_ENTITIES)
                .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;

            add_payload_bytes(&mut total_bytes, 44)?;
            let min_entity_bytes = region
                .entities
                .len()
                .checked_mul(17)
                .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
            if total_bytes
                .checked_add(min_entity_bytes)
                .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
            {
                return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
            }

            let mut seen_entities = BTreeSet::new();
            for entry in &region.entities {
                if !seen_entities.insert(entry.entity) {
                    return Err(PartitionLedgerError::DuplicateEntry("chunk entity"));
                }
                add_payload_bytes(&mut total_bytes, 17)?;
                match &entry.state {
                    ChunkEntityState::Despawned => {}
                    ChunkEntityState::Mutated { state, .. } => {
                        measure_state_map(&mut total_bytes, state)?;
                    }
                    ChunkEntityState::Migrated { destination } => {
                        let dest_bytes = match destination {
                            OwnershipTarget::Region(_) => 1 + 28,
                            OwnershipTarget::PersistentWorld => 1,
                        };
                        add_payload_bytes(&mut total_bytes, dest_bytes)?;
                    }
                }
            }
            for inbound in &region.inbound {
                if !seen_inbound_placements.insert(inbound.placement) {
                    return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
                }
                measure_inbound_record(&mut total_bytes, inbound)?;
            }
        }
        if self.persistent_world.len() > MAX_ENTITIES_PER_CHUNK {
            return Err(PartitionLedgerError::LimitExceeded(
                "persistent world entities",
            ));
        }
        total_entities = total_entities
            .checked_add(self.persistent_world.len())
            .filter(|&total| total <= MAX_TOTAL_ENTITIES)
            .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
        let _ = total_entities;
        for record in &self.persistent_world {
            if !seen_inbound_placements.insert(record.placement) {
                return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
            }
            measure_inbound_record(&mut total_bytes, record)?;
        }
        validate_migration_bijection(&self.regions, &self.persistent_world)?;
        Ok(total_bytes)
    }

    /// Encodes this snapshot into a deterministic, self-framing little-endian byte stream.
    pub fn try_encode_bytes(&self) -> Result<Vec<u8>, PartitionLedgerError> {
        let exact_bytes = self.validate_and_measure()?;
        let mut writer = BoundedWriter::with_capacity(exact_bytes)?;
        writer.write_bytes(LEDGER_MAGIC)?;
        writer.write_u32(self.version)?;
        writer.write_len(self.regions.len(), "chunk count")?;
        for region in &self.regions {
            write_region_id(&mut writer, region.region)?;
            writer.write_u64(region.visit_count)?;
            writer.write_len(region.entities.len(), "entity count")?;
            for entry in &region.entities {
                writer.write_bytes(entry.entity.as_uuid().as_bytes())?;
                match &entry.state {
                    ChunkEntityState::Despawned => writer.write_u8(0)?,
                    ChunkEntityState::Mutated { revision, state } => {
                        writer.write_u8(1)?;
                        write_state_map(&mut writer, *revision, state)?;
                    }
                    ChunkEntityState::Migrated { destination } => {
                        writer.write_u8(2)?;
                        match destination {
                            OwnershipTarget::Region(dest) => {
                                writer.write_u8(0)?;
                                write_region_id(&mut writer, *dest)?;
                            }
                            OwnershipTarget::PersistentWorld => writer.write_u8(1)?,
                        }
                    }
                }
            }
            writer.write_len(region.inbound.len(), "inbound count")?;
            for inbound in &region.inbound {
                write_inbound_record(&mut writer, inbound)?;
            }
        }
        writer.write_len(self.persistent_world.len(), "persistent world count")?;
        for record in &self.persistent_world {
            write_inbound_record(&mut writer, record)?;
        }
        let bytes = writer.into_bytes();
        debug_assert_eq!(bytes.len(), exact_bytes);
        Ok(bytes)
    }

    pub fn encode_bytes(&self) -> Result<Vec<u8>, PartitionLedgerError> {
        self.try_encode_bytes()
    }

    /// Decodes a snapshot previously produced by [`Self::encode_bytes`].
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self, PartitionLedgerError> {
        if bytes.len() > MAX_LEDGER_PAYLOAD_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }
        let mut reader = ByteReader::new(bytes);
        let magic = reader.read_array::<4>()?;
        if &magic != LEDGER_MAGIC {
            return Err(PartitionLedgerError::InvalidHeader);
        }
        let version = reader.read_u32()?;
        if version != Self::CURRENT_VERSION {
            return Err(PartitionLedgerError::UnsupportedVersion(version));
        }
        let region_count = usize::try_from(reader.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded("chunk count"))?;
        if region_count > MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        if region_count
            .checked_mul(44)
            .is_none_or(|min_bytes| min_bytes > reader.remaining())
        {
            return Err(PartitionLedgerError::UnexpectedEof);
        }
        let mut regions = Vec::new();
        regions
            .try_reserve_exact(region_count)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        let mut seen_regions = BTreeSet::new();
        let mut seen_inbound_placements = BTreeSet::new();
        let mut total_entities = 0usize;
        for _ in 0..region_count {
            let region = read_region_id(&mut reader)?;
            if !seen_regions.insert(region) {
                return Err(PartitionLedgerError::DuplicateEntry("chunk record"));
            }
            let visit_count = reader.read_u64()?;
            let entity_count = usize::try_from(reader.read_u32()?)
                .map_err(|_| PartitionLedgerError::LimitExceeded("entity count"))?;
            if entity_count > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            total_entities = total_entities
                .checked_add(entity_count)
                .filter(|&total| total <= MAX_TOTAL_ENTITIES)
                .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
            if entity_count
                .checked_mul(17)
                .is_none_or(|min_bytes| min_bytes > reader.remaining())
            {
                return Err(PartitionLedgerError::UnexpectedEof);
            }
            let mut entities = Vec::new();
            entities
                .try_reserve_exact(entity_count)
                .map_err(|_| PartitionLedgerError::AllocationFailed)?;
            let mut seen_entities = BTreeSet::new();
            for _ in 0..entity_count {
                let entity = read_entity_uuid(&mut reader)?;
                if !seen_entities.insert(entity) {
                    return Err(PartitionLedgerError::DuplicateEntry("chunk entity"));
                }
                let tag = reader.read_u8()?;
                let state = match tag {
                    0 => ChunkEntityState::Despawned,
                    1 => {
                        let persisted = read_state_map(&mut reader)?;
                        ChunkEntityState::Mutated {
                            revision: persisted.revision,
                            state: persisted.state,
                        }
                    }
                    2 => {
                        let dest_tag = reader.read_u8()?;
                        let destination = match dest_tag {
                            0 => OwnershipTarget::Region(read_region_id(&mut reader)?),
                            1 => OwnershipTarget::PersistentWorld,
                            other => return Err(PartitionLedgerError::InvalidOwnershipTag(other)),
                        };
                        ChunkEntityState::Migrated { destination }
                    }
                    other => return Err(PartitionLedgerError::InvalidStateTag(other)),
                };
                entities.push(ChunkEntityStateSnapshot { entity, state });
            }
            let inbound_count = usize::try_from(reader.read_u32()?)
                .map_err(|_| PartitionLedgerError::LimitExceeded("inbound entities per chunk"))?;
            if inbound_count > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded(
                    "inbound entities per chunk",
                ));
            }
            total_entities = total_entities
                .checked_add(inbound_count)
                .filter(|&total| total <= MAX_TOTAL_ENTITIES)
                .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
            if inbound_count
                .checked_mul(MIN_INBOUND_BYTES)
                .is_none_or(|min_bytes| min_bytes > reader.remaining())
            {
                return Err(PartitionLedgerError::UnexpectedEof);
            }
            let mut inbound = Vec::new();
            inbound
                .try_reserve_exact(inbound_count)
                .map_err(|_| PartitionLedgerError::AllocationFailed)?;
            for _ in 0..inbound_count {
                let record = read_inbound_record(&mut reader)?;
                if !seen_inbound_placements.insert(record.placement) {
                    return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
                }
                inbound.push(record);
            }
            regions.push(ChunkStateSnapshot {
                region,
                visit_count,
                entities,
                inbound,
            });
        }
        let persistent_count = usize::try_from(reader.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded("persistent world entities"))?;
        if persistent_count > MAX_ENTITIES_PER_CHUNK {
            return Err(PartitionLedgerError::LimitExceeded(
                "persistent world entities",
            ));
        }
        total_entities = total_entities
            .checked_add(persistent_count)
            .filter(|&total| total <= MAX_TOTAL_ENTITIES)
            .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
        let _ = total_entities;
        if persistent_count
            .checked_mul(MIN_INBOUND_BYTES)
            .is_none_or(|min_bytes| min_bytes > reader.remaining())
        {
            return Err(PartitionLedgerError::UnexpectedEof);
        }
        let mut persistent_world = Vec::new();
        persistent_world
            .try_reserve_exact(persistent_count)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        for _ in 0..persistent_count {
            let record = read_inbound_record(&mut reader)?;
            if !seen_inbound_placements.insert(record.placement) {
                return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
            }
            persistent_world.push(record);
        }
        if reader.remaining() != 0 {
            return Err(PartitionLedgerError::TrailingBytes(reader.remaining()));
        }
        validate_migration_bijection(&regions, &persistent_world)?;
        Ok(Self {
            version,
            regions,
            persistent_world,
        })
    }
}

fn validate_migration_bijection(
    regions: &[ChunkStateSnapshot],
    persistent_world: &[MigratedInboundRecord],
) -> Result<(), PartitionLedgerError> {
    let mut expected = BTreeMap::new();
    let mut actual = BTreeMap::new();
    for region in regions {
        for entry in &region.entities {
            if let ChunkEntityState::Migrated { destination } = entry.state {
                let placement = PersistentPlacementId::new(region.region, entry.entity);
                expected.insert(placement, destination);
            }
        }
        for inbound in &region.inbound {
            if actual
                .insert(inbound.placement, OwnershipTarget::Region(region.region))
                .is_some()
            {
                return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
            }
        }
    }
    for record in persistent_world {
        if actual
            .insert(record.placement, OwnershipTarget::PersistentWorld)
            .is_some()
        {
            return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
        }
    }
    if expected != actual {
        return Err(PartitionLedgerError::InconsistentMigrationState);
    }
    Ok(())
}

// Minimum wire size for MigratedInboundRecord:
// placement(28 + 16) + template_scene(16) + template_entity(16) + pos(24) + rot(16) + scale(12) + has_state(1) = 129
const MIN_INBOUND_BYTES: usize = 129;

fn measure_state_map(
    total_bytes: &mut usize,
    state: &BTreeMap<String, String>,
) -> Result<(), PartitionLedgerError> {
    if state.len() > MAX_STATE_PAIRS_PER_ENTITY {
        return Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity",
        ));
    }
    add_payload_bytes(total_bytes, 12)?;
    let min_pair_bytes = state
        .len()
        .checked_mul(8)
        .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
    if total_bytes
        .checked_add(min_pair_bytes)
        .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
    {
        return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
    }
    for (key, value) in state {
        if key.len() > MAX_STRING_BYTES || value.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        add_payload_bytes(total_bytes, 4)?;
        add_payload_bytes(total_bytes, key.len())?;
        add_payload_bytes(total_bytes, 4)?;
        add_payload_bytes(total_bytes, value.len())?;
    }
    Ok(())
}

fn measure_inbound_record(
    total_bytes: &mut usize,
    record: &MigratedInboundRecord,
) -> Result<(), PartitionLedgerError> {
    if !record.has_valid_pose() {
        return Err(PartitionLedgerError::InvalidPose);
    }
    add_payload_bytes(total_bytes, MIN_INBOUND_BYTES)?;
    if let Some(persisted) = &record.persisted_state {
        measure_state_map(total_bytes, &persisted.state)?;
    }
    Ok(())
}

fn write_region_id(
    writer: &mut BoundedWriter,
    region: RegionId,
) -> Result<(), PartitionLedgerError> {
    writer.write_i32(region.x)?;
    writer.write_i32(region.y)?;
    writer.write_i32(region.z)?;
    writer.write_bytes(region.scene.as_uuid().as_bytes())
}

fn read_region_id(reader: &mut ByteReader<'_>) -> Result<RegionId, PartitionLedgerError> {
    let x = reader.read_i32()?;
    let y = reader.read_i32()?;
    let z = reader.read_i32()?;
    let scene = AssetId::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
        .map_err(|_| PartitionLedgerError::InvalidUuid)?;
    Ok(RegionId::new(scene, [x, y, z]))
}

fn read_entity_uuid(reader: &mut ByteReader<'_>) -> Result<EntityUuid, PartitionLedgerError> {
    EntityUuid::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
        .map_err(|_| PartitionLedgerError::InvalidUuid)
}

fn write_state_map(
    writer: &mut BoundedWriter,
    revision: u64,
    state: &BTreeMap<String, String>,
) -> Result<(), PartitionLedgerError> {
    writer.write_u64(revision)?;
    writer.write_len(state.len(), "state pair count")?;
    for (key, value) in state {
        writer.write_str(key)?;
        writer.write_str(value)?;
    }
    Ok(())
}

fn read_state_map(
    reader: &mut ByteReader<'_>,
) -> Result<PersistedEntityState, PartitionLedgerError> {
    let revision = reader.read_u64()?;
    let pair_count = usize::try_from(reader.read_u32()?)
        .map_err(|_| PartitionLedgerError::LimitExceeded("state pair count"))?;
    if pair_count > MAX_STATE_PAIRS_PER_ENTITY {
        return Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity",
        ));
    }
    if pair_count
        .checked_mul(8)
        .is_none_or(|min_bytes| min_bytes > reader.remaining())
    {
        return Err(PartitionLedgerError::UnexpectedEof);
    }
    let mut state = BTreeMap::new();
    for _ in 0..pair_count {
        let key = reader.read_string()?;
        let value = reader.read_string()?;
        if state.insert(key, value).is_some() {
            return Err(PartitionLedgerError::DuplicateEntry("entity state key"));
        }
    }
    Ok(PersistedEntityState { revision, state })
}

fn write_inbound_record(
    writer: &mut BoundedWriter,
    record: &MigratedInboundRecord,
) -> Result<(), PartitionLedgerError> {
    write_region_id(writer, record.placement.home_region)?;
    writer.write_bytes(record.placement.entity.as_uuid().as_bytes())?;
    writer.write_bytes(record.template_scene.as_uuid().as_bytes())?;
    writer.write_bytes(record.template_entity.as_uuid().as_bytes())?;
    writer.write_f64(record.absolute_translation.x)?;
    writer.write_f64(record.absolute_translation.y)?;
    writer.write_f64(record.absolute_translation.z)?;
    writer.write_f32(record.rotation.x)?;
    writer.write_f32(record.rotation.y)?;
    writer.write_f32(record.rotation.z)?;
    writer.write_f32(record.rotation.w)?;
    writer.write_f32(record.scale.x)?;
    writer.write_f32(record.scale.y)?;
    writer.write_f32(record.scale.z)?;
    match &record.persisted_state {
        None => writer.write_u8(0),
        Some(persisted) => {
            writer.write_u8(1)?;
            write_state_map(writer, persisted.revision, &persisted.state)
        }
    }
}

fn read_inbound_record(
    reader: &mut ByteReader<'_>,
) -> Result<MigratedInboundRecord, PartitionLedgerError> {
    let home_region = read_region_id(reader)?;
    let entity = read_entity_uuid(reader)?;
    let template_scene = AssetId::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
        .map_err(|_| PartitionLedgerError::InvalidUuid)?;
    let template_entity = read_entity_uuid(reader)?;
    let absolute_translation =
        WorldPoint3d::new(reader.read_f64()?, reader.read_f64()?, reader.read_f64()?);
    let rotation = Quat::from_xyzw(
        reader.read_f32()?,
        reader.read_f32()?,
        reader.read_f32()?,
        reader.read_f32()?,
    );
    let scale = Vec3::new(reader.read_f32()?, reader.read_f32()?, reader.read_f32()?);
    let has_state = reader.read_u8()?;
    let persisted_state = match has_state {
        0 => None,
        1 => Some(read_state_map(reader)?),
        other => return Err(PartitionLedgerError::InvalidStateTag(other)),
    };
    let record = MigratedInboundRecord {
        placement: PersistentPlacementId::new(home_region, entity),
        template_scene,
        template_entity,
        absolute_translation,
        rotation,
        scale,
        persisted_state,
    };
    if !record.has_valid_pose() {
        return Err(PartitionLedgerError::InvalidPose);
    }
    Ok(record)
}

fn add_payload_bytes(
    total_bytes: &mut usize,
    additional: usize,
) -> Result<(), PartitionLedgerError> {
    let next = total_bytes
        .checked_add(additional)
        .filter(|&len| len <= MAX_LEDGER_PAYLOAD_BYTES)
        .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
    *total_bytes = next;
    Ok(())
}

struct BoundedWriter {
    out: Vec<u8>,
}

impl BoundedWriter {
    fn with_capacity(exact_bytes: usize) -> Result<Self, PartitionLedgerError> {
        if exact_bytes > MAX_LEDGER_PAYLOAD_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(exact_bytes)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        Ok(Self { out })
    }

    fn reserve_for(&mut self, additional: usize) -> Result<(), PartitionLedgerError> {
        let next_len = self
            .out
            .len()
            .checked_add(additional)
            .filter(|&len| len <= MAX_LEDGER_PAYLOAD_BYTES)
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        let needed = next_len - self.out.len();
        self.out
            .try_reserve(needed)
            .map_err(|_| PartitionLedgerError::AllocationFailed)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), PartitionLedgerError> {
        self.reserve_for(bytes.len())?;
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn write_u8(&mut self, value: u8) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&[value])
    }

    fn write_u32(&mut self, value: u32) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_i32(&mut self, value: i32) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_u64(&mut self, value: u64) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_f32(&mut self, value: f32) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_f64(&mut self, value: f64) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_len(&mut self, len: usize, field: &'static str) -> Result<(), PartitionLedgerError> {
        let count = u32::try_from(len).map_err(|_| PartitionLedgerError::LimitExceeded(field))?;
        self.write_u32(count)
    }

    fn write_str(&mut self, text: &str) -> Result<(), PartitionLedgerError> {
        if text.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let field_bytes = 4usize
            .checked_add(text.len())
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        self.reserve_for(field_bytes)?;
        self.write_len(text.len(), "string length")?;
        self.out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.out
    }
}

struct ByteReader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> ByteReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.cursor)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], PartitionLedgerError> {
        let end = self
            .cursor
            .checked_add(len)
            .ok_or(PartitionLedgerError::UnexpectedEof)?;
        let slice = self
            .bytes
            .get(self.cursor..end)
            .ok_or(PartitionLedgerError::UnexpectedEof)?;
        self.cursor = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], PartitionLedgerError> {
        let slice = self.read_slice(N)?;
        let mut out = [0; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u8(&mut self) -> Result<u8, PartitionLedgerError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u32(&mut self) -> Result<u32, PartitionLedgerError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_i32(&mut self) -> Result<i32, PartitionLedgerError> {
        Ok(i32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, PartitionLedgerError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_f32(&mut self) -> Result<f32, PartitionLedgerError> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_f64(&mut self) -> Result<f64, PartitionLedgerError> {
        Ok(f64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_string(&mut self) -> Result<String, PartitionLedgerError> {
        let len = usize::try_from(self.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded("string length"))?;
        if len > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let slice = self.read_slice(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| PartitionLedgerError::InvalidUtf8)
    }
}

/// Summary produced when reconciling a resident partition chunk against the ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileChunkReport {
    pub chunk: ChunkCoord2d,
    pub already_reconciled: bool,
    pub spawned_fresh: usize,
    pub restored_mutated: usize,
    pub suppressed_despawned: usize,
    pub duplicates_prevented: usize,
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
    visit_count: u64,
    active_instance: Option<(SceneInstanceId, u64)>,
    live_entities: BTreeMap<EntityUuid, Entity>,
    persisted_entities: BTreeMap<EntityUuid, ChunkEntityState>,
    inbound_entities: BTreeMap<PersistentPlacementId, MigratedInboundRecord>,
}

/// Look up a partition by full 3D [`RegionId`], 2D `(ChunkCoord2d, AssetId)`, or unique
/// `ChunkCoord2d`.
pub enum ChunkLookup {
    Region(RegionId),
    Coord2d {
        chunk: ChunkCoord2d,
        scene: Option<AssetId>,
    },
}

impl From<RegionId> for ChunkLookup {
    fn from(region: RegionId) -> Self {
        Self::Region(region)
    }
}

impl From<ChunkCoord2d> for ChunkLookup {
    fn from(chunk: ChunkCoord2d) -> Self {
        Self::Coord2d { chunk, scene: None }
    }
}

impl From<(ChunkCoord2d, AssetId)> for ChunkLookup {
    fn from((chunk, scene): (ChunkCoord2d, AssetId)) -> Self {
        Self::Coord2d {
            chunk,
            scene: Some(scene),
        }
    }
}

/// Per-region 3D entity identity tracker, pre-`Ready` state restoration ledger, and durable
/// cross-region ownership registry.
#[derive(Default, Resource)]
pub struct PartitionChunkLedger {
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

    fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    /// Reconstructs a validated ledger from a serialized save/load snapshot.
    pub fn try_from_snapshot(
        snapshot: PartitionLedgerSnapshot,
    ) -> Result<Self, PartitionLedgerError> {
        snapshot.validate()?;
        Ok(Self::from_snapshot(snapshot))
    }

    /// Reconstructs a fresh ledger from a serialized save/load snapshot.
    #[must_use]
    pub fn from_snapshot(snapshot: PartitionLedgerSnapshot) -> Self {
        let mut ledger = Self::new();
        for chunk in snapshot.regions {
            let mut persisted_entities = BTreeMap::new();
            for entry in chunk.entities {
                persisted_entities.insert(entry.entity, entry.state);
            }
            let mut inbound_entities = BTreeMap::new();
            for inbound in chunk.inbound {
                inbound_entities.insert(inbound.placement, inbound);
            }
            ledger.regions.insert(
                chunk.region,
                RegionLedgerRecord {
                    visit_count: chunk.visit_count,
                    active_instance: None,
                    live_entities: BTreeMap::new(),
                    persisted_entities,
                    inbound_entities,
                },
            );
        }
        for record in snapshot.persistent_world {
            ledger.persistent_world.insert(record.placement, record);
        }
        ledger
    }

    /// Exports all tracked 3D regions, entity states, inbound migration records, and
    /// `PersistentWorld` records in canonical sorted order.
    #[must_use]
    pub fn snapshot(&self) -> PartitionLedgerSnapshot {
        let regions = self
            .regions
            .iter()
            .map(|(&region, record)| ChunkStateSnapshot {
                region,
                visit_count: record.visit_count,
                entities: record
                    .persisted_entities
                    .iter()
                    .map(|(&entity, state)| ChunkEntityStateSnapshot {
                        entity,
                        state: state.clone(),
                    })
                    .collect(),
                inbound: record.inbound_entities.values().cloned().collect(),
            })
            .collect();
        let persistent_world = self.persistent_world.values().cloned().collect();
        PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions,
            persistent_world,
        }
    }

    fn resolve_lookup(&self, lookup: ChunkLookup) -> Option<RegionId> {
        match lookup {
            ChunkLookup::Region(region) => self.regions.contains_key(&region).then_some(region),
            ChunkLookup::Coord2d { chunk, scene } => {
                if let Some(scene) = scene {
                    let z0 = RegionId::new(scene, chunk.to_grid_coord());
                    if self.regions.contains_key(&z0) {
                        return Some(z0);
                    }
                    let mut matches = self
                        .regions
                        .keys()
                        .copied()
                        .filter(|r| r.scene == scene && r.x == chunk.x && r.y == chunk.y);
                    let first = matches.next()?;
                    return matches.next().is_none().then_some(first);
                }
                let mut matches = self
                    .regions
                    .keys()
                    .copied()
                    .filter(|r| r.x == chunk.x && r.y == chunk.y);
                let first = matches.next()?;
                matches.next().is_none().then_some(first)
            }
        }
    }

    fn resolve_2d_write_region(&self, chunk: ChunkCoord2d, scene: AssetId) -> RegionId {
        let z0 = RegionId::new(scene, chunk.to_grid_coord());
        if self.regions.contains_key(&z0) {
            return z0;
        }
        let mut matches = self
            .regions
            .keys()
            .copied()
            .filter(|r| r.scene == scene && r.x == chunk.x && r.y == chunk.y);
        if let Some(first) = matches.next()
            && matches.next().is_none()
        {
            return first;
        }
        z0
    }

    fn record(&self, lookup: impl Into<ChunkLookup>) -> Option<&RegionLedgerRecord> {
        let region = self.resolve_lookup(lookup.into())?;
        self.regions.get(&region)
    }

    #[must_use]
    pub fn chunk_visit_count(&self, chunk: impl Into<ChunkLookup>) -> u64 {
        self.record(chunk).map_or(0, |record| record.visit_count)
    }

    #[must_use]
    pub fn active_instance(&self, chunk: impl Into<ChunkLookup>) -> Option<SceneInstanceId> {
        self.record(chunk)?
            .active_instance
            .map(|(instance, _)| instance)
    }

    #[must_use]
    pub fn active_generation(&self, chunk: impl Into<ChunkLookup>) -> Option<u64> {
        self.record(chunk)?
            .active_instance
            .map(|(_, generation)| generation)
    }

    #[must_use]
    pub fn live_entity(&self, chunk: impl Into<ChunkLookup>, entity: EntityUuid) -> Option<Entity> {
        self.record(chunk)?.live_entities.get(&entity).copied()
    }

    #[must_use]
    pub fn live_entity_count(&self, chunk: impl Into<ChunkLookup>) -> usize {
        self.record(chunk)
            .map_or(0, |record| record.live_entities.len())
    }

    #[must_use]
    pub fn entity_state(
        &self,
        chunk: impl Into<ChunkLookup>,
        entity: EntityUuid,
    ) -> Option<&ChunkEntityState> {
        self.record(chunk)?.persisted_entities.get(&entity)
    }

    #[must_use]
    pub fn is_despawned(&self, chunk: impl Into<ChunkLookup>, entity: EntityUuid) -> bool {
        matches!(
            self.entity_state(chunk, entity),
            Some(ChunkEntityState::Despawned)
        )
    }

    #[must_use]
    pub fn active_placement(&self, placement: PersistentPlacementId) -> Option<ActivePlacement> {
        self.active_placements.get(&placement).copied()
    }

    #[must_use]
    pub fn live_placement_entity(&self, placement: PersistentPlacementId) -> Option<Entity> {
        self.active_placements.get(&placement).map(|p| p.entity)
    }

    #[must_use]
    pub fn inbound_record(
        &self,
        region: RegionId,
        placement: PersistentPlacementId,
    ) -> Option<&MigratedInboundRecord> {
        self.regions.get(&region)?.inbound_entities.get(&placement)
    }

    pub fn inbound_records(
        &self,
        region: RegionId,
    ) -> impl Iterator<Item = &MigratedInboundRecord> {
        self.regions
            .get(&region)
            .into_iter()
            .flat_map(|record| record.inbound_entities.values())
    }

    #[must_use]
    pub fn persistent_world_record(
        &self,
        placement: PersistentPlacementId,
    ) -> Option<&MigratedInboundRecord> {
        self.persistent_world.get(&placement)
    }

    pub fn persistent_world_records(&self) -> impl Iterator<Item = &MigratedInboundRecord> {
        self.persistent_world.values()
    }

    #[must_use]
    pub fn placement_persisted_state(
        &self,
        placement: PersistentPlacementId,
    ) -> Option<PersistedEntityState> {
        match self
            .regions
            .get(&placement.home_region)?
            .persisted_entities
            .get(&placement.entity)?
        {
            ChunkEntityState::Despawned => None,
            ChunkEntityState::Mutated { revision, state } => Some(PersistedEntityState {
                revision: *revision,
                state: state.clone(),
            }),
            ChunkEntityState::Migrated { destination } => match destination {
                OwnershipTarget::Region(dest) => self
                    .regions
                    .get(dest)?
                    .inbound_entities
                    .get(&placement)?
                    .persisted_state
                    .clone(),
                OwnershipTarget::PersistentWorld => self
                    .persistent_world
                    .get(&placement)?
                    .persisted_state
                    .clone(),
            },
        }
    }

    #[must_use]
    pub const fn duplicate_spawns_prevented(&self) -> u64 {
        self.duplicate_spawns_prevented
    }

    #[must_use]
    pub const fn despawned_entities_suppressed(&self) -> u64 {
        self.despawned_entities_suppressed
    }

    #[must_use]
    pub const fn migrated_entities_suppressed(&self) -> u64 {
        self.migrated_entities_suppressed
    }

    #[must_use]
    pub const fn mutated_entities_restored(&self) -> u64 {
        self.mutated_entities_restored
    }

    #[must_use]
    pub const fn inbound_entities_spawned(&self) -> u64 {
        self.inbound_entities_spawned
    }

    /// Computes authored entity UUIDs that must be suppressed off-world during `Preparing` for
    /// `region` (`Despawned`, outbound `Migrated`, or already live via `active_placements`).
    pub(crate) fn suppressed_authored_for_region(
        &self,
        region: RegionId,
    ) -> (BTreeSet<EntityUuid>, usize, usize) {
        let mut suppressed = BTreeSet::new();
        let mut despawned = 0usize;
        let mut migrated = 0usize;
        if let Some(record) = self.regions.get(&region) {
            for (&uuid, state) in &record.persisted_entities {
                match state {
                    ChunkEntityState::Despawned => {
                        if suppressed.insert(uuid) {
                            despawned += 1;
                        }
                    }
                    ChunkEntityState::Migrated { .. } => {
                        if suppressed.insert(uuid) {
                            migrated += 1;
                        }
                    }
                    ChunkEntityState::Mutated { .. } => {}
                }
            }
        }
        for &placement in self.active_placements.keys() {
            if placement.home_region == region {
                suppressed.insert(placement.entity);
            }
        }
        (suppressed, despawned, migrated)
    }

    /// Returns durable inbound records owned by `region` that are not already live in `world`.
    pub(crate) fn pending_inbound_for_region(
        &self,
        region: RegionId,
    ) -> Vec<MigratedInboundRecord> {
        let Some(record) = self.regions.get(&region) else {
            return Vec::new();
        };
        record
            .inbound_entities
            .values()
            .filter(|inbound| !self.active_placements.contains_key(&inbound.placement))
            .cloned()
            .collect()
    }

    pub(crate) fn mutated_authored_for_region(
        &self,
        region: RegionId,
    ) -> BTreeMap<EntityUuid, PersistedEntityState> {
        let Some(record) = self.regions.get(&region) else {
            return BTreeMap::new();
        };
        record
            .persisted_entities
            .iter()
            .filter_map(|(&uuid, state)| match state {
                ChunkEntityState::Mutated { revision, state } => Some((
                    uuid,
                    PersistedEntityState {
                        revision: *revision,
                        state: state.clone(),
                    },
                )),
                _ => None,
            })
            .collect()
    }

    fn resolve_placement_for_region(
        &self,
        region: RegionId,
        entity: EntityUuid,
    ) -> PersistentPlacementId {
        if let Some(record) = self.regions.get(&region)
            && let Some(&placement) = record
                .inbound_entities
                .keys()
                .find(|placement| placement.entity == entity)
        {
            return placement;
        }
        if let Some(&placement) = self
            .active_placements
            .iter()
            .find_map(|(placement, active)| {
                (placement.entity == entity && active.owner == OwnershipTarget::Region(region))
                    .then_some(placement)
            })
        {
            return placement;
        }
        PersistentPlacementId::new(region, entity)
    }

    fn resolve_placement_in_world(
        &self,
        world: &World,
        region: RegionId,
        entity: EntityUuid,
    ) -> PersistentPlacementId {
        if let Some(live) = self
            .regions
            .get(&region)
            .and_then(|record| record.live_entities.get(&entity).copied())
            && let Some(&PersistentPlacement(placement)) = world.get::<PersistentPlacement>(live)
        {
            return placement;
        }
        self.resolve_placement_for_region(region, entity)
    }

    /// Marks an entity as permanently consumed/despawned in `region`.
    pub fn record_region_despawned(&mut self, region: RegionId, entity: EntityUuid) {
        let placement = self.resolve_placement_for_region(region, entity);
        self.record_placement_despawned(placement);
    }

    /// Marks a persistent placement as permanently despawned across both its home region and any
    /// destination region or `PersistentWorld` inbound record.
    pub fn record_placement_despawned(&mut self, placement: PersistentPlacementId) {
        let previous_dest = self
            .regions
            .get(&placement.home_region)
            .and_then(|r| r.persisted_entities.get(&placement.entity))
            .and_then(|state| match state {
                ChunkEntityState::Migrated { destination } => Some(*destination),
                _ => None,
            });
        if let Some(dest) = previous_dest {
            self.remove_inbound_from_target(dest, placement);
        }
        if let Some(active) = self.active_placements.remove(&placement)
            && let OwnershipTarget::Region(owner_region) = active.owner
            && let Some(owner_record) = self.regions.get_mut(&owner_region)
        {
            owner_record.live_entities.remove(&placement.entity);
        }
        let record = self.regions.entry(placement.home_region).or_default();
        record.live_entities.remove(&placement.entity);
        record.inbound_entities.remove(&placement);
        record
            .persisted_entities
            .insert(placement.entity, ChunkEntityState::Despawned);
        self.persistent_world.remove(&placement);
        self.bump_revision();
    }

    /// Marks an entity as permanently consumed/despawned in this 2D chunk (bridging to 3D `RegionId`).
    pub fn record_despawned(&mut self, chunk: ChunkCoord2d, scene: AssetId, entity: EntityUuid) {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.record_region_despawned(region, entity);
    }

    /// Despawns the entity from `world` if currently resident and persists its despawned state.
    pub fn despawn_and_record_region(
        &mut self,
        world: &mut World,
        region: RegionId,
        entity: EntityUuid,
    ) -> bool {
        let placement = self.resolve_placement_in_world(world, region, entity);
        let prev_active = self.active_placements.get(&placement).copied();
        let live = prev_active.map(|active| active.entity).or_else(|| {
            self.regions
                .get(&region)
                .and_then(|record| record.live_entities.get(&entity).copied())
        });
        let mut despawned_descendants = Vec::new();
        if let Some(live_entity) = live {
            let mut stack = Vec::new();
            if let Some(children) = world.get::<Children>(live_entity) {
                stack.extend(children.iter().copied());
            }
            while let Some(child) = stack.pop() {
                if let Some(&PersistentPlacement(child_placement)) =
                    world.get::<PersistentPlacement>(child)
                {
                    despawned_descendants.push((child_placement, child));
                }
                if let Some(children) = world.get::<Children>(child) {
                    stack.extend(children.iter().copied());
                }
            }
        }
        self.record_placement_despawned(placement);
        for (child_placement, child_entity) in despawned_descendants {
            if let Some(active) = self.active_placements.get(&child_placement).copied()
                && active.entity == child_entity
            {
                self.active_placements.remove(&child_placement);
                if let OwnershipTarget::Region(owner_region) = active.owner
                    && let Some(owner_record) = self.regions.get_mut(&owner_region)
                    && owner_record.live_entities.get(&child_placement.entity)
                        == Some(&child_entity)
                {
                    owner_record.live_entities.remove(&child_placement.entity);
                }
            }
        }
        if let Some(mut manager) = world.get_resource_mut::<SceneManager>() {
            manager.release_migrated_placement_lease(
                placement,
                prev_active.and_then(|active| active.instance),
            );
        }
        live.is_some_and(|live_entity| world.despawn(live_entity))
    }

    /// Despawns the entity from `world` if currently resident and persists its despawned state.
    pub fn despawn_and_record(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
    ) -> bool {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.despawn_and_record_region(world, region, entity)
    }

    /// Records a key-value mutation for a persistent placement regardless of whether it currently
    /// resides in its home region, a migrated destination region, or `PersistentWorld`.
    pub fn record_placement_mutated(
        &mut self,
        placement: PersistentPlacementId,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let key = key.into();
        let value = value.into();
        let existing_dest = self
            .regions
            .get(&placement.home_region)
            .and_then(|record| record.persisted_entities.get(&placement.entity))
            .and_then(|state| match state {
                ChunkEntityState::Migrated { destination } => Some(*destination),
                _ => None,
            });
        if let Some(dest) = existing_dest {
            let inbound_opt = match dest {
                OwnershipTarget::Region(dest_region) => self
                    .regions
                    .get_mut(&dest_region)
                    .and_then(|r| r.inbound_entities.get_mut(&placement)),
                OwnershipTarget::PersistentWorld => self.persistent_world.get_mut(&placement),
            };
            if let Some(inbound) = inbound_opt {
                let persisted = inbound
                    .persisted_state
                    .get_or_insert_with(PersistedEntityState::default);
                persisted.revision = persisted.revision.saturating_add(1);
                persisted.state.insert(key, value);
                let rev = persisted.revision;
                self.bump_revision();
                return rev;
            }
        }
        let record = self.regions.entry(placement.home_region).or_default();
        let entry = record
            .persisted_entities
            .entry(placement.entity)
            .or_insert_with(|| ChunkEntityState::Mutated {
                revision: 0,
                state: BTreeMap::new(),
            });
        let rev = match entry {
            ChunkEntityState::Mutated { revision, state } => {
                *revision = revision.saturating_add(1);
                state.insert(key, value);
                *revision
            }
            ChunkEntityState::Despawned | ChunkEntityState::Migrated { .. } => {
                let mut state = BTreeMap::new();
                state.insert(key, value);
                *entry = ChunkEntityState::Mutated { revision: 1, state };
                1
            }
        };
        self.bump_revision();
        rev
    }

    pub fn record_region_mutated(
        &mut self,
        region: RegionId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let placement = self.resolve_placement_for_region(region, entity);
        self.record_placement_mutated(placement, key, value)
    }

    /// Records a key-value mutation for an entity and returns its updated monotonic revision.
    pub fn record_mutated(
        &mut self,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.record_region_mutated(region, entity, key, value)
    }

    /// Validates codec bounds before recording a key-value mutation for a persistent placement.
    pub fn try_record_placement_mutated(
        &mut self,
        placement: PersistentPlacementId,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let key = key.into();
        let value = value.into();
        if key.len() > MAX_STRING_BYTES || value.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let existing_record = self.regions.get(&placement.home_region);
        if existing_record.is_none() && self.regions.len() >= MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        let existing_entity =
            existing_record.and_then(|rec| rec.persisted_entities.get(&placement.entity));
        if existing_entity.is_none() {
            if let Some(rec) = existing_record
                && rec.persisted_entities.len() >= MAX_ENTITIES_PER_CHUNK
            {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            let total_entities: usize = self
                .regions
                .values()
                .map(|rec| rec.persisted_entities.len() + rec.inbound_entities.len())
                .sum::<usize>()
                + self.persistent_world.len();
            if total_entities >= MAX_TOTAL_ENTITIES {
                return Err(PartitionLedgerError::LimitExceeded("total entities"));
            }
        } else {
            match existing_entity {
                Some(ChunkEntityState::Mutated { state, .. }) => {
                    if !state.contains_key(&key) && state.len() >= MAX_STATE_PAIRS_PER_ENTITY {
                        return Err(PartitionLedgerError::LimitExceeded(
                            "state pairs per entity",
                        ));
                    }
                }
                Some(ChunkEntityState::Migrated { destination }) => {
                    let target_state = match destination {
                        OwnershipTarget::Region(dest_region) => self
                            .regions
                            .get(dest_region)
                            .and_then(|rec| rec.inbound_entities.get(&placement))
                            .and_then(|inbound| inbound.persisted_state.as_ref()),
                        OwnershipTarget::PersistentWorld => self
                            .persistent_world
                            .get(&placement)
                            .and_then(|inbound| inbound.persisted_state.as_ref()),
                    };
                    if let Some(persisted) = target_state
                        && !persisted.state.contains_key(&key)
                        && persisted.state.len() >= MAX_STATE_PAIRS_PER_ENTITY
                    {
                        return Err(PartitionLedgerError::LimitExceeded(
                            "state pairs per entity",
                        ));
                    }
                }
                Some(ChunkEntityState::Despawned) | None => {}
            }
        }
        Ok(self.record_placement_mutated(placement, key, value))
    }

    /// Validates codec bounds before recording a key-value mutation.
    pub fn try_record_region_mutated(
        &mut self,
        region: RegionId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let placement = self.resolve_placement_for_region(region, entity);
        self.try_record_placement_mutated(placement, key, value)
    }

    /// Validates codec bounds before recording a key-value mutation (2D bridge).
    pub fn try_record_mutated(
        &mut self,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.try_record_region_mutated(region, entity, key, value)
    }

    pub fn record_placement_mutated_in_world(
        &mut self,
        world: &mut World,
        placement: PersistentPlacementId,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let revision = self.record_placement_mutated(placement, key, value);
        self.sync_live_placement_component(world, placement, revision);
        revision
    }

    pub fn record_region_mutated_in_world(
        &mut self,
        world: &mut World,
        region: RegionId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let placement = self.resolve_placement_in_world(world, region, entity);
        self.record_placement_mutated_in_world(world, placement, key, value)
    }

    /// Records a mutation and updates [`ChunkEntityPersistedState`] on the live ECS entity.
    pub fn record_mutated_in_world(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.record_region_mutated_in_world(world, region, entity, key, value)
    }

    /// Validated counterpart to [`Self::record_mutated_in_world`].
    pub fn try_record_mutated_in_world(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let region = self.resolve_2d_write_region(chunk, scene);
        let placement = self.resolve_placement_in_world(world, region, entity);
        let revision = self.try_record_placement_mutated(placement, key, value)?;
        self.sync_live_placement_component(world, placement, revision);
        Ok(revision)
    }

    fn sync_live_placement_component(
        &self,
        world: &mut World,
        placement: PersistentPlacementId,
        revision: u64,
    ) {
        let live = self
            .active_placements
            .get(&placement)
            .map(|active| (active.entity, active.owner))
            .or_else(|| {
                self.regions
                    .get(&placement.home_region)
                    .and_then(|record| record.live_entities.get(&placement.entity).copied())
                    .map(|entity| (entity, OwnershipTarget::Region(placement.home_region)))
            });
        let Some((live_entity, owner)) = live else {
            return;
        };
        let Some(persisted) = self.placement_persisted_state(placement) else {
            return;
        };
        let region = match owner {
            OwnershipTarget::Region(region) => region,
            OwnershipTarget::PersistentWorld => placement.home_region,
        };
        let component = ChunkEntityPersistedState {
            chunk: ChunkCoord2d::from_grid_coord(region.coord()),
            region,
            entity: placement.entity,
            revision,
            state: persisted.state,
        };
        if let Ok(mut target) = world.get_entity_mut(live_entity) {
            target.insert(component);
        }
    }

    fn remove_inbound_from_target(
        &mut self,
        target: OwnershipTarget,
        placement: PersistentPlacementId,
    ) {
        match target {
            OwnershipTarget::Region(region) => {
                if let Some(record) = self.regions.get_mut(&region) {
                    record.inbound_entities.remove(&placement);
                }
            }
            OwnershipTarget::PersistentWorld => {
                self.persistent_world.remove(&placement);
            }
        }
    }

    /// Records an atomic ownership migration (`A -> B`, `B -> C`, `C -> A`, `A -> PersistentWorld`,
    /// or `PersistentWorld -> B`) preserving orthogonal `PersistedEntityState`, world pose, and
    /// live descendant placement bindings.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_migration(
        &mut self,
        placement: PersistentPlacementId,
        destination: OwnershipTarget,
        template_scene: AssetId,
        template_entity: EntityUuid,
        absolute_translation: [f64; 3],
        rotation: Quat,
        scale: Vec3,
        live_entity: Entity,
        dest_instance: Option<(SceneInstanceId, u64)>,
        descendants: &[(PersistentPlacementId, Entity)],
    ) {
        let persisted_state = self.placement_persisted_state(placement);
        // Remove any previous inbound record at prior owner.
        let prev_dest = self
            .regions
            .get(&placement.home_region)
            .and_then(|r| r.persisted_entities.get(&placement.entity))
            .and_then(|state| match state {
                ChunkEntityState::Migrated { destination } => Some(*destination),
                _ => None,
            });
        if let Some(prev) = prev_dest {
            self.remove_inbound_from_target(prev, placement);
        }
        if let Some(prev_active) = self.active_placements.remove(&placement)
            && let OwnershipTarget::Region(prev_region) = prev_active.owner
            && let Some(prev_record) = self.regions.get_mut(&prev_region)
            && prev_record.live_entities.get(&placement.entity) == Some(&prev_active.entity)
        {
            prev_record.live_entities.remove(&placement.entity);
        } else if let Some(home_record) = self.regions.get_mut(&placement.home_region)
            && home_record.live_entities.get(&placement.entity) == Some(&live_entity)
        {
            home_record.live_entities.remove(&placement.entity);
        }

        // Home region records outbound migration pointer so authored row is suppressed on reload.
        let home_record = self.regions.entry(placement.home_region).or_default();
        home_record
            .persisted_entities
            .insert(placement.entity, ChunkEntityState::Migrated { destination });

        // Store durable inbound record at destination owner.
        let normalized_rotation = if rotation.is_finite() && rotation.length_squared() > 0.0 {
            rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        let inbound = MigratedInboundRecord {
            placement,
            template_scene,
            template_entity,
            absolute_translation: WorldPoint3d::from_array(absolute_translation),
            rotation: normalized_rotation,
            scale,
            persisted_state,
        };
        match destination {
            OwnershipTarget::Region(dest_region) => {
                let dest_record = self.regions.entry(dest_region).or_default();
                dest_record.inbound_entities.insert(placement, inbound);
                dest_record
                    .live_entities
                    .insert(placement.entity, live_entity);
            }
            OwnershipTarget::PersistentWorld => {
                self.persistent_world.insert(placement, inbound);
            }
        }
        let (instance, generation) = match dest_instance {
            Some((id, gen_id)) => (Some(id), gen_id),
            None => (None, 0),
        };
        self.active_placements.insert(
            placement,
            ActivePlacement {
                owner: destination,
                instance,
                generation,
                entity: live_entity,
            },
        );

        // Move descendant live bindings so they never linger pointing at the source region.
        for &(desc_placement, desc_entity) in descendants {
            if let Some(prev_active) = self.active_placements.remove(&desc_placement)
                && let OwnershipTarget::Region(prev_region) = prev_active.owner
                && let Some(prev_record) = self.regions.get_mut(&prev_region)
                && prev_record.live_entities.get(&desc_placement.entity)
                    == Some(&prev_active.entity)
            {
                prev_record.live_entities.remove(&desc_placement.entity);
            } else if let Some(home_record) = self.regions.get_mut(&desc_placement.home_region)
                && home_record.live_entities.get(&desc_placement.entity) == Some(&desc_entity)
            {
                home_record.live_entities.remove(&desc_placement.entity);
            }
            if let OwnershipTarget::Region(dest_region) = destination {
                let dest_record = self.regions.entry(dest_region).or_default();
                dest_record
                    .live_entities
                    .insert(desc_placement.entity, desc_entity);
            }
            self.active_placements.insert(
                desc_placement,
                ActivePlacement {
                    owner: destination,
                    instance,
                    generation,
                    entity: desc_entity,
                },
            );
        }

        self.bump_revision();
    }

    /// Updates saved world poses of any live `PersistentWorld` or inbound migrated entities owned by
    /// `region` right before `instance` detaches and begins retiring, guarding against stale
    /// `(instance, generation)` notifications.
    pub(crate) fn on_region_retiring(
        &mut self,
        world: &World,
        region: RegionId,
        instance: SceneInstanceId,
        generation: u64,
    ) {
        let Some(record) = self.regions.get_mut(&region) else {
            return;
        };
        // Stale generation guard: never clear a newer activation at the same RegionId.
        if record.active_instance != Some((instance, generation)) {
            return;
        }
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        for (&placement, inbound) in &mut record.inbound_entities {
            if let Some(active) = self.active_placements.get(&placement)
                && active.owner == OwnershipTarget::Region(region)
                && active.instance == Some(instance)
                && active.generation == generation
                && let Some((transform, exempt)) = extract_local_origin_pose(world, active.entity)
            {
                let world_pos = if exempt {
                    transform.translation.as_dvec3().to_array()
                } else {
                    origin.local_to_world_f64(transform.translation)
                };
                if world_pos.into_iter().all(f64::is_finite)
                    && transform.rotation.is_finite()
                    && transform.rotation.length_squared() > 0.0
                    && transform.scale.is_finite()
                {
                    inbound.absolute_translation = WorldPoint3d::from_array(world_pos);
                    inbound.rotation = transform.rotation.normalize();
                    inbound.scale = transform.scale;
                }
            }
        }
        self.active_placements.retain(|_, active| {
            !(active.owner == OwnershipTarget::Region(region)
                && active.instance == Some(instance)
                && active.generation == generation)
        });
        record.active_instance = None;
        record.live_entities.clear();
    }

    /// Refreshes world poses of all currently live migrated/persistent-world entities from `world`
    /// before taking a save snapshot (useful when saving while regions are still loaded!).
    pub fn refresh_live_poses(&mut self, world: &World) {
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        for (&placement, active) in &self.active_placements {
            let Some((transform, exempt)) = extract_local_origin_pose(world, active.entity) else {
                continue;
            };
            let world_pos = if exempt {
                transform.translation.as_dvec3().to_array()
            } else {
                origin.local_to_world_f64(transform.translation)
            };
            if !(world_pos.into_iter().all(f64::is_finite)
                && transform.rotation.is_finite()
                && transform.rotation.length_squared() > 0.0
                && transform.scale.is_finite())
            {
                continue;
            }
            let target = match active.owner {
                OwnershipTarget::Region(region) => self
                    .regions
                    .get_mut(&region)
                    .and_then(|r| r.inbound_entities.get_mut(&placement)),
                OwnershipTarget::PersistentWorld => self.persistent_world.get_mut(&placement),
            };
            if let Some(inbound) = target {
                inbound.absolute_translation = WorldPoint3d::from_array(world_pos);
                inbound.rotation = transform.rotation.normalize();
                inbound.scale = transform.scale;
            }
        }
    }

    /// Commits a pre-`Ready` atomic publish into the ledger strictly after validation and state
    /// appliers succeed and CAS passes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_region_publish(
        &mut self,
        region: RegionId,
        instance: SceneInstanceId,
        generation: u64,
        authored_live: &[(EntityUuid, Entity)],
        inbound_live: &[(PersistentPlacementId, Entity)],
        inbound_descendants: &[(PersistentPlacementId, Entity)],
        suppressed_despawned: usize,
        suppressed_migrated: usize,
        restored_mutated: usize,
    ) {
        let record = self.regions.entry(region).or_default();
        record.active_instance = Some((instance, generation));
        record.visit_count = record.visit_count.saturating_add(1);
        record.live_entities.clear();
        for &(uuid, entity) in authored_live {
            record.live_entities.insert(uuid, entity);
            self.active_placements.insert(
                PersistentPlacementId::new(region, uuid),
                ActivePlacement {
                    owner: OwnershipTarget::Region(region),
                    instance: Some(instance),
                    generation,
                    entity,
                },
            );
        }
        for &(placement, entity) in inbound_live {
            record.live_entities.insert(placement.entity, entity);
            self.active_placements.insert(
                placement,
                ActivePlacement {
                    owner: OwnershipTarget::Region(region),
                    instance: Some(instance),
                    generation,
                    entity,
                },
            );
        }
        for &(placement, entity) in inbound_descendants {
            record.live_entities.insert(placement.entity, entity);
            self.active_placements.insert(
                placement,
                ActivePlacement {
                    owner: OwnershipTarget::Region(region),
                    instance: Some(instance),
                    generation,
                    entity,
                },
            );
        }
        self.despawned_entities_suppressed = self
            .despawned_entities_suppressed
            .saturating_add(suppressed_despawned as u64);
        self.migrated_entities_suppressed = self
            .migrated_entities_suppressed
            .saturating_add(suppressed_migrated as u64);
        self.mutated_entities_restored = self
            .mutated_entities_restored
            .saturating_add(restored_mutated as u64);
        self.inbound_entities_spawned = self
            .inbound_entities_spawned
            .saturating_add(inbound_live.len() as u64);
    }

    /// Clears live handles on chunk unload while retaining persisted entity states and visit count.
    pub fn on_chunk_unloaded(&mut self, chunk: impl Into<ChunkLookup>) {
        if let Some(region) = self.resolve_lookup(chunk.into())
            && let Some(record) = self.regions.get_mut(&region)
        {
            if let Some((instance, generation)) = record.active_instance.take() {
                self.active_placements.retain(|_, active| {
                    !(active.owner == OwnershipTarget::Region(region)
                        && active.instance == Some(instance)
                        && active.generation == generation)
                });
            }
            record.live_entities.clear();
        }
    }

    /// Reconciles one newly ready chunk instance against live entities and persisted state.
    ///
    /// Note: `WorldPartitionPlugin` now performs ledger suppression, inbound restoration, and
    /// typed appliers **pre-`Ready`** during atomic publish so live streaming has zero pop-in.
    /// This helper remains available for direct unit tests and manual callers.
    pub fn reconcile_chunk(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        instance: SceneInstanceId,
        spawned: &[(EntityUuid, Entity)],
    ) -> ReconcileChunkReport {
        let region = self.resolve_2d_write_region(chunk, scene);
        if self.active_instance(region) == Some(instance) {
            return ReconcileChunkReport {
                chunk,
                already_reconciled: true,
                ..Default::default()
            };
        }

        let mut report = ReconcileChunkReport {
            chunk,
            ..Default::default()
        };

        let mut old_active = None;
        let stale_entities: Vec<Entity> = self
            .regions
            .get_mut(&region)
            .map(|record| {
                if let Some((old_instance, old_gen)) = record.active_instance.take() {
                    old_active = Some((old_instance, old_gen));
                    if old_instance != instance
                        && let Some(mut manager) = world.get_resource_mut::<SceneManager>()
                    {
                        manager.despawn_scene(old_instance);
                    }
                }
                std::mem::take(&mut record.live_entities)
                    .into_values()
                    .collect()
            })
            .unwrap_or_default();
        if let Some((old_instance, old_gen)) = old_active {
            self.active_placements.retain(|_, active| {
                !(active.owner == OwnershipTarget::Region(region)
                    && active.instance == Some(old_instance)
                    && active.generation == old_gen)
            });
        }
        for stale in stale_entities {
            if world.despawn(stale) {
                report.duplicates_prevented += 1;
                self.duplicate_spawns_prevented = self.duplicate_spawns_prevented.saturating_add(1);
            }
        }

        let mut actions = Vec::with_capacity(spawned.len());
        let mut seen_in_batch = BTreeSet::new();
        {
            let record = self.regions.entry(region).or_default();
            record.active_instance = Some((instance, 0));
            record.visit_count = record.visit_count.saturating_add(1);
            for &(entity_uuid, entity) in spawned {
                if !seen_in_batch.insert(entity_uuid) {
                    actions.push(ReconcileAction::DespawnDuplicate(entity));
                    continue;
                }
                match record.persisted_entities.get(&entity_uuid) {
                    Some(ChunkEntityState::Despawned | ChunkEntityState::Migrated { .. }) => {
                        actions.push(ReconcileAction::SuppressDespawned(entity));
                    }
                    Some(ChunkEntityState::Mutated { revision, state }) => {
                        record.live_entities.insert(entity_uuid, entity);
                        self.active_placements.insert(
                            PersistentPlacementId::new(region, entity_uuid),
                            ActivePlacement {
                                owner: OwnershipTarget::Region(region),
                                instance: Some(instance),
                                generation: 0,
                                entity,
                            },
                        );
                        actions.push(ReconcileAction::RestoreMutated(
                            entity,
                            ChunkEntityPersistedState {
                                chunk,
                                region,
                                entity: entity_uuid,
                                revision: *revision,
                                state: state.clone(),
                            },
                        ));
                    }
                    None => {
                        record.live_entities.insert(entity_uuid, entity);
                        self.active_placements.insert(
                            PersistentPlacementId::new(region, entity_uuid),
                            ActivePlacement {
                                owner: OwnershipTarget::Region(region),
                                instance: Some(instance),
                                generation: 0,
                                entity,
                            },
                        );
                        report.spawned_fresh += 1;
                    }
                }
            }
        }

        for action in actions {
            match action {
                ReconcileAction::DespawnDuplicate(entity) => {
                    world.despawn(entity);
                    report.duplicates_prevented += 1;
                    self.duplicate_spawns_prevented =
                        self.duplicate_spawns_prevented.saturating_add(1);
                }
                ReconcileAction::SuppressDespawned(entity) => {
                    world.despawn(entity);
                    report.suppressed_despawned += 1;
                    self.despawned_entities_suppressed =
                        self.despawned_entities_suppressed.saturating_add(1);
                }
                ReconcileAction::RestoreMutated(entity, component) => {
                    if let Ok(mut target) = world.get_entity_mut(entity) {
                        target.insert(component);
                        report.restored_mutated += 1;
                        self.mutated_entities_restored =
                            self.mutated_entities_restored.saturating_add(1);
                    }
                }
            }
        }

        report
    }

    /// Reconciles any ready partition chunks not yet bound in this ledger.
    ///
    /// With pre-`Ready` atomic restoration active on `SceneManager`, chunks loaded through
    /// `WorldPartitionPlugin` are already reconciled before `Ready`, so calling this returns an
    /// empty vector unless chunks were loaded before the ledger resource was inserted.
    pub fn reconcile_world(world: &mut World) -> Vec<ReconcileChunkReport> {
        if !world.contains_resource::<PartitionChunkLedger>()
            || !world.contains_resource::<SceneManager>()
        {
            return Vec::new();
        }
        let mut reports = Vec::new();
        world.resource_scope(|world, mut ledger: Mut<PartitionChunkLedger>| {
            let manager = world.resource::<SceneManager>();
            let mut ready: BTreeMap<RegionId, SceneInstanceId> = world
                .get_resource::<WorldPartitionState>()
                .into_iter()
                .flat_map(WorldPartitionState::resident_regions)
                .filter(|&(_, instance)| manager.state(instance) == Some(&SceneLoadState::Ready))
                .collect();
            for (region, instance) in manager.ready_region_instances() {
                ready.entry(region).or_insert(instance);
            }
            let mut stale_regions = Vec::new();
            for (&region, record) in &mut ledger.regions {
                if let Some((active_inst, active_gen)) = record.active_instance
                    && !ready.contains_key(&region)
                    && manager.state(active_inst) != Some(&SceneLoadState::Ready)
                {
                    record.active_instance = None;
                    record.live_entities.clear();
                    stale_regions.push((region, active_inst, active_gen));
                }
            }
            for (region, active_inst, active_gen) in stale_regions {
                ledger.active_placements.retain(|_, active| {
                    !(active.owner == OwnershipTarget::Region(region)
                        && active.instance == Some(active_inst)
                        && active.generation == active_gen)
                });
            }
            for (region, instance) in ready {
                if ledger.active_instance(region) == Some(instance) {
                    continue;
                }
                let entities: Vec<_> = world
                    .resource::<SceneManager>()
                    .entities(instance)
                    .map(|map| map.iter().map(|(&uuid, &entity)| (uuid, entity)).collect())
                    .unwrap_or_default();
                reports.push(ledger.reconcile_chunk(
                    world,
                    ChunkCoord2d::from_grid_coord(region.coord()),
                    region.scene,
                    instance,
                    &entities,
                ));
            }
        });
        reports
    }
}

enum ReconcileAction {
    DespawnDuplicate(Entity),
    SuppressDespawned(Entity),
    RestoreMutated(Entity, ChunkEntityPersistedState),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset_id(n: u8) -> AssetId {
        format!("0193f200-2222-7000-8000-0000000000{n:02x}")
            .parse()
            .unwrap()
    }

    fn entity_id(n: u8) -> EntityUuid {
        format!("0193f200-3333-7000-8000-0000000000{n:02x}")
            .parse()
            .unwrap()
    }

    fn push_str(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }

    fn push_region(out: &mut Vec<u8>, region: RegionId) {
        out.extend_from_slice(&region.x.to_le_bytes());
        out.extend_from_slice(&region.y.to_le_bytes());
        out.extend_from_slice(&region.z.to_le_bytes());
        out.extend_from_slice(region.scene.as_uuid().as_bytes());
    }

    #[test]
    fn decode_rejects_duplicate_state_keys_entities_and_chunks() {
        let scene_a = asset_id(1);
        let scene_b = asset_id(2);
        let entity_a = entity_id(1);
        let region_a = RegionId::new(scene_a, [0, 0, 0]);

        // 1. Duplicate state key inside a mutated entity.
        let mut dup_key = Vec::new();
        dup_key.extend_from_slice(LEDGER_MAGIC);
        dup_key.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dup_key.extend_from_slice(&1u32.to_le_bytes());
        push_region(&mut dup_key, region_a);
        dup_key.extend_from_slice(&1u64.to_le_bytes());
        dup_key.extend_from_slice(&1u32.to_le_bytes());
        dup_key.extend_from_slice(entity_a.as_uuid().as_bytes());
        dup_key.push(1);
        dup_key.extend_from_slice(&1u64.to_le_bytes());
        dup_key.extend_from_slice(&2u32.to_le_bytes());
        push_str(&mut dup_key, "door");
        push_str(&mut dup_key, "open");
        push_str(&mut dup_key, "door");
        push_str(&mut dup_key, "closed");
        dup_key.extend_from_slice(&0u32.to_le_bytes()); // inbound
        dup_key.extend_from_slice(&0u32.to_le_bytes()); // persistent_world
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dup_key),
            Err(PartitionLedgerError::DuplicateEntry("entity state key"))
        );

        // 2. Duplicate entity UUID inside a single region.
        let mut dup_entity = Vec::new();
        dup_entity.extend_from_slice(LEDGER_MAGIC);
        dup_entity.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dup_entity.extend_from_slice(&1u32.to_le_bytes());
        push_region(&mut dup_entity, region_a);
        dup_entity.extend_from_slice(&1u64.to_le_bytes());
        dup_entity.extend_from_slice(&2u32.to_le_bytes());
        dup_entity.extend_from_slice(entity_a.as_uuid().as_bytes());
        dup_entity.push(0);
        dup_entity.extend_from_slice(entity_a.as_uuid().as_bytes());
        dup_entity.push(0);
        dup_entity.extend_from_slice(&0u32.to_le_bytes());
        dup_entity.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dup_entity),
            Err(PartitionLedgerError::DuplicateEntry("chunk entity"))
        );

        // 3. Duplicate RegionId rejected, while distinct 3D coords or scenes pass.
        let mut dup_chunk = Vec::new();
        dup_chunk.extend_from_slice(LEDGER_MAGIC);
        dup_chunk.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dup_chunk.extend_from_slice(&2u32.to_le_bytes());
        for _ in 0..2 {
            push_region(&mut dup_chunk, RegionId::new(scene_a, [-1, 2, -3]));
            dup_chunk.extend_from_slice(&1u64.to_le_bytes());
            dup_chunk.extend_from_slice(&0u32.to_le_bytes());
            dup_chunk.extend_from_slice(&0u32.to_le_bytes());
        }
        dup_chunk.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dup_chunk),
            Err(PartitionLedgerError::DuplicateEntry("chunk record"))
        );

        let distinct_3d = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![
                ChunkStateSnapshot {
                    region: RegionId::new(scene_a, [-1, 2, -3]),
                    visit_count: 1,
                    entities: Vec::new(),
                    inbound: Vec::new(),
                },
                ChunkStateSnapshot {
                    region: RegionId::new(scene_a, [-1, 2, 4]),
                    visit_count: 2,
                    entities: Vec::new(),
                    inbound: Vec::new(),
                },
                ChunkStateSnapshot {
                    region: RegionId::new(scene_b, [-1, 2, -3]),
                    visit_count: 3,
                    entities: Vec::new(),
                    inbound: Vec::new(),
                },
            ],
            persistent_world: Vec::new(),
        };
        let encoded = distinct_3d.try_encode_bytes().unwrap();
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap(),
            distinct_3d
        );
    }

    #[test]
    fn codec_enforces_count_and_string_limits() {
        let scene = asset_id(1);
        let entity = entity_id(1);
        let region = RegionId::new(scene, [0, 0, 0]);

        let mut huge_chunks = Vec::new();
        huge_chunks.extend_from_slice(LEDGER_MAGIC);
        huge_chunks.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_chunks.extend_from_slice(&((MAX_LEDGER_CHUNKS as u32) + 1).to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_chunks),
            Err(PartitionLedgerError::LimitExceeded("chunk count"))
        );

        let mut huge_entities = Vec::new();
        huge_entities.extend_from_slice(LEDGER_MAGIC);
        huge_entities.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_entities.extend_from_slice(&1u32.to_le_bytes());
        push_region(&mut huge_entities, region);
        huge_entities.extend_from_slice(&1u64.to_le_bytes());
        huge_entities.extend_from_slice(&((MAX_ENTITIES_PER_CHUNK as u32) + 1).to_le_bytes());
        huge_entities.extend_from_slice(&0u32.to_le_bytes());
        huge_entities.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_entities),
            Err(PartitionLedgerError::LimitExceeded("entities per chunk"))
        );

        let mut huge_pairs = Vec::new();
        huge_pairs.extend_from_slice(LEDGER_MAGIC);
        huge_pairs.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_pairs.extend_from_slice(&1u32.to_le_bytes());
        push_region(&mut huge_pairs, region);
        huge_pairs.extend_from_slice(&1u64.to_le_bytes());
        huge_pairs.extend_from_slice(&1u32.to_le_bytes());
        huge_pairs.extend_from_slice(entity.as_uuid().as_bytes());
        huge_pairs.push(1);
        huge_pairs.extend_from_slice(&1u64.to_le_bytes());
        huge_pairs.extend_from_slice(&((MAX_STATE_PAIRS_PER_ENTITY as u32) + 1).to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_pairs),
            Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity"
            ))
        );

        let mut huge_str = Vec::new();
        huge_str.extend_from_slice(LEDGER_MAGIC);
        huge_str.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_str.extend_from_slice(&1u32.to_le_bytes());
        push_region(&mut huge_str, region);
        huge_str.extend_from_slice(&1u64.to_le_bytes());
        huge_str.extend_from_slice(&1u32.to_le_bytes());
        huge_str.extend_from_slice(entity.as_uuid().as_bytes());
        huge_str.push(1);
        huge_str.extend_from_slice(&1u64.to_le_bytes());
        huge_str.extend_from_slice(&1u32.to_le_bytes());
        huge_str.extend_from_slice(&((MAX_STRING_BYTES as u32) + 1).to_le_bytes());
        huge_str.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_str),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );

        let oversized_snapshot = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![ChunkStateSnapshot {
                region,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity,
                    state: ChunkEntityState::Mutated {
                        revision: 1,
                        state: [("k".to_owned(), "x".repeat(MAX_STRING_BYTES + 1))]
                            .into_iter()
                            .collect(),
                    },
                }],
                inbound: Vec::new(),
            }],
            persistent_world: Vec::new(),
        };
        assert_eq!(
            oversized_snapshot.try_encode_bytes(),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );
    }

    #[test]
    fn default_snapshot_roundtrips_and_invalid_version_fails_encode_before_writing() {
        let default_snapshot = PartitionLedgerSnapshot::default();
        assert_eq!(
            default_snapshot.version,
            PartitionLedgerSnapshot::CURRENT_VERSION
        );
        let encoded = default_snapshot.try_encode_bytes().unwrap();
        assert_eq!(default_snapshot.encode_bytes().unwrap(), encoded);
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap(),
            default_snapshot
        );

        for bad_version in [0_u32, 2, 99, u32::MAX] {
            let invalid = PartitionLedgerSnapshot {
                version: bad_version,
                regions: Vec::new(),
                persistent_world: Vec::new(),
            };
            assert_eq!(
                invalid.try_encode_bytes(),
                Err(PartitionLedgerError::UnsupportedVersion(bad_version))
            );
            assert_eq!(
                invalid.encode_bytes(),
                Err(PartitionLedgerError::UnsupportedVersion(bad_version))
            );
        }
    }

    #[test]
    fn encode_rejects_payload_budget_overflow_before_allocating_output_buffer() {
        let scene = asset_id(1);
        let entity = entity_id(1);
        let value = "v".repeat(MAX_STRING_BYTES);
        let state: BTreeMap<String, String> = (0..1_050)
            .map(|i| (format!("k{i:04}"), value.clone()))
            .collect();
        let oversized_entity = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![ChunkStateSnapshot {
                region: RegionId::new(scene, [0, 0, 0]),
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity,
                    state: ChunkEntityState::Mutated { revision: 1, state },
                }],
                inbound: Vec::new(),
            }],
            persistent_world: Vec::new(),
        };
        assert_eq!(
            oversized_entity.validate_and_measure(),
            Err(PartitionLedgerError::LimitExceeded("payload bytes"))
        );
        assert_eq!(
            oversized_entity.try_encode_bytes(),
            Err(PartitionLedgerError::LimitExceeded("payload bytes"))
        );

        let mut writer = BoundedWriter::with_capacity(0).unwrap();
        assert_eq!(
            writer.reserve_for(MAX_LEDGER_PAYLOAD_BYTES + 1),
            Err(PartitionLedgerError::LimitExceeded("payload bytes"))
        );
        assert_eq!(writer.out.capacity(), 0);
    }

    #[test]
    fn record_mutated_oversized_value_returns_typed_save_error_and_try_record_guards_writes() {
        let chunk = ChunkCoord2d::new(0, 0);
        let scene = asset_id(1);
        let entity = entity_id(1);

        let mut ledger = PartitionChunkLedger::new();
        assert_eq!(
            ledger.record_mutated(
                chunk,
                scene,
                entity,
                "note",
                "x".repeat(MAX_STRING_BYTES + 1)
            ),
            1
        );
        assert_eq!(
            ledger.snapshot().encode_bytes(),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );

        let mut guarded = PartitionChunkLedger::new();
        assert_eq!(
            guarded
                .try_record_mutated(chunk, scene, entity, "k", "x".repeat(MAX_STRING_BYTES + 1),),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );
        assert!(guarded.entity_state((chunk, scene), entity).is_none());

        for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
            assert_eq!(
                guarded
                    .try_record_mutated(chunk, scene, entity, format!("k{i:04}"), "ok")
                    .unwrap(),
                (i + 1) as u64
            );
        }
        assert_eq!(
            guarded.try_record_mutated(chunk, scene, entity, "overflow_key", "no"),
            Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity"
            ))
        );
        assert_eq!(
            guarded
                .try_record_mutated(chunk, scene, entity, "k0000", "updated")
                .unwrap(),
            (MAX_STATE_PAIRS_PER_ENTITY + 1) as u64
        );
        let bytes = guarded.snapshot().encode_bytes().unwrap();
        let decoded = PartitionLedgerSnapshot::decode_bytes(&bytes).unwrap();
        assert_eq!(decoded, guarded.snapshot());
    }

    #[test]
    fn schema_postcard_roundtrip_preserves_3d_regions_migrations_and_persistent_world() {
        use nara_reflect::Schema;

        let region_a = RegionId::new(asset_id(1), [0, 0, -2]);
        let region_b = RegionId::new(asset_id(2), [1, -1, 3]);
        let chest = entity_id(1);
        let door = entity_id(2);
        let npc = entity_id(3);
        let companion = entity_id(4);

        let mut ledger = PartitionChunkLedger::new();
        ledger.record_region_despawned(region_a, chest);
        ledger.record_region_mutated(region_a, door, "open", "true");
        ledger.record_region_mutated(region_a, npc, "dialog", "greeted");
        let npc_placement = PersistentPlacementId::new(region_a, npc);
        ledger.record_migration(
            npc_placement,
            OwnershipTarget::Region(region_b),
            region_a.scene,
            npc,
            [128.5, 4.0, -32.25],
            Quat::from_rotation_y(0.5),
            Vec3::new(1.0, 1.25, 1.0),
            Entity::from_bits(10),
            Some((SceneInstanceId::from_raw(2), 1)),
            &[],
        );
        let comp_placement = PersistentPlacementId::new(region_a, companion);
        ledger.record_migration(
            comp_placement,
            OwnershipTarget::PersistentWorld,
            region_a.scene,
            companion,
            [5000.0, 12.0, -9000.0],
            Quat::IDENTITY,
            Vec3::ONE,
            Entity::from_bits(11),
            None,
            &[],
        );

        let snapshot = ledger.snapshot();
        let postcard_bytes = snapshot.encode_postcard().unwrap();
        let decoded = PartitionLedgerSnapshot::decode_postcard(&postcard_bytes).unwrap();
        assert_eq!(decoded, snapshot);

        let binary_bytes = snapshot.encode_bytes().unwrap();
        let decoded_bin = PartitionLedgerSnapshot::decode_bytes(&binary_bytes).unwrap();
        assert_eq!(decoded_bin, snapshot);
    }

    #[test]
    fn snapshot_bijection_and_unit_quaternion_validation() {
        use nara_reflect::Schema;

        let region_a = RegionId::new(asset_id(1), [0, 0, 0]);
        let region_b = RegionId::new(asset_id(2), [1, 0, 0]);
        let region_c = RegionId::new(asset_id(3), [2, 0, 0]);
        let npc = entity_id(7);
        let placement = PersistentPlacementId::new(region_a, npc);

        let valid_record = MigratedInboundRecord {
            placement,
            template_scene: region_a.scene,
            template_entity: npc,
            absolute_translation: WorldPoint3d::new(10.0, 2.0, -3.0),
            rotation: Quat::from_rotation_y(0.75),
            scale: Vec3::ONE,
            persisted_state: None,
        };

        // 1. Dangling Migrated pointer with no inbound record must be rejected everywhere.
        let dangling = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![ChunkStateSnapshot {
                region: region_a,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity: npc,
                    state: ChunkEntityState::Migrated {
                        destination: OwnershipTarget::Region(region_b),
                    },
                }],
                inbound: Vec::new(),
            }],
            persistent_world: Vec::new(),
        };
        assert_eq!(
            dangling.validate(),
            Err(PartitionLedgerError::InconsistentMigrationState)
        );
        assert_eq!(
            dangling.encode_bytes(),
            Err(PartitionLedgerError::InconsistentMigrationState)
        );
        assert!(
            dangling.encode_postcard().is_err(),
            "Schema::encode_postcard must also reject inconsistent migration snapshots"
        );

        // Craft matching wire bytes for dangling pointer and verify decode_bytes rejects it.
        let mut dangling_wire = Vec::new();
        dangling_wire.extend_from_slice(LEDGER_MAGIC);
        dangling_wire.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dangling_wire.extend_from_slice(&1u32.to_le_bytes());
        push_region(&mut dangling_wire, region_a);
        dangling_wire.extend_from_slice(&1u64.to_le_bytes());
        dangling_wire.extend_from_slice(&1u32.to_le_bytes());
        dangling_wire.extend_from_slice(npc.as_uuid().as_bytes());
        dangling_wire.push(2); // Migrated
        dangling_wire.push(0); // Region
        push_region(&mut dangling_wire, region_b);
        dangling_wire.extend_from_slice(&0u32.to_le_bytes()); // inbound
        dangling_wire.extend_from_slice(&0u32.to_le_bytes()); // persistent_world
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dangling_wire),
            Err(PartitionLedgerError::InconsistentMigrationState)
        );

        // 2. Orphan inbound record without a matching Migrated pointer must be rejected.
        let orphan_inbound = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![ChunkStateSnapshot {
                region: region_b,
                visit_count: 1,
                entities: Vec::new(),
                inbound: vec![valid_record.clone()],
            }],
            persistent_world: Vec::new(),
        };
        assert_eq!(
            orphan_inbound.validate(),
            Err(PartitionLedgerError::InconsistentMigrationState)
        );

        // 3. Mismatched destination (A points to B, but inbound lives in C) must be rejected.
        let wrong_dest = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![
                ChunkStateSnapshot {
                    region: region_a,
                    visit_count: 1,
                    entities: vec![ChunkEntityStateSnapshot {
                        entity: npc,
                        state: ChunkEntityState::Migrated {
                            destination: OwnershipTarget::Region(region_b),
                        },
                    }],
                    inbound: Vec::new(),
                },
                ChunkStateSnapshot {
                    region: region_c,
                    visit_count: 1,
                    entities: Vec::new(),
                    inbound: vec![valid_record.clone()],
                },
            ],
            persistent_world: Vec::new(),
        };
        assert_eq!(
            wrong_dest.validate(),
            Err(PartitionLedgerError::InconsistentMigrationState)
        );

        // 4. Non-unit quaternion fails has_valid_pose()/validate(), while local_transform normalizes.
        let mut non_unit = valid_record;
        non_unit.rotation = Quat::from_xyzw(0.0, 2.0, 0.0, 2.0);
        assert!(!non_unit.has_valid_pose());
        let local = non_unit.local_transform(WorldOriginOffset3d::default(), false);
        assert!(
            (local.rotation.length_squared() - 1.0).abs() <= 1e-5,
            "local_transform must normalize rotation, got {:?}",
            local.rotation
        );
        let bad_pose_snapshot = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions: vec![ChunkStateSnapshot {
                region: region_a,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity: npc,
                    state: ChunkEntityState::Migrated {
                        destination: OwnershipTarget::PersistentWorld,
                    },
                }],
                inbound: Vec::new(),
            }],
            persistent_world: vec![non_unit],
        };
        assert_eq!(
            bad_pose_snapshot.validate(),
            Err(PartitionLedgerError::InvalidPose)
        );
    }

    #[test]
    fn try_record_region_mutated_enforces_state_pair_limit_on_migrated_entities() {
        let region_a = RegionId::new(asset_id(1), [0, 0, 0]);
        let region_b = RegionId::new(asset_id(2), [1, 0, 0]);
        let npc_region = entity_id(10);
        let npc_pw = entity_id(11);

        let mut ledger = PartitionChunkLedger::new();
        let placement_b = PersistentPlacementId::new(region_a, npc_region);
        ledger.record_migration(
            placement_b,
            OwnershipTarget::Region(region_b),
            region_a.scene,
            npc_region,
            [1.0, 2.0, 3.0],
            Quat::IDENTITY,
            Vec3::ONE,
            Entity::from_bits(1),
            Some((SceneInstanceId::from_raw(2), 1)),
            &[],
        );
        let placement_pw = PersistentPlacementId::new(region_a, npc_pw);
        ledger.record_migration(
            placement_pw,
            OwnershipTarget::PersistentWorld,
            region_a.scene,
            npc_pw,
            [4.0, 5.0, 6.0],
            Quat::IDENTITY,
            Vec3::ONE,
            Entity::from_bits(2),
            None,
            &[],
        );

        // Mutate migrated entity via its CURRENT region (region_b) up to MAX_STATE_PAIRS_PER_ENTITY!
        for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
            assert_eq!(
                ledger
                    .try_record_region_mutated(region_b, npc_region, format!("k{i:04}"), "v")
                    .unwrap(),
                (i + 1) as u64
            );
        }
        assert_eq!(
            ledger.try_record_region_mutated(region_b, npc_region, "overflow", "no"),
            Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity"
            ))
        );
        // Updating an existing key still succeeds.
        assert_eq!(
            ledger
                .try_record_region_mutated(region_b, npc_region, "k0000", "updated")
                .unwrap(),
            (MAX_STATE_PAIRS_PER_ENTITY + 1) as u64
        );
        // Ensure no corrupt entry was added to region_b's persisted_entities!
        assert!(ledger.entity_state(region_b, npc_region).is_none());

        // Same limit enforced for PersistentWorld entities!
        for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
            assert_eq!(
                ledger
                    .try_record_region_mutated(region_a, npc_pw, format!("p{i:04}"), "v")
                    .unwrap(),
                (i + 1) as u64
            );
        }
        assert_eq!(
            ledger.try_record_region_mutated(region_a, npc_pw, "overflow", "no"),
            Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity"
            ))
        );
    }
}
