use super::{PickTileLayer2d, Pickable2d};
use nara_asset::tilemap::{
    LogicalTile, TileCoord, TileGridTopology, TileRect, TilemapMutationLog, TilemapTerrainConfig,
};
use nara_core::Vec2;
use nara_ecs::{Commands, Component, DetectChangesMut, Entity, Query, With, Without};
use std::sync::Arc;

/// Follow the entity's shared TilemapMutationLog before pointer dispatch.
/// Indices follow renderer plane order, back to front. The manual plane follows
/// auto layers with negative Z offsets and is index zero on a code-first map.
/// Use [crate::pick_tilemap_layer!] to also initialize projection and painter order.
#[derive(Component, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[require(Pickable2d)]
pub struct PickTilemapLayer2d {
    pub layer_index: usize,
}

/// Bundle for a render Tilemap. Spawn alongside the map, e.g.
/// `let picks = pick_tilemap_layer!(&map, 0); world.spawn((map, picks));`
/// The macro reads renderer-only metadata at the call site so picking also
/// works in sprite-only builds. The shared log tracks subsequent cell edits.
/// Recreate this bundle if the map or renderer-only metadata changes. For maps
/// already bundled with their mutation log, insert only the marker and layer.
#[macro_export]
macro_rules! pick_tilemap_layer {
    ($map:expr,$index:expr $(,)?) => {{
        let map = $map;
        let layer_index = $index;
        let log = map.mutation_log().clone();
        let mut layer = $crate::PickTileLayer2d::new(
            map.tile_size,
            0,
            0,
            map.layer.index,
            ::std::vec::Vec::new(),
        )
        .with_projection(map.projection)
        .with_sort_key(map.sort_key);
        layer.y_sort_anchor = map.y_sort_anchor;
        layer.sync_from_tilemap_layer(&log, layer_index);
        ($crate::PickTilemapLayer2d { layer_index }, log, layer)
    }};
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Source {
    log: TilemapMutationLog,
    epoch: u64,
    revision: u64,
    terrain: Option<Arc<TilemapTerrainConfig>>,
    index: usize,
    auto: Option<(u16, TileGridTopology)>,
}

impl PickTileLayer2d {
    // A clone of a mutation log still follows live writes. Fork once so that
    // sparse occupancy and rule resolution both read the submitted generation.
    pub(super) fn freeze(
        layer: Option<&Self>,
        link: Option<&PickTilemapLayer2d>,
        log: Option<&TilemapMutationLog>,
    ) -> Option<Self> {
        Self::freeze_with(layer, link, log, TilemapMutationLog::fork)
    }

    fn freeze_with(
        layer: Option<&Self>,
        link: Option<&PickTilemapLayer2d>,
        log: Option<&TilemapMutationLog>,
        fork: impl FnOnce(&TilemapMutationLog) -> TilemapMutationLog,
    ) -> Option<Self> {
        let mut layer = layer
            .cloned()
            .unwrap_or_else(|| Self::new(Vec2::ZERO, 0, 0, 0, Vec::new()));
        if let Some(link) = link {
            let log = log?;
            layer.sync_from_tilemap_layer(log, link.layer_index);
        }
        if layer.width == 0 || layer.height == 0 {
            return None;
        }
        if layer.cells.is_empty()
            && let Some(source) = layer.source.as_mut()
        {
            // A fork preserves the revision and epoch. Reuse the bounds unless a writer
            // advanced the log between synchronization and freezing the sparse plane.
            let frozen = fork(&source.log);
            source.log = frozen.clone();
            if link.is_some() {
                let index = source.index;
                layer.sync_from_tilemap_layer(&frozen, index);
            }
        }
        if !layer.cells.is_empty() {
            // A dense manual plane is already self-contained.
            layer.source = None;
        }
        (layer.width != 0 && layer.height != 0).then_some(layer)
    }

    pub(super) fn local_offset(&self) -> Vec2 {
        if matches!(
            self.source.as_ref().and_then(|s| s.auto),
            Some((_, TileGridTopology::DualGrid))
        ) {
            self.tile_size * 0.5
        } else {
            Vec2::ZERO
        }
    }
    pub(super) fn occupied(&self, cell: TileCoord, x: usize, y: usize) -> bool {
        if let Some(source) = &self.source
            && self.cells.is_empty()
        {
            let state = source.log.snapshot();
            let point = (cell.x, cell.y);
            let Some((id, topology)) = source.auto else {
                return matches!(state.logical_cell(point), Some(LogicalTile::Manual { .. }));
            };
            let Some(config) = &source.terrain else {
                return false;
            };
            if topology == TileGridTopology::DualGrid
                && !config
                    .bounds
                    .is_some_and(|b| dual_bounds(b).contains(point))
                && ![(0, 0), (0, 1), (1, 0), (1, 1)]
                    .into_iter()
                    .any(|(dx, dy)| {
                        cell.x
                            .checked_add(dx)
                            .zip(cell.y.checked_add(dy))
                            .is_some_and(|p| state.terrain_at(p).is_some())
                    })
            {
                return false;
            }
            return config
                .lookup
                .resolve_layer_cell(id, point, |p| state.terrain_at(p), config.seed)
                .is_some();
        }
        y.checked_mul(self.width as usize)
            .and_then(|row| row.checked_add(x))
            .and_then(|i| self.cells.get(i))
            .is_some_and(|&v| v != 0)
    }

    /// Initialize occupancy from `map.mutation_log()`. The log carries tile size
    /// and logical state. Set projection and painter metadata on the layer.
    #[must_use]
    pub fn from_tilemap_layer(log: &TilemapMutationLog, layer_index: usize) -> Option<Self> {
        let mut layer = Self::new(Vec2::ZERO, 0, 0, 0, Vec::new());
        layer.sync_from_tilemap_layer(log, layer_index);
        layer.source.is_some().then_some(layer)
    }

    /// Return true on refresh. The shared log can change without an ECS change
    /// tick. Compare its identity, restore epoch and revision before scanning cells.
    pub fn sync_from_tilemap_layer(&mut self, log: &TilemapMutationLog, index: usize) -> bool {
        let state = log.snapshot();
        let revision = state.revisions().edit_revision;
        let epoch = state.epoch();
        if let Some(s) = &self.source
            && &s.log == log
            && s.index == index
            && s.revision == revision
            && s.epoch == epoch
            && self.tile_size == state.tile_size()
            && match (&s.terrain, &state.terrain) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        {
            return false;
        }
        let planes = state
            .terrain
            .as_ref()
            .map_or(&[][..], |t| t.layers.as_ref());
        if index > planes.len() {
            let changed = self.source.take().is_some() || self.width != 0 || self.height != 0;
            self.width = 0;
            self.height = 0;
            self.cells.clear();
            return changed;
        }
        let manual = planes.partition_point(|p| p.z_order_offset < 0);
        let auto = (index != manual).then(|| {
            let p = &planes[index - usize::from(index > manual)];
            (p.id, p.topology)
        });
        let dual = matches!(auto, Some((_, TileGridTopology::DualGrid)));
        let points = || {
            state.logical_cells().filter_map(|(p, cell)| {
                (matches!(cell, LogicalTile::Terrain { .. }) == auto.is_some()).then_some(p)
            })
        };
        let mut bounds = points()
            .map(|(x, y)| TileRect::cell(x, y))
            .reduce(TileRect::union);
        if dual {
            let finite = state.terrain.as_ref().and_then(|t| t.bounds);
            bounds = bounds
                .into_iter()
                .chain(finite)
                .reduce(TileRect::union)
                .map(dual_bounds);
        }
        self.tile_size = state.tile_size();
        self.cells.clear();
        self.width = 0;
        self.height = 0;
        self.origin_x = 0;
        self.origin_y = 0;
        if let Some(rect) = bounds {
            (self.origin_x, self.origin_y) = rect.min;
            self.width = rect.max.0.abs_diff(rect.min.0).saturating_add(1);
            self.height = rect.max.1.abs_diff(rect.min.1).saturating_add(1);
            // Resolve rule planes and widely separated chunks on demand instead
            // of allocating a dense rectangle across potentially empty space.
            let area = u64::from(self.width) * u64::from(self.height);
            if auto.is_none() && area <= 1 << 20 {
                self.cells.resize(area as usize, 0);
                for (x, y) in points() {
                    self.cells[y.abs_diff(self.origin_y) as usize * self.width as usize
                        + x.abs_diff(self.origin_x) as usize] = 1;
                }
            }
        }
        self.source = Some(Box::new(Source {
            log: log.clone(),
            epoch,
            revision,
            terrain: state.terrain.clone(),
            index,
            auto,
        }));
        true
    }
}

fn dual_bounds(mut rect: TileRect) -> TileRect {
    rect.min = (rect.min.0.saturating_sub(1), rect.min.1.saturating_sub(1));
    rect
}

type Updates<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static TilemapMutationLog,
        &'static PickTilemapLayer2d,
        Option<&'static mut PickTileLayer2d>,
    ),
