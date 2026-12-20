//! Sparse collision cells and independent acknowledgements for a runtime tilemap.
use super::TileDefinition;
use crate::{AssetSlotRevision, Handle};
use nara_core::Vec2;
use nara_ecs::bevy_ecs::change_detection::Tick;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};

pub const SYNC_CHUNK_SIDE: i32 = 32;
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
    pub edit_revision: u64,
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

/// One log per map. Clones share edits across fixed-step and presentation systems.
/// Each consumer has one pending rectangle regardless of how far it lags behind.
#[derive(Clone, Debug, nara_ecs::Component)]
pub struct TilemapMutationLog(Arc<Mutex<TilemapSnapshot>>, Option<HydratedSource>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HydratedSource(
    pub Tick,
    pub Handle<super::TileSetAsset>,
    pub AssetSlotRevision,
);

impl PartialEq for TilemapMutationLog {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct TilemapSnapshot {
    tile_size: Vec2,
    chunks: BTreeMap<TilePoint, Chunk>,
    revisions: TilemapSyncRevisions,
    pending: [Option<TileRect>; 4],
}

impl TilemapMutationLog {
    pub fn new(tile_size: Vec2) -> Self {
        Self(
            Arc::new(Mutex::new(TilemapSnapshot {
                tile_size,
                ..Default::default()
            })),
            None,
        )
    }
    /// Tag a published ECS component so fixed simulation can detect a newer
    /// authored grid before the presentation schedule runs again.
    pub fn with_source(mut self, source: HydratedSource) -> Self {
        self.1 = Some(source);
        self
    }
    pub fn source(&self) -> Option<HydratedSource> {
        self.1
    }
    pub fn snapshot(&self) -> MutexGuard<'_, TilemapSnapshot> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }
    /// Independent copy for a cloned runtime map. New consumers need initial data.
    pub fn fork(&self) -> Self {
        let mut state = self.snapshot().clone();
        state.revisions = TilemapSyncRevisions {
            edit_revision: state.revisions.edit_revision,
            ..Default::default()
        };
        let bounds = state
            .chunks
            .values()
            .flat_map(|cells| cells.keys())
            .map(|&(x, y)| TileRect::cell(x, y))
            .reduce(TileRect::union);
        state.pending.fill(bounds);
        Self(Arc::new(Mutex::new(state)), None)
    }
    pub fn revisions(&self) -> TilemapSyncRevisions {
        self.snapshot().revisions
    }
    /// Record a visual edit too, even if its collision definition did not change.
    pub fn record(&self, point: TilePoint, tile: TileDefinition) {
        self.snapshot().record(point, tile);
    }
}

impl TilemapSnapshot {
    pub fn tile_size(&self) -> Vec2 {
        self.tile_size
    }
    pub fn set_tile_size(&mut self, size: Vec2) {
        self.tile_size = size;
    }
    pub fn revisions(&self) -> TilemapSyncRevisions {
        self.revisions
    }
    pub fn pending(&self, consumer: TilemapConsumer) -> Option<TileRect> {
        self.pending[consumer as usize]
    }
    pub fn collision_chunks(&self) -> impl Iterator<Item = (TilePoint, &Chunk)> {
        self.chunks.iter().map(|(&key, cells)| (key, cells))
    }
    pub fn solid(&self, point: TilePoint) -> bool {
        self.chunks
            .get(&chunk(point))
            .and_then(|cells| cells.get(&point))
            .is_some_and(|tile| tile.solid && !tile.one_way)
    }
    pub fn record(&mut self, point: TilePoint, tile: TileDefinition) {
        let key = chunk(point);
        if tile.solid || tile.one_way {
            self.chunks.entry(key).or_default().insert(point, tile);
        } else if let Some(cells) = self.chunks.get_mut(&key) {
            cells.remove(&point);
            if cells.is_empty() {
                self.chunks.remove(&key);
            }
        }
        self.revisions.edit_revision = self.revisions.edit_revision.saturating_add(1);
        let cell = TileRect::cell(point.0, point.1);
        for bounds in &mut self.pending {
            *bounds = Some(bounds.map_or(cell, |old| old.union(cell)));
        }
    }
    /// Call only after publishing the product built from this locked snapshot.
    pub fn commit(&mut self, consumer: TilemapConsumer, scanned: usize) {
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
        *rev = r.edit_revision;
        *report = stats;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_consumers_catch_up_to_one_edit_revision() {
        use TilemapConsumer::*;
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut state = log.snapshot();
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        for y in 0..64 {
            state.record((32, y), solid);
        }
        for reader in [Render, Nav, Lighting] {
            state.commit(reader, 64);
        }
        state.record((32, 32), TileDefinition::default());
        assert!(!state.solid((32, 32)));
        assert_eq!(
            state.pending(Physics),
            Some(TileRect {
                min: (32, 0),
                max: (32, 63)
            })
        );
        state.commit(Physics, 63);
        for reader in [Render, Nav, Lighting] {
            assert_eq!(state.pending(reader), Some(TileRect::cell(32, 32)));
            state.commit(reader, 1);
        }
        let r = state.revisions();
        assert_eq!(
            [r.render_rev, r.physics_rev, r.nav_rev, r.lighting_rev],
            [r.edit_revision; 4]
        );
        assert_eq!(r.edit_revision, 65);
    }
}
