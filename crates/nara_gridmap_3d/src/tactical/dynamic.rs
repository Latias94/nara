use super::*;
use crate::GridChunkCoord;

/// Stable game-owned identity, independent of insertion order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicTacticalEdgeId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicTacticalEdge {
    pub id: DynamicTacticalEdgeId,
    pub from: TacticalSpanId,
    pub to: TacticalSpanId,
    pub move_kind: TacticalMoveKind,
    pub bidirectional: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TacticalDirtySyncReport {
    /// Input columns before reverse-link expansion. Chunk sync deduplicates these.
    pub requested_columns: usize,
    pub pruned_dynamic_edges: Vec<DynamicTacticalEdgeId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DynamicLinks {
    links: BTreeMap<DynamicTacticalEdgeId, DynamicTacticalEdge>,
    outgoing: BTreeMap<TacticalSpanId, BTreeMap<DynamicTacticalEdgeId, TacticalEdge>>,
}

impl DynamicLinks {
    fn remove_arc(&mut self, from: TacticalSpanId, id: DynamicTacticalEdgeId) {
        if let Some(arcs) = self.outgoing.get_mut(&from) {
            arcs.remove(&id);
            if arcs.is_empty() {
                self.outgoing.remove(&from);
            }
        }
    }
}

impl TacticalGridGraph {
    /// Restage terrain without dropping links whose endpoints remain usable.
    pub fn try_rebuild(
        &self,
        map: &GridMap3d,
        rules: &TacticalRules,
        budget: &mut TacticalBuildBudget,
    ) -> Result<Self, GridMap3dError> {
        let mut graph = Self::try_build_from_map(map, rules, budget)?;
        graph.retain_links(self, budget)?;
        Ok(graph)
    }

    pub fn dynamic_edges(&self) -> &BTreeMap<DynamicTacticalEdgeId, DynamicTacticalEdge> {
        &self.dynamic.links
    }

    /// Terrain in lattice order, followed by temporary links in stable ID order.
    pub fn edges_from(&self, from: TacticalSpanId) -> impl Iterator<Item = &TacticalEdge> {
        self.neighbors(from).iter().chain(
            self.dynamic
                .outgoing
                .get(&from)
                .into_iter()
                .flat_map(BTreeMap::values),
        )
    }

    fn dynamic_arc(
        &self,
        from: TacticalSpanId,
        target: TacticalSpanId,
        move_kind: TacticalMoveKind,
    ) -> TacticalEdge {
        // A vertical link has no horizontal cover direction.
        let direction = self
            .direction_toward(from.column, target.column)
            .unwrap_or(u8::MAX);
        let (cover, corner_peek_mask) = self.directional_cover(from, direction);
        TacticalEdge {
            direction,
            target,
            move_kind,
            cover,
            corner_peek_mask,
        }
    }

    pub fn add_dynamic_edge(&mut self, link: DynamicTacticalEdge) -> Result<(), GridMap3dError> {
        use TacticalMoveKind::*;
        let DynamicTacticalEdge {
            id,
            from,
            to,
            move_kind,
            bidirectional,
        } = link;
        if self.dynamic.links.contains_key(&id) || from == to {
            return Err(GridMap3dError::InvalidDynamicEdge(id));
        }
        for span in [from, to] {
            if !self.has_clearance(span, 0) {
                return Err(GridMap3dError::InvalidTacticalSpan(span));
            }
        }
        let forward = self.dynamic_arc(from, to, move_kind);
        if bidirectional {
            let reverse = match move_kind {
                StepUp(n) => DropDown(n),
                DropDown(n) => StepUp(n),
                JumpGap {
                    horizontal,
                    dy_substeps,
                } => JumpGap {
                    horizontal,
                    dy_substeps: dy_substeps
                        .checked_neg()
                        .ok_or(GridMap3dError::InvalidDynamicEdge(id))?,
                },
                Walk | Ladder => move_kind,
            };
            let back = self.dynamic_arc(to, from, reverse);
            self.dynamic
                .outgoing
                .entry(to)
                .or_default()
                .insert(id, back);
        }
        self.dynamic
            .outgoing
            .entry(from)
            .or_default()
            .insert(id, forward);
        self.dynamic.links.insert(id, link);
        Ok(())
    }

    pub fn remove_dynamic_edge(
        &mut self,
        id: DynamicTacticalEdgeId,
    ) -> Option<DynamicTacticalEdge> {
        let link = self.dynamic.links.remove(&id)?;
        self.dynamic.remove_arc(link.from, id);
        if link.bidirectional {
            self.dynamic.remove_arc(link.to, id);
        }
        Some(link)
    }

    pub fn clear_dynamic_edges(&mut self) {
        self.dynamic = DynamicLinks::default();
    }

    pub fn restore_dynamic_edges(
        &mut self,
        snapshot: &crate::DynamicTacticalEdgeSnapshot,
    ) -> Result<(), GridMap3dError> {
        let previous = std::mem::take(&mut self.dynamic);
        for &link in &snapshot.0 {
            if let Err(e) = self.add_dynamic_edge(link) {
                self.dynamic = previous;
                return Err(e);
            }
        }
        Ok(())
    }

    // Recompute directional cover even for a surviving link beside an edited wall.
    pub(super) fn retain_links(
        &mut self,
        old: &Self,
        budget: &mut TacticalBuildBudget,
    ) -> Result<(), GridMap3dError> {
        for &link in old.dynamic.links.values() {
            if self.has_clearance(link.from, 0) && self.has_clearance(link.to, 0) {
                let arcs = 1 + usize::from(link.bidirectional);
                charge(&mut budget.edges, arcs)?;
                // Each endpoint may own a separate B-tree leaf.
                charge(&mut budget.bytes, 2048 * arcs)?;
                self.add_dynamic_edge(link)?;
            }
        }
        Ok(())
    }

    /// Stable ID order for both direct updates and staged navigation publications.
    pub fn pruned_dynamic_edges(&self, next: &Self) -> Vec<DynamicTacticalEdgeId> {
        self.dynamic
            .links
            .keys()
            .filter(|id| !next.dynamic.links.contains_key(id))
            .copied()
            .collect()
    }

    /// Pass receipt.dirty_chunks.keys().copied(), including emptied chunks.
    pub fn sync_dirty_chunks(
        &mut self,
        map: &GridMap3d,
        dirty_chunks: impl IntoIterator<Item = GridChunkCoord>,
    ) -> Result<TacticalDirtySyncReport, GridMap3dError> {
        let mut budget = TacticalBuildBudget::default();
        let columns = Self::dirty_chunk_columns(map, dirty_chunks, &mut budget)?;
        if columns.is_empty()
            && self.topology == map.topology()
            && self.cell_size == map.cell_size()
        {
            return Ok(TacticalDirtySyncReport::default());
        }
        let rules = self.rules;
        self.try_update_dirty_columns(map, &columns, &rules, &mut budget)
    }

    /// Expand once per XZ footprint. Clip the halo at the addressable lattice boundary.
    pub fn dirty_chunk_columns(
        map: &GridMap3d,
        chunks: impl IntoIterator<Item = GridChunkCoord>,
        budget: &mut TacticalBuildBudget,
    ) -> Result<Vec<ColumnCoord>, GridMap3dError> {
        let mut seen = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let directions: &[_] = if map.topology().is_hex() {
            &SIX
        } else {
            &EIGHT
        };
        let n = CHUNK_SIZE as i32;
        let mut insert = |k| -> Result<(), GridMap3dError> {
            if keys.insert(k) {
                charge(&mut budget.bytes, 64)?;
            }
            Ok(())
        };
        for chunk in chunks {
            let p = chunk.origin().ok_or(GridMap3dError::CoordinateOverflow)?;
            if !seen.insert((p.x, p.z)) {
                continue;
            }
            // The 64-byte per-column charge includes the footprint index.
            for x in 0..n {
                for z in 0..n {
                    // Chunk origins are aligned, so the entire interior fits.
                    let key = ColumnCoord {
                        a: p.x + x,
                        b: p.z + z,
                    };
                    insert(key)?;
                    if x == 0 || z == 0 || x == n - 1 || z == n - 1 {
                        for &d in directions {
                            if let Some(k) = key.offset(d, 1) {
                                insert(k)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(keys.into_iter().collect())
    }
}
