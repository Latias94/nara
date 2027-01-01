//! Sparse collision cells and independent acknowledgements for a runtime tilemap.
use super::{
    TerrainGroupMask, TileAutoLayerDef, TileDefinition, TileIndex, TileRuleLookup, TileSetAsset,
    TileTerrain, TileTerrainId, TileTransform,
};
use crate::{AssetSlotRevision, Handle};
use nara_core::{Color, Vec2};
use nara_ecs::bevy_ecs::change_detection::Tick;
use nara_ecs::{Entity, World};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};

use super::SYNC_CHUNK_SIDE;
pub type TilePoint = (i32, i32);
type Chunk = BTreeMap<TilePoint, TileDefinition>;

/// Inclusive bounds, including at the extremes of the signed tile domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRect {
    pub min: TilePoint,
    pub max: TilePoint,
}

impl TileRect {
    pub fn cell(x: i32, y: i32) -> Self {
        Self {
            min: (x, y),
            max: (x, y),
        }
    }
    pub fn union(self, other: Self) -> Self {
        Self {
            min: (self.min.0.min(other.min.0), self.min.1.min(other.min.1)),
            max: (self.max.0.max(other.max.0), self.max.1.max(other.max.1)),
        }
    }
    pub fn expanded(self, cells: i32) -> Self {
        Self {
            min: (
                self.min.0.saturating_sub(cells),
                self.min.1.saturating_sub(cells),
            ),
            max: (
                self.max.0.saturating_add(cells),
                self.max.1.saturating_add(cells),
            ),
        }
    }
    pub fn chunks(self) -> Self {
        Self {
            min: chunk(self.min),
            max: chunk(self.max),
        }
    }
    pub fn contains(self, (x, y): TilePoint) -> bool {
        (self.min.0..=self.max.0).contains(&x) && (self.min.1..=self.max.1).contains(&y)
    }
}

