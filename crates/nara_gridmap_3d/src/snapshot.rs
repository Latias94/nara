use crate::{GridCellCoord as P, GridChunkCoord as C, GridMap3dError as E, *};
use nara_core::Vec3;
use std::collections::BTreeMap;

/// Runtime links checkpointed separately from immutable terrain. Derived arcs and
/// cover are rebuilt against the restored terrain before publication.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicTacticalEdgeSnapshot(pub Vec<DynamicTacticalEdge>);

impl TacticalGridGraph {
    pub fn dynamic_edge_snapshot(&self) -> DynamicTacticalEdgeSnapshot {
        DynamicTacticalEdgeSnapshot(self.dynamic_edges().values().copied().collect())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicationToken {
    pub map_incarnation: u64,
    pub rollback_epoch: u64,
    pub chunk: C,
    pub residency_gen: u64,
    pub chunk_revision: u64,
    pub dependency_digest: [u8; 32],
}
#[derive(Clone, Debug)]
/// Owned, map-independent inputs for all chunk products. The dense array uses
/// X-fastest order, then Y, then Z, including a one-cell halo on every side.
pub struct ResolvedChunkSnapshot {
    pub token: PublicationToken,
    pub topology: GridTopology,
    pub cell_size: Vec3,
    pub palette_revision: u64,
    pub rules_revision: u64,
    pub external_anchors: BTreeMap<P, ResolvedAnchor>,
    palette: GridCellPalette,
    cells: Box<[ResolvedCell]>,
}
impl ResolvedChunkSnapshot {
    pub fn palette(&self) -> &GridCellPalette {
        &self.palette
    }
    pub fn cells(&self) -> &[ResolvedCell] {
        &self.cells
    }
    pub fn cell(&self, [x, y, z]: [i32; 3]) -> Option<ResolvedCell> {
        if [x, y, z].iter().all(|v| (-1..=16).contains(v)) {
            Some(self.cells[((x + 1) + 18 * (y + 1) + 324 * (z + 1)) as usize])
        } else {
            None
        }
    }
    pub fn interior(&self) -> impl Iterator<Item = (P, ResolvedCell)> + '_ {
        (0..CHUNK_VOLUME).map_while(|i| {
            let p = self.token.chunk.cell(i)?;
            Some((p, self.cell(p.local())?))
        })
    }
}

/// Zero-copy slice-masked view over a [`ResolvedChunkSnapshot`], filtering interior
/// and halo cells through [`FloorLayerSlice::admits_cell`] without cloning the snapshot
/// or palette.
#[derive(Clone, Copy)]
pub(crate) struct SnapshotView<'a> {
    pub(crate) snapshot: &'a ResolvedChunkSnapshot,
    pub(crate) base_y: i32,
    pub(crate) slice: Option<FloorLayerSlice>,
}

impl<'a> SnapshotView<'a> {
    pub(crate) const fn full(snapshot: &'a ResolvedChunkSnapshot, base_y: i32) -> Self {
        Self {
            snapshot,
            base_y,
            slice: None,
        }
    }

    pub(crate) const fn sliced(
        snapshot: &'a ResolvedChunkSnapshot,
        base_y: i32,
        slice: FloorLayerSlice,
    ) -> Self {
        Self {
            snapshot,
            base_y,
            slice: Some(slice),
        }
    }

    pub(crate) fn cell(&self, local: [i32; 3]) -> Option<ResolvedCell> {
        let cell = self.snapshot.cell(local)?;
        let Some(slice) = self.slice else {
            return Some(cell);
        };
        let ResolvedCell::Occupied { anchor, .. } = cell else {
            return Some(cell);
        };
        let Some(entry) = self.snapshot.palette().get(anchor.value.palette_id) else {
            return Some(cell);
        };
        let Some(world_y) = self.base_y.checked_add(local[1]) else {
            return Some(ResolvedCell::Air);
        };
        if slice.admits_cell(world_y, anchor, entry) {
            Some(cell)
        } else {
            Some(ResolvedCell::Air)
        }
    }