>;
type Detached<'w, 's> = Query<
    'w,
    's,
    Entity,
    (
        With<PickTileLayer2d>,
        With<PickTilemapLayer2d>,
        Without<TilemapMutationLog>,
    ),
>;

pub(super) fn sync_layers(mut commands: Commands, mut updates: Updates, detached: Detached) {
    for (entity, log, link, layer) in &mut updates {
        if let Some(mut layer) = layer {
            if layer
                .bypass_change_detection()
                .sync_from_tilemap_layer(log, link.layer_index)
            {
                layer.set_changed();
            }
        } else if let Some(layer) = PickTileLayer2d::from_tilemap_layer(log, link.layer_index) {
            commands.entity(entity).insert(layer);
        }
    }
    for entity in &detached {
        commands.entity(entity).remove::<PickTileLayer2d>();
    }
}

#[test]
fn empty_or_absent_planes_never_fork_the_live_log() {
    let log = TilemapMutationLog::new(Vec2::ONE);
    let layer = PickTileLayer2d::from_tilemap_layer(&log, 0).unwrap();
    for layer_index in [0, 1] {
        let link = PickTilemapLayer2d { layer_index };
        assert!(
            PickTileLayer2d::freeze_with(Some(&layer), Some(&link), Some(&log), |_| {
                panic!("no occupancy to freeze")
            })
            .is_none()
        );
    }
}
