use crate::{
    ChunkDirtyDomains as D, GridCellCoord as P, GridChunkCoord as C, GridMap3dError as E, *,
};
use std::collections::{BTreeMap, BTreeSet};
type Cells = BTreeMap<P, Option<PackedCell>>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlapPolicy {
    Reject,
    ReplaceWholePieces,
}
/// Optimistic transaction. Every operation observes previous operations in this
/// patch. Failed operations leave the existing overlay intact. All coordinates
/// consulted by a successful operation survive cancellation in the read set.
/// A patch may touch up to 4096 distinct chunks and retain 64 sparse selections.
/// A conservative 256 MiB work estimate includes temporary storage and undo.
#[derive(Clone, Default, Debug)]
pub struct GridMap3dPatch {
    read_set: Cells,
    writes: Cells,
    expected_palette_revision: Option<u64>,
    identity: Option<(u64, u64)>,
    generations: BTreeMap<C, u64>,
    sparse_boxes: Vec<(P, P)>,
    // Count successful work even when subsequent writes cancel it.
    cell_work: usize,
}
#[derive(Clone, Debug)]
pub struct GridMap3dPatchReceipt {
    pub inverse: GridMap3dPatch,
    pub changed_cells: usize,
    pub dirty_chunks: BTreeMap<C, D>,
    pub emptied_chunks: BTreeSet<C>,
}
impl GridMap3dPatch {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn read_set(&self) -> &Cells {
        &self.read_set
    }
    fn check(&self, m: &GridMap3d) -> Result<(), E> {
        if self
            .expected_palette_revision
            .is_some_and(|r| r != m.palette_revision)
            || self
                .identity
                .is_some_and(|id| id != (m.map_incarnation, m.rollback_epoch))
        {
            return Err(E::StalePatch);
        }
        Ok(())
    }
    fn view(&self, m: &GridMap3d, p: P) -> Option<PackedCell> {
        self.writes
            .get(&p)
            .or_else(|| self.read_set.get(&p))
            .copied()
            .unwrap_or_else(|| m.packed(p))
    }
    fn check_sparse_read(&self, m: &GridMap3d, p: P) -> Result<(), E> {
        if !self.sparse_boxes.is_empty()
            && !self.read_set.contains_key(&p)
            && self.sparse_boxes.iter().any(|&(lo, hi)| p.inside(lo, hi))
            && m.packed(p).is_some()
        {
            return Err(E::Conflict(p));
        }
        Ok(())
    }
    fn preflight_box(&self, min: P, max: P) -> Result<(), E> {
        let cells = volume(min.array(), max.array());
        let lo = min.chunk_coord();
        let hi = max.chunk_coord();
        let chunks = volume(lo.array(), hi.array());
        // First reject impossible boxes in constant time, even at i32 extremes.
        let work = self.cell_work.saturating_add(cells);
        check_cost(work, chunks.max(self.generations.len()))?;
        if check_cost(work, chunks + self.generations.len()).is_err() {
            // Only borderline requests need an exact overlap count (bounded by MAX_CHUNKS).
            let shared = self
                .generations
                .keys()
                .filter(|&&c| intersects(c, min, max))
                .count();
            check_cost(work, chunks + self.generations.len() - shared)?;
        }
        Ok(())
    }
    fn stage(&mut self, m: &GridMap3d, edits: Cells) -> Result<&mut Self, E> {
        for p in edits.keys() {
            let c = p.chunk_coord();
            if m.residency(c) == ChunkResidency::Unloaded {
                return Err(E::ChunkUnloaded(c));
            }
        }
        self.cell_work += edits.len();
        self.expected_palette_revision = Some(m.palette_revision);
        self.identity = Some((m.map_incarnation, m.rollback_epoch));
        for (p, value) in edits {
            let c = p.chunk_coord();
            self.generations
                .entry(c)
                .or_insert_with(|| m.ledger.stamp(c).residency_gen);
            let base = *self.read_set.entry(p).or_insert_with(|| m.packed(p));
            if base == value {
                self.writes.remove(&p);
            } else {
                self.writes.insert(p, value);
            }
        }
        Ok(self)
    }
    // Discover complete owners against the overlay before staging any part of an operation.
    fn collect(
        &self,
        m: &GridMap3d,
        points: impl IntoIterator<Item = P>,
        layer: Option<u8>,
        reject: bool,
    ) -> Result<Cells, E> {
        self.check(m)?;
        let mut edits = Cells::new();
        let mut chunks = BTreeSet::new();
        // Every expansion is charged before inserting into the temporary overlay.
        let mut reserve = |p: P, count: usize| {
            self.check_sparse_read(m, p)?;
            let c = p.chunk_coord();
            if !self.generations.contains_key(&c) {
                chunks.insert(c);
            }
            check_cost(
                self.cell_work + count,
                self.generations.len() + chunks.len(),
            )
        };
        for p in points {
            if edits.contains_key(&p) {
                continue;
            }
            let Some(cell) = self.view(m, p) else {
                reserve(p, edits.len() + 1)?;
                edits.insert(p, None);
                continue;
            };
            self.check_sparse_read(m, p)?;
            if reject {
                return Err(E::Overlap(p));
            }
            let a = match cell.offset() {
                Some(d) => p
                    .checked_add(d.map(i32::from))
                    .ok_or(E::CoordinateOverflow)?,
                None => p,
            };
            let mut v = self
                .view(m, a)
                .and_then(PackedCell::value)
                .ok_or(E::InvalidPiece(p))?;
            if let Some(l) = layer {
                v.layer = l
            }
            m.expand(a, v, |q, c| {
                if !edits.contains_key(&q) {
                    reserve(q, edits.len() + 1)?;
                }
                edits.insert(q, layer.map(|_| c));
                Ok(())
            })?;
            if !edits.contains_key(&p) {
                // A concurrent follower cannot redirect an earlier owner read.
                return Err(E::Conflict(p));
            }
        }
        Ok(edits)
    }
    pub fn place_piece(
        &mut self,
        m: &GridMap3d,
        a: P,
        v: GridCellValue,
        policy: OverlapPolicy,
    ) -> Result<&mut Self, E> {
        let cells = m
            .entry(v)?
            .footprint
            .map(usize::from)
            .into_iter()
            .product::<usize>();
        check_cost(self.cell_work + cells, self.generations.len())?;
        let mut piece = Vec::with_capacity(cells);
        m.expand(a, v, |p, c| {
            piece.push((p, c));
            Ok(())
        })?;
        let mut edits = self.collect(
            m,
            piece.iter().map(|x| x.0),
            None,
            policy == OverlapPolicy::Reject,
        )?;
        edits.extend(piece.into_iter().map(|(p, c)| (p, Some(c))));
        self.stage(m, edits)
    }
    pub fn set_cell(&mut self, m: &GridMap3d, p: P, v: GridCellValue) -> Result<&mut Self, E> {
        self.fill_box(m, p, p, v)
    }
    pub fn fill_box(
        &mut self,
        m: &GridMap3d,
        min: P,
        max: P,
        v: GridCellValue,
    ) -> Result<&mut Self, E> {
        if m.entry(v)?.footprint != [1; 3] {
            return Err(E::MultiCellRequiresPlacePiece);
        }
        self.preflight_box(min, max)?;
        let mut edits = self.collect(m, min.through(max), None, false)?;
        for p in min.through(max) {
            edits.insert(p, Some(PackedCell::anchor(v)));
        }
        self.stage(m, edits)
    }
    pub fn clear_cell(&mut self, m: &GridMap3d, p: P) -> Result<&mut Self, E> {
        let edits = self.collect(m, [p], None, false)?;
        self.stage(m, edits)
    }
    fn region(&mut self, m: &GridMap3d, min: P, max: P, layer: Option<u8>) -> Result<&mut Self, E> {
        // Air is an implicit read for sparse selections. Use the same cumulative
        // dense cost as fill_box, including chunk overlap with previous edits.
        let sparse = self.preflight_box(min, max).is_err();
        let edits = if !sparse {
            self.collect(m, min.through(max), layer, false)?
        } else {
            if self.sparse_boxes.len() >= 64 {
                return Err(E::EditBudgetExceeded);
            }
            // Very large sparse selections operate on occupied coordinates only.
            for &c in &m.ledger.unloaded_chunks {
                if intersects(c, min, max) {
                    return Err(E::ChunkUnloaded(c));
                }
            }
            let points = m
                .cells()
                .map(|x| x.0)
                .chain(self.writes.keys().copied())
                .filter(|p| p.inside(min, max));
            self.collect(m, points, layer, false)?
        };
        self.stage(m, edits)?;
        if sparse {
            self.sparse_boxes.push((min, max));
        }
        Ok(self)
    }
    pub fn clear_box(&mut self, m: &GridMap3d, min: P, max: P) -> Result<&mut Self, E> {
        self.region(m, min, max, None)
    }
    pub fn paint_layer(
        &mut self,
        m: &GridMap3d,
        min: P,
        max: P,
        layer: u8,
    ) -> Result<&mut Self, E> {
        self.region(m, min, max, Some(layer))
    }
    pub fn apply(&self, m: &mut GridMap3d) -> Result<GridMap3dPatchReceipt, E> {
        self.check(m)?;
        for (&c, &g) in &self.generations {
            let s = m.ledger.stamp(c);
            if s.residency == ChunkResidency::Unloaded {
                return Err(E::ChunkUnloaded(c));
            }
            if s.residency_gen != g {
                return Err(E::StalePatch);
            }
        }
        for (&p, &before) in &self.read_set {
            if m.packed(p) != before {
                return Err(E::Conflict(p));
            }
        }
        // Sparse selections read empty space implicitly. A new occupant or
        // unloaded chunk in that space must still invalidate the operation.
        for &(min, max) in &self.sparse_boxes {
            for &c in &m.ledger.unloaded_chunks {
                if intersects(c, min, max) {
                    return Err(E::ChunkUnloaded(c));
                }
            }
            for (p, _) in m.cells() {
                if p.inside(min, max) && !self.read_set.contains_key(&p) {
                    return Err(E::Conflict(p));
                }
            }
        }
        // A resolved halo cell can read one more authored neighbor. Logical entries
        // also cover snapshots captured with an externally compiled resolver.
        let resolves_neighbors = !m.rules.is_empty() || m.palette.has_logical_tiles;
        let radius = if resolves_neighbors { 2 } else { 1 };
        let mut dirty = BTreeMap::<C, D>::new();
        let mut spans = BTreeMap::new();
        let mut followers = 0;
        let mut expected = 0;
        let mut inverse = Self {
            identity: self.identity,
            expected_palette_revision: self.expected_palette_revision,
            generations: self.generations.clone(),
            sparse_boxes: self.sparse_boxes.clone(),
            cell_work: self.read_set.len(),
            ..Self::new()
        };
        for (&p, &before) in &self.read_set {
            let after = self.view(m, p);
            inverse.read_set.insert(p, after);
            if before != after {
                inverse.writes.insert(p, before);
            }
            // Every touched piece is included in full. Forward equality and equal follower
            // cardinality also prove the reverse relation, without expanding per follower.
            if let Some(cell) = after {
                if let Some(v) = cell.value() {
                    let mut span = BTreeSet::new();
                    m.expand(p, v, |q, c| {
                        if !self.read_set.contains_key(&q) || self.view(m, q) != Some(c) {
                            return Err(E::InvalidPiece(q));
                        }
                        if q != p {
                            expected += 1;
                            span.insert(q.chunk_coord());
                        }
                        Ok(())
                    })?;
                    if !span.is_empty() {
                        span.insert(p.chunk_coord());
                        if span.len() > 1 {
                            spans.insert(p, span);
                        }
                    }
                } else {
                    followers += 1;
                }
            }
            let owner_changed = |cell: Option<PackedCell>| {
                cell.and_then(PackedCell::offset)
                    .and_then(|d| p.checked_add(d.map(i32::from)))
                    .is_some_and(|a| self.writes.contains_key(&a))
            };
            if before != after || owner_changed(before) || owner_changed(after) {
                let mut domains = D::default();
                for (cell, new) in [(before, false), (after, true)] {
                    if let Some(c) = cell {
                        let a = match c.offset() {
                            Some(d) => p
                                .checked_add(d.map(i32::from))
                                .ok_or(E::CoordinateOverflow)?,
                            None => p,
                        };
                        let v = if new { self.view(m, a) } else { m.packed(a) }
                            .and_then(PackedCell::value)
                            .ok_or(E::InvalidPiece(p))?;
                        let e = m.entry(v)?;
                        domains |= if e.visual.block().is_some() {
                            D::RENDER_TERRAIN
                        } else {
                            D::RENDER_INSTANCES
                        };
                        if e.solid_collider {
                            domains |= D::PHYSICS_COLLIDER
                        }
                        if e.walkable_nav || e.solid_collider {
                            domains |= D::NAV_MESH_TILE
                        }
                        domains |= D::NAV_TACTICAL;
                    }
                }
                if resolves_neighbors {
                    // The target may enable products absent on the edited cell.
                    domains = D::ALL;
                }
                *dirty.entry(p.chunk_coord()).or_default() |= domains;
                for c in halo_chunks(p, radius) {
                    if c != p.chunk_coord() && m.chunks.contains_key(&c) {
                        *dirty.entry(c).or_default() |= domains | D::RENDER_TERRAIN;
                    }
                }
            }
        }
        if followers != expected {
            return Err(E::InvalidPiece(*self.read_set.keys().next().unwrap()));
        }
        for &c in dirty.keys() {
            crate::map::next(m.chunk_revision(c))?;
        }
        // Commit begins here. All fallible work is complete.
        for (&p, &after) in &self.writes {
            m.spans.remove(&p);
            m.chunks
                .entry(p.chunk_coord())
                .or_default()
                .write(p.index(), after.unwrap_or_default());
        }
        m.spans.extend(spans);
        let mut emptied_chunks = BTreeSet::new();
        for (&c, &domains) in &dirty {
            let s = m.ledger.stamps.entry(c).or_default();
            s.revision += 1;
            let chunk = m.chunks.get_mut(&c).unwrap();
            if chunk.occupied_count == 0 {
                m.chunks.remove(&c);
                emptied_chunks.insert(c);
                m.ledger.emptied_chunks.insert(c);
            } else {
                chunk.revision = s.revision;
                chunk.dirty |= domains;
                m.ledger.emptied_chunks.remove(&c);
            }
        }
        Ok(GridMap3dPatchReceipt {
            inverse,
            changed_cells: self.writes.len(),
            dirty_chunks: dirty,
            emptied_chunks,
        })
    }
}
fn intersects(c: C, min: P, max: P) -> bool {
    c.array()
        .iter()
        .zip(min.chunk_coord().array())
        .zip(max.chunk_coord().array())
        .all(|((&x, a), b)| a <= x && x <= b)
}
fn volume(min: [i32; 3], max: [i32; 3]) -> usize {
    min.into_iter().zip(max).fold(1usize, |n, (lo, hi)| {
        let width = (i64::from(hi) - i64::from(lo) + 1).max(0);
        n.saturating_mul(usize::try_from(width).unwrap_or(usize::MAX))
    })
}