    pub(crate) fn interior(&self) -> impl Iterator<Item = (P, ResolvedCell)> + '_ {
        (0..CHUNK_VOLUME).map_while(|i| {
            let p = self.snapshot.token.chunk.cell(i)?;
            Some((p, self.cell(p.local())?))
        })
    }
}

impl std::ops::Deref for SnapshotView<'_> {
    type Target = ResolvedChunkSnapshot;

    fn deref(&self) -> &Self::Target {
        self.snapshot
    }
}
impl GridMap3d {
    pub fn publication_token(&self, c: C) -> Result<PublicationToken, E> {
        c.origin().ok_or(E::CoordinateOverflow)?;
        let s = self.ledger.stamp(c);
        if s.residency == ChunkResidency::Unloaded {
            return Err(E::ChunkUnloaded(c));
        }
        let mut h = blake3::Hasher::new();
        h.update(&self.palette_revision.to_le_bytes());
        h.update(&self.rules_revision.to_le_bytes());
        // Halo resolution looks one more cell out. Include the owner of every
        // intersecting cross-chunk piece even if it lies outside this neighborhood.
        let mut dependencies = std::collections::BTreeSet::new();
        for d in P::new(-1, -1, -1).through(P::new(1, 1, 1)) {
            if let Some(q) = c.checked_add(d.array()) {
                dependencies.insert(q);
                dependencies.extend(self.spans.owners(q).map(P::chunk_coord));
            }
        }
        for q in dependencies {
            let stamp = self.ledger.stamp(q);
            for v in q.array() {
                h.update(&v.to_le_bytes());
            }
            h.update(&stamp.residency_gen.to_le_bytes());
            h.update(&stamp.revision.to_le_bytes());
        }
        Ok(PublicationToken {
            map_incarnation: self.map_incarnation,
            rollback_epoch: self.rollback_epoch,
            chunk: c,
            residency_gen: s.residency_gen,
            chunk_revision: s.revision,
            dependency_digest: *h.finalize().as_bytes(),
        })
    }
    pub fn is_token_current(&self, t: &PublicationToken) -> bool {
        self.publication_token(t.chunk).is_ok_and(|v| v == *t)
    }
    pub fn snapshot(&self, c: C) -> Result<ResolvedChunkSnapshot, E> {
        self.snapshot_with(c, |p| Ok(self.resolve_cell(p)))
    }
    pub(crate) fn snapshot_with(
        &self,
        c: C,
        mut resolve: impl FnMut(P) -> Result<ResolvedCell, E>,
    ) -> Result<ResolvedChunkSnapshot, E> {
        let token = self.publication_token(c)?;
        let base = c.origin().ok_or(E::CoordinateOverflow)?;
        let mut cells = Vec::with_capacity(18 * 18 * 18);
        let mut external_anchors = BTreeMap::new();
        let mut palette = GridCellPalette::for_topology(self.topology);
        for z in -1..=16 {
            for y in -1..=16 {
                for x in -1..=16 {
                    let point = base.checked_add([x, y, z]);
                    let cell = point.map_or(Ok(ResolvedCell::Air), &mut resolve)?;
                    if let Some(a) = cell.anchor() {
                        if a.coord.chunk_coord() != c && Some(a.coord) != point {
                            external_anchors.insert(a.coord, a);
                        }
                        let id = a.value.palette_id;
                        let entry = self.entry(a.value)?;
                        if palette.get(id).is_none() {
                            if let Some((_, faces, _)) = entry.visual.block() {
                                for f in CubeFace::ALL {
                                    palette.bind(self.palette.binding(faces.for_face(f)));
                                }
                            }
                            palette.insert(entry.clone())?;
                        }
                    }
                    cells.push(cell);
                }
            }
        }
        Ok(ResolvedChunkSnapshot {
            token,
            topology: self.topology,
            cell_size: self.cell_size,
            palette_revision: self.palette_revision,
            rules_revision: self.rules_revision,
            external_anchors,
            palette,
            cells: cells.into_boxed_slice(),
        })
    }
}
