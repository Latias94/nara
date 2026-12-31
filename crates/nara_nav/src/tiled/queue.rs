use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use glam::{DVec2, DVec3, Vec3Swizzles};
use rstar::{RTree, primitives::GeomWithData};

use super::{NavTileBounds, NavTileConfig, NavTileCoord, grid::SourceBounds};

/// A request to publish a pending tile in the originating grid and timeline.
#[derive(Clone, Debug)]
pub struct NavTileBakeTicket {
    epoch: Arc<()>,
    generation: u64,
}

impl NavTileBakeTicket {
    /// The logical generation, which can repeat across grids or rollback branches.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

/// Pending and running rebuilds for one mesh. A pending tile keeps its place across edits
/// and stores one rectangle enclosing the footprints that changed in that tile.
#[derive(Debug, Default)]
#[cfg_attr(feature = "rollback", derive(Clone))]
pub struct DirtyNavTiles {
    publication_epoch: Arc<()>,
    pending: HashMap<NavTileCoord, PendingTile>,
    pub(super) running: HashMap<NavTileCoord, PendingTile>,
    priority: RTree<ReadyTile>,
    fifo: BTreeSet<(u64, u64, NavTileCoord)>,
    delayed: BTreeSet<(u64, NavTileCoord)>,
    frame: u64,
    last_fixed_tick: Option<u64>,
    source_to_local: DVec3,
}

type ReadyTile = GeomWithData<[f64; 2], (u64, NavTileCoord)>;

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingTile {
    pub(super) epoch: u64,
    pub(super) generation: u64,
    pub(super) local_to_source: DVec3,
    footprint: Option<SourceBounds>,
    local_footprint: Option<NavTileBounds>,
    sequence: u64,
    enqueued_at: u64,
    ready_at: u64,
    retries: u32,
}

impl PendingTile {
    fn present_footprint(&mut self, source_to_local: DVec3) {
        self.local_footprint = self
            .footprint
            .map(|bounds| bounds.local(source_to_local.xz()));
    }
}

impl DirtyNavTiles {
    #[cfg(feature = "rollback")]
    pub(super) fn renew_publication_epoch(&mut self) {
        self.publication_epoch = Arc::new(());
    }

    pub(super) fn publication_epoch(&self) -> &Arc<()> {
        &self.publication_epoch
    }

    pub(super) fn ticket(&self, generation: u64) -> NavTileBakeTicket {
        NavTileBakeTicket {
            epoch: Arc::clone(&self.publication_epoch),
            generation,
        }
    }

    /// Returns a publication ticket for a pending coordinate in the current timeline.
    #[must_use]
    pub fn pending_ticket(&self, coord: NavTileCoord) -> Option<NavTileBakeTicket> {
        Some(self.ticket(self.pending(coord)?.generation))
    }

    pub(super) fn pending_for_ticket(
        &self,
        coord: NavTileCoord,
        ticket: &NavTileBakeTicket,
    ) -> Option<PendingTile> {
        self.pending(coord).filter(|entry| {
            Arc::ptr_eq(&ticket.epoch, &self.publication_epoch)
                && entry.generation == ticket.generation
        })
    }

