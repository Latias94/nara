use std::collections::{BTreeSet, HashMap};

use glam::DVec2;
use rstar::{RTree, primitives::GeomWithData};

use super::{NavTileBounds, NavTileConfig, NavTileCoord};

/// Pending and running rebuilds for one mesh. A pending tile keeps its place across edits
/// and stores one rectangle enclosing the footprints that changed in that tile.
#[derive(Debug, Default)]
pub struct DirtyNavTiles {
    pending: HashMap<NavTileCoord, PendingTile>,
    running: HashMap<NavTileCoord, u64>,
    priority: RTree<ReadyTile>,
    fifo: BTreeSet<(u64, u64, NavTileCoord)>,
    delayed: BTreeSet<(u64, NavTileCoord)>,
    frame: u64,
}

type ReadyTile = GeomWithData<[f64; 2], (u64, NavTileCoord)>;

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingTile {
    pub(super) epoch: u64,
    pub(super) generation: u64,
    footprint: Option<NavTileBounds>,
    sequence: u64,
    enqueued_at: u64,
    ready_at: u64,
    retries: u32,
}

impl PendingTile {
    pub(super) fn translate_origin(&mut self, delta: DVec2) {
        self.footprint = self.footprint.map(|bounds| bounds.translated(delta));
    }
}

impl DirtyNavTiles {
    pub(super) fn translate_origin(&mut self, delta: DVec2, config: NavTileConfig) {
        for pending in self.pending.values_mut() {
            pending.translate_origin(delta);
        }
        self.priority = RTree::bulk_load(
            self.fifo
                .iter()
                .filter_map(|&(_, _, coord)| Self::indexed(config, coord, self.pending[&coord]))
                .collect(),
        );
    }

    #[must_use]
    pub fn desired_generation(&self, coord: NavTileCoord) -> Option<u64> {
        self.pending
            .get(&coord)
            .map(|entry| entry.generation)
            .or_else(|| self.running.get(&coord).copied())
    }

    #[must_use]
    pub fn footprint(&self, coord: NavTileCoord) -> &[NavTileBounds] {
        self.pending
            .get(&coord)
            .map_or(&[], |entry| entry.footprint.as_slice())
    }

    #[must_use]
    pub fn queued(&self) -> usize {
        self.pending.len()
    }

    /// Coordinates with pending work, including entries waiting for a running bake to finish.
    pub fn coordinates(&self) -> impl Iterator<Item = NavTileCoord> + '_ {
        self.pending.keys().copied()
    }

    pub(super) fn pending(&self, coord: NavTileCoord) -> Option<PendingTile> {
        self.pending.get(&coord).copied()
    }

    pub(super) fn is_running(&self, coord: NavTileCoord, generation: u64) -> bool {
        self.running.get(&coord) == Some(&generation)
    }

    pub(super) fn mark(
        &mut self,
        coord: NavTileCoord,
        config: NavTileConfig,
        epoch: u64,
        generation: u64,
        footprint: Option<NavTileBounds>,
    ) {
        if let Some(entry) = self.pending.get_mut(&coord) {
            entry.generation = generation;
            if let Some(rect) = footprint {
                entry.footprint = Some(entry.footprint.map_or(rect, |old| NavTileBounds {
                    min: old.min.min(rect.min),
                    max: old.max.max(rect.max),
                }));
            }
            return;
        }
        let entry = PendingTile {
            epoch,
            generation,
            footprint,
            sequence: generation,
            enqueued_at: self.frame,
            ready_at: self.frame,
            retries: 0,
        };
        self.pending.insert(coord, entry);
        if !self.running.contains_key(&coord) {
            self.ready(coord, config, entry);
        }
    }

    pub(super) fn cancel(&mut self, coord: NavTileCoord, config: NavTileConfig) {
        if let Some(entry) = self.pending.remove(&coord) {
            self.unlist(coord, config, entry);
        }
        self.running.remove(&coord);
    }

    pub(super) fn advance(&mut self, config: NavTileConfig) {
        self.frame += 1;
        while let Some(&(when, coord)) = self.delayed.first() {
            if when > self.frame {
                break;
            }
            self.delayed.pop_first();
            self.ready(coord, config, self.pending[&coord]);
        }
    }

    pub(super) fn start(
        &mut self,
        config: NavTileConfig,
        focus: Option<DVec2>,
    ) -> Option<(NavTileCoord, PendingTile)> {
        const FAIR_WAIT_FRAMES: u64 = 8;
        let &(enqueued_at, _, oldest) = self.fifo.first()?;
        let coord = focus
            .filter(|_| self.frame - enqueued_at < FAIR_WAIT_FRAMES)
            .and_then(|point| {
                let mut closest = self
                    .priority
                    .nearest_neighbor_iter_with_distance_2(point.to_array());
                let (first, distance) = closest.next()?;
                Some(
                    closest
                        .take_while(|(_, next)| *next == distance)
                        .map(|(tile, _)| tile.data)
                        .fold(first.data, Ord::min)
                        .1,
                )
            })
            .unwrap_or(oldest);
        let entry = self.pending.remove(&coord)?;
        self.unlist(coord, config, entry);
        self.running.insert(coord, entry.generation);
        Some((coord, entry))
    }

    pub(super) fn finish(
        &mut self,
        coord: NavTileCoord,
        config: NavTileConfig,
        mut entry: PendingTile,
        retry: bool,
    ) {
        if !self.is_running(coord, entry.generation) {
            return;
        }
        self.running.remove(&coord);
        if let Some(pending) = self.pending.get_mut(&coord) {
            if retry {
                pending.ready_at = self.frame + (1 << entry.retries.min(6));
                pending.retries = entry.retries.saturating_add(1);
                self.delayed.insert((pending.ready_at, coord));
            } else {
                let pending = *pending;
                self.ready(coord, config, pending);
            }
        } else if retry {
            entry.ready_at = self.frame + (1 << entry.retries.min(6));
            entry.retries = entry.retries.saturating_add(1);
            self.pending.insert(coord, entry);
            self.delayed.insert((entry.ready_at, coord));
        }
    }

    fn indexed(
        config: NavTileConfig,
        coord: NavTileCoord,
        entry: PendingTile,
    ) -> Option<ReadyTile> {
        let bounds = config.tile_bounds(coord)?;
        let center = bounds.min.as_dvec2().midpoint(bounds.max.as_dvec2());
        Some(GeomWithData::new(
            center.to_array(),
            (entry.sequence, coord),
        ))
    }

    fn ready(&mut self, coord: NavTileCoord, config: NavTileConfig, entry: PendingTile) {
        if let Some(tile) = Self::indexed(config, coord, entry) {
            self.priority.insert(tile);
        }
        self.fifo.insert((entry.enqueued_at, entry.sequence, coord));
    }

    fn unlist(&mut self, coord: NavTileCoord, config: NavTileConfig, entry: PendingTile) {
        if let Some(tile) = Self::indexed(config, coord, entry) {
            self.priority.remove(&tile);
        }
        self.fifo
            .remove(&(entry.enqueued_at, entry.sequence, coord));
        self.delayed.remove(&(entry.ready_at, coord));
    }
}