fn chunk((x, y): TilePoint) -> TilePoint {
    (x.div_euclid(SYNC_CHUNK_SIDE), y.div_euclid(SYNC_CHUNK_SIDE))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TilemapDirtyRegion {
    /// Input edits, before chunk alignment or radius expansion.
    pub last_dirty_bounds: Option<TileRect>,
    /// Sparse source records visited for chunks, or output cells patched for navigation.
    pub last_scanned_cells: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TilemapSyncRevisions {
    /// Authored inputs, including manual orientation and tint edits.
    pub edit_revision: u64,
    /// Last input revision which changed a logical owner or collision metadata.
    pub logical_revision: u64,
    pub render_rev: u64,
    pub physics_rev: u64,
    pub nav_rev: u64,
    pub lighting_rev: u64,
    pub render: TilemapDirtyRegion,
    pub physics: TilemapDirtyRegion,
    pub nav: TilemapDirtyRegion,
    pub lighting: TilemapDirtyRegion,
}

#[derive(Clone, Copy, Debug)]
pub enum TilemapConsumer {
    Render,
    Physics,
    Nav,
    Lighting,
}

/// Inputs retained for rollback. Generated visual candidates are never logical cells.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogicalTile {
    Terrain {
        id: TileTerrainId,
        group_mask: TerrainGroupMask,
        color: Color,
    },
    Manual {
        tile: TileIndex,
        transform: TileTransform,
        color: Color,
    },
}

/// Shared across checkpoints until a rules, seed or grid change.
#[derive(Debug, PartialEq, Eq)]
pub struct TilemapTerrainConfig {
    pub lookup: Arc<TileRuleLookup<'static>>,
    pub layers: Arc<[TileAutoLayerDef]>,
    pub seed: u64,
    /// Authored maps have a finite extent, including empty corners.
    pub bounds: Option<TileRect>,
}

impl TileTerrain {
    /// Explicit collision memberships take precedence over terrain groups.
    /// Zero in both fields preserves the physics mode's default memberships.
    pub fn logical_collision(&self) -> TileDefinition {
        let mut tile = self.collision;
        if tile.collision_group == 0 {
            tile.collision_group = self.group_mask.0;
        }
        tile
    }
}

impl TileSetAsset {
    /// Resolve an authored cell before visual hydration. An invalid terrain ID
    /// never falls through to a potentially unrelated visual atlas entry.
    pub fn logical_collision(
        &self,
        terrain: Option<TileTerrainId>,
        packed: u16,
    ) -> Option<TileDefinition> {
        if let Some(id) = terrain {
            return self
                .terrains
                .get(usize::from(id.0))
                .map(TileTerrain::logical_collision);
        }
        self.tiles.get(usize::from(packed.checked_sub(1)?)).copied()
    }
}

type RestoreHandler = fn(&mut World, Entity, &TilemapMutationLog);

/// One log per map. Clones share edits across fixed-step and presentation systems.
#[derive(Clone, Debug, nara_ecs::Component)]
pub struct TilemapMutationLog {
    state: Arc<Mutex<TilemapSnapshot>>,
    source: Option<HydratedSource>,
    intent: Option<(Tick, Arc<[u16]>)>,
    on_restore: Option<RestoreHandler>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HydratedSource(pub Tick, pub Handle<TileSetAsset>, pub AssetSlotRevision);

impl PartialEq for TilemapMutationLog {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

#[derive(Clone, Debug, Default)]
pub struct TilemapSnapshot {
    tile_size: Vec2,
    chunks: BTreeMap<TilePoint, Arc<Chunk>>,
    cells: BTreeMap<TilePoint, Arc<BTreeMap<TilePoint, LogicalTile>>>,
    pub terrain: Option<Arc<TilemapTerrainConfig>>,
    pub definitions: Arc<[TileDefinition]>,
    // Revisions rewind. Optimistic readers also need a non-rewinding token.
    epoch: u64,
    nav_rebuild: bool,
    revisions: TilemapSyncRevisions,
    pending: [Option<TileRect>; 4],
    physics_chunks: Arc<BTreeSet<TilePoint>>,
    lighting_chunks: Arc<BTreeSet<TilePoint>>,
}

impl TilemapMutationLog {
    pub fn new(tile_size: Vec2) -> Self {
        Self {
            state: Arc::new(Mutex::new(TilemapSnapshot {
                tile_size,
                ..Default::default()
            })),
            source: None,
            intent: None,
            on_restore: None,
        }
    }
    pub fn with_source(mut self, source: HydratedSource) -> Self {
        self.source = Some(source);
        self
    }
    pub fn with_intent(mut self, intent: Option<(Tick, Arc<[u16]>)>) -> Self {
        self.intent = intent;
        self
    }
    /// A seed change updates the component tick without replacing logical inputs.
    pub fn matches_intent(&self, intent: Option<(Tick, &[u16])>) -> bool {
        match (&self.intent, intent) {
            (Some((old, cells)), Some((tick, now))) => *old == tick || cells.as_ref() == now,
            (None, None) => true,
            _ => false,
        }
    }
    pub fn source(&self) -> Option<HydratedSource> {
        self.source
    }
    pub fn snapshot(&self) -> MutexGuard<'_, TilemapSnapshot> {
        loop {
            let mut state = match self.state.lock() {
                Ok(state) => return state,
                Err(error) => error.into_inner(),
            };
            // Logical cells and raw collisions can be edited independently. Neither
            // plane can reconstruct the other after an interrupted mutation. Publish
            // an empty epoch. Immutable configuration still applies to future edits.
            let empty = TilemapSnapshot {
                tile_size: state.tile_size,
                definitions: Arc::clone(&state.definitions),
                terrain: state.terrain.clone(),
                epoch: state.epoch.wrapping_add(1),
                nav_rebuild: true,
                ..Default::default()
            };
            let retired = std::mem::replace(&mut *state, empty);
            self.state.clear_poison();
            drop(state);
            drop(retired);
        }
    }
    /// Non-rewinding invalidation token for derived planes. Reading it also
    /// completes any pending poison recovery, even without a logical edit.
    pub fn epoch(&self) -> u64 {
        self.snapshot().epoch()
    }
    /// Register a presentation cache rebuilder without depending on a specific renderer.
    pub fn with_restore_handler(mut self, handler: RestoreHandler) -> Self {
        self.on_restore = Some(handler);
        self
    }
    /// Copy-on-write chunks retain the logical and consumer state at a fixed boundary.
    pub fn checkpoint(&self) -> TilemapSnapshot {
        self.snapshot().clone()
    }
    pub fn restore(&self, saved: &TilemapSnapshot) {
        let mut restored = saved.clone();
        // Navigation is an external product. Its contents may be from a discarded
        // timeline even when saved.pending is empty and the revision matches.
        restored.nav_rebuild = true;
        let mut state = self.snapshot();
        restored.epoch = state.epoch.wrapping_add(1);
        std::mem::swap(&mut *state, &mut restored);
    }
    /// Rebind the original handle and synchronize any resident presentation owner.
    pub fn restore_entity(&self, world: &mut World, entity: Entity, saved: &TilemapSnapshot) {
        self.restore(saved);
        if world
            .get::<Self>(entity)
            .is_none_or(|log| log != self || log.source != self.source || log.intent != self.intent)
        {
            world.entity_mut(entity).insert(self.clone());
        }
        if let Some(handler) = self.on_restore {
            handler(world, entity, self);
        }
    }
    /// Independent copy for a cloned runtime map. New consumers need initial data.
    pub fn fork(&self) -> Self {
        let mut state = self.checkpoint();
        state.revisions = TilemapSyncRevisions {
            edit_revision: state.revisions.edit_revision,
            logical_revision: state.revisions.logical_revision,
            ..Default::default()
        };
        let bounds = state.collision_bounds();
        state.pending.fill(bounds);
        state.physics_chunks = Arc::new(state.chunks.keys().copied().collect());
        state.lighting_chunks = state.physics_chunks.clone();
        Self {
            state: Arc::new(Mutex::new(state)),
            source: None,
            intent: None,
            on_restore: self.on_restore,
        }
    }
    pub fn revisions(&self) -> TilemapSyncRevisions {
        self.snapshot().revisions
    }
    /// Record a raw collision edit for a headless map.
    pub fn record(&self, point: TilePoint, tile: TileDefinition) {
        self.snapshot().record(point, tile);
    }
}

impl TilemapSnapshot {
    pub fn tile_size(&self) -> Vec2 {
        self.tile_size
    }
    pub fn set_tile_size(&mut self, size: Vec2) {
        if self.tile_size != size {
            self.tile_size = size;
            self.nav_rebuild = true;
        }
    }
    pub fn revisions(&self) -> TilemapSyncRevisions {
        self.revisions
    }
    pub fn pending(&self, consumer: TilemapConsumer) -> Option<TileRect> {
        self.pending[consumer as usize]
    }
    /// Exact dirty chunks, including chunks whose last solid was removed.
    pub fn pending_physics_chunks(&self) -> &BTreeSet<TilePoint> {
        &self.physics_chunks
    }
    pub fn pending_lighting_chunks(&self) -> &BTreeSet<TilePoint> {
        &self.lighting_chunks
    }
    pub fn collision_chunk(&self, key: TilePoint) -> Option<&Chunk> {
        self.chunks.get(&key).map(Arc::as_ref)
    }
    pub fn collision_chunk_count(&self) -> usize {
        self.chunks.len()
    }
    pub fn collision_chunks(&self) -> impl Iterator<Item = (TilePoint, &Chunk)> {
        self.chunks
            .iter()
            .map(|(&key, cells)| (key, cells.as_ref()))
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn nav_rebuild_required(&self) -> bool {
        self.nav_rebuild
    }
    pub fn logical_cell(&self, point: TilePoint) -> Option<LogicalTile> {
        self.cells.get(&chunk(point))?.get(&point).copied()
    }
    pub fn logical_cells(&self) -> impl Iterator<Item = (TilePoint, LogicalTile)> + '_ {
        self.cells
            .values()
            .flat_map(|chunk| chunk.iter().map(|(&p, &cell)| (p, cell)))
    }
    pub fn terrain_at(&self, point: TilePoint) -> Option<TileTerrainId> {
        match self.logical_cell(point)? {
            LogicalTile::Terrain { id, .. } => Some(id),
            LogicalTile::Manual { .. } => None,
        }
    }
    fn collision_bounds(&self) -> Option<TileRect> {
        self.chunks
            .values()
            .flat_map(|cells| cells.keys())
            .map(|&(x, y)| TileRect::cell(x, y))
            .reduce(TileRect::union)
    }
    pub fn solid_count(&self) -> usize {
        self.chunks
            .values()
            .flat_map(|chunk| chunk.values())
            .filter(|tile| tile.solid && !tile.one_way)
            .count()
    }
    pub fn solid(&self, point: TilePoint) -> bool {
        self.collision_chunk(chunk(point))
            .and_then(|cells| cells.get(&point))
            .is_some_and(|tile| tile.solid && !tile.one_way)
    }
    /// Replace one logical input. Manual UV and tint edits only affect rendering.
    pub fn set_logical_cell(
        &mut self,
        point: TilePoint,
        cell: Option<LogicalTile>,
        tile: TileDefinition,
    ) {
        let previous = self.logical_cell(point);
        let key = chunk(point);
        let collision = self
            .collision_chunk(key)
            .and_then(|cells| cells.get(&point))
            .copied();
        let changed = collision != (tile.solid || tile.one_way).then_some(tile);
        if previous != cell {
            if let Some(cell) = cell {
                Arc::make_mut(self.cells.entry(key).or_default()).insert(point, cell);
            } else if let Some(cells) = self.cells.get_mut(&key) {
                Arc::make_mut(cells).remove(&point);
                if cells.is_empty() {
                    self.cells.remove(&key);
                }
            }
        }
        let visual_only = matches!(
            (previous, cell),
            (
                Some(LogicalTile::Manual { .. }),
                Some(LogicalTile::Manual { .. })
            )
        );
        if changed || (previous != cell && !visual_only) {
            self.record(point, tile);
        } else if previous != cell {
            self.revisions.edit_revision = self.revisions.edit_revision.saturating_add(1);
            self.record_visual(point);
        }
    }
    pub fn record(&mut self, point: TilePoint, tile: TileDefinition) {
        let key = chunk(point);
        if tile.solid || tile.one_way {
            Arc::make_mut(self.chunks.entry(key).or_default()).insert(point, tile);
        } else if let Some(cells) = self.chunks.get_mut(&key) {
            Arc::make_mut(cells).remove(&point);
            if cells.is_empty() {
                self.chunks.remove(&key);
            }
        }
        self.revisions.edit_revision = self.revisions.edit_revision.saturating_add(1);
        self.revisions.logical_revision = self.revisions.edit_revision;
        Arc::make_mut(&mut self.physics_chunks).insert(key);
        Arc::make_mut(&mut self.lighting_chunks).insert(key);
        let cell = TileRect::cell(point.0, point.1);
        for bounds in &mut self.pending {
            *bounds = Some(bounds.map_or(cell, |old| old.union(cell)));
        }
    }
    fn invalidate(&mut self, consumer: TilemapConsumer, bounds: TileRect) {
        let pending = &mut self.pending[consumer as usize];
        *pending = Some(pending.map_or(bounds, |old| old.union(bounds)));
    }
    pub fn record_visual(&mut self, (x, y): TilePoint) {
        self.invalidate(TilemapConsumer::Render, TileRect::cell(x, y));
    }
    /// Call only after publishing the product built from this locked snapshot.
    pub fn commit(&mut self, consumer: TilemapConsumer, scanned: usize) {
        match consumer {
            TilemapConsumer::Physics => self.physics_chunks = Arc::default(),
            TilemapConsumer::Lighting => self.lighting_chunks = Arc::default(),
            TilemapConsumer::Nav => self.nav_rebuild = false,
            TilemapConsumer::Render => {}
        }
        let stats = TilemapDirtyRegion {
            last_dirty_bounds: self.pending[consumer as usize].take(),
            last_scanned_cells: scanned,
        };
        let r = &mut self.revisions;
        let (rev, report) = match consumer {
            TilemapConsumer::Render => (&mut r.render_rev, &mut r.render),
            TilemapConsumer::Physics => (&mut r.physics_rev, &mut r.physics),
            TilemapConsumer::Nav => (&mut r.nav_rev, &mut r.nav),
            TilemapConsumer::Lighting => (&mut r.lighting_rev, &mut r.lighting),
        };
        *rev = if matches!(consumer, TilemapConsumer::Render) {
            r.edit_revision
        } else {
            r.logical_revision
        };
        *report = stats;
    }
}

#[cfg(all(test, panic = "unwind"))]
#[test]
fn interrupted_tile_edit_fences_consumers_and_accepts_checkpoint_restore() {
    let log = TilemapMutationLog::new(Vec2::splat(16.0));
    let solid = TileDefinition {
        solid: true,
        ..Default::default()
    };
    log.record((1, 2), solid);
    let saved = log.checkpoint();
    let reader = log.clone();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut state = log.snapshot();
            state.record((3, 4), solid);
            state.commit(TilemapConsumer::Lighting, 2);
            panic!("interrupted tile edit");
        }))
        .is_err()
    );
    let clean = reader.checkpoint();
    assert!(!log.state.is_poisoned());
    assert_ne!(clean.epoch(), saved.epoch());
    assert!(clean.nav_rebuild_required());
    assert_eq!(clean.tile_size(), saved.tile_size());
    assert_eq!(clean.collision_chunk_count(), 0);
    assert_eq!(clean.revisions(), TilemapSyncRevisions::default());
    log.restore(&saved);
    let restored = reader.snapshot();
    assert_ne!(restored.epoch(), clean.epoch());
    assert!(restored.solid((1, 2)));
    assert!(!restored.solid((3, 4)));
}