const MAX_CHUNKS: usize = 4096;
const PATCH_BYTES: usize = 256 * 1024 * 1024;
// Reserve one physical allocation per distinct touched chunk, even for existing
// chunks that may disappear before commit or be recreated by undo. Include the
// occupancy and B-tree node slack, generations, stamps and up to 27 dirty neighbors.
const CHUNK_BYTES: usize =
    CHUNK_VOLUME * size_of::<PackedCell>() + 4 * size_of::<Chunk16>() + 27 * 256;
// Five cell trees (reads, writes, staging and both inverse trees), footprint
// expansion, span sets and reverse links. Charge repeat edits conservatively.
const CELL_BYTES: usize = 5 * 4 * size_of::<(P, Option<PackedCell>)>() + 256;
fn check_cost(cells: usize, chunks: usize) -> Result<(), E> {
    if chunks > MAX_CHUNKS || cells > (PATCH_BYTES - chunks * CHUNK_BYTES) / CELL_BYTES {
        return Err(E::EditBudgetExceeded);
    }
    Ok(())
}
fn halo_chunks(p: P, radius: i32) -> impl Iterator<Item = C> {
    let [x, y, z] = p.local().map(|n| match n {
        n if n < radius => -1..=0,
        n if n >= CHUNK_SIZE as i32 - radius => 0..=1,
        _ => 0..=0,
    });
    x.flat_map(move |i| {
        let z = z.clone();
        y.clone().flat_map(move |j| {
            z.clone()
                .filter_map(move |k| p.chunk_coord().checked_add([i, j, k]))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preflight_caps_cells_and_chunks_without_building_the_overlay() {
        let mut patch = GridMap3dPatch::new();
        assert!(matches!(
            patch.preflight_box(P::default(), P::new(4_194_303, 0, 0)),
            Err(E::EditBudgetExceeded)
        ));
        assert!(matches!(
            patch.preflight_box(P::default(), P::new(99, 99, 99)),
            Err(E::EditBudgetExceeded)
        ));
        patch.cell_work = (PATCH_BYTES - CHUNK_BYTES) / CELL_BYTES - 1;
        let mut m = GridMap3d::default();
        let id = PaletteId::new(1).unwrap();
        m.insert_palette_entry(GridPaletteEntry::new(id, "solid", GridBlockShape::Solid))
            .unwrap();
        patch
            .set_cell(&m, P::default(), GridCellValue::new(id))
            .unwrap();
        assert!(matches!(
            patch.clear_cell(&m, P::default()),
            Err(E::EditBudgetExceeded)
        ));
        assert_eq!(patch.apply(&mut m).unwrap().changed_cells, 1);
    }
    #[test]
    fn exhausted_revision_is_atomic_across_chunks() {
        let mut m = GridMap3d::default();
        let id = PaletteId::new(1).unwrap();
        m.insert_palette_entry(GridPaletteEntry::new(id, "solid", GridBlockShape::Solid))
            .unwrap();
        let c = C::new(1, 0, 0);
        m.ledger.stamps.entry(c).or_default().revision = u64::MAX;
        let mut edit = GridMap3dPatch::new();
        edit.fill_box(&m, P::default(), P::new(16, 0, 0), GridCellValue::new(id))
            .unwrap();
        assert!(matches!(edit.apply(&mut m), Err(E::RevisionOverflow)));
        assert_eq!(m.cells().count(), 0);
        assert_eq!(m.chunk_revision(C::default()), 0);
        assert!(matches!(
            m.unload_chunks(&[C::default(), c]),
            Err(E::RevisionOverflow)
        ));
        assert_eq!(m.residency(C::default()), ChunkResidency::Loaded);
        m.rollback_epoch = u64::MAX;
        assert!(matches!(
            m.advance_rollback_epoch(),
            Err(E::RevisionOverflow)
        ));
    }
}