    #[cfg(feature = "rollback")]
    pub(super) fn write_digest(
        &self,
        digest: &mut nara_input::replay::CanonicalDigest,
    ) -> crate::rollback::DigestResult {
        use crate::rollback::{dvec2, dvec3, optional};

        digest.push_u64(self.frame);
        digest.push_bool(self.last_fixed_tick.is_some());
        if let Some(tick) = self.last_fixed_tick {
            digest.push_u64(tick);
        }
        dvec3(digest, self.source_to_local)?;
        for entries in [&self.pending, &self.running] {
            let mut entries: Vec<_> = entries.iter().collect();
            entries.sort_unstable_by_key(|row| *row.0);
            digest.push_u64(entries.len() as u64);
            for (coord, entry) in entries {
                coord.write_digest(digest);
                for value in [
                    entry.epoch,
                    entry.generation,
                    entry.sequence,
                    entry.enqueued_at,
                    entry.ready_at,
                ] {
                    digest.push_u64(value);
                }
                digest.push_u32(entry.retries);
                dvec3(digest, entry.local_to_source)?;
                optional(digest, entry.footprint, |digest, bounds| {
                    dvec2(digest, bounds.min)?;
                    dvec2(digest, bounds.max)
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn enter_fixed_tick(&mut self, tick: u64) -> bool {
        self.last_fixed_tick.replace(tick) != Some(tick)
    }

    pub(super) fn set_source_to_local(&mut self, translation: DVec3) {
        self.source_to_local = translation;
        for pending in self.pending.values_mut() {
            pending.present_footprint(translation);
        }
    }

    #[must_use]
    pub fn desired_generation(&self, coord: NavTileCoord) -> Option<u64> {
        self.pending
            .get(&coord)
            .map(|entry| entry.generation)
            .or_else(|| self.running.get(&coord).map(|entry| entry.generation))
    }

    #[must_use]
    pub fn footprint(&self, coord: NavTileCoord) -> &[NavTileBounds] {
        self.pending
            .get(&coord)
            .map_or(&[], |entry| entry.local_footprint.as_slice())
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
        self.running
            .get(&coord)
            .is_some_and(|entry| entry.generation == generation)
    }

    pub(super) fn mark(
        &mut self,
        coord: NavTileCoord,
        config: NavTileConfig,
        epoch: u64,
        generation: u64,
        footprint: Option<SourceBounds>,
    ) {
        if let Some(entry) = self.pending.get_mut(&coord) {
            entry.generation = generation;
            entry.local_to_source = -self.source_to_local;
            if let Some(rect) = footprint {
                entry.footprint = Some(entry.footprint.map_or(rect, |old| old.union(rect)));
                entry.present_footprint(self.source_to_local);
            }
            return;
        }
        let mut entry = PendingTile {
            epoch,
            generation,
            local_to_source: -self.source_to_local,
            footprint,
            local_footprint: None,
            sequence: generation,
            enqueued_at: self.frame,
            ready_at: self.frame,
            retries: 0,
        };
        entry.present_footprint(self.source_to_local);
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

    pub(super) fn requeue_running(&mut self, config: NavTileConfig) {
        for (coord, running) in std::mem::take(&mut self.running) {
            let entry = self.pending.entry(coord).or_insert(running);
            if let Some(footprint) = running.footprint {
                entry.footprint = Some(
                    entry
                        .footprint
                        .map_or(footprint, |old| old.union(footprint)),
                );
            }
            entry.sequence = running.sequence;
            entry.enqueued_at = running.enqueued_at;
            entry.ready_at = self.frame;
            entry.retries = 0;
            entry.present_footprint(self.source_to_local);
            let entry = *entry;
            self.ready(coord, config, entry);
        }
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
            .filter(|_| self.frame.saturating_sub(enqueued_at) < FAIR_WAIT_FRAMES)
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
        self.running.insert(coord, entry);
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
            entry.present_footprint(self.source_to_local);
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
#[cfg(feature = "rollback")]
mod portable {
    use super::*;
    use crate::portable::{Reader, Result, Wire, Writer, check, record};
    record!(
        PendingTile,
        epoch,
        generation,
        local_to_source,
        footprint,
        local_footprint,
        sequence,
        enqueued_at,
        ready_at,
        retries
    );
    impl Wire for DirtyNavTiles {
        fn write(&self, w: &mut Writer) -> Result<()> {
            w.put(&self.frame)?;
            w.put(&self.last_fixed_tick)?;
            w.put(&self.source_to_local)?;
            w.put(
                &self
                    .pending
                    .iter()
                    .map(|(&k, &v)| (k, v))
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )?;
            // Running tickets have no portable executor. Reserve a zero count so a
            // non-settled stream is rejected before allocating or rebuilding work.
            w.put(&0usize)
        }
        fn read(r: &mut Reader<'_>) -> Result<Self> {
            let frame = r.get()?;
            check(frame < u64::MAX - 64)?;
            let queue = Self {
                frame,
                last_fixed_tick: r.get()?,
                source_to_local: r.get()?,
                pending: r
                    .get::<std::collections::BTreeMap<_, _>>()?
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            if r.get::<usize>()? != 0 {
                return Err(crate::rollback::BakeCheckpointError::Unsettled.into());
            }
            check(
                queue
                    .pending
                    .values()
                    .all(|entry| entry.enqueued_at <= frame && entry.ready_at <= frame + 64),
            )?;
            Ok(queue)
        }
    }
}
#[cfg(feature = "rollback")]
impl DirtyNavTiles {
    pub(super) fn rebuild(&mut self, config: NavTileConfig) {
        for (c, e) in self.pending.clone() {
            if e.ready_at > self.frame {
                self.delayed.insert((e.ready_at, c));
            } else {
                self.ready(c, config, e)
            }
        }
    }
}
