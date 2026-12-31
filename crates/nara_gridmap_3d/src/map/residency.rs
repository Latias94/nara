use super::*;

impl UnloadedChunks {
    pub(super) fn empty(map: &GridMap3d) -> Self {
        Self {
            incarnation: map.map_incarnation,
            epoch: map.rollback_epoch,
            generations: BTreeMap::new(),
            chunks: BTreeMap::new(),
            spans: PieceSpanIndex::default(),
        }
    }
}

impl GridMap3d {
    // Each destination has already reserved its counter increments. Route spans once
    // across all groups, rejecting split footprints before touching the live index.
    pub(super) fn detach_groups(
        &mut self,
        destinations: BTreeMap<C, usize>,
        batches: &mut [UnloadedChunks],
    ) -> Result<(), E> {
        if destinations.is_empty() {
            return Ok(());
        }
        let mut anchors = Vec::new();
        for (&anchor, span) in self.spans.iter() {
            let owner = destinations.get(&anchor.chunk_coord());
            for &coord in span {
                if destinations.get(&coord) != owner {
                    return Err(E::ChunkPinned(if owner.is_some() {
                        anchor.chunk_coord()
                    } else {
                        coord
                    }));
                }
            }
            if let Some(&index) = owner {
                anchors.push((anchor, index));
            }
        }
        for (anchor, index) in anchors {
            let span = self.spans.remove(&anchor).expect("validated span");
            batches[index].spans.insert(anchor, span);
        }
        for (coord, index) in destinations {
            self.transition(coord, ChunkResidency::Unloaded);
            let batch = &mut batches[index];
            batch
                .generations
                .insert(coord, self.ledger.stamp(coord).residency_gen);
            if let Some(chunk) = self.chunks.remove(&coord) {
                batch.chunks.insert(coord, chunk);
            }
        }
        Ok(())
    }
}

/// Whole-piece groups suspended independently by one streaming owner. A clone
/// retains the same epoch and generation checks as the original payloads.
#[derive(Clone, Debug, Default)]
pub struct UnloadedChunkGroups(BTreeMap<C, UnloadedChunks>);

impl UnloadedChunkGroups {
    /// Group identifiers and the destinations reserved by each group.
    pub fn groups(&self) -> impl Iterator<Item = (C, impl Iterator<Item = C> + Clone + '_)> + '_ {
        self.0
            .iter()
            .map(|(&id, batch)| (id, batch.generations.keys().copied()))
    }

    /// Atomically unload disjoint groups of loaded coordinates and restore selected
    /// group IDs. Each new group's first coordinate identifies it until restoration.
    pub fn sync(
        &mut self,
        map: &mut GridMap3d,
        unload: &[Vec<C>],
        restore: &BTreeSet<C>,
    ) -> Result<(), E> {
        for batch in self.0.values() {
            map.validate_reload(batch)?;
        }
        if restore.iter().any(|id| !self.0.contains_key(id)) {
            return Err(E::StalePatch);
        }
        let mut destinations = BTreeMap::new();
        let mut batches = Vec::with_capacity(unload.len());
        for (index, group) in unload.iter().enumerate() {
            if group.is_empty() {
                return Err(E::StalePatch);
            }
            for &coord in group {
                coord.origin().ok_or(E::CoordinateOverflow)?;
                let stamp = map.ledger.stamp(coord);
                if stamp.residency != ChunkResidency::Loaded
                    || destinations.insert(coord, index).is_some()
                {
                    return Err(E::StalePatch);
                }
                // Reserve the return trip before giving up the live payload.
                stamp.revision.checked_add(2).ok_or(E::RevisionOverflow)?;
                stamp
                    .residency_gen
                    .checked_add(2)
                    .ok_or(E::RevisionOverflow)?;
            }
            batches.push(UnloadedChunks::empty(map));
        }
        map.detach_groups(destinations, &mut batches)?;
        // All transitions below are infallible and target disjoint coordinates.
        for id in restore {
            map.install_batch(self.0.remove(id).expect("validated group"));
        }
        for (group, batch) in unload.iter().zip(batches) {
            self.0.insert(group[0], batch);
        }
        Ok(())
    }

    /// Copy a map and all of its suspended payloads into one fresh incarnation.
    pub fn snapshot(&self, map: &GridMap3d) -> Result<(GridMap3d, Self), E> {
        self.copy_with(map, || Ok(map.clone()))
    }

    /// Stage a saved pair for rollback. Only the new copy receives the new epoch.
    pub fn prepare_rollback(
        &self,
        live: &GridMap3d,
        saved: &GridMap3d,
    ) -> Result<(GridMap3d, Self), E> {
        self.copy_with(saved, || live.prepare_rollback(saved))
    }

    fn copy_with(
        &self,
        source: &GridMap3d,
        copy: impl FnOnce() -> Result<GridMap3d, E>,
    ) -> Result<(GridMap3d, Self), E> {
        let mut covered = BTreeSet::new();
        for batch in self.0.values() {
            source.validate_reload(batch)?;
            covered.extend(batch.generations.keys().copied());
        }
        if let Some(&missing) = source.ledger.unloaded_chunks.difference(&covered).next() {
            return Err(E::ChunkUnloaded(missing));
        }
        let map = copy()?;
        let mut groups = self.clone();
        for batch in groups.0.values_mut() {
            (batch.incarnation, batch.epoch) = map.publication_epoch();
            // Both clone and prepare_rollback copy the exact ledger. Require every
            // destination to still be unloaded at its saved generation.
            map.validate_reload(batch)?;
        }
        Ok((map, groups))
    }

    /// Reinstall all suspended groups into an independent, fully resident map.
    pub fn materialize_complete_map(&self, map: &GridMap3d) -> Result<GridMap3d, E> {
        let (mut complete, groups) = self.snapshot(map)?;
        for batch in groups.0.into_values() {
            complete.install_batch(batch);
        }
        if complete.has_unloaded_chunks() {
            return Err(E::StalePatch);
        }
        Ok(complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_group_overflow_preserves_live_chunks_and_pending_restore() {
        let mut map = GridMap3d::default();
        let id = PaletteId::new(1).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(id, "stone", GridBlockShape::Solid))
            .unwrap();
        let [a, b, c] = [0, 1, 2].map(|x| C::new(x, 0, 0));
        let mut edit = GridMap3dPatch::new();
        for coord in [a, b, c] {
            edit.set_cell(&map, coord.origin().unwrap(), GridCellValue::new(id))
                .unwrap();
        }
        edit.apply(&mut map).unwrap();
        let mut groups = UnloadedChunkGroups::default();
        groups.sync(&mut map, &[vec![c]], &BTreeSet::new()).unwrap();
        map.ledger.stamps.get_mut(&b).unwrap().revision = u64::MAX - 1;
        let stamps = map.ledger.stamps.clone();
        let cells = map.cells().collect::<Vec<_>>();
        assert!(matches!(
            groups.sync(&mut map, &[vec![a], vec![b]], &[c].into()),
            Err(E::RevisionOverflow)
        ));
        assert_eq!(map.ledger.stamps, stamps);
        assert_eq!(map.cells().collect::<Vec<_>>(), cells);
        assert_eq!(map.ledger.unloaded_chunks, [c].into());
        assert_eq!(groups.0.keys().copied().collect::<Vec<_>>(), [c]);
        groups.sync(&mut map, &[], &[c].into()).unwrap();
        assert_eq!(map.cells().count(), 3);
    }
}
